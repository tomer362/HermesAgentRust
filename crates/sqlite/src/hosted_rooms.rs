//! Minimal shared-state persistence for hosted-room peer grants.
//!
//! Mirrors the upstream `shared-state.db` grant fence/reservation tables used by the API
//! server's room-member routes: a scope-keyed revocation fence and a per-room/member/profile
//! reservation row. The full hosted-room driver/log lives outside this bounded port.

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::connect;

/// Grant identity/scope fields read by the reservation and revocation checks.
#[derive(Clone, Debug)]
pub struct RoomGrantScope {
    pub room_id: String,
    pub home_install_id: String,
    pub authority_gateway_id: String,
    pub authority_epoch: i64,
    pub member_id: String,
    pub target_install_id: String,
    pub target_profile: String,
    pub issued_at: f64,
}

pub(crate) fn shared_db_path(profile_root: &Path) -> PathBuf {
    let root = profile_root
        .canonicalize()
        .unwrap_or_else(|_| profile_root.to_path_buf());
    if root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(home) = root.parent().and_then(Path::parent)
    {
        return home.join("shared-state.db");
    }
    root.join("shared-state.db")
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let fields = entries
                .into_iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{fields}}}")
        }
        serde_json::Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn scope_key(claims: &RoomGrantScope) -> String {
    let value = serde_json::json!({
        "room_id": claims.room_id,
        "home_install_id": claims.home_install_id,
        "authority_gateway_id": claims.authority_gateway_id,
        "authority_epoch": claims.authority_epoch.to_string(),
        "member_id": claims.member_id,
        "target_install_id": claims.target_install_id,
        "target_profile": claims.target_profile,
    });
    let digest = Sha256::digest(canonical_json(&value).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn store_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(crate) fn ensure_grant_schema(connection: &rusqlite::Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS hosted_room_revoked_grants (
                scope_key TEXT PRIMARY KEY,
                expires_at REAL NOT NULL,
                revoked_before REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hosted_room_peer_reservations (
                room_id TEXT NOT NULL,
                member_id TEXT NOT NULL,
                target_profile TEXT NOT NULL,
                authority_gateway_id TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL CHECK (authority_epoch >= 1),
                expires_at REAL NOT NULL,
                revoked_at REAL,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                PRIMARY KEY (room_id, member_id, target_profile)
            );
            CREATE TABLE IF NOT EXISTS hosted_room_peer_routes (
                room_id TEXT NOT NULL,
                member_id TEXT NOT NULL,
                target_install_id TEXT NOT NULL,
                target_profile TEXT NOT NULL,
                target_url TEXT NOT NULL,
                transport_security TEXT NOT NULL,
                capability_digest TEXT NOT NULL,
                execution_policy_digest TEXT NOT NULL,
                grant TEXT NOT NULL,
                cancellation_scope_id TEXT NOT NULL,
                trace_id TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                PRIMARY KEY (room_id, member_id)
            );",
        )
        .map_err(store_error)
}

fn open_store(profile_root: &Path) -> Result<rusqlite::Connection, String> {
    let path = shared_db_path(profile_root);
    let connection = connect(&path).map_err(store_error)?;
    ensure_grant_schema(&connection)?;
    Ok(connection)
}

/// Reserve a peer room for a grant's authority; a higher authority supersedes lower epochs.
pub fn reserve_peer_room(
    profile_root: &Path,
    claims: &RoomGrantScope,
    expires_at: f64,
    now: f64,
) -> Result<(), String> {
    if expires_at <= now {
        return Err("peer room reservation must expire in the future".to_owned());
    }
    let mut connection = open_store(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    transaction
        .execute(
            "DELETE FROM hosted_room_peer_reservations WHERE expires_at <= ?1",
            [now],
        )
        .map_err(store_error)?;
    // A live reservation of this room/profile (or this member's own row) with a higher epoch,
    // or a different authority at the same epoch, wins.
    let conflict: Option<(String, i64, String)> = transaction
        .query_row(
            "SELECT authority_gateway_id, authority_epoch, member_id FROM hosted_room_peer_reservations \
             WHERE room_id = ?1 AND target_profile = ?2 AND expires_at > ?3 AND revoked_at IS NULL \
             AND member_id != ?4 \
             ORDER BY authority_epoch DESC LIMIT 1",
            params![claims.room_id, claims.target_profile, now, claims.member_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(store_error)?;
    if let Some((gateway, epoch, _member)) = &conflict
        && (*epoch > claims.authority_epoch
            || (*epoch == claims.authority_epoch && gateway != &claims.authority_gateway_id))
    {
        return Err("peer room reservation authority changed".to_owned());
    }
    let own_conflict: Option<(String, i64)> = transaction
        .query_row(
            "SELECT authority_gateway_id, authority_epoch FROM hosted_room_peer_reservations \
             WHERE room_id = ?1 AND member_id = ?2 AND target_profile = ?3 \
             AND expires_at > ?4 AND revoked_at IS NULL",
            params![claims.room_id, claims.member_id, claims.target_profile, now],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(store_error)?;
    if let Some((gateway, epoch)) = own_conflict
        && (epoch > claims.authority_epoch
            || (epoch == claims.authority_epoch && gateway != claims.authority_gateway_id))
    {
        return Err("peer room reservation authority changed".to_owned());
    }
    // Revoke lower-epoch reservations for the same room/profile.
    transaction
        .execute(
            "UPDATE hosted_room_peer_reservations SET revoked_at = ?4, updated_at = ?4 \
             WHERE room_id = ?1 AND target_profile = ?2 AND expires_at > ?3 AND revoked_at IS NULL \
             AND authority_epoch < ?5",
            params![
                claims.room_id,
                claims.target_profile,
                now,
                now,
                claims.authority_epoch
            ],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "INSERT INTO hosted_room_peer_reservations(room_id, member_id, target_profile, \
             authority_gateway_id, authority_epoch, expires_at, revoked_at, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?7) \
             ON CONFLICT(room_id, member_id, target_profile) DO UPDATE SET \
             authority_gateway_id = excluded.authority_gateway_id, \
             authority_epoch = excluded.authority_epoch, \
             expires_at = excluded.expires_at, revoked_at = NULL, updated_at = excluded.updated_at",
            params![
                claims.room_id,
                claims.member_id,
                claims.target_profile,
                claims.authority_gateway_id,
                claims.authority_epoch,
                expires_at,
                now
            ],
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)
}

/// Whether the scope has an unexpired revocation at or after the grant's `issued_at`.
pub fn room_grant_is_revoked(
    profile_root: &Path,
    claims: &RoomGrantScope,
    now: f64,
) -> Result<bool, String> {
    let connection = open_store(profile_root)?;
    let key = scope_key(claims);
    let revoked: Option<f64> = connection
        .query_row(
            "SELECT revoked_before FROM hosted_room_revoked_grants \
             WHERE scope_key = ?1 AND expires_at > ?2",
            params![key, now],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    Ok(revoked.is_some_and(|revoked_before| revoked_before >= claims.issued_at))
}

/// Whether a live, unrevoked reservation matches the claim's room, member, profile and authority.
pub fn peer_room_grant_is_current(
    profile_root: &Path,
    claims: &RoomGrantScope,
    now: f64,
) -> Result<bool, String> {
    let connection = open_store(profile_root)?;
    let found: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_room_peer_reservations \
             WHERE room_id = ?1 AND member_id = ?2 AND target_profile = ?3 \
             AND authority_gateway_id = ?4 AND authority_epoch = ?5 \
             AND expires_at > ?6 AND revoked_at IS NULL)",
            params![
                claims.room_id,
                claims.member_id,
                claims.target_profile,
                claims.authority_gateway_id,
                claims.authority_epoch,
                now
            ],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    Ok(found)
}

/// Revoke every grant issued at or before `now` for one exact room scope.
pub fn revoke_room_grant_scope(
    profile_root: &Path,
    claims: &RoomGrantScope,
    expires_at: f64,
    now: f64,
) -> Result<(), String> {
    if expires_at <= now {
        return Ok(());
    }
    let mut connection = open_store(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    transaction
        .execute(
            "DELETE FROM hosted_room_revoked_grants WHERE expires_at <= ?1",
            [now],
        )
        .map_err(store_error)?;
    let key = scope_key(claims);
    transaction
        .execute(
            "INSERT INTO hosted_room_revoked_grants(scope_key, expires_at, revoked_before) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(scope_key) DO UPDATE SET \
             expires_at = MAX(expires_at, excluded.expires_at), \
             revoked_before = MAX(revoked_before, excluded.revoked_before)",
            params![key, expires_at, now],
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "UPDATE hosted_room_peer_reservations SET revoked_at = ?4, updated_at = ?4 \
             WHERE room_id = ?1 AND member_id = ?2 AND target_profile = ?3 \
             AND authority_gateway_id = ?5 AND authority_epoch = ?6 \
             AND revoked_at IS NULL AND expires_at > ?4",
            params![
                claims.room_id,
                claims.member_id,
                claims.target_profile,
                now,
                claims.authority_gateway_id,
                claims.authority_epoch
            ],
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)
}

/// Persisted RoomLink route for one remote member on the room home.
#[derive(Clone, Debug, PartialEq)]
pub struct HostedRoomPeerRoute {
    pub room_id: String,
    pub member_id: String,
    pub target_install_id: String,
    pub target_profile: String,
    pub target_url: String,
    pub transport_security: String,
    pub capability_digest: String,
    pub execution_policy_digest: String,
    pub grant: String,
    pub cancellation_scope_id: String,
    pub trace_id: String,
    pub status: String,
    pub created_at: f64,
    pub updated_at: f64,
}

fn route_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostedRoomPeerRoute> {
    Ok(HostedRoomPeerRoute {
        room_id: row.get(0)?,
        member_id: row.get(1)?,
        target_install_id: row.get(2)?,
        target_profile: row.get(3)?,
        target_url: row.get(4)?,
        transport_security: row.get(5)?,
        capability_digest: row.get(6)?,
        execution_policy_digest: row.get(7)?,
        grant: row.get(8)?,
        cancellation_scope_id: row.get(9)?,
        trace_id: row.get(10)?,
        status: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

const SELECT_PEER_ROUTE: &str = "SELECT room_id, member_id, target_install_id, target_profile, \
     target_url, transport_security, capability_digest, execution_policy_digest, grant, \
     cancellation_scope_id, trace_id, status, created_at, updated_at \
     FROM hosted_room_peer_routes";

pub fn existing_peer_route(
    profile_root: &Path,
    room_id: &str,
    member_id: &str,
) -> Result<Option<HostedRoomPeerRoute>, String> {
    let connection = open_store(profile_root)?;
    connection
        .query_row(
            &format!("{SELECT_PEER_ROUTE} WHERE room_id = ?1 AND member_id = ?2"),
            params![room_id, member_id],
            route_from_row,
        )
        .optional()
        .map_err(store_error)
}

pub fn save_peer_route(
    profile_root: &Path,
    route: &HostedRoomPeerRoute,
) -> Result<HostedRoomPeerRoute, String> {
    let mut connection = open_store(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    transaction
        .execute(
            "INSERT INTO hosted_room_peer_routes(room_id, member_id, target_install_id, \
             target_profile, target_url, transport_security, capability_digest, \
             execution_policy_digest, grant, cancellation_scope_id, trace_id, status, \
             created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
             ?12, ?13, ?14) ON CONFLICT(room_id, member_id) DO UPDATE SET \
             target_install_id = excluded.target_install_id, target_profile = excluded.target_profile, \
             target_url = excluded.target_url, transport_security = excluded.transport_security, \
             capability_digest = excluded.capability_digest, \
             execution_policy_digest = excluded.execution_policy_digest, grant = excluded.grant, \
             cancellation_scope_id = excluded.cancellation_scope_id, trace_id = excluded.trace_id, \
             status = excluded.status, updated_at = excluded.updated_at",
            params![
                route.room_id,
                route.member_id,
                route.target_install_id,
                route.target_profile,
                route.target_url,
                route.transport_security,
                route.capability_digest,
                route.execution_policy_digest,
                route.grant,
                route.cancellation_scope_id,
                route.trace_id,
                route.status,
                route.created_at,
                route.updated_at
            ],
        )
        .map_err(store_error)?;
    let saved = transaction
        .query_row(
            &format!("{SELECT_PEER_ROUTE} WHERE room_id = ?1 AND member_id = ?2"),
            params![route.room_id, route.member_id],
            route_from_row,
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(saved)
}

pub fn list_peer_routes(
    profile_root: &Path,
    room_id: &str,
) -> Result<Vec<HostedRoomPeerRoute>, String> {
    let connection = open_store(profile_root)?;
    let mut statement = connection
        .prepare(&format!(
            "{SELECT_PEER_ROUTE} WHERE room_id = ?1 ORDER BY member_id ASC"
        ))
        .map_err(store_error)?;
    let rows = statement
        .query_map([room_id], route_from_row)
        .map_err(store_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(store_error)
}

pub fn delete_peer_routes(profile_root: &Path, room_id: &str) -> Result<usize, String> {
    let connection = open_store(profile_root)?;
    connection
        .execute(
            "DELETE FROM hosted_room_peer_routes WHERE room_id = ?1",
            [room_id],
        )
        .map_err(store_error)
}

/// Test/helper: create a profile root's shared-state path check.
pub fn shared_state_path(profile_root: &Path) -> PathBuf {
    shared_db_path(profile_root)
}
