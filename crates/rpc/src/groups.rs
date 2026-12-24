//! Bounded hosted-room JSON-RPC methods (`groups.*`) backed by the durable SQLite room log
//! and driver tables.
//!
//! Mirrors the local-store half of upstream `tui_gateway/methods_groups.py`: capability
//! advertisement, idempotent room creation/listing, replayable `message.user` sends, log
//! deltas, atomic renames, disband tombstones and fenced authority state. Driver lease/task
//! operations are exposed through `groups.driver` so the bounded driver state machine
//! (two-phase cancellation, indeterminate resolution, requeue/defer and recovery) is reachable
//! over the same authenticated TUI WebSocket/stdio dispatcher without spawning a background
//! worker. Peer RoomLink routing/replication/attachments/context remain documented gaps.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use hermes_sqlite::{
    DriverLease, DriverTaskAttempt, DriverTaskId, acquire_driver_lease, admit_driver_task,
    append_hosted_room_event, begin_driver_task_cancel, cancel_driver_task,
    claim_hosted_room_authority, complete_driver_task_cancel, create_hosted_room,
    defer_indeterminate_driver_task, disband_hosted_room, get_driver_task,
    hosted_room_authority_claim, hosted_room_record, list_driver_tasks, list_hosted_rooms,
    read_hosted_room_events, recover_driver_tasks, release_driver_lease, rename_hosted_room,
    renew_driver_lease, requeue_indeterminate_driver_task, resolve_indeterminate_driver_task,
    settle_driver_task, start_driver_task,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::protocol::RpcError;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

pub const ROOM_PROTOCOL_VERSION: i64 = 2;
pub const MAX_LOG_LIMIT: i64 = 500;
const MAX_ROOM_MEMBERS: usize = 128;
const MAX_PROMPT_BYTES: usize = 128 * 1024;

pub const METHODS: &[&str] = &[
    "groups.capabilities",
    "groups.list",
    "groups.create",
    "groups.state",
    "groups.send",
    "groups.rename",
    "groups.log",
    "groups.disband",
    "groups.driver",
    "groups.authority.claim",
];

fn launch_home(profile_root: &Path) -> PathBuf {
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
        return home.to_path_buf();
    }
    root
}

fn local_install_id(profile_root: &Path) -> Result<String, String> {
    let home = launch_home(profile_root);
    fs::create_dir_all(&home).map_err(|exc| exc.to_string())?;
    let path = home.join("install_id");
    let read = |path: &Path| -> Option<String> {
        let text = fs::read_to_string(path).ok()?;
        let value = text.trim().to_ascii_lowercase();
        (value.len() == 32 && value.chars().all(|ch| ch.is_ascii_hexdigit())).then_some(value)
    };
    if let Some(existing) = read(&path) {
        return Ok(existing);
    }
    let value = Uuid::new_v4().simple().to_string();
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            let _ = file.write_all(format!("{value}\n").as_bytes());
            let _ = file.sync_all();
            Ok(value)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read(&path).ok_or_else(|| "stable gateway install identity is unavailable".to_owned())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn local_gateway_id(profile_root: &Path) -> Result<String, String> {
    Ok(format!("install:{}", local_install_id(profile_root)?))
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message)
}

fn error(message: impl Into<String>) -> RpcError {
    let message = message.into();
    if message.contains("not found")
        || message.contains("must be")
        || message.contains("invalid")
        || message.contains("already has different")
        || message.contains("already exists with different")
    {
        RpcError::new(4000, message).with_data(json!({"reason": "invalid_params"}))
    } else {
        RpcError::new(5000, message)
    }
}

fn required_string(params: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid(format!("{key} is required")))
}

fn optional_string(params: &Map<String, Value>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn optional_bool(params: &Map<String, Value>, key: &str) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn integer(params: &Map<String, Value>, key: &str) -> Result<i64, RpcError> {
    params
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid(format!("{key} must be an integer")))
}

