//! Durable hosted-room driver lease and task state machine.
//!
//! Bounded port of upstream `gateway/hosted_room_driver.py` and the lease/task persistence behind
//! it. A driver lease is tied to the room's live authority epoch and a monotonic process/lease
//! generation; abandoned running tasks are fenced as `indeterminate` by recovery rather than
//! silently re-run.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::hosted_room_log::{HostedRoomRecord, open_room_db, require_room_authority};

#[derive(Clone, Debug, PartialEq)]
pub struct DriverLease {
    pub room_id: String,
    pub gateway_id: String,
    pub authority_epoch: i64,
    pub process_generation: String,
    pub lease_generation: i64,
    pub expires_at: f64,
    pub reclaimed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DriverTaskId {
    pub room_id: String,
    pub task_id: String,
    pub thread_id: String,
    pub turn_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DriverTaskAttempt {
    pub identity: DriverTaskId,
    pub lease: DriverLease,
    pub execution_generation: i64,
    pub cancel_generation: i64,
    pub target_profile: String,
    pub prompt: String,
    pub source_event_seq: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DriverRecovery {
    pub queued: Vec<DriverTaskId>,
    pub indeterminate: Vec<DriverTaskId>,
}

fn store_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn validate_text(value: &str, label: &str, max_chars: usize) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max_chars || value.chars().any(char::is_control)
    {
        return Err(format!("{label} is invalid"));
    }
    Ok(value.to_owned())
}

fn validate_identifier(value: &str, label: &str) -> Result<String, String> {
    let value = validate_text(value, label, 128)?;
    let mut chars = value.chars();
    let valid_start = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    let valid_rest = chars
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-'));
    if !valid_start || !valid_rest {
        return Err(format!("invalid {label}"));
    }
    Ok(value)
}

fn ensure_driver_schema(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS hosted_room_driver_leases (
                room_id TEXT PRIMARY KEY NOT NULL,
                gateway_id TEXT NOT NULL,
                authority_epoch INTEGER NOT NULL CHECK (authority_epoch >= 1),
                process_generation TEXT NOT NULL,
                lease_generation INTEGER NOT NULL CHECK (lease_generation >= 1),
                expires_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hosted_room_driver_tasks (
                room_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                turn_id TEXT NOT NULL,
                admitted_order INTEGER NOT NULL,
                target_profile TEXT NOT NULL,
                prompt TEXT NOT NULL,
                source_event_seq INTEGER NOT NULL CHECK (source_event_seq >= 1),
                status TEXT NOT NULL,
                execution_generation INTEGER NOT NULL DEFAULT 0,
                cancel_generation INTEGER NOT NULL DEFAULT 0,
                run_gateway_id TEXT,
                run_process_generation TEXT,
                run_lease_generation INTEGER,
                cancel_id TEXT,
                settlement_id TEXT,
                settlement_status TEXT,
                result_json TEXT,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                started_at REAL,
                terminal_at REAL,
                indeterminate_at REAL,
                PRIMARY KEY (room_id, task_id, thread_id, turn_id)
            );
            CREATE INDEX IF NOT EXISTS idx_hosted_room_driver_tasks_order
                ON hosted_room_driver_tasks(room_id, admitted_order);",
        )
        .map_err(store_error)
}

fn open_driver_db(profile_root: &Path) -> Result<Connection, String> {
    let connection = open_room_db(profile_root)?;
    ensure_driver_schema(&connection)?;
    Ok(connection)
}

fn now_lease_ttl(ttl_seconds: f64, now: f64) -> Result<(f64, f64), String> {
    if !ttl_seconds.is_finite() || ttl_seconds <= 0.0 || !now.is_finite() {
        return Err("ttl_seconds must be a finite positive number".to_owned());
    }
    let expiry = now + ttl_seconds;
    if !expiry.is_finite() {
        return Err("lease expiry must be finite".to_owned());
    }
    Ok((now, ttl_seconds))
}

#[allow(clippy::type_complexity)]
fn lease_row(
    connection: &Connection,
    room_id: &str,
) -> Result<Option<(String, i64, String, i64, f64)>, String> {
    connection
        .query_row(
            "SELECT gateway_id, authority_epoch, process_generation, lease_generation, expires_at \
             FROM hosted_room_driver_leases WHERE room_id = ?1",
            [room_id],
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
        .map_err(store_error)
}

fn require_lease(
    connection: &Connection,
    lease: &DriverLease,
    now: f64,
    allow_expired: bool,
) -> Result<(), String> {
    let row = lease_row(connection, &lease.room_id)?
        .ok_or_else(|| "driver lease is stale or expired".to_owned())?;
    if row.0 != lease.gateway_id
        || row.1 != lease.authority_epoch
        || row.2 != lease.process_generation
        || row.3 != lease.lease_generation
    {
        return Err("driver lease is stale or expired".to_owned());
    }
    if !allow_expired && row.4 <= now {
        return Err("driver lease is stale or expired".to_owned());
    }
    Ok(())
}

fn task_view(connection: &Connection, identity: &DriverTaskId) -> Result<Option<Value>, String> {
    connection
        .query_row(
            "SELECT target_profile, prompt, source_event_seq, status, execution_generation, \
             cancel_generation, run_gateway_id, run_process_generation, run_lease_generation, \
             cancel_id, settlement_id, settlement_status, result_json, created_at, updated_at, \
             started_at, terminal_at, indeterminate_at, admitted_order \
             FROM hosted_room_driver_tasks WHERE room_id = ?1 AND task_id = ?2 \
             AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id
            ],
            |row| {
                let result_json: Option<String> = row.get(12)?;
                Ok(json!({
                    "room_id": identity.room_id,
                    "task_id": identity.task_id,
                    "thread_id": identity.thread_id,
                    "turn_id": identity.turn_id,
                    "target_profile": row.get::<_, String>(0)?,
                    "prompt": row.get::<_, String>(1)?,
                    "source_event_seq": row.get::<_, i64>(2)?,
                    "status": row.get::<_, String>(3)?,
                    "execution_generation": row.get::<_, i64>(4)?,
                    "cancel_generation": row.get::<_, i64>(5)?,
                    "run_gateway_id": row.get::<_, Option<String>>(6)?,
                    "run_process_generation": row.get::<_, Option<String>>(7)?,
                    "run_lease_generation": row.get::<_, Option<i64>>(8)?,
                    "cancel_id": row.get::<_, Option<String>>(9)?,
                    "settlement_id": row.get::<_, Option<String>>(10)?,
                    "settlement_status": row.get::<_, Option<String>>(11)?,
                    "result": result_json.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                    "created_at": row.get::<_, f64>(13)?,
                    "updated_at": row.get::<_, f64>(14)?,
                    "started_at": row.get::<_, Option<f64>>(15)?,
                    "terminal_at": row.get::<_, Option<f64>>(16)?,
                    "indeterminate_at": row.get::<_, Option<f64>>(17)?,
                    "admitted_order": row.get::<_, i64>(18)?,
                }))
            },
        )
        .optional()
        .map_err(store_error)
}

pub fn acquire_driver_lease(
    profile_root: &Path,
    room_id: &str,
    gateway_id: &str,
    authority_epoch: i64,
    process_generation: &str,
    ttl_seconds: f64,
    now: f64,
) -> Result<DriverLease, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let gateway_id = validate_identifier(gateway_id, "gateway_id")?;
    let process_generation = validate_identifier(process_generation, "process_generation")?;
    if authority_epoch < 1 {
        return Err("authority_epoch must be a positive integer".to_owned());
    }
    let (now, ttl) = now_lease_ttl(ttl_seconds, now)?;
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_room_authority(&transaction, &room_id, &gateway_id, authority_epoch)?;
    let existing = lease_row(&transaction, &room_id)?;
    let (lease_generation, reclaimed) = match existing {
        Some((gateway, epoch, process, generation, expires_at)) if expires_at > now => {
            if gateway != gateway_id || epoch != authority_epoch || process != process_generation {
                return Err("driver lease is held by another live generation".to_owned());
            }
            let new_expiry = expires_at.max(now + ttl);
            transaction
                .execute(
                    "UPDATE hosted_room_driver_leases SET expires_at = ?2, updated_at = ?3 \
                     WHERE room_id = ?1",
                    params![room_id, new_expiry, now],
                )
                .map_err(store_error)?;
            let lease = DriverLease {
                room_id,
                gateway_id,
                authority_epoch,
                process_generation,
                lease_generation: generation,
                expires_at: new_expiry,
                reclaimed: false,
            };
            transaction.commit().map_err(store_error)?;
            return Ok(lease);
        }
        Some((_, _, _, generation, _)) => (generation + 1, true),
        None => (1, false),
    };
    let expires_at = now + ttl;
    transaction
        .execute(
            "INSERT INTO hosted_room_driver_leases(room_id, gateway_id, authority_epoch, \
             process_generation, lease_generation, expires_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(room_id) DO UPDATE SET gateway_id = excluded.gateway_id, \
             authority_epoch = excluded.authority_epoch, \
             process_generation = excluded.process_generation, \
             lease_generation = excluded.lease_generation, expires_at = excluded.expires_at, \
             updated_at = excluded.updated_at",
            params![
                room_id,
                gateway_id,
                authority_epoch,
                process_generation,
                lease_generation,
                expires_at,
                now
            ],
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(DriverLease {
        room_id,
        gateway_id,
        authority_epoch,
        process_generation,
        lease_generation,
        expires_at,
        reclaimed,
    })
}

pub fn renew_driver_lease(
    profile_root: &Path,
    lease: &DriverLease,
    ttl_seconds: f64,
    now: f64,
) -> Result<DriverLease, String> {
    let (now, ttl) = now_lease_ttl(ttl_seconds, now)?;
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_lease(&transaction, lease, now, false)?;
    require_room_authority(
        &transaction,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    let current: f64 = transaction
        .query_row(
            "SELECT expires_at FROM hosted_room_driver_leases WHERE room_id = ?1",
            [&lease.room_id],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    let expires_at = current.max(now + ttl);
    transaction
        .execute(
            "UPDATE hosted_room_driver_leases SET expires_at = ?2, updated_at = ?3 \
             WHERE room_id = ?1",
            params![lease.room_id, expires_at, now],
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(DriverLease {
        expires_at,
        reclaimed: false,
        ..lease.clone()
    })
}

pub fn release_driver_lease(
    profile_root: &Path,
    lease: &DriverLease,
    now: f64,
) -> Result<Value, String> {
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let Some(row) = lease_row(&transaction, &lease.room_id)? else {
        return Ok(json!({"released": true, "idempotent": true}));
    };
    require_room_authority(
        &transaction,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    if row.0 != lease.gateway_id
        || row.1 != lease.authority_epoch
        || row.2 != lease.process_generation
        || row.3 != lease.lease_generation
    {
        return Err("driver lease is stale or expired".to_owned());
    }
    if row.4 <= now {
        return Err("driver lease is stale or expired".to_owned());
    }
    let running: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_room_driver_tasks WHERE room_id = ?1 \
             AND status = 'running' AND run_gateway_id = ?2 AND run_process_generation = ?3 \
             AND run_lease_generation = ?4)",
            params![
                lease.room_id,
                lease.gateway_id,
                lease.process_generation,
                lease.lease_generation
            ],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    if running {
        return Err("driver lease still owns running work".to_owned());
    }
    transaction
        .execute(
            "DELETE FROM hosted_room_driver_leases WHERE room_id = ?1",
            [&lease.room_id],
        )
        .map_err(store_error)?;
    transaction.commit().map_err(store_error)?;
    Ok(json!({"released": true, "idempotent": false}))
}

#[allow(clippy::too_many_arguments)]
pub fn admit_driver_task(
    profile_root: &Path,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    target_profile: &str,
    prompt: &str,
    source_event_seq: i64,
    now: f64,
) -> Result<Value, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let task_id = validate_identifier(task_id, "task_id")?;
    let thread_id = validate_identifier(thread_id, "thread_id")?;
    let turn_id = validate_identifier(turn_id, "turn_id")?;
    let target_profile = validate_identifier(target_profile, "target_profile")?;
    if prompt.is_empty() || prompt.len() > 128 * 1024 {
        return Err("prompt must be a bounded non-empty string".to_owned());
    }
    if source_event_seq < 1 {
        return Err("source_event_seq must be a positive integer".to_owned());
    }
    let identity = DriverTaskId {
        room_id,
        task_id,
        thread_id,
        turn_id,
    };
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let room: HostedRoomRecord = require_room_authority_any(&transaction, &identity.room_id)?;
    let _ = room;
    if let Some(existing) = task_view(&transaction, &identity)? {
        let same = existing["target_profile"] == json!(target_profile)
            && existing["prompt"] == json!(prompt)
            && existing["source_event_seq"] == json!(source_event_seq);
        if same {
            return Ok(existing);
        }
        return Err("task admission conflicts with existing task".to_owned());
    }
    let next_order: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(admitted_order), 0) + 1 FROM hosted_room_driver_tasks \
             WHERE room_id = ?1",
            [&identity.room_id],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    transaction
        .execute(
            "INSERT INTO hosted_room_driver_tasks(room_id, task_id, thread_id, turn_id, \
             admitted_order, target_profile, prompt, source_event_seq, status, \
             execution_generation, cancel_generation, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', 0, 0, ?9, ?9)",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                next_order,
                target_profile,
                prompt,
                source_event_seq,
                now
            ],
        )
        .map_err(store_error)?;
    let view = task_view(&transaction, &identity)?
        .ok_or_else(|| "admitted task could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

fn require_room_authority_any(
    connection: &Connection,
    room_id: &str,
) -> Result<HostedRoomRecord, String> {
    let room: Option<HostedRoomRecord> = connection
        .query_row(
            "SELECT room_id, name, members_json, authority_gateway_id, authority_epoch, \
             next_seq, revision, created_at, updated_at, disbanded_at \
             FROM hosted_rooms WHERE room_id = ?1",
            [room_id],
            |row| {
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
            },
        )
        .optional()
        .map_err(store_error)?;
    match room {
        Some(room) if room.disbanded_at.is_none() => Ok(room),
        Some(_) => Err("hosted room was disbanded".to_owned()),
        None => Err("hosted room not found".to_owned()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn start_driver_task(
    profile_root: &Path,
    lease: &DriverLease,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    expected_cancel_generation: i64,
    now: f64,
) -> Result<DriverTaskAttempt, String> {
    if expected_cancel_generation < 0 {
        return Err("expected_cancel_generation must be non-negative".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    if lease.room_id != identity.room_id {
        return Err("lease and task belong to different rooms".to_owned());
    }
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_lease(&transaction, lease, now, false)?;
    require_room_authority(
        &transaction,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    if task["status"] == "indeterminate" {
        return Err("indeterminate task must be resolved first".to_owned());
    }
    let has_indeterminate: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM hosted_room_driver_tasks WHERE room_id = ?1 \
             AND status = 'indeterminate')",
            [&identity.room_id],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    if has_indeterminate {
        return Err(
            "room recovery must resolve the prior task before starting new work".to_owned(),
        );
    }
    if task["status"] != "queued" {
        return Err(format!(
            "cannot start task in state '{}'",
            task["status"].as_str().unwrap_or("unknown")
        ));
    }
    if task["cancel_generation"] != json!(expected_cancel_generation) {
        return Err("task cancellation generation changed".to_owned());
    }
    let next_queued: Option<(String, String, String, String)> = transaction
        .query_row(
            "SELECT task_id, thread_id, turn_id, room_id FROM hosted_room_driver_tasks \
             WHERE room_id = ?1 AND status = 'queued' ORDER BY admitted_order ASC LIMIT 1",
            [&identity.room_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(store_error)?;
    if let Some((next_task, next_thread, next_turn, next_room)) = next_queued
        && (next_task != identity.task_id
            || next_thread != identity.thread_id
            || next_turn != identity.turn_id
            || next_room != identity.room_id)
    {
        return Err("start_task must start the next queued task".to_owned());
    }
    let execution_generation = task["execution_generation"].as_i64().unwrap_or(0) + 1;
    let cancel_generation = task["cancel_generation"].as_i64().unwrap_or(0);
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'running', \
             execution_generation = ?5, run_gateway_id = ?6, run_process_generation = ?7, \
             run_lease_generation = ?8, started_at = ?9, updated_at = ?9 \
             WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                execution_generation,
                lease.gateway_id,
                lease.process_generation,
                lease.lease_generation,
                now
            ],
        )
        .map_err(store_error)?;
    let view = task_view(&transaction, &identity)?
        .ok_or_else(|| "started task could not be reloaded".to_owned())?;
    transaction.commit().map_err(store_error)?;
    Ok(DriverTaskAttempt {
        identity,
        lease: lease.clone(),
        execution_generation,
        cancel_generation,
        target_profile: view["target_profile"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        prompt: view["prompt"].as_str().unwrap_or_default().to_owned(),
        source_event_seq: view["source_event_seq"].as_i64().unwrap_or(1),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn settle_driver_task(
    profile_root: &Path,
    attempt: &DriverTaskAttempt,
    lease: &DriverLease,
    settlement_id: &str,
    status: &str,
    result_json: &str,
    allow_expired_lease: bool,
    now: f64,
) -> Result<Value, String> {
    let settlement_id = validate_identifier(settlement_id, "settlement_id")?;
    if !matches!(status, "settled" | "failed") {
        return Err("status must be 'settled' or 'failed'".to_owned());
    }
    let result: Value =
        serde_json::from_str(result_json).map_err(|_| "result must be valid JSON".to_owned())?;
    let result_json = serde_json::to_string(&result).map_err(store_error)?;
    if lease.room_id != attempt.identity.room_id || lease.room_id != attempt.lease.room_id {
        return Err("lease and task belong to different rooms".to_owned());
    }
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let task = task_view(&transaction, &attempt.identity)?
        .ok_or_else(|| "driver task not found".to_owned())?;
    let task_status = task["status"].as_str().unwrap_or_default();
    if matches!(task_status, "settled" | "failed") {
        let same = task["settlement_id"] == json!(settlement_id)
            && task["settlement_status"] == json!(status)
            && task["result"] == result;
        if same {
            let mut replay = task;
            if let Some(object) = replay.as_object_mut() {
                object.insert("idempotent".to_owned(), json!(true));
            }
            return Ok(replay);
        }
        return Err("task already has a different terminal settlement".to_owned());
    }
    if task_status != "running" {
        return Err("task attempt is stale or cancelled".to_owned());
    }
    if task["execution_generation"] != json!(attempt.execution_generation)
        || task["cancel_generation"] != json!(attempt.cancel_generation)
        || task["run_gateway_id"] != json!(lease.gateway_id)
        || task["run_process_generation"] != json!(lease.process_generation)
        || task["run_lease_generation"] != json!(lease.lease_generation)
    {
        return Err("task attempt is stale or cancelled".to_owned());
    }
    require_lease(&transaction, lease, now, allow_expired_lease)?;
    require_room_authority(
        &transaction,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = ?5, settlement_id = ?6, \
             settlement_status = ?5, result_json = ?7, terminal_at = ?8, updated_at = ?8 \
             WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                attempt.identity.room_id,
                attempt.identity.task_id,
                attempt.identity.thread_id,
                attempt.identity.turn_id,
                status,
                settlement_id,
                result_json,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &attempt.identity)?
        .ok_or_else(|| "settled task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

#[allow(clippy::too_many_arguments)]
pub fn cancel_driver_task(
    profile_root: &Path,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    cancel_id: &str,
    expected_cancel_generation: i64,
    now: f64,
) -> Result<Value, String> {
    let cancel_id = validate_identifier(cancel_id, "cancel_id")?;
    if expected_cancel_generation < 0 {
        return Err("expected_cancel_generation must be non-negative".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let status = task["status"].as_str().unwrap_or_default();
    if status == "running" {
        return Err("running work requires acknowledged two-phase cancellation".to_owned());
    }
    if status == "cancelled" {
        if task["cancel_id"] == json!(cancel_id)
            && task["cancel_generation"] == json!(expected_cancel_generation + 1)
        {
            let mut replay = task;
            if let Some(object) = replay.as_object_mut() {
                object.insert("idempotent".to_owned(), json!(true));
            }
            return Ok(replay);
        }
        return Err("cannot cancel task in state 'cancelled'".to_owned());
    }
    if !matches!(status, "queued" | "deferred") {
        return Err(format!("cannot cancel task in state '{status}'"));
    }
    if task["cancel_generation"] != json!(expected_cancel_generation) {
        return Err("task cancellation generation changed".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'cancelled', \
             cancel_generation = cancel_generation + 1, cancel_id = ?5, \
             terminal_at = ?6, updated_at = ?6 \
             WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                cancel_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "cancelled task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

pub fn recover_driver_tasks(
    profile_root: &Path,
    lease: &DriverLease,
    now: f64,
) -> Result<DriverRecovery, String> {
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_lease(&transaction, lease, now, false)?;
    require_room_authority(
        &transaction,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    let mut statement = transaction
        .prepare(
            "SELECT task_id, thread_id, turn_id FROM hosted_room_driver_tasks \
             WHERE room_id = ?1 AND status = 'running' AND NOT (\
             run_gateway_id = ?2 AND run_process_generation = ?3 AND run_lease_generation = ?4) \
             ORDER BY admitted_order ASC",
        )
        .map_err(store_error)?;
    let abandoned: Vec<(String, String, String)> = statement
        .query_map(
            params![
                lease.room_id,
                lease.gateway_id,
                lease.process_generation,
                lease.lease_generation
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    drop(statement);
    for (task_id, thread_id, turn_id) in &abandoned {
        transaction
            .execute(
                "UPDATE hosted_room_driver_tasks SET status = 'indeterminate', \
                 indeterminate_at = ?5, updated_at = ?5 WHERE room_id = ?1 AND task_id = ?2 \
                 AND thread_id = ?3 AND turn_id = ?4 AND status = 'running'",
                params![lease.room_id, task_id, thread_id, turn_id, now],
            )
            .map_err(store_error)?;
    }
    let mut statement = transaction
        .prepare(
            "SELECT task_id, thread_id, turn_id FROM hosted_room_driver_tasks \
             WHERE room_id = ?1 AND status = 'queued' ORDER BY admitted_order ASC",
        )
        .map_err(store_error)?;
    let queued: Vec<DriverTaskId> = statement
        .query_map([&lease.room_id], |row| {
            Ok(DriverTaskId {
                room_id: lease.room_id.clone(),
                task_id: row.get(0)?,
                thread_id: row.get(1)?,
                turn_id: row.get(2)?,
            })
        })
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    drop(statement);
    let indeterminate = abandoned
        .into_iter()
        .map(|(task_id, thread_id, turn_id)| DriverTaskId {
            room_id: lease.room_id.clone(),
            task_id,
            thread_id,
            turn_id,
        })
        .collect();
    transaction.commit().map_err(store_error)?;
    Ok(DriverRecovery {
        queued,
        indeterminate,
    })
}

pub fn list_driver_tasks(
    profile_root: &Path,
    room_id: &str,
    status: Option<&str>,
) -> Result<Vec<Value>, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let connection = open_driver_db(profile_root)?;
    let mut statement = connection
        .prepare(
            "SELECT task_id, thread_id, turn_id FROM hosted_room_driver_tasks \
             WHERE room_id = ?1 AND (?2 IS NULL OR status = ?2) ORDER BY admitted_order ASC",
        )
        .map_err(store_error)?;
    let identities: Vec<DriverTaskId> = statement
        .query_map(params![room_id, status], |row| {
            Ok(DriverTaskId {
                room_id: room_id.clone(),
                task_id: row.get(0)?,
                thread_id: row.get(1)?,
                turn_id: row.get(2)?,
            })
        })
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    drop(statement);
    let mut tasks = Vec::with_capacity(identities.len());
    for identity in identities {
        if let Some(view) = task_view(&connection, &identity)? {
            tasks.push(view);
        }
    }
    Ok(tasks)
}

pub fn get_driver_task(
    profile_root: &Path,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<Value>, String> {
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    let connection = open_driver_db(profile_root)?;
    task_view(&connection, &identity)
}

/// Start a two-phase cancellation for running/indeterminate work; the task moves to `stopping`
/// under the next cancel generation and replays idempotently for the same cancel id.
#[allow(clippy::too_many_arguments)]
pub fn begin_driver_task_cancel(
    profile_root: &Path,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    cancel_id: &str,
    expected_cancel_generation: i64,
    now: f64,
) -> Result<Value, String> {
    let cancel_id = validate_identifier(cancel_id, "cancel_id")?;
    if expected_cancel_generation < 0 {
        return Err("expected_cancel_generation must be non-negative".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let status = task["status"].as_str().unwrap_or_default();
    if matches!(status, "settled" | "failed" | "cancelled" | "queued") {
        return Err(format!("cannot request remote stop in state '{status}'"));
    }
    if status == "stopping"
        && task["cancel_id"] == json!(cancel_id)
        && task["cancel_generation"] == json!(expected_cancel_generation + 1)
    {
        let mut replay = task;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok(replay);
    }
    if task["cancel_generation"] != json!(expected_cancel_generation) {
        return Err("task cancellation generation changed".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'stopping', \
             cancel_generation = cancel_generation + 1, cancel_id = ?5, updated_at = ?6 \
             WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                cancel_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "stopping task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

/// Commit cancellation once the remote stop was acknowledged for the exact cancel generation.
#[allow(clippy::too_many_arguments)]
pub fn complete_driver_task_cancel(
    profile_root: &Path,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    cancel_id: &str,
    expected_cancel_generation: i64,
    now: f64,
) -> Result<Value, String> {
    let cancel_id = validate_identifier(cancel_id, "cancel_id")?;
    if expected_cancel_generation < 1 {
        return Err("expected_cancel_generation must be a positive integer".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let status = task["status"].as_str().unwrap_or_default();
    if status == "cancelled"
        && task["cancel_id"] == json!(cancel_id)
        && task["cancel_generation"] == json!(expected_cancel_generation)
    {
        let mut replay = task;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok(replay);
    }
    if status != "stopping"
        || task["cancel_id"] != json!(cancel_id)
        || task["cancel_generation"] != json!(expected_cancel_generation)
    {
        return Err("task stop acknowledgement is stale".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'cancelled', terminal_at = ?5, \
             updated_at = ?5 WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "cancelled task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

fn require_active_lease_for_driver(
    connection: &Connection,
    lease: &DriverLease,
    now: f64,
) -> Result<(), String> {
    require_lease(connection, lease, now, false)?;
    require_room_authority(
        connection,
        &lease.room_id,
        &lease.gateway_id,
        lease.authority_epoch,
    )?;
    Ok(())
}

/// Resolve an `indeterminate` attempt with its verified terminal result under the current lease.
#[allow(clippy::too_many_arguments)]
pub fn resolve_indeterminate_driver_task(
    profile_root: &Path,
    lease: &DriverLease,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    expected_execution_generation: i64,
    expected_cancel_generation: i64,
    settlement_id: &str,
    status: &str,
    result_json: &str,
    now: f64,
) -> Result<Value, String> {
    let settlement_id = validate_identifier(settlement_id, "settlement_id")?;
    if !matches!(status, "settled" | "failed") {
        return Err("status must be 'settled' or 'failed'".to_owned());
    }
    if expected_execution_generation < 1 || expected_cancel_generation < 0 {
        return Err("stopping settlement generations are invalid".to_owned());
    }
    let result: Value =
        serde_json::from_str(result_json).map_err(|_| "result must be valid JSON".to_owned())?;
    let result_json = serde_json::to_string(&result).map_err(store_error)?;
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    if lease.room_id != identity.room_id {
        return Err("lease and task belong to different rooms".to_owned());
    }
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_active_lease_for_driver(&transaction, lease, now)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let task_status = task["status"].as_str().unwrap_or_default();
    if matches!(task_status, "settled" | "failed") {
        let same = task["settlement_id"] == json!(settlement_id)
            && task["settlement_status"] == json!(status)
            && task["result"] == result;
        if same {
            let mut replay = task;
            if let Some(object) = replay.as_object_mut() {
                object.insert("idempotent".to_owned(), json!(true));
            }
            return Ok(replay);
        }
        return Err("task already has a different terminal settlement".to_owned());
    }
    if task_status != "indeterminate"
        || task["execution_generation"] != json!(expected_execution_generation)
        || task["cancel_generation"] != json!(expected_cancel_generation)
    {
        return Err("task attempt is stale or cancelled".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = ?5, settlement_id = ?6, \
             settlement_status = ?5, result_json = ?7, terminal_at = ?8, updated_at = ?8 \
             WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                status,
                settlement_id,
                result_json,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "resolved task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

/// Return an `indeterminate` task to the queue under the current lease.
#[allow(clippy::too_many_arguments)]
pub fn requeue_indeterminate_driver_task(
    profile_root: &Path,
    lease: &DriverLease,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    expected_execution_generation: i64,
    expected_cancel_generation: i64,
    now: f64,
) -> Result<Value, String> {
    if expected_execution_generation < 1 || expected_cancel_generation < 0 {
        return Err("stopping settlement generations are invalid".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    if lease.room_id != identity.room_id {
        return Err("lease and task belong to different rooms".to_owned());
    }
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_active_lease_for_driver(&transaction, lease, now)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let task_status = task["status"].as_str().unwrap_or_default();
    if task_status == "queued"
        && task["execution_generation"] == json!(expected_execution_generation)
        && task["cancel_generation"] == json!(expected_cancel_generation)
    {
        let mut replay = task;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok(replay);
    }
    if task_status != "indeterminate"
        || task["execution_generation"] != json!(expected_execution_generation)
        || task["cancel_generation"] != json!(expected_cancel_generation)
    {
        return Err("task attempt is stale or cancelled".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'queued', \
             run_gateway_id = NULL, run_process_generation = NULL, run_lease_generation = NULL, \
             updated_at = ?5 WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "requeued task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

/// Stop a room: append the idempotent `room.stop_requested` fence and cancel stoppable tasks.
///
/// Queued/deferred tasks are cancelled directly; running/indeterminate tasks enter the durable
/// two-phase `stopping` state under the next cancel generation. Already-stopping tasks keep their
/// persisted cancellation and count as targeted while the fence is new. Returns the target count.
pub fn stop_hosted_room_work(
    profile_root: &Path,
    room_id: &str,
    expected_gateway_id: &str,
    expected_epoch: i64,
    cancel_id: &str,
    now: f64,
) -> Result<i64, String> {
    let cancel_id = validate_identifier(cancel_id, "cancel_id")?;
    let room_id = validate_identifier(room_id, "room_id")?;
    let actor_json = json!({"kind": "gateway", "id": expected_gateway_id}).to_string();
    let payload_json = json!({"cancel_id": cancel_id}).to_string();
    let digest: String = {
        use sha2::Digest;
        sha2::Sha256::digest(cancel_id.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let event_id = format!("room-stop:{}", &digest[..32]);
    let event = crate::hosted_room_log::append_hosted_room_event(
        profile_root,
        &room_id,
        &event_id,
        "room.stop_requested",
        &actor_json,
        &payload_json,
        expected_gateway_id,
        expected_epoch,
        None,
        now,
    )?;
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_room_authority(&transaction, &room_id, expected_gateway_id, expected_epoch)?;
    let mut statement = transaction
        .prepare(
            "SELECT task_id, thread_id, turn_id, status, cancel_generation, source_event_seq, \
             cancel_id FROM hosted_room_driver_tasks WHERE room_id = ?1 AND status IN \
             ('queued', 'running', 'indeterminate', 'stopping', 'deferred') \
             ORDER BY admitted_order ASC",
        )
        .map_err(store_error)?;
    type CancelRow = (String, String, String, String, i64, i64, Option<String>);
    let rows: Vec<CancelRow> = statement
        .query_map([&room_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .map_err(store_error)?
        .collect::<Result<_, _>>()
        .map_err(store_error)?;
    drop(statement);
    let mut cancelled = 0i64;
    for (
        task_id,
        thread_id,
        turn_id,
        status,
        cancel_generation,
        source_event_seq,
        existing_cancel,
    ) in rows
    {
        if source_event_seq >= event.seq {
            continue;
        }
        match status.as_str() {
            "queued" | "deferred" => {
                transaction
                    .execute(
                        "UPDATE hosted_room_driver_tasks SET status = 'cancelled', \
                         cancel_generation = cancel_generation + 1, cancel_id = ?5, \
                         terminal_at = ?6, updated_at = ?6 WHERE room_id = ?1 AND task_id = ?2 \
                         AND thread_id = ?3 AND turn_id = ?4 AND status IN ('queued', 'deferred')",
                        params![room_id, task_id, thread_id, turn_id, cancel_id, now],
                    )
                    .map_err(store_error)?;
                cancelled += 1;
            }
            "running" | "indeterminate" => {
                transaction
                    .execute(
                        "UPDATE hosted_room_driver_tasks SET status = 'stopping', \
                         cancel_generation = cancel_generation + 1, cancel_id = ?5, \
                         updated_at = ?6 WHERE room_id = ?1 AND task_id = ?2 \
                         AND thread_id = ?3 AND turn_id = ?4 AND status IN ('running', 'indeterminate')",
                        params![room_id, task_id, thread_id, turn_id, cancel_id, now],
                    )
                    .map_err(store_error)?;
                cancelled += 1;
            }
            "stopping" => {
                // Join the already persisted stop generation rather than minting another one.
                let _ = (cancel_generation, existing_cancel);
                cancelled += 1;
            }
            _ => {}
        }
    }
    transaction.commit().map_err(store_error)?;
    Ok(cancelled)
}

/// Retry one `deferred` attempt after explicit user confirmation.
#[allow(clippy::too_many_arguments)]
pub fn retry_hosted_room_task(
    profile_root: &Path,
    room_id: &str,
    expected_gateway_id: &str,
    expected_epoch: i64,
    task_id: &str,
    member_id: Option<&str>,
    execution_generation: Option<i64>,
    now: f64,
) -> Result<Value, String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let task_id = validate_identifier(task_id, "task_id")?;
    if let Some(member_id) = member_id {
        validate_identifier(member_id, "member_id")?;
    }
    if let Some(generation) = execution_generation
        && generation < 1
    {
        return Err("execution_generation must be a positive integer".to_owned());
    }
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_room_authority(&transaction, &room_id, expected_gateway_id, expected_epoch)?;
    let row: Option<(String, String, String, String, String, i64, i64)> = transaction
        .query_row(
            "SELECT task_id, thread_id, turn_id, target_profile, status, execution_generation, \
             cancel_generation FROM hosted_room_driver_tasks WHERE room_id = ?1 AND task_id = ?2 \
             ORDER BY admitted_order ASC LIMIT 1",
            params![room_id, task_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(store_error)?;
    let Some((task_id, thread_id, turn_id, target_profile, status, generation, cancel_generation)) =
        row
    else {
        return Err("no retryable room task matches task_id".to_owned());
    };
    if member_id.is_some_and(|member| member != target_profile) {
        return Err("stale_generation".to_owned());
    }
    if execution_generation.is_some_and(|expected| expected != generation) {
        return Err("stale_generation".to_owned());
    }
    let identity = DriverTaskId {
        room_id: room_id.clone(),
        task_id,
        thread_id,
        turn_id,
    };
    if status == "queued" {
        let mut replay = task_view(&transaction, &identity)?
            .ok_or_else(|| "driver task not found".to_owned())?;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok(replay);
    }
    if status == "indeterminate" {
        return Err("unknown_execution".to_owned());
    }
    if status != "deferred" {
        return Err("stale_generation".to_owned());
    }
    let _ = cancel_generation;
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'queued', run_gateway_id = NULL, \
             run_process_generation = NULL, run_lease_generation = NULL, cancel_id = NULL, \
             result_json = NULL, updated_at = ?5 WHERE room_id = ?1 AND task_id = ?2 \
             AND thread_id = ?3 AND turn_id = ?4 AND status = 'deferred'",
            params![
                room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "requeued task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

/// Discard one exact `indeterminate` attempt after explicit user confirmation.
#[allow(clippy::too_many_arguments)]
pub fn discard_hosted_room_task(
    profile_root: &Path,
    room_id: &str,
    expected_gateway_id: &str,
    expected_epoch: i64,
    task_id: &str,
    member_id: &str,
    execution_generation: i64,
    now: f64,
) -> Result<(Value, bool), String> {
    let room_id = validate_identifier(room_id, "room_id")?;
    let task_id = validate_identifier(task_id, "task_id")?;
    let member_id = validate_identifier(member_id, "member_id")?;
    if execution_generation < 1 {
        return Err("execution_generation must be a positive integer".to_owned());
    }
    let cancel_id = format!("discard:{execution_generation}");
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_room_authority(&transaction, &room_id, expected_gateway_id, expected_epoch)?;
    type DiscardRow = (String, String, String, String, i64, String, Option<String>);
    let row: Option<DiscardRow> = transaction
        .query_row(
            "SELECT task_id, thread_id, turn_id, target_profile, execution_generation, status, \
             cancel_id FROM hosted_room_driver_tasks WHERE room_id = ?1 AND task_id = ?2 \
             ORDER BY admitted_order ASC LIMIT 1",
            params![room_id, task_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(store_error)?;
    let Some((task_id, thread_id, turn_id, target_profile, generation, status, existing_cancel)) =
        row
    else {
        return Err("stale_generation".to_owned());
    };
    if target_profile != member_id || generation != execution_generation {
        return Err("stale_generation".to_owned());
    }
    let identity = DriverTaskId {
        room_id,
        task_id,
        thread_id,
        turn_id,
    };
    if status == "cancelled" && existing_cancel.as_deref() == Some(cancel_id.as_str()) {
        let mut replay = task_view(&transaction, &identity)?
            .ok_or_else(|| "driver task not found".to_owned())?;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok((replay, true));
    }
    if status != "indeterminate" {
        return Err("stale_generation".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'cancelled', \
             cancel_generation = cancel_generation + 1, cancel_id = ?5, terminal_at = ?6, \
             updated_at = ?6 WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 \
             AND turn_id = ?4 AND status = 'indeterminate'",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                cancel_id,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "discarded task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok((view, false))
}

/// Fence an uncertain attempt as `deferred` with a retryable reason; the same deferral replays.
#[allow(clippy::too_many_arguments)]
pub fn defer_indeterminate_driver_task(
    profile_root: &Path,
    lease: &DriverLease,
    room_id: &str,
    task_id: &str,
    thread_id: &str,
    turn_id: &str,
    expected_execution_generation: i64,
    expected_cancel_generation: i64,
    reason: &str,
    now: f64,
) -> Result<Value, String> {
    let reason = validate_identifier(reason, "defer_reason")?;
    if expected_execution_generation < 1 || expected_cancel_generation < 0 {
        return Err("stopping settlement generations are invalid".to_owned());
    }
    let identity = DriverTaskId {
        room_id: validate_identifier(room_id, "room_id")?,
        task_id: validate_identifier(task_id, "task_id")?,
        thread_id: validate_identifier(thread_id, "thread_id")?,
        turn_id: validate_identifier(turn_id, "turn_id")?,
    };
    if lease.room_id != identity.room_id {
        return Err("lease and task belong to different rooms".to_owned());
    }
    let result = json!({"reason": reason, "retryable": true});
    let result_json = serde_json::to_string(&result).map_err(store_error)?;
    let mut connection = open_driver_db(profile_root)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    require_active_lease_for_driver(&transaction, lease, now)?;
    let task =
        task_view(&transaction, &identity)?.ok_or_else(|| "driver task not found".to_owned())?;
    let task_status = task["status"].as_str().unwrap_or_default();
    if task_status == "deferred"
        && task["execution_generation"] == json!(expected_execution_generation)
        && task["cancel_generation"] == json!(expected_cancel_generation)
        && task["result"] == result
    {
        let mut replay = task;
        if let Some(object) = replay.as_object_mut() {
            object.insert("idempotent".to_owned(), json!(true));
        }
        return Ok(replay);
    }
    if task_status != "indeterminate"
        || task["execution_generation"] != json!(expected_execution_generation)
        || task["cancel_generation"] != json!(expected_cancel_generation)
    {
        return Err("task attempt is stale or cancelled".to_owned());
    }
    transaction
        .execute(
            "UPDATE hosted_room_driver_tasks SET status = 'deferred', result_json = ?5, \
             updated_at = ?6 WHERE room_id = ?1 AND task_id = ?2 AND thread_id = ?3 AND turn_id = ?4",
            params![
                identity.room_id,
                identity.task_id,
                identity.thread_id,
                identity.turn_id,
                result_json,
                now
            ],
        )
        .map_err(store_error)?;
    let mut view = task_view(&transaction, &identity)?
        .ok_or_else(|| "deferred task could not be reloaded".to_owned())?;
    if let Some(object) = view.as_object_mut() {
        object.insert("idempotent".to_owned(), json!(false));
    }
    transaction.commit().map_err(store_error)?;
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted_room_log::{
        append_hosted_room_event, claim_hosted_room_authority, create_hosted_room,
    };

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("p");
        std::fs::create_dir_all(&root).unwrap();
        create_hosted_room(&root, "room", "Room", "[]", "gw", 10.0).unwrap();
        (dir, root)
    }

    #[test]
    fn lease_task_recovery_and_authority_epoch_fence() {
        let (_dir, root) = setup();
        let lease = acquire_driver_lease(&root, "room", "gw", 1, "proc-a", 60.0, 100.0).unwrap();
        assert_eq!(lease.lease_generation, 1);
        assert!(!lease.reclaimed);
        assert!(
            acquire_driver_lease(&root, "room", "gw", 1, "proc-b", 60.0, 101.0)
                .unwrap_err()
                .contains("another live generation")
        );
        let task = admit_driver_task(
            &root, "room", "task-1", "thread-1", "turn-1", "p", "hello", 1, 100.0,
        )
        .unwrap();
        assert_eq!(task["status"], "queued");
        assert_eq!(
            admit_driver_task(
                &root, "room", "task-1", "thread-1", "turn-1", "p", "hello", 1, 101.0
            )
            .unwrap()["execution_generation"],
            json!(0)
        );
        assert!(
            admit_driver_task(
                &root, "room", "task-1", "thread-1", "turn-1", "p", "other", 1, 101.0
            )
            .is_err()
        );
        let attempt = start_driver_task(
            &root, &lease, "room", "task-1", "thread-1", "turn-1", 0, 110.0,
        )
        .unwrap();
        assert_eq!(attempt.execution_generation, 1);
        admit_driver_task(
            &root, "room", "task-2", "thread-2", "turn-2", "p", "next", 2, 111.0,
        )
        .unwrap();
        let recovery = recover_driver_tasks(&root, &lease, 120.0).unwrap();
        assert_eq!(recovery.queued.len(), 1);
        assert_eq!(recovery.queued[0].task_id, "task-2");
        assert!(recovery.indeterminate.is_empty());

        // A successor lease after expiry reclaims and fences the old running attempt.
        let successor =
            acquire_driver_lease(&root, "room", "gw", 1, "proc-b", 60.0, 200.0).unwrap();
        assert_eq!(successor.lease_generation, 2);
        assert!(successor.reclaimed);
        let recovery = recover_driver_tasks(&root, &successor, 201.0).unwrap();
        assert_eq!(recovery.indeterminate.len(), 1);
        assert_eq!(recovery.indeterminate[0].task_id, "task-1");
        assert!(
            recover_driver_tasks(&root, &lease, 202.0)
                .unwrap_err()
                .contains("stale or expired")
        );
        assert!(
            start_driver_task(
                &root, &successor, "room", "task-2", "thread-2", "turn-2", 0, 203.0
            )
            .unwrap_err()
            .contains("resolve the prior task")
        );

        // Settling the old attempt under the successor lease fails closed; authority claim fences
        // the successor lease completely.
        assert!(
            settle_driver_task(
                &root, &attempt, &successor, "settle-1", "settled", "{}", false, 204.0
            )
            .is_err()
        );
        claim_hosted_room_authority(&root, "room", "gw", 1, "gw-2", "claim-1", 205.0).unwrap();
        assert!(
            acquire_driver_lease(&root, "room", "gw", 1, "proc-c", 60.0, 206.0)
                .unwrap_err()
                .contains("authority changed")
        );
        assert!(
            renew_driver_lease(&root, &successor, 60.0, 206.0)
                .unwrap_err()
                .contains("authority changed")
        );
        let _ = append_hosted_room_event(
            &root,
            "room",
            "e1",
            "room.activity",
            "{}",
            "{}",
            "gw-2",
            2,
            None,
            206.0,
        )
        .ok();
    }

    #[test]
    fn cancel_queued_task_and_release_requires_no_running_work() {
        let (_dir, root) = setup();
        let lease = acquire_driver_lease(&root, "room", "gw", 1, "proc", 60.0, 100.0).unwrap();
        admit_driver_task(
            &root, "room", "task-1", "thread-1", "turn-1", "p", "hello", 1, 100.0,
        )
        .unwrap();
        start_driver_task(
            &root, &lease, "room", "task-1", "thread-1", "turn-1", 0, 110.0,
        )
        .unwrap();
        assert!(
            cancel_driver_task(
                &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 0, 111.0
            )
            .unwrap_err()
            .contains("two-phase")
        );
        assert!(
            release_driver_lease(&root, &lease, 112.0)
                .unwrap_err()
                .contains("running work")
        );
        admit_driver_task(
            &root, "room", "task-2", "thread-2", "turn-2", "p", "next", 2, 112.0,
        )
        .unwrap();
        let cancelled = cancel_driver_task(
            &root, "room", "task-2", "thread-2", "turn-2", "cancel-2", 0, 113.0,
        )
        .unwrap();
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["cancel_generation"], json!(1));
        assert!(
            cancel_driver_task(
                &root, "room", "task-2", "thread-2", "turn-2", "cancel-3", 1, 114.0
            )
            .is_err()
        );
        let tasks = list_driver_tasks(&root, "room", None).unwrap();
        assert_eq!(tasks.len(), 2);
    }

    #[test]
    fn two_phase_cancel_and_indeterminate_resolution_are_generation_fenced() {
        let (_dir, root) = setup();
        let lease = acquire_driver_lease(&root, "room", "gw", 1, "proc", 60.0, 100.0).unwrap();
        admit_driver_task(
            &root, "room", "task-1", "thread-1", "turn-1", "p", "hello", 1, 100.0,
        )
        .unwrap();
        let attempt = start_driver_task(
            &root, &lease, "room", "task-1", "thread-1", "turn-1", 0, 101.0,
        )
        .unwrap();
        let stopping = begin_driver_task_cancel(
            &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 0, 102.0,
        )
        .unwrap();
        assert_eq!(stopping["status"], "stopping");
        assert_eq!(stopping["cancel_generation"], json!(1));
        let replay = begin_driver_task_cancel(
            &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 0, 103.0,
        )
        .unwrap();
        assert_eq!(replay["idempotent"], json!(true));
        assert!(
            complete_driver_task_cancel(
                &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 0, 104.0
            )
            .is_err()
        );
        let cancelled = complete_driver_task_cancel(
            &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 1, 105.0,
        )
        .unwrap();
        assert_eq!(cancelled["status"], "cancelled");
        let replay = complete_driver_task_cancel(
            &root, "room", "task-1", "thread-1", "turn-1", "cancel-1", 1, 106.0,
        )
        .unwrap();
        assert_eq!(replay["idempotent"], json!(true));

        admit_driver_task(
            &root, "room", "task-2", "thread-2", "turn-2", "p", "next", 2, 110.0,
        )
        .unwrap();
        let attempt2 = start_driver_task(
            &root, &lease, "room", "task-2", "thread-2", "turn-2", 0, 111.0,
        )
        .unwrap();
        // A successor process reclaims the lease and fences the old attempt indeterminate.
        let successor =
            acquire_driver_lease(&root, "room", "gw", 1, "proc-b", 60.0, 200.0).unwrap();
        let recovery = recover_driver_tasks(&root, &successor, 201.0).unwrap();
        assert_eq!(recovery.indeterminate.len(), 1);
        let resolved = resolve_indeterminate_driver_task(
            &root,
            &successor,
            "room",
            "task-2",
            "thread-2",
            "turn-2",
            attempt2.execution_generation,
            attempt2.cancel_generation,
            "settle-2",
            "settled",
            r#"{"text":"done"}"#,
            202.0,
        )
        .unwrap();
        assert_eq!(resolved["status"], "settled");
        assert_eq!(resolved["result"]["text"], "done");
        let replay = resolve_indeterminate_driver_task(
            &root,
            &successor,
            "room",
            "task-2",
            "thread-2",
            "turn-2",
            attempt2.execution_generation,
            attempt2.cancel_generation,
            "settle-2",
            "settled",
            r#"{"text":"done"}"#,
            203.0,
        )
        .unwrap();
        assert_eq!(replay["idempotent"], json!(true));
        assert!(
            settle_driver_task(
                &root, &attempt, &lease, "s-old", "settled", "{}", false, 204.0
            )
            .is_err()
        );
        assert!(
            begin_driver_task_cancel(
                &root, "room", "task-2", "thread-2", "turn-2", "late", 0, 205.0
            )
            .is_err()
        );
    }
}
