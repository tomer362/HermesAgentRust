//! Bounded hosted-room JSON-RPC methods (`groups.*`) backed by the durable SQLite room log
//! and driver tables.
//!
//! Mirrors the local-store half of upstream `tui_gateway/methods_groups.py`: capability
//! advertisement, idempotent room creation/listing, replayable `message.user` sends, log
//! deltas, atomic renames, room context/settings, attachments, Stop/Continue/Retry/Discard
//! controls, disband tombstones, RoomLink peer grants/routes and fenced authority state.
//! Driver lease/task operations are exposed through `groups.driver` so the bounded driver state
//! machine (two-phase cancellation, indeterminate resolution, requeue/defer and recovery) is
//! reachable over the same authenticated TUI WebSocket/stdio dispatcher without spawning a
//! background worker. Replication pages/takeover and live room approval waiters are exposed here;
//! the transport-free service worker/lease keeper lives in `crate::groups_service`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_sqlite::{
    AttachmentManifestEntry, DriverLease, DriverTaskAttempt, DriverTaskId, HostedRoomPeerRoute,
    abort_attachment_commit, acquire_driver_lease, admit_driver_task, append_hosted_room_event,
    begin_driver_task_cancel, cancel_driver_task, claim_hosted_room_authority,
    commit_attachment_message, complete_driver_task_cancel, create_hosted_room,
    defer_indeterminate_driver_task, delete_peer_routes, demote_room, disband_hosted_room,
    discard_hosted_room_task, existing_peer_route, get_driver_task, hosted_room_authority_claim,
    hosted_room_authority_permits, hosted_room_record, ingest_replica_page, list_driver_tasks,
    list_hosted_rooms, list_peer_routes, promote_replica, put_attachment, read_attachment,
    read_hosted_room_events, read_replica_events, recover_driver_tasks, release_driver_lease,
    rename_hosted_room, renew_driver_lease, replica_state, requeue_indeterminate_driver_task,
    resolve_indeterminate_driver_task, retry_hosted_room_task, room_context, save_peer_route,
    set_hosted_room_context, settle_driver_task, start_driver_task, stop_hosted_room_work,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::groups_approval::{ApprovalResolveError, shared_registry as room_approvals};
use crate::groups_discussion::{MAX_DISCUSSION_CONTINUES, paused_discussion, turn_round};
use crate::protocol::RpcError;
use crate::roomlink::{
    GRANT_PERMISSIONS, MAX_DISPATCH_GRANT_TTL, MAX_STATUS_GRANT_TTL, PROTOCOL_VERSION,
    decode_room_grant, float_field, grant_secret, grant_secret_available, issue_room_grant,
    local_authority_gateway_id, local_room_catalog, room_grant_matches_scope, validate_identifier,
    validate_room_catalog, validate_target_url,
};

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
    "groups.context",
    "groups.log",
    "groups.disband",
    "groups.stop",
    "groups.continue",
    "groups.retry",
    "groups.approve",
    "groups.discard",
    "groups.peer.invite",
    "groups.peer.revoke",
    "groups.peer.register",
    "groups.attachment.upload",
    "groups.attachment.download",
    "groups.driver",
    "groups.authority.claim",
    "groups.replicate",
    "groups.replica_state",
    "groups.promote",
    "groups.demote",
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

fn room_error(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(4000, message.into()).with_data(json!({"reason": reason}))
}

fn served_profile(profile_root: &Path) -> String {
    crate::roomlink::profile_name_for_root(profile_root)
}

fn local_owned_room(
    profile_root: &Path,
    room_id: &str,
) -> Result<hermes_sqlite::HostedRoomRecord, RpcError> {
    let room = hosted_room_record(profile_root, room_id)
        .map_err(error)?
        .ok_or_else(|| error("hosted room not found"))?;
    if room.disbanded_at.is_some() {
        return Err(error("hosted room was disbanded"));
    }
    let local = local_gateway_id(profile_root).map_err(error)?;
    if room.authority_gateway_id != local {
        return Err(room_error(
            "authority_conflict",
            "This Group Chat is managed by another gateway.",
        ));
    }
    Ok(room)
}

fn all_room_events(
    profile_root: &Path,
    room_id: &str,
) -> Result<Vec<hermes_sqlite::HostedRoomEvent>, RpcError> {
    let mut events = Vec::new();
    let mut since = 0i64;
    for _page in 0..100 {
        let page =
            read_hosted_room_events(profile_root, room_id, since, MAX_LOG_LIMIT).map_err(error)?;
        let Some(last) = page.last() else {
            break;
        };
        since = last.seq;
        let got = page.len() as i64;
        events.extend(page);
        if got < MAX_LOG_LIMIT {
            break;
        }
    }
    Ok(events)
}

