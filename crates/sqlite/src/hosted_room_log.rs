//! Durable hosted-room authority and append-only event log.
//!
//! Bounded port of the room-log half of upstream `gateway/hosted_rooms.py`: identity, monotonic
//! sequence allocation, idempotent event replay, compare-and-swap authority epoch transfer and
//! dismantling. The log lives in the installation `shared-state.db` beside the peer grant tables
//! so an authority transfer atomically revokes lower-epoch peer reservations.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::connect;
use crate::hosted_rooms::{ensure_grant_schema, shared_db_path};

const MAX_LOG_LIMIT: i64 = 500;

#[derive(Clone, Debug, PartialEq)]
pub struct HostedRoomRecord {
    pub room_id: String,
    pub name: String,
    pub members_json: String,
    pub authority_gateway_id: String,
    pub authority_epoch: i64,
    pub next_seq: i64,
    pub revision: i64,
    pub created_at: f64,
    pub updated_at: f64,
    pub disbanded_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostedRoomEvent {
    pub room_id: String,
    pub seq: i64,
    pub event_id: String,
    pub kind: String,
    pub actor_json: String,
    pub authority_epoch: i64,
    pub payload_json: String,
    pub created_at: f64,
}

fn store_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !valid_start || !valid_rest || value.len() > 128 {
        return Err(format!("invalid {label}"));
    }
    Ok(value.to_owned())
}

fn validate_name(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 200 || value.chars().any(char::is_control) {
        return Err("invalid room name".to_owned());
    }
    Ok(value.to_owned())
}

pub(crate) fn ensure_room_log_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS hosted_rooms (
                room_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                members_json TEXT NOT NULL,
                authority_gateway_id TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL DEFAULT 1 CHECK (authority_epoch >= 1),
                next_seq INTEGER NOT NULL DEFAULT 1 CHECK (next_seq >= 1),
                revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                disbanded_at REAL
            );
            CREATE TABLE IF NOT EXISTS hosted_room_events (
                room_id TEXT NOT NULL,
                seq INTEGER NOT NULL CHECK (seq >= 1),
                event_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                actor_json TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL CHECK (authority_epoch >= 1),
                payload_json TEXT NOT NULL,
                created_at REAL NOT NULL,
                PRIMARY KEY (room_id, seq),
                UNIQUE (room_id, event_id),
                FOREIGN KEY (room_id) REFERENCES hosted_rooms(room_id)
            );
            CREATE INDEX IF NOT EXISTS idx_hosted_room_events_cursor
                ON hosted_room_events(room_id, seq);",
        )
        .map_err(store_error)?;
    ensure_grant_schema(connection)
}

pub(crate) fn open_room_db(profile_root: &Path) -> Result<Connection, String> {
    let connection = connect(&shared_db_path(profile_root)).map_err(store_error)?;
    ensure_room_log_schema(&connection)?;
    Ok(connection)
}

fn room_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostedRoomRecord> {
    Ok(HostedRoomRecord {
        room_id: row.get(0)?,
        name: row.get(1)?,
        members_json: row.get(2)?,
        authority_gateway_id: row.get(3)?,
        authority_epoch: row.get(4)?,
        next_seq: row.get(5)?,
        revision: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        disbanded_at: row.get(9)?,
    })
}

const SELECT_ROOM: &str = "SELECT room_id, name, members_json, authority_gateway_id, authority_epoch, \
     next_seq, revision, created_at, updated_at, disbanded_at FROM hosted_rooms WHERE room_id = ?1";

fn load_room(connection: &Connection, room_id: &str) -> Result<Option<HostedRoomRecord>, String> {
    connection
        .query_row(SELECT_ROOM, [room_id], room_from_row)
        .optional()
        .map_err(store_error)
}

fn event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostedRoomEvent> {
    Ok(HostedRoomEvent {
        room_id: row.get(0)?,
        seq: row.get(1)?,
        event_id: row.get(2)?,
        kind: row.get(3)?,
        actor_json: row.get(4)?,
        authority_epoch: row.get(5)?,
        payload_json: row.get(6)?,
        created_at: row.get(7)?,
    })
}

