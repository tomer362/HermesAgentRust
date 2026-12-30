//! Queue producers `a2a.forward` and `kanban.run`: they resolve/create the produced session,
//! admit one prompt through the ordinary `prompt.submit` path (so the durable prompt-admission
//! ledger, receipt and live queue apply), and return the canonical admission status.
//!
//! Bounded local behavior: A2A identity tuples map to one deterministic profile session in
//! `state_meta` (`a2a.session.<identity-hash>`), recreating on the next generation after a
//! deleted row; Kanban claims validate the live board/task/run claim against the profile
//! `kanban.db`, append a durable `owner_admitted` marker and admit a finite-card prompt.

use std::path::{Path, PathBuf};

use hermes_sqlite::{KanbanActor, KanbanStore};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::admissions;
use crate::protocol::RpcRequest;
use crate::protocol::{RpcError, refusal};
use crate::server::RpcServer;
use crate::transport::Peer;

const E_PRODUCER: i32 = 5007;

fn string_field(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn digest_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn producer_profile_name(root: &Path) -> String {
    admissions::profile_name(root)
}

fn prompt_submit_params(session_id: &str, text: &str, request_id: &str) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert("session_id".to_owned(), json!(session_id));
    params.insert("text".to_owned(), json!(text));
    params.insert("submission_id".to_owned(), json!(request_id));
    params.insert("queued".to_owned(), json!(true));
    params
}

async fn submit_for_producer(
    server: &RpcServer,
    session_id: &str,
    text: &str,
    request_id: &str,
) -> Result<Option<futures_util::future::BoxFuture<'static, ()>>, RpcError> {
    let request = RpcRequest {
        id: Value::Null,
        method: "prompt.submit".to_owned(),
        params: prompt_submit_params(session_id, text, request_id),
        notification: false,
    };
    let (_result, action) = server.prompt_submit(&request, None).await?;
    Ok(action)
}

fn receipt_with_result(row: &hermes_sqlite::PromptAdmissionRow, epoch: i64) -> (Value, Value) {
    let receipt = admissions::receipt_value(row, epoch, false);
    let result = row
        .result_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);
    (receipt, result)
}

fn safe_context_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(ch);
        } else {
            dash = true;
        }
    }
    let out = if out.is_empty() {
        "context".to_owned()
    } else {
        out
    };
    out.chars().take(40).collect()
}

fn a2a_mapping_key(identity_hash: &str) -> String {
    format!("a2a.session.{identity_hash}")
}

struct A2aMapping {
    session_id: String,
    identity: Vec<String>,
    generation: i64,
}