fn room_link_status(profile_root: &Path) -> Value {
    if !grant_secret_available(profile_root) {
        return json!({
            "enabled": false,
            "reason": "gateway_roomlink_secret_unavailable",
        });
    }
    let profile = served_profile(profile_root);
    let installation_id = match local_authority_gateway_id(profile_root) {
        Ok(id) => id,
        Err(_) => {
            return json!({
                "enabled": false,
                "reason": "gateway_roomlink_secret_unavailable",
            });
        }
    };
    match local_room_catalog(profile_root, &profile, &installation_id) {
        Ok((_, catalog)) => json!({
            "enabled": true,
            "profile": profile,
            "catalog": catalog,
            "endpoint": catalog.get("endpoint").cloned().unwrap_or(Value::Null),
        }),
        Err(error) => {
            let reason = if error.contains("approval")
                || error.contains("execution")
                || error.contains("toolsets")
            {
                "execution_policy_unsupported"
            } else {
                "gateway_roomlink_secret_unavailable"
            };
            json!({"enabled": false, "reason": reason})
        }
    }
}

fn manifest_from_value(value: &Value) -> Result<Vec<AttachmentManifestEntry>, RpcError> {
    let Some(items) = value.as_array() else {
        return Err(invalid("payload.attachments must be a list"));
    };
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(invalid("each attachment manifest entry must be an object"));
        };
        let text = |key: &str| -> Result<String, RpcError> {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| invalid(format!("attachment.{key} is required")))
        };
        let size = object
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("attachment.size must be a non-negative integer"))?
            as usize;
        entries.push(AttachmentManifestEntry {
            attachment_id: text("attachment_id")?,
            kind: text("kind")?,
            name: text("name")?,
            size,
            mime: text("mime")?,
        });
    }
    hermes_sqlite::validate_manifest(&entries).map_err(invalid)
}

fn attachment_value(
    record: &hermes_sqlite::AttachmentRecord,
    data_base64: Option<String>,
) -> Value {
    let mut value = json!({
        "attachment_id": record.attachment_id,
        "kind": record.kind,
        "name": record.name,
        "mime": record.mime,
        "size": record.size,
        "state": record.state,
        "event_id": record.event_id,
        "idempotent": record.idempotent,
    });
    if let Some(data) = data_base64
        && let Some(object) = value.as_object_mut()
    {
        object.insert("data_base64".to_owned(), json!(data));
    }
    value
}

fn task_receipt(task: &Value) -> Value {
    json!({
        "room_id": task["room_id"],
        "task_id": task["task_id"],
        "thread_id": task["thread_id"],
        "turn_id": task["turn_id"],
        "status": task["status"],
        "execution_generation": task["execution_generation"],
        "cancel_generation": task["cancel_generation"],
    })
}