const SELECT_EVENT: &str = "SELECT room_id, seq, event_id, kind, actor_json, authority_epoch, \
     payload_json, created_at FROM hosted_room_events WHERE room_id = ?1 AND event_id = ?2";

fn load_event(
    connection: &Connection,
    room_id: &str,
    event_id: &str,
) -> Result<Option<HostedRoomEvent>, String> {
    connection
        .query_row(SELECT_EVENT, params![room_id, event_id], event_from_row)
        .optional()
        .map_err(store_error)
}

fn require_live_room(connection: &Connection, room_id: &str) -> Result<HostedRoomRecord, String> {
    let room = load_room(connection, room_id)?.ok_or_else(|| "hosted room not found".to_owned())?;
    if room.disbanded_at.is_some() {
        return Err("hosted room was disbanded".to_owned());
    }
    Ok(room)
}

pub(crate) fn require_room_authority(
    connection: &Connection,
    room_id: &str,
    gateway_id: &str,
    epoch: i64,
) -> Result<HostedRoomRecord, String> {
    let room = require_live_room(connection, room_id)?;
    if room.authority_gateway_id != gateway_id || room.authority_epoch != epoch {
        return Err("hosted room authority changed".to_owned());
    }
    Ok(room)
}

pub fn create_hosted_room(
    profile_root: &Path,
    room_id: &str,
    name: &str,
    members_json: &str,
    authority_gateway_id: &str,
    now: f64,
) -> Result<HostedRoomRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let name = validate_name(name)?;
    let authority_gateway_id = validate_identifier(authority_gateway_id, "authority_gateway_id")?;
    let members_value: Value =
        serde_json::from_str(members_json).map_err(|_| "members must be valid JSON".to_owned())?;
    if !members_value.is_array() {
        return Err("members must be a list".to_owned());
    }
    let members_json = serde_json::to_string(&members_value).map_err(store_error)?;
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    if let Some(existing) = load_room(&transaction, &room_id)? {
        if existing.name == name
            && existing.members_json == members_json
            && existing.authority_gateway_id == authority_gateway_id
            && existing.disbanded_at.is_none()
        {
            return Ok(existing);
        }
        return Err("room_id already exists with different state".to_owned());
    }
    transaction
        .execute(
            "INSERT INTO hosted_rooms(room_id, name, members_json, authority_gateway_id, \
             authority_epoch, next_seq, revision, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 1, 1, 1, ?5, ?5)",
            params![room_id, name, members_json, authority_gateway_id, now],
        )
        .map_err(store_error)?;
    let room = require_live_room(&transaction, &room_id)?;
    transaction.commit().map_err(store_error)?;
    Ok(room)
}

#[allow(clippy::too_many_arguments)]
pub fn append_hosted_room_event(
    profile_root: &Path,
    room_id: &str,
    event_id: &str,
    kind: &str,
    actor_json: &str,
    payload_json: &str,
    authority_gateway_id: &str,
    authority_epoch: i64,
    expected_latest_seq: Option<i64>,
    now: f64,
) -> Result<HostedRoomEvent, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    let kind = validate_identifier(kind, "kind")?;
    let authority_gateway_id = validate_identifier(authority_gateway_id, "authority_gateway_id")?;
    if authority_epoch < 1 {
        return Err("authority_epoch must be a positive integer".to_owned());
    }
    let actor: Value =
        serde_json::from_str(actor_json).map_err(|_| "actor must be valid JSON".to_owned())?;
    let payload: Value =
        serde_json::from_str(payload_json).map_err(|_| "payload must be valid JSON".to_owned())?;
    if !actor.is_object() || !payload.is_object() {
        return Err("actor and payload must be objects".to_owned());
    }
    let actor_json = serde_json::to_string(&actor).map_err(store_error)?;
    let payload_json = serde_json::to_string(&payload).map_err(store_error)?;
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room = require_live_room(&transaction, &room_id)?;
    if let Some(existing) = load_event(&transaction, &room_id, &event_id)? {
        if existing.kind == kind
            && existing.actor_json == actor_json
            && existing.authority_epoch == authority_epoch
            && existing.payload_json == payload_json
        {
            return Ok(existing);
        }
        return Err("event_id already exists with different content".to_owned());
    }
    if room.authority_gateway_id != authority_gateway_id || room.authority_epoch != authority_epoch
    {
        return Err("hosted room authority changed".to_owned());
    }
    if let Some(expected) = expected_latest_seq
        && expected != room.next_seq - 1
    {
        return Err("room log cursor mismatch".to_owned());
    }
    let seq = room.next_seq;
    transaction
        .execute(
            "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
             authority_epoch, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                room_id,
                seq,
                event_id,
                kind,
                actor_json,
                authority_epoch,
                payload_json,
                now
            ],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_rooms SET next_seq = next_seq + 1, revision = revision + 1, \
             updated_at = ?2 WHERE room_id = ?1",
            params![room_id, now],
        )
        .map_err(store_error)?;
    let event = load_event(&transaction, &room_id, &event_id)?
        .ok_or_else(|| "appended event could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(event)
}