fn optional_integer(params: &Map<String, Value>, key: &str) -> Option<i64> {
    params.get(key).and_then(Value::as_i64)
}

fn room_value(room: &hermes_sqlite::HostedRoomRecord, idempotent: bool) -> Value {
    let members: Value = serde_json::from_str(&room.members_json).unwrap_or(json!([]));
    json!({
        "room_id": room.room_id,
        "name": room.name,
        "members": members,
        "authority_gateway_id": room.authority_gateway_id,
        "authority_epoch": room.authority_epoch,
        "latest_seq": room.next_seq - 1,
        "revision": room.revision,
        "created_at": room.created_at,
        "updated_at": room.updated_at,
        "disbanded_at": room.disbanded_at,
        "idempotent": idempotent,
    })
}

fn event_value(event: &hermes_sqlite::HostedRoomEvent) -> Value {
    let actor: Value = serde_json::from_str(&event.actor_json).unwrap_or(Value::Null);
    let payload: Value = serde_json::from_str(&event.payload_json).unwrap_or(Value::Null);
    json!({
        "room_id": event.room_id,
        "seq": event.seq,
        "event_id": event.event_id,
        "kind": event.kind,
        "actor": actor,
        "authority_epoch": event.authority_epoch,
        "payload": payload,
        "created_at": event.created_at,
    })
}

fn user_event_id(client_event_id: &str) -> Result<String, RpcError> {
    let trimmed = client_event_id.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(invalid("event_id is invalid"));
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("user:{hex}"))
}

fn validate_user_payload(payload: &Value) -> Result<Value, RpcError> {
    let Some(object) = payload.as_object() else {
        return Err(invalid("payload must be an object"));
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "text" | "thread_id" | "attachments"))
    {
        return Err(invalid(format!("unknown payload field: {key}")));
    }
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("payload.text must be a string"))?;
    if text.len() > 64 * 1024 {
        return Err(invalid("payload.text exceeds 65536 bytes"));
    }
    if text.trim().is_empty()
        && !object
            .get("attachments")
            .is_some_and(|value| value.is_array())
    {
        return Err(invalid("payload must contain text or attachments"));
    }
    let thread_id = match object.get("thread_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(thread_id)) => {
            let thread_id = thread_id.trim();
            if thread_id.is_empty()
                || thread_id.len() > 128
                || !thread_id.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '@' | '/' | '-')
                })
            {
                return Err(invalid("payload.thread_id is invalid"));
            }
            Some(thread_id.to_owned())
        }
        Some(_) => return Err(invalid("payload.thread_id must be a string")),
    };
    let mut normalized = Map::new();
    normalized.insert("text".to_owned(), json!(text.trim()));
    if let Some(thread_id) = thread_id {
        normalized.insert("thread_id".to_owned(), json!(thread_id));
    }
    if let Some(attachments) = object.get("attachments") {
        if !attachments.is_array() {
            return Err(invalid("payload.attachments must be a list"));
        }
        normalized.insert("attachments".to_owned(), attachments.clone());
    }
    Ok(Value::Object(normalized))
}

