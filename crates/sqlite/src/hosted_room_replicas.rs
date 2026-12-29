//! Hosted-room replica storage, page ingestion and takeover primitives.
//!
//! Bounded port of upstream `gateway/hosted_room_replicas.py` (+ the replica store behind
//! `ingest_page`, `replica_state`, `promote_replica` and `demote_room`): non-authority gateways
//! keep an idempotent local copy of a room log, can continue it at `epoch + 1` with a
//! lineage-proving `authority.claimed` event, and fence a stale authority with `authority.lost`.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::connect;
use crate::hosted_room_log::{
    HostedRoomEvent, HostedRoomRecord, ensure_room_log_schema, open_room_db,
};
use crate::hosted_rooms::shared_db_path;

const MAX_LOG_LIMIT: i64 = 500;

#[derive(Clone, Debug, PartialEq)]
pub struct ReplicaEvent {
    pub seq: i64,
    pub event_id: String,
    pub kind: String,
    pub actor_json: String,
    pub authority_epoch: i64,
    pub payload_json: String,
    pub created_at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReplicaState {
    pub room_id: String,
    pub room_name: String,
    pub members_json: String,
    pub authority_gateway_id: String,
    pub authority_epoch: i64,
    pub latest_seq: i64,
    pub promoted_epoch: Option<i64>,
    pub demoted_epoch: Option<i64>,
    pub updated_at: f64,
    pub event_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReplicaPromotion {
    pub room: HostedRoomRecord,
    pub claim_event: HostedRoomEvent,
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

fn ensure_replica_schema(connection: &Connection) -> Result<(), String> {
    ensure_room_log_schema(connection)?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS hosted_room_replicas (
                room_id TEXT PRIMARY KEY NOT NULL,
                room_name TEXT NOT NULL,
                members_json TEXT NOT NULL,
                authority_gateway_id TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL CHECK (authority_epoch >= 1),
                latest_seq INTEGER NOT NULL DEFAULT 0 CHECK (latest_seq >= 0),
                promoted_epoch INTEGER,
                demoted_epoch INTEGER,
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hosted_room_replica_events (
                room_id TEXT NOT NULL,
                seq INTEGER NOT NULL CHECK (seq >= 1),
                event_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                actor_json TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL CHECK (authority_epoch >= 1),
                payload_json TEXT NOT NULL,
                created_at REAL NOT NULL,
                PRIMARY KEY (room_id, seq),
                UNIQUE (room_id, event_id)
            );",
        )
        .map_err(store_error)
}

fn open_replica_db(profile_root: &Path) -> Result<Connection, String> {
    let connection = connect(&shared_db_path(profile_root)).map_err(store_error)?;
    ensure_replica_schema(&connection)?;
    Ok(connection)
}

fn replica_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReplicaState> {
    Ok(ReplicaState {
        room_id: row.get(0)?,
        room_name: row.get(1)?,
        members_json: row.get(2)?,
        authority_gateway_id: row.get(3)?,
        authority_epoch: row.get(4)?,
        latest_seq: row.get(5)?,
        promoted_epoch: row.get(6)?,
        demoted_epoch: row.get(7)?,
        updated_at: row.get(8)?,
        event_count: 0,
    })
}

const SELECT_REPLICA: &str = "SELECT room_id, room_name, members_json, authority_gateway_id, \
    authority_epoch, latest_seq, promoted_epoch, demoted_epoch, updated_at \
    FROM hosted_room_replicas WHERE room_id = ?1";

fn load_replica(connection: &Connection, room_id: &str) -> Result<Option<ReplicaState>, String> {
    let mut state = connection
        .query_row(SELECT_REPLICA, [room_id], replica_from_row)
        .optional()
        .map_err(store_error)?;
    if let Some(state) = state.as_mut() {
        state.event_count = connection
            .query_row(
                "SELECT COUNT(*) FROM hosted_room_replica_events WHERE room_id = ?1",
                [room_id],
                |row| Ok(row.get::<_, i64>(0)?),
            )
            .map_err(store_error)?
            .max(0) as usize;
    }
    Ok(state)
}

fn replica_event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReplicaEvent> {
    Ok(ReplicaEvent {
        seq: row.get(0)?,
        event_id: row.get(1)?,
        kind: row.get(2)?,
        actor_json: row.get(3)?,
        authority_epoch: row.get(4)?,
        payload_json: row.get(5)?,
        created_at: row.get(6)?,
    })
}

pub fn read_replica_events(
    profile_root: &Path,
    room_id: &str,
    since_seq: i64,
    limit: i64,
) -> Result<Vec<ReplicaEvent>, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    if since_seq < 0 {
        return Err("since_seq must be a non-negative integer".to_owned());
    }
    if !(1..=MAX_LOG_LIMIT).contains(&limit) {
        return Err(format!("limit must be between 1 and {MAX_LOG_LIMIT}"));
    }
    let connection = open_replica_db(profile_root)?;
    let mut statement = connection
        .prepare(
            "SELECT seq, event_id, kind, actor_json, authority_epoch, payload_json, created_at \
             FROM hosted_room_replica_events WHERE room_id = ?1 AND seq > ?2 \
             ORDER BY seq ASC LIMIT ?3",
        )
        .map_err(store_error)?;
    let rows = statement
        .query_map(params![room_id, since_seq, limit], replica_event_from_row)
        .map_err(store_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(store_error)
}

/// Validate and persist one `read_events()` page idempotently. Events must be contiguous within
/// the page; a seq gap, conflicting replay, or authority epoch regression fails closed.
pub fn ingest_replica_page(
    profile_root: &Path,
    room_id: &str,
    room_name: &str,
    members_json: &str,
    page: &Value,
    now: f64,
) -> Result<ReplicaState, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let room_name = validate_name(room_name)?;
    let members_value: Value =
        serde_json::from_str(members_json).map_err(|_| "members must be valid JSON".to_owned())?;
    if !members_value.is_array() {
        return Err("members must be a list".to_owned());
    }
    let members_json = serde_json::to_string(&members_value).map_err(store_error)?;
    let Some(page) = page.as_object() else {
        return Err("page must be an object".to_owned());
    };
    let authority = page
        .get("authority")
        .and_then(Value::as_object)
        .ok_or_else(|| "page.authority is required for replication".to_owned())?;
    let gateway_id = validate_identifier(
        authority
            .get("gateway_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "page.authority.gateway_id",
    )?;
    let epoch = authority
        .get("epoch")
        .and_then(Value::as_i64)
        .filter(|epoch| *epoch >= 1)
        .ok_or_else(|| "page.authority.epoch must be a positive integer".to_owned())?;
    let raw_events = page
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "page.events must be a list".to_owned())?;
    let supplied_latest_seq = page
        .get("latest_seq")
        .and_then(Value::as_i64)
        .filter(|seq| *seq >= 0);
    let mut parsed = Vec::with_capacity(raw_events.len());
    let mut previous_seq: Option<i64> = None;
    for raw in raw_events {
        let Some(event) = raw.as_object() else {
            return Err("page events must be objects".to_owned());
        };
        let seq = event
            .get("seq")
            .and_then(Value::as_i64)
            .filter(|seq| *seq >= 1)
            .ok_or_else(|| "event.seq must be a positive integer".to_owned())?;
        if let Some(previous) = previous_seq
            && seq != previous + 1
        {
            return Err("page events must be contiguous".to_owned());
        }
        previous_seq = Some(seq);
        let event_id = event
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "event.event_id must be a non-empty string".to_owned())?;
        let event_id = validate_identifier(event_id, "event.event_id")?;
        let kind = event
            .get("kind")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "event.kind must be a non-empty string".to_owned())?;
        let kind = validate_identifier(kind, "event.kind")?;
        let actor = event
            .get("actor")
            .filter(|value| value.is_object())
            .ok_or_else(|| "event.actor must be an object".to_owned())?;
        let payload = event
            .get("payload")
            .ok_or_else(|| "event.payload is required".to_owned())?;
        let actor_json = serde_json::to_string(actor).map_err(store_error)?;
        let payload_json = serde_json::to_string(payload).map_err(store_error)?;
        let event_epoch = event
            .get("authority_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(epoch);
        if event_epoch < 1 {
            return Err("event.authority_epoch must be a positive integer".to_owned());
        }
        let created_at = event
            .get("created_at")
            .and_then(Value::as_f64)
            .unwrap_or(now);
        parsed.push(ReplicaEvent {
            seq,
            event_id,
            kind,
            actor_json,
            authority_epoch: event_epoch,
            payload_json,
            created_at,
        });
    }
    let page_latest = match (parsed.last().map(|event| event.seq), supplied_latest_seq) {
        (Some(last), Some(supplied)) => last.max(supplied).max(supplied),
        (Some(last), None) => last,
        (None, Some(supplied)) => supplied,
        (None, None) => 0,
    };
    let mut connection = open_replica_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let existing = load_replica(&transaction, &room_id)?;
    let (latest_seq, promoted_epoch) = match &existing {
        Some(existing) if existing.authority_epoch > epoch => {
            return Err("replica authority epoch regressed".to_owned());
        }
        Some(existing)
            if existing.authority_epoch == epoch && existing.authority_gateway_id != gateway_id =>
        {
            return Err("replica authority lineage changed".to_owned());
        }
        Some(existing) if existing.authority_epoch == epoch => {
            // Merge contiguous/new events; gaps beyond existing latest fail closed.
            if let Some(first) = parsed.first()
                && first.seq > existing.latest_seq + 1
            {
                return Err("replica page has a sequence gap".to_owned());
            }
            for event in &parsed {
                let stored: Option<(String, String, String, i64, String)> = transaction
                    .query_row(
                        "SELECT event_id, kind, actor_json, authority_epoch, payload_json \
                         FROM hosted_room_replica_events WHERE room_id = ?1 AND seq = ?2",
                        params![room_id, event.seq],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(store_error)?;
                if let Some((id, kind, actor, event_epoch, payload)) = stored
                    && (id != event.event_id
                        || kind != event.kind
                        || actor != event.actor_json
                        || event_epoch != event.authority_epoch
                        || payload != event.payload_json)
                {
                    return Err("replica page conflicts with stored event".to_owned());
                }
            }
            (
                existing.latest_seq.max(page_latest),
                existing.promoted_epoch,
            )
        }
        Some(_) => {
            // Newer authority epoch: replace the replica log with the new lineage page.
            transaction
                .execute(
                    "DELETE FROM hosted_room_replica_events WHERE room_id = ?1",
                    [&room_id],
                )
                .map_err(store_error)?;
            (page_latest, None)
        }
        None => (page_latest, None),
    };
    transaction
        .execute(
            "INSERT INTO hosted_room_replicas(room_id, room_name, members_json, \
             authority_gateway_id, authority_epoch, latest_seq, promoted_epoch, demoted_epoch, \
             updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8) \
             ON CONFLICT(room_id) DO UPDATE SET room_name = excluded.room_name, \
             members_json = excluded.members_json, \
             authority_gateway_id = excluded.authority_gateway_id, \
             authority_epoch = excluded.authority_epoch, latest_seq = excluded.latest_seq, \
             promoted_epoch = excluded.promoted_epoch, updated_at = excluded.updated_at",
            params![
                room_id,
                room_name,
                members_json,
                gateway_id,
                epoch,
                latest_seq,
                promoted_epoch,
                now
            ],
        )
        .map_err(store_error)?;
    for event in &parsed {
        transaction
            .execute(
                "INSERT OR IGNORE INTO hosted_room_replica_events(room_id, seq, event_id, \
                 kind, actor_json, authority_epoch, payload_json, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    room_id,
                    event.seq,
                    event.event_id,
                    event.kind,
                    event.actor_json,
                    event.authority_epoch,
                    event.payload_json,
                    event.created_at
                ],
            )
            .map_err(store_error)?;
    }
    let state = load_replica(&transaction, &room_id)?
        .ok_or_else(|| "replica page could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(state)
}

pub fn replica_state(profile_root: &Path, room_id: &str) -> Result<Option<ReplicaState>, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let connection = open_replica_db(profile_root)?;
    load_replica(&connection, &room_id)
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

const SELECT_ROOM: &str = "SELECT room_id, name, members_json, authority_gateway_id, \
    authority_epoch, next_seq, revision, created_at, updated_at, disbanded_at \
    FROM hosted_rooms WHERE room_id = ?1";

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

/// Continue a replicated room on this gateway at `epoch + 1` with a lineage-proving
/// `authority.claimed` event; the replica log is copied into the authoritative store first.
#[allow(clippy::too_many_arguments)]
pub fn promote_replica(
    profile_root: &Path,
    room_id: &str,
    local_gateway_id: &str,
    reason: &str,
    event_id: &str,
    now: f64,
) -> Result<ReplicaPromotion, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let local_gateway_id = validate_identifier(local_gateway_id, "local_gateway_id")?;
    let event_id = validate_identifier(event_id, "event_id")?;
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 200 || reason.chars().any(char::is_control) {
        return Err("reason must be a non-empty string of at most 200 chars".to_owned());
    }
    let mut connection = open_room_db(profile_root)?;
    ensure_replica_schema(&connection)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let replica = load_replica(&transaction, &room_id)?
        .ok_or_else(|| "hosted room replica not found".to_owned())?;
    let target_epoch = replica.authority_epoch + 1;
    let actor_json = serde_json::to_string(&json!({"kind": "system", "id": "authority-control"}))
        .map_err(store_error)?;
    let payload_json = serde_json::to_string(&json!({
        "previous_gateway_id": replica.authority_gateway_id,
        "authority_gateway_id": local_gateway_id,
        "authority_epoch": target_epoch,
        "reason": reason,
        "replica": true,
    }))
    .map_err(store_error)?;
    // Idempotent replay of this exact claim event.
    let existing_event: Option<HostedRoomEvent> = transaction
        .query_row(
            "SELECT room_id, seq, event_id, kind, actor_json, authority_epoch, payload_json, \
             created_at FROM hosted_room_events WHERE room_id = ?1 AND event_id = ?2",
            params![room_id, event_id],
            event_from_row,
        )
        .optional()
        .map_err(store_error)?;
    if let Some(event) = existing_event {
        if event.kind != "authority.claimed"
            || event.authority_epoch != target_epoch
            || event.actor_json != actor_json
            || event.payload_json != payload_json
        {
            return Err("event_id already exists with different content".to_owned());
        }
        let room = load_room(&transaction, &room_id)?
            .ok_or_else(|| "promoted room could not be reloaded".to_owned())?;
        if room.authority_gateway_id != local_gateway_id || room.authority_epoch != target_epoch {
            return Err("replica promotion was superseded".to_owned());
        }
        transaction.commit().map_err(store_error)?;
        return Ok(ReplicaPromotion {
            room,
            claim_event: event,
        });
    }
    let existing_room = load_room(&transaction, &room_id)?;
    if let Some(room) = &existing_room {
        if room.disbanded_at.is_some() {
            return Err("hosted room was disbanded".to_owned());
        }
        if room.authority_epoch > replica.authority_epoch {
            return Err("replica authority is stale".to_owned());
        }
    }
    let replica_events: Vec<ReplicaEvent> = {
        let mut statement = transaction
            .prepare(
                "SELECT seq, event_id, kind, actor_json, authority_epoch, payload_json, \
                 created_at FROM hosted_room_replica_events WHERE room_id = ?1 \
                 ORDER BY seq ASC",
            )
            .map_err(store_error)?;
        let rows = statement
            .query_map([&room_id], replica_event_from_row)
            .map_err(store_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(store_error)?
    };
    let last_seq = replica_events.last().map_or(0, |event| event.seq);
    let next_seq = last_seq + 1;
    match existing_room {
        Some(room) => {
            transaction
                .execute(
                    "DELETE FROM hosted_room_events WHERE room_id = ?1",
                    [&room_id],
                )
                .map_err(store_error)?;
            transaction
                .execute(
                    "UPDATE hosted_rooms SET name = ?2, members_json = ?3, \
                     authority_gateway_id = ?4, authority_epoch = ?5, next_seq = ?6, \
                     revision = revision + 1, updated_at = ?7 WHERE room_id = ?1",
                    params![
                        room_id,
                        replica.room_name,
                        replica.members_json,
                        replica.authority_gateway_id,
                        replica.authority_epoch,
                        next_seq,
                        now
                    ],
                )
                .map_err(store_error)?;
            let _ = room;
        }
        None => {
            transaction
                .execute(
                    "INSERT INTO hosted_rooms(room_id, name, members_json, \
                     authority_gateway_id, authority_epoch, next_seq, revision, created_at, \
                     updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                    params![
                        room_id,
                        replica.room_name,
                        replica.members_json,
                        replica.authority_gateway_id,
                        replica.authority_epoch,
                        next_seq,
                        now
                    ],
                )
                .map_err(store_error)?;
        }
    }
    for event in &replica_events {
        transaction
            .execute(
                "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
                 authority_epoch, payload_json, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    room_id,
                    event.seq,
                    event.event_id,
                    event.kind,
                    event.actor_json,
                    event.authority_epoch,
                    event.payload_json,
                    event.created_at
                ],
            )
            .map_err(store_error)?;
    }
    transaction
        .execute(
            "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
             authority_epoch, payload_json, created_at) \
             VALUES (?1, ?2, ?3, 'authority.claimed', ?4, ?5, ?6, ?7)",
            params![
                room_id,
                next_seq,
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
            "UPDATE hosted_rooms SET authority_gateway_id = ?2, authority_epoch = ?3, \
             next_seq = next_seq + 1, revision = revision + 1, updated_at = ?4 \
             WHERE room_id = ?1",
            params![room_id, local_gateway_id, target_epoch, now],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_room_replicas SET promoted_epoch = ?2, updated_at = ?3 \
             WHERE room_id = ?1",
            params![room_id, target_epoch, now],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_room_peer_reservations SET revoked_at = ?2, updated_at = ?2 \
             WHERE room_id = ?1 AND revoked_at IS NULL AND authority_epoch < ?3",
            params![room_id, now, target_epoch],
        )
        .map_err(store_error)?;
    let room = load_room(&transaction, &room_id)?
        .ok_or_else(|| "promoted room could not be reloaded".to_owned())?;
    let claim_event = transaction
        .query_row(
            "SELECT room_id, seq, event_id, kind, actor_json, authority_epoch, payload_json, \
             created_at FROM hosted_room_events WHERE room_id = ?1 AND event_id = ?2",
            params![room_id, event_id],
            event_from_row,
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(ReplicaPromotion { room, claim_event })
}

/// Fence this gateway's stale authority after observing a proven newer lineage epoch.
#[allow(clippy::too_many_arguments)]
pub fn demote_room(
    profile_root: &Path,
    room_id: &str,
    local_gateway_id: &str,
    observed_gateway_id: &str,
    observed_epoch: i64,
    now: f64,
) -> Result<HostedRoomRecord, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let local_gateway_id = validate_identifier(local_gateway_id, "local_gateway_id")?;
    let observed_gateway_id = validate_identifier(observed_gateway_id, "observed_gateway_id")?;
    if observed_epoch < 1 {
        return Err("observed_epoch must be a positive integer".to_owned());
    }
    let mut connection = open_room_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room =
        load_room(&transaction, &room_id)?.ok_or_else(|| "hosted room not found".to_owned())?;
    if room.disbanded_at.is_some() {
        return Err("hosted room was disbanded".to_owned());
    }
    if room.authority_gateway_id == observed_gateway_id && room.authority_epoch == observed_epoch {
        transaction.commit().map_err(store_error)?;
        return Ok(room);
    }
    if room.authority_gateway_id != local_gateway_id {
        return Err("hosted room is not owned by this gateway".to_owned());
    }
    if observed_epoch <= room.authority_epoch {
        return Err("observed authority epoch is not newer".to_owned());
    }
    let event_id = format!(
        "authority-lost-{}-to-{observed_epoch}",
        room.authority_epoch
    );
    let event_id = validate_identifier(&event_id, "event_id")?;
    let actor_json = serde_json::to_string(&json!({"kind": "system", "id": "authority-control"}))
        .map_err(store_error)?;
    let payload_json = serde_json::to_string(&json!({
        "previous_gateway_id": local_gateway_id,
        "observed_gateway_id": observed_gateway_id,
        "observed_epoch": observed_epoch,
        "local_gateway_id": local_gateway_id,
    }))
    .map_err(store_error)?;
    let seq = room.next_seq;
    transaction
        .execute(
            "INSERT INTO hosted_room_events(room_id, seq, event_id, kind, actor_json, \
             authority_epoch, payload_json, created_at) \
             VALUES (?1, ?2, ?3, 'authority.lost', ?4, ?5, ?6, ?7)",
            params![
                room_id,
                seq,
                event_id,
                actor_json,
                observed_epoch,
                payload_json,
                now
            ],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_rooms SET authority_gateway_id = ?2, authority_epoch = ?3, \
             next_seq = next_seq + 1, revision = revision + 1, updated_at = ?4 \
             WHERE room_id = ?1",
            params![room_id, observed_gateway_id, observed_epoch, now],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_room_peer_reservations SET revoked_at = ?2, updated_at = ?2 \
             WHERE room_id = ?1 AND revoked_at IS NULL AND authority_epoch < ?3",
            params![room_id, now, observed_epoch],
        )
        .map_err(store_error)?;
    let room = load_room(&transaction, &room_id)?
        .ok_or_else(|| "demoted room could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted_room_log::{create_hosted_room, read_hosted_room_events};

    fn page(epoch: i64, gateway: &str, events: Vec<Value>) -> Value {
        json!({
            "authority": {"gateway_id": gateway, "epoch": epoch},
            "events": events,
            "latest_seq": events.last().and_then(|event| event["seq"].as_i64()).unwrap_or(0),
        })
    }

    fn event(seq: i64, id: &str, kind: &str, text: &str) -> Value {
        json!({
            "seq": seq,
            "event_id": id,
            "kind": kind,
            "actor": {"kind": "user", "id": "desktop"},
            "payload": {"text": text},
        })
    }

    #[test]
    fn ingest_is_idempotent_rejects_gaps_and_epoch_regression() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = page(1, "gw-a", vec![event(1, "u1", "message.user", "hi")]);
        let state =
            ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &first, 10.0)
                .unwrap();
        assert_eq!(state.authority_epoch, 1);
        assert_eq!(state.latest_seq, 1);
        assert_eq!(state.event_count, 1);
        // Replaying the same page is idempotent.
        let replay =
            ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &first, 11.0)
                .unwrap();
        assert_eq!(replay.event_count, 1);
        // Appending the next contiguous event works.
        let next = page(
            1,
            "gw-a",
            vec![
                event(1, "u1", "message.user", "hi"),
                event(2, "u2", "message.user", "there"),
            ],
        );
        let state =
            ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &next, 12.0)
                .unwrap();
        assert_eq!(state.latest_seq, 2);
        assert_eq!(state.event_count, 2);
        // Gap fails closed.
        let gap = page(1, "gw-a", vec![event(4, "u4", "message.user", "gap")]);
        assert!(
            ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &gap, 13.0)
                .unwrap_err()
                .contains("gap")
        );
        // Conflicting content for an existing seq fails closed.
        let conflict = page(1, "gw-a", vec![event(2, "u2", "message.user", "changed")]);
        assert!(
            ingest_replica_page(
                root,
                "room",
                "Room",
                r#"[{"member_id":"a"}]"#,
                &conflict,
                14.0
            )
            .unwrap_err()
            .contains("conflicts")
        );
        // Authority regression fails closed; a newer epoch replaces the lineage log.
        let regressed = page(0, "gw-a", vec![]);
        assert!(
            ingest_replica_page(
                root,
                "room",
                "Room",
                r#"[{"member_id":"a"}]"#,
                &regressed,
                15.0
            )
            .is_err()
        );
        let newer = page(2, "gw-b", vec![event(1, "b1", "message.user", "new era")]);
        let state =
            ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &newer, 16.0)
                .unwrap();
        assert_eq!(state.authority_epoch, 2);
        assert_eq!(state.authority_gateway_id, "gw-b");
        assert_eq!(state.event_count, 1);
        assert_eq!(read_replica_events(root, "room", 0, 10).unwrap().len(), 1);
    }

    #[test]
    fn promote_copies_log_claims_next_epoch_and_replays_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let page = page(2, "gw-a", vec![event(1, "u1", "message.user", "hi")]);
        ingest_replica_page(root, "room", "Room", r#"[{"member_id":"a"}]"#, &page, 10.0).unwrap();
        let promoted = promote_replica(
            root,
            "room",
            "gw-b",
            "authority-unreachable",
            "claim-1",
            20.0,
        )
        .unwrap();
        assert_eq!(promoted.room.authority_gateway_id, "gw-b");
        assert_eq!(promoted.room.authority_epoch, 3);
        assert_eq!(promoted.claim_event.kind, "authority.claimed");
        assert_eq!(promoted.claim_event.authority_epoch, 3);
        assert_eq!(promoted.claim_event.seq, 2);
        let events = read_hosted_room_events(root, "room", 0, 10).unwrap();
        assert_eq!(events.len(), 2);
        // Exact replay returns the same promotion.
        let replay = promote_replica(
            root,
            "room",
            "gw-b",
            "authority-unreachable",
            "claim-1",
            21.0,
        )
        .unwrap();
        assert_eq!(replay.room, promoted.room);
        assert_eq!(replay.claim_event, promoted.claim_event);
        // A different claim event is stale because the authoritative epoch advanced.
        assert!(promote_replica(root, "room", "gw-c", "takeover", "claim-2", 22.0).is_err());
        let state = replica_state(root, "room").unwrap().unwrap();
        assert_eq!(state.promoted_epoch, Some(3));
    }

    #[test]
    fn demote_fences_stale_authority_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_hosted_room(root, "room", "Room", "[]", "gw-a", 1.0).unwrap();
        assert!(demote_room(root, "room", "gw-a", "gw-b", 1, 2.0).is_err());
        let demoted = demote_room(root, "room", "gw-a", "gw-b", 2, 3.0).unwrap();
        assert_eq!(demoted.authority_gateway_id, "gw-b");
        assert_eq!(demoted.authority_epoch, 2);
        let events = read_hosted_room_events(root, "room", 0, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "authority.lost");
        assert_eq!(events[0].authority_epoch, 2);
        // Idempotent once the observed lineage is already adopted.
        let again = demote_room(root, "room", "gw-a", "gw-b", 2, 4.0).unwrap();
        assert_eq!(again, demoted);
    }
}