pub fn claim_hosted_room_authority(
    profile_root: &Path,
    room_id: &str,
    expected_gateway_id: &str,
    expected_epoch: i64,
    new_gateway_id: &str,
    event_id: &str,
    now: f64,
) -> Result<HostedRoomRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let expected_gateway_id = validate_identifier(expected_gateway_id, "expected_gateway_id")?;
    let new_gateway_id = validate_identifier(new_gateway_id, "new_gateway_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    if expected_epoch < 1 {
        return Err("expected_epoch must be a positive integer".to_owned());
    }
    let target_epoch = expected_epoch + 1;
    let actor_json = serde_json::to_string(&serde_json::json!({
        "kind": "system",
        "id": "authority-control",
    }))
    .map_err(store_error)?;
    let payload_json = serde_json::to_string(&serde_json::json!({
        "previous_gateway_id": expected_gateway_id,
        "authority_gateway_id": new_gateway_id,
        "authority_epoch": target_epoch,
    }))
    .map_err(store_error)?;
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room = require_live_room(&transaction, &room_id)?;
    if let Some(existing) = load_event(&transaction, &room_id, &event_id)? {
        let same_content = existing.kind == "authority.claimed"
            && existing.actor_json == actor_json
            && existing.authority_epoch == target_epoch
            && existing.payload_json == payload_json;
        if !same_content {
            return Err("event_id already exists with different content".to_owned());
        }
        if room.authority_gateway_id != new_gateway_id || room.authority_epoch != target_epoch {
            return Err("authority claim succeeded but was later superseded".to_owned());
        }
        return Ok(room);
    }
    if room.authority_gateway_id != expected_gateway_id || room.authority_epoch != expected_epoch {
        return Err("hosted room authority changed".to_owned());
    }
    let seq = room.next_seq;
    transaction
        .execute(
            "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
             authority_epoch, payload_json, created_at) VALUES (?1, ?2, ?3, 'authority.claimed', ?4, ?5, ?6, ?7)",
            params![
                room_id,
                seq,
                event_id,
                actor_json,
                target_epoch,
                payload_json,
                now
            ],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_rooms SET authority_gateway_id = ?2, authority_epoch = authority_epoch + 1, \
             next_seq = next_seq + 1, revision = revision + 1, updated_at = ?3 \
             WHERE room_id = ?1 AND disbanded_at IS NULL AND authority_gateway_id = ?4 \
             AND authority_epoch = ?5",
            params![
                room_id,
                new_gateway_id,
                now,
                expected_gateway_id,
                expected_epoch
            ],
        )
        .map_err(store_error)?;
    // Fence older peer grants for this room immediately; verify_claims also checks the room log.
    transaction
        .execute(
            "UPDATE hosted_room_peer_reservations SET revoked_at = ?2, updated_at = ?2 \
             WHERE room_id = ?1 AND revoked_at IS NULL AND authority_epoch < ?3",
            params![room_id, now, target_epoch],
        )
        .map_err(store_error)?;
    let room = require_live_room(&transaction, &room_id)?;
    transaction.commit().map_err(store_error)?;
    Ok(room)
}