fn parse_lease(value: &Value) -> Result<DriverLease, RpcError> {
    let Some(object) = value.as_object() else {
        return Err(invalid("lease must be an object"));
    };
    let text = |key: &str| -> Result<String, RpcError> {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("lease.{key} is required")))
    };
    let number = |key: &str| -> Result<f64, RpcError> {
        object
            .get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| invalid(format!("lease.{key} must be a number")))
    };
    let generation = |key: &str| -> Result<i64, RpcError> {
        object
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| invalid(format!("lease.{key} must be an integer")))
    };
    Ok(DriverLease {
        room_id: text("room_id")?,
        gateway_id: text("gateway_id")?,
        authority_epoch: generation("authority_epoch")?,
        process_generation: text("process_generation")?,
        lease_generation: generation("lease_generation")?,
        expires_at: number("expires_at")?,
        reclaimed: object
            .get("reclaimed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn lease_value(lease: &DriverLease) -> Value {
    json!({
        "room_id": lease.room_id,
        "gateway_id": lease.gateway_id,
        "authority_epoch": lease.authority_epoch,
        "process_generation": lease.process_generation,
        "lease_generation": lease.lease_generation,
        "expires_at": lease.expires_at,
        "reclaimed": lease.reclaimed,
    })
}

fn parse_attempt(
    params: &Map<String, Value>,
    lease: DriverLease,
) -> Result<(DriverTaskId, DriverTaskAttempt), RpcError> {
    let identity = DriverTaskId {
        room_id: optional_string(params, "room_id").unwrap_or_else(|| lease.room_id.clone()),
        task_id: required_string(params, "task_id")?,
        thread_id: required_string(params, "thread_id")?,
        turn_id: required_string(params, "turn_id")?,
    };
    let attempt = DriverTaskAttempt {
        identity: identity.clone(),
        lease,
        execution_generation: integer(params, "execution_generation")?,
        cancel_generation: optional_integer(params, "cancel_generation").unwrap_or(0),
        target_profile: optional_string(params, "target_profile").unwrap_or_default(),
        prompt: String::new(),
        source_event_seq: 1,
    };
    Ok((identity, attempt))
}

fn driver_action(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let action = required_string(params, "action")?;
    match action.as_str() {
        "lease.acquire" => {
            let room_id = required_string(params, "room_id")?;
            let gateway_id = match optional_string(params, "gateway_id") {
                Some(gateway_id) => gateway_id,
                None => local_gateway_id(profile_root).map_err(error)?,
            };
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            let authority_epoch =
                optional_integer(params, "authority_epoch").unwrap_or(room.authority_epoch);
            let process_generation = required_string(params, "process_generation")?;
            let ttl_seconds = params
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .ok_or_else(|| invalid("ttl_seconds must be a number"))?;
            let lease = acquire_driver_lease(
                profile_root,
                &room_id,
                &gateway_id,
                authority_epoch,
                &process_generation,
                ttl_seconds,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"lease": lease_value(&lease)}))
        }
        "lease.renew" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let ttl_seconds = params
                .get("ttl_seconds")
                .and_then(Value::as_f64)
                .ok_or_else(|| invalid("ttl_seconds must be a number"))?;
            let renewed =
                renew_driver_lease(profile_root, &lease, ttl_seconds, now_secs()).map_err(error)?;
            Ok(json!({"lease": lease_value(&renewed)}))
        }
        "lease.release" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let released = release_driver_lease(profile_root, &lease, now_secs()).map_err(error)?;
            Ok(released)
        }
        "lease.recover" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let recovery = recover_driver_tasks(profile_root, &lease, now_secs()).map_err(error)?;
            let identity = |id: &DriverTaskId| {
                json!({
                    "room_id": id.room_id,
                    "task_id": id.task_id,
                    "thread_id": id.thread_id,
                    "turn_id": id.turn_id,
                })
            };
            Ok(json!({
                "queued": recovery.queued.iter().map(identity).collect::<Vec<_>>(),
                "indeterminate": recovery.indeterminate.iter().map(identity).collect::<Vec<_>>(),
            }))
        }
        "task.admit" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let thread_id = required_string(params, "thread_id")?;
            let turn_id = required_string(params, "turn_id")?;
            let target_profile = required_string(params, "target_profile")?;
            let prompt = required_string(params, "prompt")?;
            if prompt.len() > MAX_PROMPT_BYTES {
                return Err(invalid("prompt exceeds 131072 bytes"));
            }
            let source_event_seq = integer(params, "source_event_seq")?;
            let task = admit_driver_task(
                profile_root,
                &room_id,
                &task_id,
                &thread_id,
                &turn_id,
                &target_profile,
                &prompt,
                source_event_seq,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.list" => {
            let room_id = required_string(params, "room_id")?;
            let status = optional_string(params, "status");
            let tasks =
                list_driver_tasks(profile_root, &room_id, status.as_deref()).map_err(error)?;
            Ok(json!({"tasks": tasks}))
        }
        "task.get" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let thread_id = required_string(params, "thread_id")?;
            let turn_id = required_string(params, "turn_id")?;
            let task = get_driver_task(profile_root, &room_id, &task_id, &thread_id, &turn_id)
                .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.start" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let identity = DriverTaskId {
                room_id: optional_string(params, "room_id")
                    .unwrap_or_else(|| lease.room_id.clone()),
                task_id: required_string(params, "task_id")?,
                thread_id: required_string(params, "thread_id")?,
                turn_id: required_string(params, "turn_id")?,
            };
            let expected_cancel_generation =
                optional_integer(params, "expected_cancel_generation").unwrap_or(0);
            let attempt = start_driver_task(
                profile_root,
                &lease,
                &identity.room_id,
                &identity.task_id,
                &identity.thread_id,
                &identity.turn_id,
                expected_cancel_generation,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({
                "attempt": {
                    "identity": {
                        "room_id": attempt.identity.room_id,
                        "task_id": attempt.identity.task_id,
                        "thread_id": attempt.identity.thread_id,
                        "turn_id": attempt.identity.turn_id,
                    },
                    "lease": lease_value(&attempt.lease),
                    "execution_generation": attempt.execution_generation,
                    "cancel_generation": attempt.cancel_generation,
                    "target_profile": attempt.target_profile,
                    "source_event_seq": attempt.source_event_seq,
                }
            }))
        }
        "task.settle" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let (_identity, attempt) = parse_attempt(params, lease.clone())?;
            let settlement_id = required_string(params, "settlement_id")?;
            let status = required_string(params, "status")?;
            let result = params.get("result").cloned().unwrap_or_else(|| json!({}));
            let result_json =
                serde_json::to_string(&result).map_err(|exc| error(exc.to_string()))?;
            let allow_expired = optional_bool(params, "allow_expired_lease");
            let task = settle_driver_task(
                profile_root,
                &attempt,
                &lease,
                &settlement_id,
                &status,
                &result_json,
                allow_expired,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.cancel" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let thread_id = required_string(params, "thread_id")?;
            let turn_id = required_string(params, "turn_id")?;
            let cancel_id = required_string(params, "cancel_id")?;
            let expected_cancel_generation =
                optional_integer(params, "expected_cancel_generation").unwrap_or(0);
            let task = cancel_driver_task(
                profile_root,
                &room_id,
                &task_id,
                &thread_id,
                &turn_id,
                &cancel_id,
                expected_cancel_generation,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.cancel.begin" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let thread_id = required_string(params, "thread_id")?;
            let turn_id = required_string(params, "turn_id")?;
            let cancel_id = required_string(params, "cancel_id")?;
            let expected_cancel_generation =
                optional_integer(params, "expected_cancel_generation").unwrap_or(0);
            let task = begin_driver_task_cancel(
                profile_root,
                &room_id,
                &task_id,
                &thread_id,
                &turn_id,
                &cancel_id,
                expected_cancel_generation,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.cancel.complete" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let thread_id = required_string(params, "thread_id")?;
            let turn_id = required_string(params, "turn_id")?;
            let cancel_id = required_string(params, "cancel_id")?;
            let expected_cancel_generation =
                optional_integer(params, "expected_cancel_generation").unwrap_or(1);
            let task = complete_driver_task_cancel(
                profile_root,
                &room_id,
                &task_id,
                &thread_id,
                &turn_id,
                &cancel_id,
                expected_cancel_generation,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.resolve" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let identity = DriverTaskId {
                room_id: optional_string(params, "room_id")
                    .unwrap_or_else(|| lease.room_id.clone()),
                task_id: required_string(params, "task_id")?,
                thread_id: required_string(params, "thread_id")?,
                turn_id: required_string(params, "turn_id")?,
            };
            let settlement_id = required_string(params, "settlement_id")?;
            let status = required_string(params, "status")?;
            let result = params.get("result").cloned().unwrap_or_else(|| json!({}));
            let result_json =
                serde_json::to_string(&result).map_err(|exc| error(exc.to_string()))?;
            let task = resolve_indeterminate_driver_task(
                profile_root,
                &lease,
                &identity.room_id,
                &identity.task_id,
                &identity.thread_id,
                &identity.turn_id,
                integer(params, "execution_generation")?,
                optional_integer(params, "cancel_generation").unwrap_or(0),
                &settlement_id,
                &status,
                &result_json,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.requeue" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let room_id =
                optional_string(params, "room_id").unwrap_or_else(|| lease.room_id.clone());
            let task = requeue_indeterminate_driver_task(
                profile_root,
                &lease,
                &room_id,
                &required_string(params, "task_id")?,
                &required_string(params, "thread_id")?,
                &required_string(params, "turn_id")?,
                integer(params, "execution_generation")?,
                optional_integer(params, "cancel_generation").unwrap_or(0),
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        "task.defer" => {
            let lease = parse_lease(
                params
                    .get("lease")
                    .ok_or_else(|| invalid("lease is required"))?,
            )?;
            let room_id =
                optional_string(params, "room_id").unwrap_or_else(|| lease.room_id.clone());
            let task = defer_indeterminate_driver_task(
                profile_root,
                &lease,
                &room_id,
                &required_string(params, "task_id")?,
                &required_string(params, "thread_id")?,
                &required_string(params, "turn_id")?,
                integer(params, "execution_generation")?,
                optional_integer(params, "cancel_generation").unwrap_or(0),
                &required_string(params, "reason")?,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"task": task}))
        }
        other => Err(invalid(format!("unknown groups.driver action: {other}"))),
    }
}

pub fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "groups.capabilities" => {
            let gateway_id = local_gateway_id(profile_root).map_err(error)?;
            Ok(json!({
                "protocol_version": ROOM_PROTOCOL_VERSION,
                "driver": true,
                "persistent_process": true,
                "authority_gateway_id": gateway_id,
                "room_link": {"enabled": false, "reason": "not_configured"},
                "features": [
                    "authority_epoch", "coordinator_fencing", "room_identity", "monotonic_log",
                    "idempotent_send", "replayable_disband", "typed_events", "actor_identity",
                    "durable_driver_tasks"
                ],
                "methods": METHODS,
                "max_log_limit": MAX_LOG_LIMIT,
            }))
        }
        "groups.list" => {
            let include_disbanded = optional_bool(params, "include_disbanded");
            let limit = optional_integer(params, "limit").unwrap_or(MAX_LOG_LIMIT);
            let offset = optional_integer(params, "offset").unwrap_or(0);
            let rooms =
                list_hosted_rooms(profile_root, include_disbanded, limit, offset).map_err(error)?;
            let next_offset = if i64::try_from(rooms.len()).unwrap_or(0) == limit {
                Some(offset + limit)
            } else {
                None
            };
            Ok(json!({
                "rooms": rooms
                    .iter()
                    .map(|room| room_value(room, false))
                    .collect::<Vec<_>>(),
                "next_offset": next_offset,
            }))
        }
        "groups.create" => {
            let room_id = required_string(params, "room_id")?;
            let name = required_string(params, "name")?;
            let members = params
                .get("members")
                .ok_or_else(|| invalid("members is required"))?;
            let Some(members) = members.as_array() else {
                return Err(invalid("members must be a list"));
            };
            if members.len() > MAX_ROOM_MEMBERS {
                return Err(invalid("too many room members"));
            }
            if members.iter().any(|member| !member.is_object()) {
                return Err(invalid("each room member must be an object"));
            }
            let members_json =
                serde_json::to_string(members).map_err(|exc| error(exc.to_string()))?;
            let gateway_id = local_gateway_id(profile_root).map_err(error)?;
            let existed = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .is_some();
            let room = create_hosted_room(
                profile_root,
                &room_id,
                &name,
                &members_json,
                &gateway_id,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"room": room_value(&room, existed)}))
        }
        "groups.state" => {
            let room_id = required_string(params, "room_id")?;
            let include_disbanded = optional_bool(params, "include_disbanded");
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            if room.disbanded_at.is_some() && !include_disbanded {
                return Err(error("hosted room not found"));
            }
            let mut value = room_value(&room, false);
            if let Some(claim) =
                hosted_room_authority_claim(profile_root, &room_id).map_err(error)?
            {
                value
                    .as_object_mut()
                    .map(|object| object.insert("authority_claim".to_owned(), event_value(&claim)));
            }
            let tasks = list_driver_tasks(profile_root, &room_id, None).unwrap_or_default();
            let counts = tasks.iter().fold(Map::new(), |mut counts, task| {
                let status = task["status"].as_str().unwrap_or("unknown").to_owned();
                let count = counts.get(&status).and_then(Value::as_i64).unwrap_or(0) + 1;
                counts.insert(status, json!(count));
                counts
            });
            let mut result = json!({
                "room": value,
                "change_events": true,
                "driver_status": {
                    "running": false,
                    "counts": counts,
                    "pending_actions": [],
                    "member_activity": [],
                },
            });
            if room.disbanded_at.is_none() {
                let events = read_hosted_room_events(profile_root, &room_id, 0, MAX_LOG_LIMIT)
                    .unwrap_or_default();
                let context = events
                    .iter()
                    .rev()
                    .find(|event| event.kind == "room.context_set")
                    .and_then(|event| serde_json::from_str::<Value>(&event.payload_json).ok())
                    .unwrap_or_else(|| {
                        json!({"purpose": "", "notes": "", "routing": "everyone", "lead_member_id": null})
                    });
                result["context"] = context;
            }
            Ok(result)
        }
        "groups.send" => {
            let room_id = required_string(params, "room_id")?;
            let client_event_id = params
                .get("event_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let payload = validate_user_payload(
                params
                    .get("payload")
                    .ok_or_else(|| invalid("payload is required"))?,
            )?;
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            if room.disbanded_at.is_some() {
                return Err(error("hosted room was disbanded"));
            }
            let event_id = user_event_id(&client_event_id)?;
            let actor = json!({"kind": "user", "id": "desktop", "display_name": "Desktop"});
            let event = append_hosted_room_event(
                profile_root,
                &room_id,
                &event_id,
                "message.user",
                &actor.to_string(),
                &payload.to_string(),
                &room.authority_gateway_id,
                room.authority_epoch,
                None,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({
                "event": event_value(&event),
                "client_event_id": client_event_id,
                "accepted": true,
                "driver_started": false,
            }))
        }
        "groups.rename" => {
            let room_id = required_string(params, "room_id")?;
            let event_id = required_string(params, "event_id")?;
            let name = required_string(params, "name")?;
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            if room.disbanded_at.is_some() {
                return Err(error("hosted room not found"));
            }
            let renamed = rename_hosted_room(
                profile_root,
                &room_id,
                &name,
                &room.authority_gateway_id,
                room.authority_epoch,
                &event_id,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"room": room_value(&renamed, false)}))
        }
        "groups.log" => {
            let room_id = required_string(params, "room_id")?;
            let include_disbanded = optional_bool(params, "include_disbanded");
            let since_seq = optional_integer(params, "since_seq").unwrap_or(0);
            let limit = optional_integer(params, "limit").unwrap_or(100);
            if since_seq < 0 {
                return Err(invalid("since_seq must be a non-negative integer"));
            }
            if !(1..=MAX_LOG_LIMIT).contains(&limit) {
                return Err(invalid(format!(
                    "limit must be between 1 and {MAX_LOG_LIMIT}"
                )));
            }
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            if room.disbanded_at.is_some() && !include_disbanded {
                return Err(error("hosted room not found"));
            }
            let latest_seq = room.next_seq - 1;
            if since_seq > latest_seq {
                return Err(invalid("since_seq is ahead of the hosted room log"));
            }
            let events =
                read_hosted_room_events(profile_root, &room_id, since_seq, limit).map_err(error)?;
            let cursor = events.last().map_or(since_seq, |event| event.seq);
            Ok(json!({
                "events": events.iter().map(event_value).collect::<Vec<_>>(),
                "cursor": cursor,
                "latest_seq": latest_seq,
                "has_more": cursor < latest_seq,
                "authority": {
                    "gateway_id": room.authority_gateway_id,
                    "epoch": room.authority_epoch,
                },
            }))
        }
        "groups.disband" => {
            let room_id = required_string(params, "room_id")?;
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            let expected_gateway_id = optional_string(params, "expected_gateway_id")
                .unwrap_or_else(|| room.authority_gateway_id.clone());
            let expected_epoch =
                optional_integer(params, "expected_epoch").unwrap_or(room.authority_epoch);
            let disbanded = disband_hosted_room(
                profile_root,
                &room_id,
                &expected_gateway_id,
                expected_epoch,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({
                "tombstone": {
                    "room_id": disbanded.room_id,
                    "disbanded_at": disbanded.disbanded_at,
                    "idempotent": true,
                }
            }))
        }
        "groups.driver" => driver_action(profile_root, params),
        "groups.authority.claim" => {
            let room_id = required_string(params, "room_id")?;
            let expected_gateway_id = required_string(params, "expected_gateway_id")?;
            let expected_epoch = integer(params, "expected_epoch")?;
            let new_gateway_id = match optional_string(params, "new_gateway_id") {
                Some(gateway_id) => gateway_id,
                None => local_gateway_id(profile_root).map_err(error)?,
            };
            let event_id = params
                .get("event_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("claim-{}", Uuid::new_v4().simple()));
            let room = claim_hosted_room_authority(
                profile_root,
                &room_id,
                &expected_gateway_id,
                expected_epoch,
                &new_gateway_id,
                &event_id,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"room": room_value(&room, false), "event_id": event_id}))
        }
        other => Err(invalid(format!("unknown groups method: {other}"))),
    }
}