fn load_a2a_mapping(root: &Path, key: &str) -> Result<Option<A2aMapping>, RpcError> {
    let raw = hermes_sqlite::state_meta_get_sync(root, key)
        .map_err(|error| RpcError::new(E_PRODUCER, error.to_string()))?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Some(object) = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
    else {
        return Ok(None);
    };
    let Some(session_id) = object.get("session_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(identity) = object
        .get("identity")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    else {
        return Ok(None);
    };
    let generation = object
        .get("generation")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    Ok(Some(A2aMapping {
        session_id: session_id.to_owned(),
        identity,
        generation,
    }))
}

fn save_a2a_mapping(root: &Path, key: &str, mapping: &A2aMapping) -> Result<(), RpcError> {
    let value = json!({
        "session_id": mapping.session_id,
        "identity": mapping.identity,
        "generation": mapping.generation,
    });
    hermes_sqlite::state_meta_set_sync(root, key, &value.to_string())
        .map_err(|error| RpcError::new(E_PRODUCER, error.to_string()))
}

async fn session_meta_exists(root: &Path, session_id: &str) -> bool {
    let root = root.to_path_buf();
    let session_id = session_id.to_owned();
    tokio::task::spawn_blocking(move || {
        hermes_sqlite::session_metadata_exists(&root, &session_id).unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

pub(crate) async fn a2a_forward(
    server: &RpcServer,
    connection_peer: Option<&Peer>,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let fields = ["agent", "tenant", "peer", "context_id", "input_id", "text"];
    if params.len() != fields.len() || params.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(refusal("invalid_params"));
    }
    for key in fields {
        if !params.get(key).is_some_and(Value::is_string) {
            return Err(refusal("invalid_params"));
        }
    }
    let agent = params["agent"].as_str().unwrap_or_default().to_owned();
    let tenant = params["tenant"].as_str().unwrap_or_default().to_owned();
    let peer = params["peer"].as_str().unwrap_or_default().to_owned();
    let context_id = params["context_id"].as_str().unwrap_or_default().to_owned();
    let input_id = params["input_id"].as_str().unwrap_or_default().to_owned();
    let text = params["text"].as_str().unwrap_or_default().to_owned();
    if agent.is_empty() || peer.is_empty() || context_id.is_empty() || input_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    if [&agent, &tenant, &peer, &context_id, &input_id]
        .iter()
        .any(|value| value.chars().count() > 1024)
        || text.chars().count() > 1_048_576
    {
        return Err(refusal("invalid_params"));
    }
    let identity = vec![
        agent.clone(),
        tenant.clone(),
        peer.clone(),
        context_id.clone(),
    ];
    let identity_json = serde_json::to_string(&identity).unwrap_or_default();
    let identity_hash = digest_hex(&identity_json);
    let key = a2a_mapping_key(&identity_hash);
    let root = server.inner.profile_root.clone();
    let existing = load_a2a_mapping(&root, &key)?;
    let mapping = match existing {
        Some(mut mapping) => {
            if mapping.identity != identity {
                return Err(refusal("admission_conflict"));
            }
            if !session_meta_exists(&root, &mapping.session_id).await {
                mapping.generation += 1;
                let next_id = format!(
                    "a2a_{}",
                    &digest_hex(&format!("{identity_hash}:{}", mapping.generation))[..16]
                );
                mapping.session_id = next_id;
                save_a2a_mapping(&root, &key, &mapping)?;
            }
            mapping
        }
        None => {
            let mapping = A2aMapping {
                session_id: format!("a2a_{}", &digest_hex(&format!("{identity_hash}:1"))[..16]),
                identity: identity.clone(),
                generation: 1,
            };
            save_a2a_mapping(&root, &key, &mapping)?;
            mapping
        }
    };
    let title = format!("a2a-{agent}-{}", safe_context_slug(&context_id));
    let session = server
        .ensure_live_producer_session(&mapping.session_id, "a2a", Some(&title), None)
        .await?;
    server.subscribe(connection_peer, &session.id);
    let action = submit_for_producer(server, &session.id, &text, &input_id).await?;
    let row = admissions::admission_by_request(&root, &session.id, &input_id)?
        .ok_or_else(|| RpcError::new(E_PRODUCER, "a2a admission was not recorded"))?;
    if let Some(action) = action {
        tokio::spawn(action);
    }
    let (receipt, result) = receipt_with_result(&row, server.inner.authority_epoch as i64);
    let mut out = receipt.as_object().cloned().unwrap_or_default();
    out.insert("session_id".to_owned(), json!(session.id));
    out.insert("result".to_owned(), result);
    Ok(Value::Object(out))
}

fn validate_board_slug(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('-')
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(refusal("invalid_kanban_claim"));
    }
    Ok(trimmed.to_owned())
}

pub(crate) async fn kanban_run(
    server: &RpcServer,
    connection_peer: Option<&Peer>,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let allowed = ["board", "task_id", "run_id", "claim_lock", "db"];
    if params.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(refusal("invalid_params"));
    }
    let board = validate_board_slug(&string_field(params, "board").unwrap_or_default())?;
    let task_id = string_field(params, "task_id")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| refusal("invalid_params"))?;
    let claim_lock = string_field(params, "claim_lock")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| refusal("invalid_params"))?;
    let run_id = match params.get("run_id") {
        Some(Value::Number(number)) => number.as_i64().ok_or_else(|| refusal("invalid_params"))?,
        _ => return Err(refusal("invalid_params")),
    };
    let db = match params.get("db") {
        None => None,
        Some(Value::String(path)) if !path.trim().is_empty() => {
            let path = PathBuf::from(path.trim());
            let canonical =
                std::fs::canonicalize(&path).map_err(|_| refusal("invalid_kanban_claim"))?;
            if !canonical.is_file() {
                return Err(refusal("invalid_kanban_claim"));
            }
            Some(canonical)
        }
        Some(_) => return Err(refusal("invalid_params")),
    };
    let root = server.inner.profile_root.clone();
    let store = match db.as_deref() {
        Some(path) => KanbanStore::open_at(path),
        None => KanbanStore::open(&root),
    }
    .map_err(|_| refusal("invalid_kanban_claim"))?;
    let actor = KanbanActor::operator("hermes");
    let task = store
        .get_task(&board, &actor, &task_id)
        .map_err(|_| refusal("invalid_kanban_claim"))?;
    let run = store
        .list_runs(&board, &task_id)
        .map_err(|_| refusal("invalid_kanban_claim"))?
        .into_iter()
        .find(|run| run.id == run_id)
        .ok_or_else(|| refusal("invalid_kanban_claim"))?;
    if task.status != "running"
        || run.status != "running"
        || task.current_run_id != Some(run_id)
        || run.task_id != task.id
        || task.claim_lock.as_deref() != Some(claim_lock.as_str())
        || run.claim_lock.as_deref() != Some(claim_lock.as_str())
    {
        return Err(refusal("stale_kanban_claim"));
    }
    let profile = producer_profile_name(&root);
    let assignee = task.assignee.trim();
    if !assignee.is_empty()
        && assignee != profile
        && assignee != "default"
        && root
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name != assignee)
    {
        return Err(refusal("profile_mismatch"));
    }
    let request_id = format!(
        "kanban:[{},{},{}]",
        serde_json::to_string(&board).unwrap_or_default(),
        serde_json::to_string(&task_id).unwrap_or_default(),
        run_id
    );
    let session_id = format!(
        "kanban_{}",
        &digest_hex(&format!("{}\0{request_id}", root.to_string_lossy()))[..16]
    );
    let owner_db = std::fs::canonicalize(&root)
        .unwrap_or_else(|_| root.clone())
        .to_string_lossy()
        .into_owned();
    let events = store
        .list_events(&board, &task_id)
        .map_err(|_| refusal("invalid_kanban_claim"))?;
    let marker = events
        .iter()
        .rev()
        .find(|event| event.kind == "owner_admitted" && event.run_id == Some(run_id))
        .and_then(|event| event.payload.as_ref())
        .cloned();
    if let Some(payload) = marker {
        let existing_request = payload.get("request_id").and_then(Value::as_str);
        let existing_session = payload.get("session_id").and_then(Value::as_str);
        if existing_request != Some(request_id.as_str())
            || existing_session != Some(session_id.as_str())
        {
            return Err(refusal("stale_kanban_claim"));
        }
    } else {
        store
            .append_task_event(
                &board,
                &task_id,
                Some(run_id),
                "owner_admitted",
                Some(json!({
                    "db": owner_db,
                    "session_id": session_id,
                    "request_id": request_id,
                    "pid": std::process::id(),
                })),
            )
            .map_err(|_| refusal("invalid_kanban_claim"))?;
    }
    let session = server
        .ensure_live_producer_session(
            &session_id,
            "kanban",
            Some(&task.title),
            task.workspace_path.as_deref(),
        )
        .await?;
    server.subscribe(connection_peer, &session.id);
    let text = format!("work kanban task {task_id}");
    let action = submit_for_producer(server, &session.id, &text, &request_id).await?;
    let row = admissions::admission_by_request(&root, &session.id, &request_id)?
        .ok_or_else(|| RpcError::new(E_PRODUCER, "kanban admission was not recorded"))?;
    if let Some(action) = action {
        tokio::spawn(action);
    }
    let receipt = admissions::receipt_value(&row, server.inner.authority_epoch as i64, false);
    Ok(json!({"session_id": session.id, "receipt": receipt}))
}