pub fn disband_hosted_room(
    profile_root: &Path,
    room_id: &str,
    expected_gateway_id: &str,
    expected_epoch: i64,
    now: f64,
) -> Result<HostedRoomRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let expected_gateway_id = validate_identifier(expected_gateway_id, "expected_gateway_id")?;
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room =
        load_room(&transaction, &room_id)?.ok_or_else(|| "hosted room not found".to_owned())?;
    if room.disbanded_at.is_some() {
        return Ok(room);
    }
    if room.authority_gateway_id != expected_gateway_id || room.authority_epoch != expected_epoch {
        return Err("hosted room authority changed".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_rooms SET disbanded_at = ?2, revision = revision + 1, updated_at = ?2 \
             WHERE room_id = ?1",
            params![room_id, now],
        )
        .map_err(store_error)?;
    let room = load_room(&transaction, &room_id)?
        .ok_or_else(|| "disbanded room could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(room)
}

pub fn read_hosted_room_events(
    profile_root: &Path,
    room_id: &str,
    since_seq: i64,
    limit: i64,
) -> Result<Vec<HostedRoomEvent>, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    if since_seq < 0 {
        return Err("since_seq must be a non-negative integer".to_owned());
    }
    if !(1..=MAX_LOG_LIMIT).contains(&limit) {
        return Err(format!("limit must be between 1 and {MAX_LOG_LIMIT}"));
    }
    let connection = open_room_db(profile_root)?;
    if load_room(&connection, &room_id)?.is_none() {
        return Err("hosted room not found".to_owned());
    }
    let mut statement = connection
        .prepare(
            "SELECT room_id, seq, event_id, kind, actor_json, authority_epoch, payload_json, \
             created_at FROM hosted_room_events WHERE room_id = ?1 AND seq > ?2 \
             ORDER BY seq ASC LIMIT ?3",
        )
        .map_err(store_error)?;
    let rows = statement
        .query_map(params![room_id, since_seq, limit], event_from_row)
        .map_err(store_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(store_error)
}

pub fn hosted_room_record(
    profile_root: &Path,
    room_id: &str,
) -> Result<Option<HostedRoomRecord>, String> {
    let connection = open_room_db(profile_root)?;
    load_room(&connection, room_id)
}

/// Bounded room list ordered by most recent change (`updated_at DESC, room_id ASC`).
pub fn list_hosted_rooms(
    profile_root: &Path,
    include_disbanded: bool,
    limit: i64,
    offset: i64,
) -> Result<Vec<HostedRoomRecord>, String> {
    if !(1..=500).contains(&limit) {
        return Err("limit must be between 1 and 500".to_owned());
    }
    if offset < 0 {
        return Err("offset must be a non-negative integer".to_owned());
    }
    let connection = open_room_db(profile_root)?;
    let mut statement = connection
        .prepare(
            "SELECT room_id, name, members_json, authority_gateway_id, authority_epoch, \
             next_seq, revision, created_at, updated_at, disbanded_at FROM hosted_rooms \
             WHERE disbanded_at IS NULL OR ?1 ORDER BY updated_at DESC, room_id ASC \
             LIMIT ?2 OFFSET ?3",
        )
        .map_err(store_error)?;
    let rows = statement
        .query_map(
            params![include_disbanded as i64, limit, offset],
            room_from_row,
        )
        .map_err(store_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(store_error)
}

/// Rename a live room and append its `room.renamed` event atomically. Repeating the same
/// event id + name replays; different content or a stale authority fails closed.
pub fn rename_hosted_room(
    profile_root: &Path,
    room_id: &str,
    name: &str,
    authority_gateway_id: &str,
    authority_epoch: i64,
    event_id: &str,
    now: f64,
) -> Result<HostedRoomRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let name = validate_name(name)?;
    let authority_gateway_id = validate_identifier(authority_gateway_id, "authority_gateway_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    if authority_epoch < 1 {
        return Err("authority_epoch must be a positive integer".to_owned());
    }
    let actor_json = serde_json::to_string(&serde_json::json!({
        "kind": "system",
        "id": "room-control",
    }))
    .map_err(store_error)?;
    let payload_json =
        serde_json::to_string(&serde_json::json!({"name": name})).map_err(store_error)?;
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room = require_live_room(&transaction, &room_id)?;
    if room.authority_gateway_id != authority_gateway_id || room.authority_epoch != authority_epoch
    {
        return Err("hosted room authority changed".to_owned());
    }
    if let Some(existing) = load_event(&transaction, &room_id, &event_id)? {
        if existing.kind != "room.renamed" || existing.payload_json != payload_json {
            return Err("event_id already exists with different content".to_owned());
        }
        return Ok(room);
    }
    let seq = room.next_seq;
    transaction
        .execute(
            "UPDATE hosted_rooms SET name = ?2, next_seq = next_seq + 1, \
             revision = revision + 1, updated_at = ?3 WHERE room_id = ?1",
            params![room_id, name, now],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
             authority_epoch, payload_json, created_at) VALUES (?1, ?2, ?3, 'room.renamed', ?4, ?5, ?6, ?7)",
            params![
                room_id,
                seq,
                event_id,
                actor_json,
                authority_epoch,
                payload_json,
                now
            ],
        )
        .map_err(store_error)?;
    let renamed = require_live_room(&transaction, &room_id)?;
    transaction.commit().map_err(store_error)?;
    Ok(renamed)
}