pub fn allowed_keys(method: &str) -> Option<&'static [&'static str]> {
    match method {
        "groups.capabilities" => Some(&["profile"]),
        "groups.list" => Some(&["profile", "include_disbanded", "limit", "offset"]),
        "groups.create" => Some(&[
            "profile",
            "room_id",
            "name",
            "members",
            "authority_gateway_id",
        ]),
        "groups.state" => Some(&["profile", "room_id", "include_disbanded"]),
        "groups.send" => Some(&["profile", "room_id", "event_id", "payload"]),
        "groups.rename" => Some(&["profile", "room_id", "event_id", "name"]),
        "groups.log" => Some(&[
            "profile",
            "room_id",
            "since_seq",
            "limit",
            "include_disbanded",
        ]),
        "groups.disband" => Some(&[
            "profile",
            "room_id",
            "expected_gateway_id",
            "expected_epoch",
        ]),
        "groups.authority.claim" => Some(&[
            "profile",
            "room_id",
            "expected_gateway_id",
            "expected_epoch",
            "new_gateway_id",
            "event_id",
        ]),
        "groups.driver" => Some(&[
            "profile",
            "action",
            "room_id",
            "gateway_id",
            "authority_epoch",
            "process_generation",
            "ttl_seconds",
            "lease",
            "task_id",
            "thread_id",
            "turn_id",
            "target_profile",
            "prompt",
            "source_event_seq",
            "status",
            "expected_cancel_generation",
            "expected_execution_generation",
            "cancel_id",
            "settlement_id",
            "result",
            "allow_expired_lease",
            "execution_generation",
            "cancel_generation",
            "reason",
        ]),
        _ => None,
    }
}