fn task_member_id(task: &Value) -> String {
    task.get("target_member_id")
        .and_then(Value::as_str)
        .or_else(|| task.get("target_profile").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned()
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

fn replica_state_value(state: &hermes_sqlite::ReplicaState) -> Value {
    json!({
        "room_id": state.room_id,
        "room_name": state.room_name,
        "authority": {
            "gateway_id": state.authority_gateway_id,
            "epoch": state.authority_epoch,
        },
        "latest_seq": state.latest_seq,
        "promoted_epoch": state.promoted_epoch,
        "demoted_epoch": state.demoted_epoch,
        "updated_at": state.updated_at,
        "event_count": state.event_count,
    })
}

fn find_task_thread(profile_root: &Path, room_id: &str, task_id: &str) -> Option<String> {
    list_driver_tasks(profile_root, room_id, None)
        .ok()?
        .into_iter()
        .find(|task| task["task_id"].as_str() == Some(task_id))
        .and_then(|task| task["thread_id"].as_str().map(str::to_owned))
}

fn find_task_turn(profile_root: &Path, room_id: &str, task_id: &str) -> Option<String> {
    list_driver_tasks(profile_root, room_id, None)
        .ok()?
        .into_iter()
        .find(|task| task["task_id"].as_str() == Some(task_id))
        .and_then(|task| task["turn_id"].as_str().map(str::to_owned))
}

pub async fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "groups.capabilities" => {
            let gateway_id = local_gateway_id(profile_root).map_err(error)?;
            let room_link = room_link_status(profile_root);
            let persistent_process = room_link
                .pointer("/catalog/persistent_process")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({
                "protocol_version": ROOM_PROTOCOL_VERSION,
                "driver": true,
                "persistent_process": persistent_process,
                "authority_gateway_id": gateway_id,
                "room_link": room_link,
                "features": [
                    "authority_epoch", "coordinator_fencing", "room_identity", "monotonic_log",
                    "idempotent_send", "replayable_disband", "typed_events", "actor_identity",
                    "durable_driver_tasks", "room_context", "attachments", "peer_grants",
                    "discussion_planner", "execution_controls"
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
            let mut pending_actions = Vec::new();
            let mut member_activity = Vec::new();
            let mut working = false;
            let mut blocked = false;
            for task in &tasks {
                let status = task["status"].as_str().unwrap_or("");
                let member_id = task_member_id(task);
                let task_id = task["task_id"].as_str().unwrap_or("");
                let generation = task["execution_generation"].as_i64().unwrap_or(0);
                if matches!(status, "running" | "indeterminate" | "deferred")
                    && let Some(approval) =
                        room_approvals().pending_for_task(&room_id, &member_id, task_id, generation)
                {
                    pending_actions.push(json!({
                        "kind": "approval",
                        "member_id": member_id,
                        "task_id": task_id,
                        "execution_generation": generation,
                        "request_id": approval.request_id,
                        "approval": approval.to_value(),
                    }));
                }
                match status {
                    "indeterminate" => {
                        blocked = true;
                        pending_actions.push(json!({
                            "kind": "discard",
                            "member_id": member_id,
                            "task_id": task_id,
                            "execution_generation": generation,
                        }));
                    }
                    "deferred" => {
                        blocked = true;
                        pending_actions.push(json!({
                            "kind": "retry",
                            "member_id": member_id,
                            "task_id": task_id,
                            "execution_generation": generation,
                        }));
                    }
                    "queued" | "running" | "stopping" => {
                        working = true;
                        let mut row = json!({
                            "member_id": member_id,
                            "status": status,
                            "thread_id": task["thread_id"],
                        });
                        if let Some(turn_id) = task["turn_id"].as_str()
                            && let Some(round) = turn_round(turn_id)
                        {
                            row["round_index"] = json!(round);
                        }
                        if let Some(started_at) = task.get("started_at").filter(|v| !v.is_null()) {
                            row["started_at"] = started_at.clone();
                        }
                        member_activity.push(row);
                    }
                    _ => {}
                }
            }
            let peer_routes: Vec<Value> = list_peer_routes(profile_root, &room_id)
                .unwrap_or_default()
                .into_iter()
                .map(|route| {
                    json!({
                        "room_id": route.room_id,
                        "member_id": route.member_id,
                        "status": route.status,
                    })
                })
                .collect();
            let mut driver_status = json!({
                "running": false,
                "working": working,
                "blocked": blocked,
                "counts": counts,
                "pending_actions": pending_actions,
                "member_activity": member_activity,
                "last_error": null,
                "max_rounds": 3,
                "max_continues": MAX_DISCUSSION_CONTINUES,
                "routing_modes": ["everyone", "lead", "auto"],
                "peer_routes": peer_routes,
            });
            if room.disbanded_at.is_some() {
                driver_status["peer_routes"] = json!([]);
            }
            let mut result = json!({
                "room": value,
                "change_events": true,
                "driver_status": driver_status,
            });
            if room.disbanded_at.is_none() {
                result["context"] = room_context(profile_root, &room_id, None).map_err(error)?;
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
            let mut payload = validate_user_payload(
                params
                    .get("payload")
                    .ok_or_else(|| invalid("payload is required"))?,
            )?;
            let room = local_owned_room(profile_root, &room_id)?;
            let event_id = user_event_id(&client_event_id)?;
            let manifest = match payload.get("attachments") {
                Some(attachments) => {
                    let manifest = manifest_from_value(attachments)?;
                    payload["attachments"] =
                        serde_json::to_value(&manifest).map_err(|exc| error(exc.to_string()))?;
                    manifest
                }
                None => Vec::new(),
            };
            let now = now_secs();
            if !manifest.is_empty() {
                let recipients: Vec<String> = serde_json::from_str::<Value>(&room.members_json)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|member| {
                        member
                            .get("member_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect();
                commit_attachment_message(
                    profile_root,
                    &room_id,
                    &event_id,
                    &manifest,
                    &recipients,
                    true,
                    now,
                )
                .map_err(error)?;
            }
            let actor = json!({"kind": "user", "id": "desktop", "display_name": "Desktop"});
            let event = match append_hosted_room_event(
                profile_root,
                &room_id,
                &event_id,
                "message.user",
                &actor.to_string(),
                &payload.to_string(),
                &room.authority_gateway_id,
                room.authority_epoch,
                None,
                now,
            ) {
                Ok(event) => event,
                Err(append_error) => {
                    if !manifest.is_empty() {
                        let ids: Vec<String> = manifest
                            .iter()
                            .map(|entry| entry.attachment_id.clone())
                            .collect();
                        let _ =
                            abort_attachment_commit(profile_root, &room_id, &event_id, &ids, now);
                    }
                    return Err(error(append_error));
                }
            };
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
            let room = local_owned_room(profile_root, &room_id)?;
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
        "groups.context" => {
            let room_id = required_string(params, "room_id")?;
            let event_id = required_string(params, "event_id")?;
            let purpose = params
                .get("purpose")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("purpose must be a string"))?;
            let notes = params
                .get("notes")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("notes must be a string"))?;
            let routing = match params.get("routing") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.as_str()),
                Some(_) => return Err(invalid("routing must be 'everyone', 'lead' or 'auto'")),
            };
            let lead_member_id = match params.get("lead_member_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.as_str()),
                Some(_) => return Err(invalid("lead_member_id must be a string")),
            };
            let room = local_owned_room(profile_root, &room_id)?;
            let (_, event, context) = set_hosted_room_context(
                profile_root,
                &room_id,
                &event_id,
                purpose,
                notes,
                routing,
                lead_member_id,
                &room.authority_gateway_id,
                room.authority_epoch,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"context": context, "event": event_value(&event)}))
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
        "groups.stop" => {
            let room_id = required_string(params, "room_id")?;
            let cancel_id = optional_string(params, "cancel_id")
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let room = local_owned_room(profile_root, &room_id)?;
            let cancelled = stop_hosted_room_work(
                profile_root,
                &room_id,
                &room.authority_gateway_id,
                room.authority_epoch,
                &cancel_id,
                now_secs(),
            )
            .map_err(error)?;
            let withdrawn = room_approvals().withdraw_room(&room_id).len();
            Ok(json!({"cancelled": cancelled, "approvals_withdrawn": withdrawn}))
        }
        "groups.continue" => {
            let room_id = required_string(params, "room_id")?;
            let discussion_event_id = required_string(params, "discussion_event_id")?;
            let room = local_owned_room(profile_root, &room_id)?;
            let events = all_room_events(profile_root, &room_id)?;
            let Some((thread_id, grant)) = paused_discussion(&events, &discussion_event_id) else {
                return Err(room_error("not_paused", "This discussion is not paused."));
            };
            if grant > MAX_DISCUSSION_CONTINUES {
                return Err(room_error(
                    "continue_limit",
                    "This discussion already used every Continue.",
                ));
            }
            let event_id = format!("dcontinue:{discussion_event_id}:{grant}");
            let actor = json!({"kind": "gateway", "id": room.authority_gateway_id});
            let payload = json!({
                "discussion_event_id": discussion_event_id,
                "thread_id": thread_id,
                "grant": grant,
            });
            let latest_seq = events.last().map_or(0, |event| event.seq);
            let event = append_hosted_room_event(
                profile_root,
                &room_id,
                &event_id,
                "room.continued",
                &actor.to_string(),
                &payload.to_string(),
                &room.authority_gateway_id,
                room.authority_epoch,
                Some(latest_seq),
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"continued": true, "event": event_value(&event)}))
        }
        "groups.retry" => {
            let room_id = required_string(params, "room_id")?;
            let task_id = required_string(params, "task_id")?;
            let member_id = optional_string(params, "member_id");
            let execution_generation = optional_integer(params, "execution_generation");
            let room = local_owned_room(profile_root, &room_id)?;
            let task = retry_hosted_room_task(
                profile_root,
                &room_id,
                &room.authority_gateway_id,
                room.authority_epoch,
                &task_id,
                member_id.as_deref(),
                execution_generation,
                now_secs(),
            )
            .map_err(|message| match message.as_str() {
                "stale_generation" => {
                    room_error("stale_generation", "task attempt changed before retry")
                }
                "unknown_execution" => {
                    room_error("unknown_execution", "cannot retry an unknown task attempt")
                }
                _ => error(message),
            })?;
            let generation = task["execution_generation"].as_i64().unwrap_or(0);
            let member = task_member_id(&task);
            room_approvals().withdraw_task(&room_id, &member, &task_id, generation);
            Ok(json!({"retried": true, "task": task_receipt(&task)}))
        }
        "groups.approve" => {
            let room_id = required_string(params, "room_id")?;
            let member_id = required_string(params, "member_id")?;
            let task_id = required_string(params, "task_id")?;
            let execution_generation = integer(params, "execution_generation")?;
            if execution_generation < 1 {
                return Err(invalid("execution_generation must be a positive integer"));
            }
            let choice = required_string(params, "choice")?;
            if !matches!(choice.as_str(), "once" | "deny") {
                return Err(invalid("room approval choice must be once or deny"));
            }
            let request_id = required_string(params, "request_id")?;
            let _ = validate_identifier(&member_id, "member_id").map_err(invalid)?;
            let _ = validate_identifier(&task_id, "task_id").map_err(invalid)?;
            let _ = validate_identifier(&request_id, "request_id").map_err(invalid)?;
            let _room = local_owned_room(profile_root, &room_id)?;
            let approval = room_approvals()
                .resolve(
                    &room_id,
                    &member_id,
                    &task_id,
                    execution_generation,
                    &request_id,
                    &choice,
                )
                .map_err(|err| match err {
                    ApprovalResolveError::InvalidChoice => {
                        invalid("room approval choice must be once or deny")
                    }
                    ApprovalResolveError::NotPending => room_error(
                        "room_approval_not_pending",
                        "room approval is no longer pending",
                    ),
                })?;
            let mut response = json!({
                "resolved": true,
                "request_id": approval.request_id,
                "choice": choice,
                "member_id": approval.member_id,
                "task_id": approval.task_id,
                "execution_generation": approval.execution_generation,
            });
            let thread_id = find_task_thread(profile_root, &room_id, &approval.task_id);
            let turn_id = find_task_turn(profile_root, &room_id, &approval.task_id);
            if let (Some(thread_id), Some(turn_id)) = (thread_id, turn_id)
                && let Ok(Some(task)) = get_driver_task(
                    profile_root,
                    &room_id,
                    &approval.task_id,
                    &thread_id,
                    &turn_id,
                )
            {
                response["task"] = task_receipt(&task);
            }
            Ok(response)
        }
        "groups.discard" => {
            let room_id = required_string(params, "room_id")?;
            let member_id = required_string(params, "member_id")?;
            let task_id = required_string(params, "task_id")?;
            let execution_generation = integer(params, "execution_generation")?;
            let room = local_owned_room(profile_root, &room_id)?;
            let (task, _idempotent) = discard_hosted_room_task(
                profile_root,
                &room_id,
                &room.authority_gateway_id,
                room.authority_epoch,
                &task_id,
                &member_id,
                execution_generation,
                now_secs(),
            )
            .map_err(|message| match message.as_str() {
                "stale_generation" => room_error(
                    "stale_generation",
                    "task attempt is stale or not discardable",
                ),
                _ => error(message),
            })?;
            room_approvals().withdraw_task(&room_id, &member_id, &task_id, execution_generation);
            Ok(json!({"discarded": true, "task": task_receipt(&task)}))
        }
        "groups.peer.invite" => {
            let identity = crate::roomlink::identity_from_body(params).map_err(error)?;
            if !hosted_room_authority_permits(
                profile_root,
                &identity.room_id,
                &identity.authority_gateway_id,
                identity.authority_epoch,
            )
            .map_err(error)?
            {
                return Err(error("room authority changed"));
            }
            let ttl = float_field(params.get("ttl_seconds"))
                .map_err(error)?
                .unwrap_or(3600.0);
            if !(60.0..=MAX_DISPATCH_GRANT_TTL).contains(&ttl) {
                return Err(invalid("ttl_seconds must be between 60 and 86400"));
            }
            let status_ttl = float_field(params.get("status_ttl_seconds"))
                .map_err(error)?
                .unwrap_or(ttl);
            if !(ttl..=MAX_STATUS_GRANT_TTL).contains(&status_ttl) {
                return Err(invalid(
                    "status_ttl_seconds must be at least ttl_seconds and no more than 2592000",
                ));
            }
            if !grant_secret_available(profile_root) {
                return Err(room_error(
                    "gateway_roomlink_secret_unavailable",
                    "gateway RoomLink secret is unavailable",
                ));
            }
            let profile = served_profile(profile_root);
            let installation_id = local_authority_gateway_id(profile_root).map_err(error)?;
            let (policy, catalog) =
                local_room_catalog(profile_root, &profile, &installation_id).map_err(error)?;
            let policy_digest = policy
                .get("policy_digest")
                .and_then(Value::as_str)
                .ok_or_else(|| error("execution policy digest is missing"))?;
            let grant_id = optional_string(params, "grant_id")
                .unwrap_or_else(|| format!("grant-{}", Uuid::new_v4().simple()));
            let secret = grant_secret(profile_root).map_err(error)?;
            let permissions: Vec<String> = GRANT_PERMISSIONS
                .iter()
                .map(|permission| (*permission).to_owned())
                .collect();
            let at = now_secs();
            let (token, _) = issue_room_grant(
                &secret,
                &grant_id,
                &identity,
                &installation_id,
                &profile,
                policy_digest,
                &permissions,
                at,
                ttl,
                Some(at + status_ttl),
            )
            .map_err(error)?;
            let claims = decode_room_grant(&secret, &token, "status", at).map_err(error)?;
            let scope = claims.scope().map_err(error)?;
            hermes_sqlite::reserve_peer_room(profile_root, &scope, claims.hard_expiry(), at)
                .map_err(error)?;
            let endpoint = catalog.get("endpoint").cloned().unwrap_or(Value::Null);
            Ok(json!({
                "grant": token,
                "target_profile": profile,
                "catalog": catalog,
                "endpoint": endpoint,
            }))
        }
        "groups.peer.revoke" => {
            let grant = required_string(params, "grant")?;
            let profile = served_profile(profile_root);
            let installation_id = local_authority_gateway_id(profile_root).map_err(error)?;
            let secret = grant_secret(profile_root).map_err(error)?;
            let at = now_secs();
            let claims = decode_room_grant(&secret, &grant, "status", at).map_err(error)?;
            if claims.text("target_profile").map_err(error)? != profile
                || claims.text("target_install_id").map_err(error)? != installation_id
            {
                return Err(error("room grant target does not match this profile"));
            }
            let scope = claims.scope().map_err(error)?;
            hermes_sqlite::revoke_room_grant_scope(profile_root, &scope, claims.hard_expiry(), at)
                .map_err(error)?;
            Ok(json!({"revoked": true}))
        }
        "groups.peer.register" => {
            let room_id = required_string(params, "room_id")?;
            let member_id = required_string(params, "member_id")?;
            let target_url_raw = required_string(params, "target_url")?;
            let target_profile = required_string(params, "target_profile")?;
            let grant = required_string(params, "grant")?;
            let catalog_raw = params
                .get("catalog")
                .ok_or_else(|| invalid("catalog is required"))?;
            let (target_url, transport_security) =
                validate_target_url(&target_url_raw).map_err(error)?;
            let catalog = validate_room_catalog(catalog_raw).map_err(error)?;
            let versions = catalog["protocol_versions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !versions
                .iter()
                .any(|version| version.as_i64() == Some(PROTOCOL_VERSION))
            {
                return Err(error(format!(
                    "target does not support RoomLink protocol v{PROTOCOL_VERSION}"
                )));
            }
            let modes = catalog["link_modes"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !modes.iter().any(|mode| mode.as_str() == Some("direct")) {
                return Err(error("target does not support a direct RoomLink"));
            }
            let room = local_owned_room(profile_root, &room_id)?;
            let home_install_id = local_authority_gateway_id(profile_root).map_err(error)?;
            if !room_grant_matches_scope(
                &grant,
                &room_id,
                &member_id,
                &home_install_id,
                &room.authority_gateway_id,
                room.authority_epoch,
            ) {
                return Err(error("group chat grant scope does not match this route"));
            }
            let line = format!(
                "{}/v1/room-members/capabilities",
                target_url.trim_end_matches('/')
            );
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|exc| error(exc.to_string()))?;
            let response = client
                .get(&line)
                .header("authorization", format!("HermesRoom {grant}"))
                .send()
                .await
                .map_err(|_| {
                    room_error("peer_unreachable", "peer RoomLink endpoint is unreachable")
                })?;
            if !response.status().is_success() {
                return Err(room_error(
                    "peer_probe_refused",
                    format!(
                        "Peer RoomLink request returned HTTP {}",
                        response.status().as_u16()
                    ),
                ));
            }
            let response_bytes = response.bytes().await.map_err(|_| {
                room_error("invalid_peer_response", "peer RoomLink response is invalid")
            })?;
            if response_bytes.len() > 1024 * 1024 {
                return Err(room_error(
                    "invalid_peer_response",
                    "peer RoomLink response exceeded the RoomLink size limit",
                ));
            }
            let probe: Value = serde_json::from_slice(&response_bytes).map_err(|_| {
                room_error("invalid_peer_response", "peer RoomLink response is invalid")
            })?;
            let probe_catalog = probe
                .get("catalog")
                .ok_or_else(|| {
                    room_error(
                        "invalid_peer_response",
                        "target capability catalog changed during setup",
                    )
                })
                .and_then(|value| validate_room_catalog(value).map_err(error))?;
            if crate::roomlink::canonical_json(&probe_catalog)
                != crate::roomlink::canonical_json(&catalog)
            {
                return Err(error("target capability catalog changed during setup"));
            }
            let expected = json!({
                "room_id": room_id,
                "home_install_id": home_install_id,
                "authority_gateway_id": room.authority_gateway_id,
                "authority_epoch": room.authority_epoch,
                "member_id": member_id,
                "target_profile": target_profile,
            });
            for (field, value) in expected.as_object().into_iter().flatten() {
                if probe.get(field) != Some(value) {
                    return Err(error("group chat grant scope does not match this route"));
                }
            }
            let existing =
                existing_peer_route(profile_root, &room_id, &member_id).map_err(error)?;
            let cancellation_scope_id = match optional_string(params, "cancellation_scope_id") {
                Some(value) => {
                    validate_identifier(&value, "cancellation_scope_id").map_err(error)?;
                    value
                }
                None => match existing.as_ref() {
                    Some(route) => route.cancellation_scope_id.clone(),
                    None if room_id.len() <= 100 => format!("cancel-{room_id}"),
                    None => format!(
                        "cancel-{}",
                        &crate::roomlink::sha256_hex(room_id.as_bytes())[..32]
                    ),
                },
            };
            let trace_id = match optional_string(params, "trace_id") {
                Some(value) => {
                    validate_identifier(&value, "trace_id").map_err(error)?;
                    value
                }
                None => match existing.as_ref() {
                    Some(route) => route.trace_id.clone(),
                    None => format!(
                        "trace-{}",
                        &crate::roomlink::sha256_hex(
                            format!("{home_install_id}\0{room_id}\0{member_id}").as_bytes()
                        )[..32]
                    ),
                },
            };
            let now = now_secs();
            let route = HostedRoomPeerRoute {
                room_id: room_id.clone(),
                member_id: member_id.clone(),
                target_install_id: catalog["installation_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                target_profile: target_profile.clone(),
                target_url,
                transport_security: transport_security.clone(),
                capability_digest: catalog["catalog_digest"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                execution_policy_digest: catalog["execution_policy"]["policy_digest"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                grant,
                cancellation_scope_id,
                trace_id,
                status: "ready".to_owned(),
                created_at: existing.as_ref().map_or(now, |route| route.created_at),
                updated_at: now,
            };
            save_peer_route(profile_root, &route).map_err(error)?;
            Ok(json!({
                "registered": true,
                "mode": "direct",
                "transport_security": transport_security,
                "target_install_id": route.target_install_id,
                "target_profile": target_profile,
            }))
        }
        "groups.attachment.upload" => {
            let room_id = required_string(params, "room_id")?;
            let upload_id = required_string(params, "upload_id")?;
            let kind = required_string(params, "kind")?;
            let name = required_string(params, "name")?;
            let mime = required_string(params, "mime")?;
            let encoded = params
                .get("data_base64")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("data_base64 must be a string"))?;
            if encoded.len()
                > hermes_sqlite::MAX_HOSTED_ATTACHMENT_BYTES
                    .div_ceil(3)
                    .saturating_mul(4)
            {
                return Err(invalid("data_base64 is too large"));
            }
            let data = BASE64
                .decode(encoded)
                .map_err(|_| invalid("data_base64 is invalid"))?;
            let _ = local_owned_room(profile_root, &room_id)?;
            let record = put_attachment(
                profile_root,
                &room_id,
                &upload_id,
                &kind,
                &name,
                &mime,
                &data,
                now_secs(),
            )
            .map_err(error)?;
            Ok(attachment_value(&record, None))
        }
        "groups.attachment.download" => {
            let room_id = required_string(params, "room_id")?;
            let event_id = required_string(params, "event_id")?;
            let attachment_id = required_string(params, "attachment_id")?;
            let room = local_owned_room(profile_root, &room_id)?;
            let saved = read_attachment(
                profile_root,
                &room_id,
                &attachment_id,
                None,
                Some(&event_id),
                true,
                &room.authority_gateway_id,
                room.authority_epoch,
                now_secs(),
            )
            .map_err(error)?;
            Ok(attachment_value(
                &saved.attachment,
                Some(BASE64.encode(&saved.data)),
            ))
        }
        "groups.disband" => {
            let room_id = required_string(params, "room_id")?;
            let room = hosted_room_record(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room not found"))?;
            if room.disbanded_at.is_none() {
                let local = local_gateway_id(profile_root).map_err(error)?;
                if room.authority_gateway_id != local {
                    return Err(room_error(
                        "authority_conflict",
                        "This Group Chat is managed by another gateway.",
                    ));
                }
            }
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
            let _ = delete_peer_routes(profile_root, &room_id);
            room_approvals().withdraw_room(&room_id);
            Ok(json!({
                "tombstone": {
                    "room_id": disbanded.room_id,
                    "disbanded_at": disbanded.disbanded_at,
                    "idempotent": true,
                }
            }))
        }
        "groups.replicate" => {
            let room_id = required_string(params, "room_id")?;
            let room_name = optional_string(params, "room_name")
                .or_else(|| optional_string(params, "name"))
                .unwrap_or_else(|| room_id.clone());
            let members = params
                .get("members")
                .ok_or_else(|| invalid("members is required"))?;
            if !members.is_array() {
                return Err(invalid("members must be a list"));
            }
            let page = params
                .get("page")
                .ok_or_else(|| invalid("page is required"))?;
            let state = ingest_replica_page(
                profile_root,
                &room_id,
                &room_name,
                &members.to_string(),
                page,
                now_secs(),
            )
            .map_err(error)?;
            Ok(replica_state_value(&state))
        }
        "groups.replica_state" => {
            let room_id = required_string(params, "room_id")?;
            let state = replica_state(profile_root, &room_id)
                .map_err(error)?
                .ok_or_else(|| error("hosted room replica not found"))?;
            let mut value = replica_state_value(&state);
            if optional_bool(params, "include_events") {
                let events =
                    read_replica_events(profile_root, &room_id, 0, MAX_LOG_LIMIT).map_err(error)?;
                value["events"] = Value::Array(
                    events
                        .into_iter()
                        .map(|event| {
                            json!({
                                "room_id": room_id,
                                "seq": event.seq,
                                "event_id": event.event_id,
                                "kind": event.kind,
                                "actor": serde_json::from_str::<Value>(&event.actor_json)
                                    .unwrap_or(Value::Null),
                                "authority_epoch": event.authority_epoch,
                                "payload": serde_json::from_str::<Value>(&event.payload_json)
                                    .unwrap_or(Value::Null),
                                "created_at": event.created_at,
                            })
                        })
                        .collect(),
                );
            }
            Ok(value)
        }
        "groups.promote" => {
            let room_id = required_string(params, "room_id")?;
            let local_gateway_id = local_gateway_id(profile_root).map_err(error)?;
            let reason = optional_string(params, "reason")
                .unwrap_or_else(|| "authority-unreachable".to_owned());
            let event_id = optional_string(params, "event_id")
                .unwrap_or_else(|| format!("claim-{}", Uuid::new_v4().simple()));
            let promoted = promote_replica(
                profile_root,
                &room_id,
                &local_gateway_id,
                &reason,
                &event_id,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({
                "room": room_value(&promoted.room, false),
                "claim_event": event_value(&promoted.claim_event),
            }))
        }
        "groups.demote" => {
            let room_id = required_string(params, "room_id")?;
            let observed_gateway_id = required_string(params, "observed_gateway_id")?;
            let observed_epoch = integer(params, "observed_epoch")?;
            let local_gateway_id = local_gateway_id(profile_root).map_err(error)?;
            let room = demote_room(
                profile_root,
                &room_id,
                &local_gateway_id,
                &observed_gateway_id,
                observed_epoch,
                now_secs(),
            )
            .map_err(error)?;
            Ok(json!({"room": room_value(&room, false)}))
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
        "groups.context" => Some(&[
            "profile",
            "room_id",
            "event_id",
            "purpose",
            "notes",
            "routing",
            "lead_member_id",
        ]),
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
            "cancel_id",
        ]),
        "groups.stop" => Some(&["profile", "room_id", "cancel_id"]),
        "groups.continue" => Some(&["profile", "room_id", "discussion_event_id"]),
        "groups.retry" => Some(&[
            "profile",
            "room_id",
            "task_id",
            "member_id",
            "execution_generation",
        ]),
        "groups.approve" => Some(&[
            "profile",
            "room_id",
            "member_id",
            "task_id",
            "execution_generation",
            "choice",
            "request_id",
        ]),
        "groups.discard" => Some(&[
            "profile",
            "room_id",
            "member_id",
            "task_id",
            "execution_generation",
        ]),
        "groups.peer.invite" => Some(&[
            "profile",
            "room_id",
            "home_install_id",
            "authority_gateway_id",
            "authority_epoch",
            "member_id",
            "grant_id",
            "ttl_seconds",
            "status_ttl_seconds",
        ]),
        "groups.peer.revoke" => Some(&["profile", "grant"]),
        "groups.peer.register" => Some(&[
            "profile",
            "room_id",
            "member_id",
            "target_url",
            "target_profile",
            "grant",
            "catalog",
            "cancellation_scope_id",
            "trace_id",
        ]),
        "groups.attachment.upload" => Some(&[
            "profile",
            "room_id",
            "upload_id",
            "kind",
            "name",
            "mime",
            "data_base64",
        ]),
        "groups.attachment.download" => Some(&["profile", "room_id", "event_id", "attachment_id"]),
        "groups.authority.claim" => Some(&[
            "profile",
            "room_id",
            "expected_gateway_id",
            "expected_epoch",
            "new_gateway_id",
            "event_id",
        ]),
        "groups.replicate" => Some(&["profile", "room_id", "room_name", "name", "members", "page"]),
        "groups.replica_state" => Some(&["profile", "room_id", "include_events"]),
        "groups.promote" => Some(&["profile", "room_id", "reason", "event_id"]),
        "groups.demote" => Some(&[
            "profile",
            "room_id",
            "observed_gateway_id",
            "observed_epoch",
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