/// Latest `authority.claimed` event for the room's current epoch, if any.
pub fn hosted_room_authority_claim(
    profile_root: &Path,
    room_id: &str,
) -> Result<Option<HostedRoomEvent>, String> {
    let connection = open_room_db(profile_root)?;
    let Some(room) = load_room(&connection, room_id)? else {
        return Ok(None);
    };
    connection
        .query_row(
            "SELECT room_id, seq, event_id, kind, actor_json, authority_epoch, payload_json, \
             created_at FROM hosted_room_events WHERE room_id = ?1 AND kind = 'authority.claimed' \
             AND authority_epoch = ?2 ORDER BY seq DESC LIMIT 1",
            params![room_id, room.authority_epoch],
            event_from_row,
        )
        .optional()
        .map_err(store_error)
}

/// Whether a room grant's authority still matches the durable room log. A room identity that has
/// never been materialized in this store is allowed (legacy Desktop-driven grants); once a room
/// exists, stale epochs/gateways and disbanded rooms fail closed.
pub fn hosted_room_authority_permits(
    profile_root: &Path,
    room_id: &str,
    authority_gateway_id: &str,
    authority_epoch: i64,
) -> Result<bool, String> {
    let connection = open_room_db(profile_root)?;
    let Some(room) = load_room(&connection, room_id)? else {
        return Ok(true);
    };
    Ok(room.disbanded_at.is_none()
        && room.authority_gateway_id == authority_gateway_id
        && room.authority_epoch == authority_epoch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RoomGrantScope, peer_room_grant_is_current, reserve_peer_room, room_grant_is_revoked,
    };

    #[test]
    fn room_log_is_idempotent_and_epoch_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        std::fs::create_dir_all(&root).unwrap();
        let room = create_hosted_room(
            &root,
            "room-1",
            "Room",
            r#"[{"member_id":"m1"}]"#,
            "gw-1",
            10.0,
        )
        .unwrap();
        assert_eq!(room.authority_epoch, 1);
        let first = append_hosted_room_event(
            &root,
            "room-1",
            "e1",
            "message.user",
            r#"{"kind":"user","id":"u1"}"#,
            r#"{"text":"hi"}"#,
            "gw-1",
            1,
            Some(0),
            11.0,
        )
        .unwrap();
        assert_eq!(first.seq, 1);
        let replay = append_hosted_room_event(
            &root,
            "room-1",
            "e1",
            "message.user",
            r#"{"kind":"user","id":"u1"}"#,
            r#"{"text":"hi"}"#,
            "gw-1",
            1,
            None,
            12.0,
        )
        .unwrap();
        assert_eq!(replay.seq, 1);
        assert!(
            append_hosted_room_event(
                &root,
                "room-1",
                "e1",
                "message.user",
                r#"{"kind":"user","id":"u1"}"#,
                r#"{"text":"different"}"#,
                "gw-1",
                1,
                None,
                12.0,
            )
            .is_err()
        );
        assert!(
            append_hosted_room_event(
                &root,
                "room-1",
                "e2",
                "message.user",
                r#"{"kind":"user","id":"u1"}"#,
                r#"{"text":"x"}"#,
                "gw-2",
                2,
                None,
                12.0,
            )
            .is_err()
        );

        // A live peer grant at epoch 1 becomes unusable after an authority claim to epoch 2.
        let scope = RoomGrantScope {
            room_id: "room-1".into(),
            home_install_id: "home".into(),
            authority_gateway_id: "gw-1".into(),
            authority_epoch: 1,
            member_id: "m1".into(),
            target_install_id: "install".into(),
            target_profile: "p".into(),
            issued_at: 9.0,
        };
        reserve_peer_room(&root, &scope, 100.0, 10.0).unwrap();
        assert!(peer_room_grant_is_current(&root, &scope, 10.0).unwrap());
        assert!(hosted_room_authority_permits(&root, "room-1", "gw-1", 1).unwrap());
        let claimed =
            claim_hosted_room_authority(&root, "room-1", "gw-1", 1, "gw-2", "claim-1", 20.0)
                .unwrap();
        assert_eq!(claimed.authority_epoch, 2);
        assert!(!hosted_room_authority_permits(&root, "room-1", "gw-1", 1).unwrap());
        assert!(hosted_room_authority_permits(&root, "room-1", "gw-2", 2).unwrap());
        assert!(!peer_room_grant_is_current(&root, &scope, 21.0).unwrap());
        let _ = room_grant_is_revoked(&root, &scope, 21.0).unwrap();
        let events = read_hosted_room_events(&root, "room-1", 0, 10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].kind, "authority.claimed");
        disband_hosted_room(&root, "room-1", "gw-2", 2, 30.0).unwrap();
        assert!(!hosted_room_authority_permits(&root, "room-1", "gw-2", 2).unwrap());
        assert!(read_hosted_room_events(&root, "room-1", 0, 10).is_ok());
    }

    #[test]
    fn list_rename_claim_lookup_and_authority_fence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        std::fs::create_dir_all(&root).unwrap();
        create_hosted_room(&root, "room-a", "Alpha", "[]", "gw", 10.0).unwrap();
        create_hosted_room(&root, "room-b", "Beta", "[]", "gw", 11.0).unwrap();
        let listed = list_hosted_rooms(&root, false, 10, 0).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].room_id, "room-b");
        assert_eq!(
            list_hosted_rooms(&root, false, 1, 1).unwrap()[0].room_id,
            "room-a"
        );
        assert!(list_hosted_rooms(&root, false, 0, 0).is_err());

        let renamed =
            rename_hosted_room(&root, "room-a", "Gamma", "gw", 1, "rename-1", 20.0).unwrap();
        assert_eq!(renamed.name, "Gamma");
        assert_eq!(renamed.revision, 2);
        let replay =
            rename_hosted_room(&root, "room-a", "Gamma", "gw", 1, "rename-1", 21.0).unwrap();
        assert_eq!(replay.revision, 2);
        assert!(rename_hosted_room(&root, "room-a", "Delta", "gw", 1, "rename-1", 22.0).is_err());
        assert!(
            rename_hosted_room(&root, "room-a", "Delta", "gw-other", 1, "rename-2", 22.0).is_err()
        );
        let events = read_hosted_room_events(&root, "room-a", 0, 10).unwrap();
        assert_eq!(events.last().unwrap().kind, "room.renamed");
        assert!(
            hosted_room_authority_claim(&root, "room-a")
                .unwrap()
                .is_none()
        );
        claim_hosted_room_authority(&root, "room-a", "gw", 1, "gw-2", "claim-a", 30.0).unwrap();
        let claim = hosted_room_authority_claim(&root, "room-a")
            .unwrap()
            .unwrap();
        assert_eq!(claim.event_id, "claim-a");
        assert_eq!(claim.authority_epoch, 2);
        rename_hosted_room(&root, "room-a", "Renamed", "gw-2", 2, "rename-3", 31.0).unwrap();
        disband_hosted_room(&root, "room-a", "gw-2", 2, 40.0).unwrap();
        assert_eq!(list_hosted_rooms(&root, false, 10, 0).unwrap().len(), 1);
        assert_eq!(list_hosted_rooms(&root, true, 10, 0).unwrap().len(), 2);
    }
}
