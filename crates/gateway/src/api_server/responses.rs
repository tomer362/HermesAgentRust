//! OpenAI Responses API routes backed by the profile's durable response store.
//!
//! Mirrors the bounded surface of the pinned `api_server_openai_routes.py`:
//! `POST /v1/responses` (buffered and SSE), `GET /v1/responses/{id}` and
//! `DELETE /v1/responses/{id}`. Per-response snapshots, named conversation
//! pointers and keyed idempotency identities live in `<profile>/response_store.db`.
//! `previous_response_id` chains resume the stored conversation and inherit
//! instructions when the next request omits them; `conversation` names map to the
//! latest response id. Streamed turns register their response id with the same
//! approval registry as chat completions, so their `approval.request` events are
//! answered at `POST /v1/runs/{id}/approval`.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_runtime::{
    AdapterError, CommittedTurn, Session, TurnError, TurnInput, TurnLimits, run_turn_with_policy,
};
use hermes_sqlite::SqliteResponseStore;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedMutexGuard, mpsc};
use tokio_util::sync::CancellationToken;

use super::approval::RunGuard;
use super::messages::{ChatTurn, Content, coerce_request_bool_default, normalize_multimodal};
use super::{
    API_SERVER_PLATFORM, GatewayState, GatewayStreamTask, PreparedGatewayTurn, RequestedSession,
    StreamSetup, TURN_TIMEOUT, TurnSurfaces, api_error, auth_error, authorized, echo_session_key,
    gateway_turn_error, idempotency_key_header, merge_usage, prepare_gateway_turn_with_surfaces,
    session_key_header, validate_session_id,
};
use crate::api_server::idempotency::request_fingerprint_with_keys;

const SSE_KEEPALIVE: Duration = Duration::from_secs(30);
const RESPONSES_FINGERPRINT_KEYS: [&str; 9] = [
    "input",
    "instructions",
    "previous_response_id",
    "conversation",
    "conversation_history",
    "model",
    "provider",
    "model_options",
    "tools",
];
const AUTO_TRUNCATION_HISTORY_LIMIT: usize = 100;

/// Per-key async locks so concurrent duplicate keyed Responses requests run the
/// turn once; the second request re-reads the settled replay record.
#[derive(Default)]
pub(super) struct ResponseLocks {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ResponseLocks {
    pub(super) async fn acquire(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(
                locks
                    .entry(key.to_owned())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        lock.lock_owned().await
    }
}

#[derive(Clone, Debug)]
struct DurableKey {
    /// Upstream durable key `idem:<scope>:<Idempotency-Key>`.
    key: String,
    /// The raw client `Idempotency-Key`.
    raw_key: String,
    /// Fingerprint of the request body fields.
    fingerprint: String,
    /// Fingerprint of the request + declared session key, used to reserve the key.
    binding: String,
}

struct ResponseContext {
    session_id: SessionId,
    instructions: Option<String>,
    prior_history: Vec<Value>,
    history_messages: Vec<Message>,
    user_message: String,
    conversation: Option<String>,
}

enum Precheck {
    Proceed,
    Conflict,
    UnknownExecution,
    Replay(Value),
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn uuid_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn redact(message: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(message, true)
}

fn json_error(
    status: StatusCode,
    message: &str,
    err_type: &str,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    (
        status,
        Json(json!({"error": {
            "message": redact(message),
            "type": err_type,
            "param": param,
            "code": code,
        }})),
    )
        .into_response()
}

fn error_response(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    json_error(status, message, "invalid_request_error", None, code)
}

fn invalid_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {"message": redact(message), "type": "invalid_request_error"}})),
    )
        .into_response()
}

fn store_failure(error: impl std::fmt::Display) -> Response {
    eprintln!("[api_server] response store failed: {error}");
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Response store unavailable",
        "server_error",
        None,
        Some("response_store_unavailable"),
    )
}

async fn off_loop<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AdapterError> + Send + 'static,
) -> Result<T, AdapterError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| {
            AdapterError::from(io::Error::other(format!(
                "response store worker failed: {error}"
            )))
        })?
}

fn durable_response_id(request_key: &str) -> String {
    let digest = Sha256::digest(request_key.as_bytes());
    format!("resp_{}", &hex(&digest)[..28])
}

fn responses_fingerprint(body: &Value) -> String {
    let mut keys: Vec<&str> = RESPONSES_FINGERPRINT_KEYS.to_vec();
    if body.get("truncation").is_some_and(|value| !value.is_null()) {
        keys.push("truncation");
    }
    request_fingerprint_with_keys(body, &keys)
}

fn binding_fingerprint(request_fingerprint: &str, session_key: Option<&str>) -> String {
    let subset = json!([request_fingerprint, session_key]);
    hex(&Sha256::digest(subset.to_string()))
}

fn responses_usage_payload(usage: TokenUsage) -> Value {
    let input = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    let output = usage.output_tokens;
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": input.saturating_add(output),
    })
}

fn message_item(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
    })
}

fn reasoning_item(text: &str) -> Value {
    json!({
        "id": format!("rs_{}", &uuid_hex()[..24]),
        "type": "reasoning",
        "status": "completed",
        "summary": [{"type": "summary_text", "text": text}],
    })
}

fn next_item_id_for(
    response_id: &str,
    counters: &mut HashMap<(String, Option<String>, bool), usize>,
    kind: &str,
    call_id: Option<&str>,
    commentary: bool,
) -> String {
    let key = (kind.to_owned(), call_id.map(str::to_owned), commentary);
    let occurrence = counters.entry(key.clone()).or_insert(0);
    let digest = Sha256::digest(
        json!([response_id, key.0, key.1, key.2, *occurrence])
            .to_string()
            .as_bytes(),
    );
    *occurrence += 1;
    let prefix = match kind {
        "function_call" => "fc",
        "function_call_output" => "fco",
        "reasoning" => "rs",
        "message" => "msg",
        _ => "item",
    };
    format!("{prefix}_{}", &hex(&digest)[..24])
}

fn identify_output(items: Vec<Value>, response_id: &str) -> Vec<Value> {
    let mut counters = HashMap::new();
    items
        .into_iter()
        .map(|mut item| {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let commentary = item.get("phase").and_then(Value::as_str) == Some("commentary");
            let id = next_item_id_for(
                response_id,
                &mut counters,
                &kind,
                call_id.as_deref(),
                commentary,
            );
            item["id"] = json!(id);
            item
        })
        .collect()
}

fn message_to_json(message: &Message) -> Value {
    match message {
        Message::User { content } => json!({"role": "user", "content": content}),
        Message::Assistant { content, .. } => json!({"role": "assistant", "content": content}),
        Message::AssistantToolCalls { calls, content, .. } => {
            let tool_calls: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments.to_string(),
                        },
                    })
                })
                .collect();
            json!({
                "role": "assistant",
                "content": content.clone().unwrap_or_default(),
                "tool_calls": tool_calls,
            })
        }
        Message::Tool {
            tool_call_id,
            content,
            ..
        } => json!({
            "role": "tool",
            "tool_call_id": tool_call_id,
            "content": content,
        }),
    }
}

fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => super::messages::normalize_chat_content(other, 0),
    }
}

fn history_json_to_messages(history: &[Value]) -> Result<Vec<Message>, Response> {
    let mut messages = Vec::with_capacity(history.len());
    for entry in history {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let role = object.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = content_text(object.get("content").unwrap_or(&Value::Null));
        match role {
            "user" => messages.push(Message::User { content }),
            "assistant" => {
                let calls = object
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .filter_map(|call| {
                                let function = call.get("function")?;
                                let id = call.get("id").and_then(Value::as_str)?.to_owned();
                                let name = function.get("name").and_then(Value::as_str)?.to_owned();
                                let raw = function.get("arguments")?;
                                let arguments = match raw {
                                    Value::String(text) => serde_json::from_str::<Value>(text)
                                        .unwrap_or_else(|_| Value::String(text.clone())),
                                    other => other.clone(),
                                };
                                Some(hermes_contracts::ToolCall {
                                    id,
                                    name,
                                    arguments,
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|calls| !calls.is_empty());
                if let Some(calls) = calls {
                    messages.push(Message::AssistantToolCalls {
                        calls,
                        content: (!content.is_empty()).then_some(content),
                        reasoning: Vec::new(),
                    });
                } else {
                    messages.push(Message::Assistant {
                        content,
                        reasoning: Vec::new(),
                    });
                }
            }
            "tool" => messages.push(Message::Tool {
                tool_call_id: object
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                content,
                effect_disposition: None,
            }),
            _ => {}
        }
    }
    Ok(messages)
}

fn normalize_content(value: &Value, param: &str) -> Result<String, Response> {
    match normalize_multimodal(value) {
        Ok(Content::Text(text)) => Ok(text),
        Ok(Content::Image) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Image inputs are not supported by this gateway yet.",
            "invalid_request_error",
            Some(param),
            Some("unsupported_content_type"),
        )),
        Err((code, message)) => Err(json_error(
            StatusCode::BAD_REQUEST,
            &message,
            "invalid_request_error",
            Some(param),
            Some(&code),
        )),
    }
}

fn parse_responses_input(raw: &Value) -> Result<Vec<(String, String)>, Response> {
    let mut messages = Vec::new();
    match raw {
        Value::String(text) => messages.push(("user".to_owned(), text.clone())),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(text) => messages.push(("user".to_owned(), text.clone())),
                    Value::Object(object) => {
                        if object.get("type").and_then(Value::as_str) == Some("reasoning") {
                            continue;
                        }
                        let role = object
                            .get("role")
                            .and_then(Value::as_str)
                            .unwrap_or("user")
                            .to_owned();
                        let content = normalize_content(
                            object.get("content").unwrap_or(&Value::Null),
                            &format!("input[{index}].content"),
                        )?;
                        messages.push((role, content));
                    }
                    _ => {}
                }
            }
        }
        _ => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "'input' must be a string or array",
                None,
            ));
        }
    }
    Ok(messages)
}

fn parse_conversation_history(body: &Value) -> Result<Vec<Value>, Response> {
    let Some(raw) = body.get("conversation_history") else {
        return Ok(Vec::new());
    };
    match raw {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) if items.is_empty() => Ok(Vec::new()),
        Value::Array(items) => {
            let mut history = Vec::new();
            for (index, item) in items.iter().enumerate() {
                if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    continue;
                }
                let Some(object) = item
                    .as_object()
                    .filter(|object| object.contains_key("role") && object.contains_key("content"))
                else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        &format!(
                            "conversation_history[{index}] must have 'role' and 'content' fields"
                        ),
                        None,
                    ));
                };
                let role = match object.get("role") {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => "user".to_owned(),
                };
                let content = normalize_content(
                    object.get("content").unwrap_or(&Value::Null),
                    &format!("conversation_history[{index}].content"),
                )?;
                history.push(json!({"role": role, "content": content}));
            }
            Ok(history)
        }
        Value::String(text) if text.is_empty() => Ok(Vec::new()),
        Value::Bool(false) => Ok(Vec::new()),
        _ => Err(error_response(
            StatusCode::BAD_REQUEST,
            "'conversation_history' must be an array of message objects",
            None,
        )),
    }
}

async fn store_get_conversation(
    store: &Arc<SqliteResponseStore>,
    name: String,
) -> Result<Option<String>, AdapterError> {
    let store = Arc::clone(store);
    off_loop(move || store.get_conversation(&name)).await
}

async fn store_get_response(
    store: &Arc<SqliteResponseStore>,
    id: String,
) -> Result<Option<Value>, AdapterError> {
    let store = Arc::clone(store);
    off_loop(move || store.get(&id)).await
}

async fn save_snapshot(
    store: Arc<SqliteResponseStore>,
    response_id: String,
    snapshot: Value,
    conversation: Option<String>,
) {
    let result = off_loop(move || {
        store.put(&response_id, &snapshot)?;
        if let Some(name) = conversation {
            store.set_conversation(&name, &response_id)?;
        }
        Ok(())
    })
    .await;
    if let Err(error) = result {
        eprintln!("[api_server] failed to persist response snapshot: {error}");
    }
}

async fn store_replay(store: Arc<SqliteResponseStore>, key: String, record: Value) {
    let result = off_loop(move || store.put(&key, &record)).await;
    if let Err(error) = result {
        eprintln!("[api_server] failed to persist response replay record: {error}");
    }
}

async fn durable_precheck(
    store: &Arc<SqliteResponseStore>,
    durable: &DurableKey,
) -> Result<Precheck, AdapterError> {
    let store = Arc::clone(store);
    let key = durable.key.clone();
    let binding = durable.binding.clone();
    let fingerprint = durable.fingerprint.clone();
    off_loop(move || {
        if !store.request_key_matches(&key, &binding)? {
            return Ok(Precheck::Conflict);
        }
        if let Some(record) = store.get(&key)? {
            if record.get("fingerprint").and_then(Value::as_str) != Some(fingerprint.as_str()) {
                return Ok(Precheck::Conflict);
            }
            if record.get("response").is_none_or(Value::is_null) {
                return Ok(Precheck::UnknownExecution);
            }
            return Ok(Precheck::Replay(record));
        }
        if store.request_settled(&key)? == Some(true) {
            return Ok(Precheck::Conflict);
        }
        Ok(Precheck::Proceed)
    })
    .await
}

fn record_headers(record: &Value) -> Vec<(HeaderName, HeaderValue)> {
    let mut headers = Vec::new();
    if let Some(map) = record.get("headers").and_then(Value::as_object) {
        for (name, value) in map {
            let Some(value) = value.as_str() else {
                continue;
            };
            let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) else {
                continue;
            };
            headers.push((name, value));
        }
    }
    headers
}

fn apply_stored_headers(mut response: Response, record: &Value) -> Response {
    for (name, value) in record_headers(record) {
        response.headers_mut().insert(name, value);
    }
    response
}

fn replay_sse(record: &Value) -> Response {
    let frames: Vec<Result<Event, Infallible>> = if let Some(events) = record
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| !events.is_empty())
    {
        events
            .iter()
            .filter_map(|wrapper| {
                let event = wrapper.get("event").and_then(Value::as_str)?;
                let data = wrapper.get("data")?;
                Some(Ok(Event::default().event(event).data(data.to_string())))
            })
            .collect()
    } else if let Some(response) = record.get("response") {
        let mut created = Map::new();
        for key in ["id", "object", "created_at", "model"] {
            if let Some(value) = response.get(key) {
                created.insert(key.to_owned(), value.clone());
            }
        }
        created.insert("status".to_owned(), json!("in_progress"));
        created.insert("output".to_owned(), json!([]));
        let created_event = json!({
            "type": "response.created",
            "response": Value::Object(created),
            "sequence_number": 0,
        });
        let status = response
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let terminal_event = json!({
            "type": format!("response.{status}"),
            "response": response,
            "sequence_number": 1,
        });
        vec![
            Ok(Event::default()
                .event("response.created")
                .data(created_event.to_string())),
            Ok(Event::default()
                .event(format!("response.{status}"))
                .data(terminal_event.to_string())),
        ]
    } else {
        Vec::new()
    };
    Sse::new(stream::iter(frames))
        .keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE))
        .into_response()
}

fn replay_response(record: &Value, stream_requested: bool) -> Response {
    let response = if stream_requested {
        replay_sse(record)
    } else {
        Json(record.get("response").cloned().unwrap_or(Value::Null)).into_response()
    };
    apply_stored_headers(response, record)
}

async fn prepare_context(
    state: &GatewayState,
    body: &Value,
    deterministic_session: Option<SessionId>,
) -> Result<ResponseContext, Response> {
    let input = parse_responses_input(body.get("input").unwrap_or(&Value::Null))?;
    let mut history = parse_conversation_history(body)?;
    let conversation = body
        .get("conversation")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let previous_response_id = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if conversation.is_some() && previous_response_id.is_some() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "Cannot use both 'conversation' and 'previous_response_id'",
            None,
        ));
    }
    let mut instructions = body
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut stored_session_id: Option<SessionId> = None;
    let previous = if history.is_empty() {
        match (&conversation, &previous_response_id) {
            (Some(name), _) => store_get_conversation(&state.responses, name.clone())
                .await
                .map_err(store_failure)?,
            (None, Some(previous)) => Some(previous.clone()),
            _ => None,
        }
    } else {
        None
    };
    if history.is_empty()
        && let Some(previous) = previous
    {
        let stored = store_get_response(&state.responses, previous.clone())
            .await
            .map_err(store_failure)?
            .ok_or_else(|| {
                error_response(
                    StatusCode::NOT_FOUND,
                    &format!("Previous response not found: {previous}"),
                    None,
                )
            })?;
        if let Some(stored_history) = stored.get("conversation_history").and_then(Value::as_array) {
            history = stored_history.clone();
        }
        if instructions.is_none() {
            instructions = stored
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if let Some(session_id) = stored.get("session_id").and_then(Value::as_str) {
            stored_session_id =
                Some(validate_session_id(session_id.trim()).map_err(|message| {
                    error_response(StatusCode::BAD_REQUEST, message, Some("invalid_session_id"))
                })?);
        }
    }
    let user_message = match input.split_last() {
        Some((last, earlier)) => {
            let mut earlier_json: Vec<Value> = earlier
                .iter()
                .map(|(role, content)| json!({"role": role, "content": content}))
                .collect();
            history.append(&mut earlier_json);
            last.1.clone()
        }
        None => String::new(),
    };
    if user_message.trim().is_empty() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "No user message found in input",
            None,
        ));
    }
    if body.get("truncation").and_then(Value::as_str) == Some("auto")
        && history.len() > AUTO_TRUNCATION_HISTORY_LIMIT
    {
        history = history.split_off(history.len() - AUTO_TRUNCATION_HISTORY_LIMIT);
    }
    let history_messages = history_json_to_messages(&history)?;
    let session_id = stored_session_id
        .or(deterministic_session)
        .unwrap_or_else(|| {
            uuid::Uuid::new_v4()
                .to_string()
                .parse()
                .expect("generated session IDs are valid")
        });
    Ok(ResponseContext {
        session_id,
        instructions,
        prior_history: history,
        history_messages,
        user_message,
        conversation,
    })
}

fn full_history(prior: &[Value], messages: &[Message], before_len: usize) -> Vec<Value> {
    if before_len > 0 && messages.len() >= before_len {
        messages.iter().map(message_to_json).collect()
    } else {
        let mut history = prior.to_vec();
        history.extend(messages.iter().skip(before_len).map(message_to_json));
        history
    }
}

fn output_items_from_rows(
    rows: &[Message],
    final_text: &str,
    response_id: &str,
    identify: bool,
    include_reasoning: bool,
) -> Vec<Value> {
    let mut items = Vec::new();
    for message in rows {
        match message {
            Message::AssistantToolCalls {
                calls, reasoning, ..
            } => {
                if include_reasoning {
                    let text = hermes_contracts::reasoning::reasoning_text(reasoning);
                    if !text.trim().is_empty() {
                        items.push(reasoning_item(&text));
                    }
                }
                for call in calls {
                    items.push(json!({
                        "id": format!("fc_{}", &uuid_hex()[..24]),
                        "type": "function_call",
                        "status": "completed",
                        "name": call.name,
                        "arguments": call.arguments.to_string(),
                        "call_id": call.id,
                    }));
                }
            }
            Message::Assistant { reasoning, .. } => {
                if include_reasoning {
                    let text = hermes_contracts::reasoning::reasoning_text(reasoning);
                    if !text.trim().is_empty() {
                        items.push(reasoning_item(&text));
                    }
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                items.push(json!({
                    "id": format!("fco_{}", &uuid_hex()[..24]),
                    "type": "function_call_output",
                    "status": "completed",
                    "call_id": tool_call_id,
                    "output": content,
                }));
            }
            Message::User { .. } => {}
        }
    }
    items.push(message_item(final_text));
    if identify {
        identify_output(items, response_id)
    } else {
        items
    }
}

fn headers_json(session_id: &str, session_key: Option<&str>) -> Value {
    let mut headers = Map::new();
    headers.insert(
        "X-Hermes-Session-Id".to_owned(),
        Value::String(session_id.to_owned()),
    );
    if let Some(key) = session_key {
        headers.insert(
            "X-Hermes-Session-Key".to_owned(),
            Value::String(key.to_owned()),
        );
    }
    Value::Object(headers)
}

fn attach_session_headers(response: &mut Response, session_id: &str, session_key: Option<&str>) {
    if let Ok(value) = HeaderValue::from_str(session_id) {
        response.headers_mut().insert("X-Hermes-Session-Id", value);
    }
    if let Some(key) = session_key
        && let Ok(value) = HeaderValue::from_str(key)
    {
        response.headers_mut().insert("X-Hermes-Session-Key", value);
    }
}

#[allow(clippy::too_many_arguments)]
fn response_envelope(
    response_id: &str,
    model: &str,
    created_at: u64,
    status: &str,
    output: Vec<Value>,
    usage: TokenUsage,
    error: Option<&str>,
    durable: bool,
) -> Value {
    let mut response = json!({
        "id": response_id,
        "object": "response",
        "status": status,
        "created_at": created_at,
        "model": model,
        "output": output,
        "usage": responses_usage_payload(usage),
    });
    if let Some(message) = error {
        response["error"] = if durable {
            json!({"code": "agent_error", "message": redact(message)})
        } else {
            json!({"message": redact(message), "type": "server_error"})
        };
    }
    response
}

fn snapshot_value(
    response: &Value,
    conversation_history: Vec<Value>,
    instructions: &Option<String>,
    session_id: &str,
) -> Value {
    json!({
        "response": response,
        "conversation_history": conversation_history,
        "instructions": instructions,
        "session_id": session_id,
    })
}

async fn run_prepared(
    prepared: &mut PreparedGatewayTurn,
    content: String,
) -> (Result<CommittedTurn, TurnError>, TokenUsage, Vec<Message>) {
    let (sender, mut receiver) = mpsc::channel(16);
    let content = prepared.input_text(&content);
    let policy = super::gateway_reliability_policy(&prepared.profile_root);
    let turn = run_turn_with_policy(
        &mut prepared.session,
        &mut prepared.model,
        &prepared.tools,
        TurnInput::New(content),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: prepared.max_model_calls,
            timeout: TURN_TIMEOUT,
            compaction: Some(prepared.compaction.clone()),
            max_input_tokens: None,
        },
        policy,
    );
    let drain = async {
        let mut usage = TokenUsage::default();
        while let Some(event) = receiver.recv().await {
            if let TurnEvent::Usage { counts } = event {
                usage = merge_usage(usage, counts);
            }
        }
        usage
    };
    let (outcome, usage) = tokio::join!(turn, drain);
    let messages = prepared.session.inner.load().await.unwrap_or_default();
    if outcome.is_ok() {
        prepared.review_after_turn().await;
    }
    (outcome, usage, messages)
}

/// `POST /v1/responses`.
pub(super) async fn create(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Some(response) = super::drain_refusal(&state.profile_root) {
        return response;
    }
    let session_key = match session_key_header(&headers) {
        Ok(key) => key,
        Err(message) => {
            return api_error(StatusCode::BAD_REQUEST, message, "invalid_request_error");
        }
    };
    let Some(slot) = state.runs.begin_turn() else {
        return super::runs::limited(state.runs.limit());
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return invalid_request("Invalid JSON in request body");
    };
    if body.get("input").is_none() {
        return error_response(StatusCode::BAD_REQUEST, "Missing 'input' field", None);
    }
    let conversation_requested = body
        .get("conversation")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    let previous_requested = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    if conversation_requested && previous_requested {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Cannot use both 'conversation' and 'previous_response_id'",
            None,
        );
    }
    let persist_snapshot = coerce_request_bool_default(body.get("store"), true);
    let stream_requested = coerce_request_bool_default(body.get("stream"), false);
    let session_key_text = session_key
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let durable = idempotency_key_header(&headers).map(|raw_key| {
        let fingerprint = responses_fingerprint(&body);
        let binding = binding_fingerprint(&fingerprint, session_key_text.as_deref());
        DurableKey {
            key: format!("idem:{}:{raw_key}", state.idempotency_scope),
            raw_key,
            fingerprint,
            binding,
        }
    });
    let _idem_guard = match &durable {
        Some(durable) => Some(state.response_locks.acquire(&durable.key).await),
        None => None,
    };
    if let Some(durable) = &durable {
        match durable_precheck(&state.responses, durable).await {
            Ok(Precheck::Replay(record)) => {
                return replay_response(&record, stream_requested);
            }
            Ok(Precheck::Conflict) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "admission_conflict",
                    Some("admission_conflict"),
                );
            }
            Ok(Precheck::UnknownExecution) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "unknown_execution",
                    Some("unknown_execution"),
                );
            }
            Ok(Precheck::Proceed) => {}
            Err(error) => return store_failure(error),
        }
    }
    let deterministic_session = durable
        .as_ref()
        .filter(|_| session_key_text.is_none())
        .and_then(|durable| {
            let digest = Sha256::digest(
                format!("{}\0{}", state.idempotency_scope, durable.raw_key).as_bytes(),
            );
            format!("response-{}", hex(&digest)).parse().ok()
        });
    let mut context = match prepare_context(&state, &body, deterministic_session).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let requested_model = body
        .get("model")
        .cloned()
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| json!(state.model_name.as_ref()));
    let mut model = requested_model
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(state.model_name.as_ref())
        .to_owned();
    if let Some(durable) = &durable {
        let store = Arc::clone(&state.responses);
        let key = durable.key.clone();
        let binding = durable.binding.clone();
        let requested = requested_model.clone();
        let bound =
            off_loop(move || store.bind_request_key(&key, &binding, Some(&requested))).await;
        match bound {
            Ok(true) => {}
            Ok(false) => {
                return error_response(
                    StatusCode::CONFLICT,
                    "admission_conflict",
                    Some("admission_conflict"),
                );
            }
            Err(error) => return store_failure(error),
        }
        let store = Arc::clone(&state.responses);
        let key = durable.key.clone();
        let fallback = requested_model.clone();
        match off_loop(move || store.request_model(&key, fallback)).await {
            Ok(value) => {
                if let Some(text) = value.as_str().filter(|text| !text.trim().is_empty()) {
                    model = text.to_owned();
                }
            }
            Err(error) => return store_failure(error),
        }
    }
    let (response_id, created_at) = if let Some(durable) = &durable {
        let store = Arc::clone(&state.responses);
        let key = durable.key.clone();
        let created_at = off_loop(move || store.request_created_at(&key))
            .await
            .ok()
            .flatten()
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or_else(now_secs);
        (durable_response_id(&durable.key), created_at)
    } else {
        (format!("resp_{}", &uuid_hex()[..28]), now_secs())
    };
    let turn = ChatTurn {
        system_prompt: context.instructions.clone(),
        history: std::mem::take(&mut context.history_messages),
        user_message: context.user_message.clone(),
        first_user: context.user_message.clone(),
    };
    if stream_requested {
        let (events, approval_events) = mpsc::unbounded_channel();
        let stream = StreamSetup {
            registry: Arc::clone(&state.approvals),
            clarify: Arc::clone(&state.clarify),
            run_id: response_id.clone(),
            events,
        };
        return match prepare_gateway_turn_with_surfaces(
            &state.profile_root,
            &state.processes,
            &state.reviews,
            state.memory_turn_context(),
            RequestedSession::Named(context.session_id.clone()),
            Some(stream),
            &turn,
            API_SERVER_PLATFORM,
            None,
            TurnSurfaces {
                subagents: Some(Arc::clone(&state.subagents)),
                ..TurnSurfaces::default()
            },
        )
        .await
        {
            Ok(prepared) => {
                state
                    .approvals
                    .register(&response_id, &state.idempotency_scope);
                let guard = RunGuard {
                    registry: Arc::clone(&state.approvals),
                    run_id: response_id.clone(),
                };
                let before_len = prepared
                    .session
                    .inner
                    .load()
                    .await
                    .map(|messages| messages.len())
                    .unwrap_or(0);
                if persist_snapshot {
                    let mut in_progress = response_envelope(
                        &response_id,
                        &model,
                        created_at,
                        "in_progress",
                        Vec::new(),
                        TokenUsage::default(),
                        None,
                        durable.is_some(),
                    );
                    in_progress["output"] = json!([]);
                    let mut history = context.prior_history.clone();
                    history.push(json!({
                        "role": "user",
                        "content": context.user_message,
                    }));
                    let snapshot = snapshot_value(
                        &in_progress,
                        history,
                        &context.instructions,
                        &context.session_id.to_string(),
                    );
                    save_snapshot(
                        Arc::clone(&state.responses),
                        response_id.clone(),
                        snapshot,
                        context.conversation.clone(),
                    )
                    .await;
                }
                stream_responses(
                    state,
                    prepared,
                    context,
                    response_id,
                    model,
                    created_at,
                    persist_snapshot,
                    durable,
                    _idem_guard,
                    approval_events,
                    guard,
                    slot,
                    before_len,
                    session_key_text,
                )
            }
            Err(error) => gateway_turn_error(&error),
        };
    }
    let mut prepared = match prepare_gateway_turn_with_surfaces(
        &state.profile_root,
        &state.processes,
        &state.reviews,
        state.memory_turn_context(),
        RequestedSession::Named(context.session_id.clone()),
        None,
        &turn,
        API_SERVER_PLATFORM,
        None,
        TurnSurfaces {
            subagents: Some(Arc::clone(&state.subagents)),
            ..TurnSurfaces::default()
        },
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => return gateway_turn_error(&error),
    };
    let _slot = slot;
    let before_len = prepared
        .session
        .inner
        .load()
        .await
        .map(|messages| messages.len())
        .unwrap_or(0);
    let (outcome, usage, messages) =
        run_prepared(&mut prepared, context.user_message.clone()).await;
    let committed = match outcome {
        Ok(committed) => committed,
        Err(_) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                "The configured model request failed",
                "model_error",
            );
        }
    };
    let effective_session_id = prepared.session_id.clone();
    let new_rows_start = before_len.min(messages.len());
    let new_rows = &messages[new_rows_start..];
    let output = output_items_from_rows(
        new_rows,
        &committed.response,
        &response_id,
        durable.is_some(),
        prepared.show_reasoning,
    );
    let response_data = response_envelope(
        &response_id,
        &model,
        created_at,
        "completed",
        output,
        usage,
        None,
        durable.is_some(),
    );
    let history = full_history(&context.prior_history, &messages, before_len);
    if persist_snapshot {
        let snapshot = snapshot_value(
            &response_data,
            history,
            &context.instructions,
            &effective_session_id,
        );
        save_snapshot(
            Arc::clone(&state.responses),
            response_id.clone(),
            snapshot,
            context.conversation.clone(),
        )
        .await;
    }
    if let Some(durable) = &durable {
        let record = json!({
            "fingerprint": durable.fingerprint,
            "response": response_data,
            "headers": headers_json(&effective_session_id, session_key_text.as_deref()),
        });
        store_replay(Arc::clone(&state.responses), durable.key.clone(), record).await;
    }
    let mut response = Json(response_data).into_response();
    attach_session_headers(
        &mut response,
        &effective_session_id,
        session_key_text.as_deref(),
    );
    echo_session_key(&mut response, session_key);
    response
}

/// `GET /v1/responses/{response_id}`.
pub(super) async fn get(
    State(state): State<GatewayState>,
    Path(response_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    match store_get_response(&state.responses, response_id.clone()).await {
        Ok(Some(stored)) => match stored.get("response") {
            Some(response) => Json(response.clone()).into_response(),
            None => error_response(
                StatusCode::NOT_FOUND,
                &format!("Response not found: {response_id}"),
                None,
            ),
        },
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            &format!("Response not found: {response_id}"),
            None,
        ),
        Err(error) => store_failure(error),
    }
}

/// `DELETE /v1/responses/{response_id}`.
pub(super) async fn delete(
    State(state): State<GatewayState>,
    Path(response_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let store = Arc::clone(&state.responses);
    let id = response_id.clone();
    match off_loop(move || store.delete(&id)).await {
        Ok(true) => Json(json!({
            "id": response_id,
            "object": "response",
            "deleted": true,
        }))
        .into_response(),
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            &format!("Response not found: {response_id}"),
            None,
        ),
        Err(error) => store_failure(error),
    }
}

struct ResponseTaskResult {
    committed: Result<CommittedTurn, TurnError>,
    messages: Vec<Message>,
}

#[derive(Clone)]
struct PendingCall {
    item_id: String,
    output_index: u64,
    name: String,
    arguments: String,
    call_id: String,
}

struct StreamFrame {
    event: String,
    data: Value,
}

impl StreamFrame {
    fn into_event(self) -> Event {
        Event::default()
            .event(self.event)
            .data(self.data.to_string())
    }
}

struct ResponseSse {
    receiver: mpsc::Receiver<TurnEvent>,
    task: GatewayStreamTask<ResponseTaskResult>,
    approval_events: mpsc::UnboundedReceiver<Value>,
    _run: RunGuard,
    _idem_guard: Option<OwnedMutexGuard<()>>,
    store: Arc<SqliteResponseStore>,
    response_id: String,
    model: String,
    created_at: u64,
    session_id: String,
    user_message: String,
    instructions: Option<String>,
    prior_history: Vec<Value>,
    before_len: usize,
    conversation: Option<String>,
    store_snapshot: bool,
    durable: Option<DurableKey>,
    session_key: Option<String>,
    calls: super::CallLog,
    results: super::ResultLog,
    usage: TokenUsage,
    pending_calls: HashMap<String, PendingCall>,
    output_items: Vec<(u64, Value)>,
    next_local_index: u64,
    item_counters: HashMap<(String, Option<String>, bool), usize>,
    message_item_id: String,
    message_output_index: Option<u64>,
    message_opened: bool,
    text_parts: String,
    reasoning_item_id: String,
    reasoning_output_index: Option<u64>,
    reasoning_opened: bool,
    reasoning_parts: String,
    show_reasoning: bool,
    call_counter: u64,
    sequence_number: u64,
    recorded_events: Vec<Value>,
    pending: VecDeque<StreamFrame>,
    created_sent: bool,
    finished: bool,
    terminal_persisted: bool,
    done: bool,
}

#[allow(clippy::too_many_arguments)]
fn stream_responses(
    state: GatewayState,
    mut prepared: PreparedGatewayTurn,
    context: ResponseContext,
    response_id: String,
    model: String,
    created_at: u64,
    store_snapshot: bool,
    durable: Option<DurableKey>,
    idem_guard: Option<OwnedMutexGuard<()>>,
    approval_events: mpsc::UnboundedReceiver<Value>,
    run: RunGuard,
    slot: super::runs::TurnSlot,
    before_len: usize,
    session_key: Option<String>,
) -> Response {
    let session_id = prepared.session_id.clone();
    let calls = Arc::clone(&prepared.tools.calls);
    let results = Arc::clone(&prepared.tools.results);
    let show_reasoning = prepared.show_reasoning;
    let (sender, receiver) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let policy = super::gateway_reliability_policy(&prepared.profile_root);
    let content = context.user_message.clone();
    let task = tokio::spawn(async move {
        let _slot = slot;
        let content = prepared.input_text(&content);
        let committed = run_turn_with_policy(
            &mut prepared.session,
            &mut prepared.model,
            &prepared.tools,
            TurnInput::New(content),
            sender,
            task_cancel,
            TurnLimits {
                max_model_calls: prepared.max_model_calls,
                timeout: TURN_TIMEOUT,
                compaction: Some(prepared.compaction.clone()),
                max_input_tokens: None,
            },
            policy,
        )
        .await;
        let messages = prepared.session.inner.load().await.unwrap_or_default();
        if committed.is_ok() {
            prepared.review_after_turn().await;
        }
        ResponseTaskResult {
            committed,
            messages,
        }
    });
    let message_item_id =
        next_item_id_for(&response_id, &mut HashMap::new(), "message", None, false);
    let reasoning_item_id =
        next_item_id_for(&response_id, &mut HashMap::new(), "reasoning", None, false);
    let state = ResponseSse {
        receiver,
        task: GatewayStreamTask {
            cancel,
            task: Some(task),
            cleanup_grace: Duration::from_secs(2),
        },
        approval_events,
        _run: run,
        _idem_guard: idem_guard,
        store: Arc::clone(&state.responses),
        response_id,
        model,
        created_at,
        session_id: session_id.clone(),
        user_message: context.user_message,
        instructions: context.instructions,
        prior_history: context.prior_history,
        before_len,
        conversation: context.conversation,
        store_snapshot,
        durable,
        session_key: session_key.clone(),
        calls,
        results,
        usage: TokenUsage::default(),
        pending_calls: HashMap::new(),
        output_items: Vec::new(),
        next_local_index: 0,
        item_counters: HashMap::new(),
        message_item_id,
        message_output_index: None,
        message_opened: false,
        text_parts: String::new(),
        reasoning_item_id,
        reasoning_output_index: None,
        reasoning_opened: false,
        reasoning_parts: String::new(),
        show_reasoning,
        call_counter: 0,
        sequence_number: 0,
        recorded_events: Vec::new(),
        pending: VecDeque::new(),
        created_sent: false,
        finished: false,
        terminal_persisted: false,
        done: false,
    };
    let body = stream::unfold(state, |mut state| async move {
        state
            .next_event()
            .await
            .map(|event| (Ok::<_, Infallible>(event), state))
    });
    let mut response = Sse::new(body)
        .keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE))
        .into_response();
    attach_session_headers(&mut response, &session_id, session_key.as_deref());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

impl ResponseSse {
    fn emit_frame(&mut self, event_type: &str, data: Value) {
        if self.durable.is_some() {
            self.recorded_events.push(json!({
                "event": event_type,
                "data": data,
            }));
        }
        self.pending.push_back(StreamFrame {
            event: event_type.to_owned(),
            data,
        });
    }

    fn emit(&mut self, event_type: &str, mut data: Value) {
        if data.get("sequence_number").is_none() {
            data["sequence_number"] = json!(self.sequence_number);
            self.sequence_number += 1;
        }
        self.emit_frame(event_type, data);
    }

    async fn allocate_index(&mut self, item_id: &str) -> u64 {
        if let Some(durable) = &self.durable {
            let store = Arc::clone(&self.store);
            let key = durable.key.clone();
            let id = item_id.to_owned();
            if let Ok(Ok(index)) =
                tokio::task::spawn_blocking(move || store.output_index(&key, &id)).await
                && let Ok(index) = u64::try_from(index)
            {
                self.next_local_index = self.next_local_index.max(index + 1);
                return index;
            }
        }
        let index = self.next_local_index;
        self.next_local_index += 1;
        index
    }

    fn next_item_id(&mut self, kind: &str, call_id: Option<&str>) -> String {
        next_item_id_for(
            &self.response_id,
            &mut self.item_counters,
            kind,
            call_id,
            false,
        )
    }

    fn insert_item(&mut self, index: u64, item: Value) {
        self.output_items.push((index, item));
    }

    fn sorted_output(&self) -> Vec<Value> {
        let mut items = self.output_items.clone();
        items.sort_by_key(|(index, _)| *index);
        items.into_iter().map(|(_, item)| item).collect()
    }

    async fn on_reasoning(&mut self, delta: String) {
        if !self.reasoning_opened {
            self.reasoning_opened = true;
            let item_id = self.reasoning_item_id.clone();
            let index = self.allocate_index(&item_id).await;
            self.reasoning_output_index = Some(index);
            let item = json!({
                "id": item_id,
                "type": "reasoning",
                "status": "in_progress",
                "summary": [],
            });
            self.insert_item(index, item.clone());
            self.emit(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": index,
                    "item": item,
                }),
            );
            self.emit(
                "response.reasoning_summary_part.added",
                json!({
                    "type": "response.reasoning_summary_part.added",
                    "item_id": item_id,
                    "output_index": index,
                    "summary_index": 0,
                    "part": {"type": "summary_text", "text": ""},
                }),
            );
        }
        self.reasoning_parts.push_str(&delta);
        let item_id = self.reasoning_item_id.clone();
        let index = self.reasoning_output_index.unwrap_or(0);
        self.emit(
            "response.reasoning_summary_text.delta",
            json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": item_id,
                "output_index": index,
                "summary_index": 0,
                "delta": delta,
            }),
        );
    }

    async fn close_reasoning_item(&mut self) {
        if !self.reasoning_opened {
            return;
        }
        self.reasoning_opened = false;
        let index = self.reasoning_output_index.take().unwrap_or(0);
        let text = std::mem::take(&mut self.reasoning_parts);
        let item_id = self.reasoning_item_id.clone();
        let item = json!({
            "id": item_id,
            "type": "reasoning",
            "status": "completed",
            "summary": [{"type": "summary_text", "text": text}],
        });
        if let Some((_, slot)) = self
            .output_items
            .iter_mut()
            .find(|(slot, _)| *slot == index)
        {
            *slot = item.clone();
        }
        let base = json!({
            "item_id": item_id,
            "output_index": index,
            "summary_index": 0,
        });
        self.emit(
            "response.reasoning_summary_text.done",
            json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": base["item_id"],
                "output_index": base["output_index"],
                "summary_index": base["summary_index"],
                "text": text,
            }),
        );
        self.emit(
            "response.reasoning_summary_part.done",
            json!({
                "type": "response.reasoning_summary_part.done",
                "item_id": base["item_id"],
                "output_index": base["output_index"],
                "summary_index": base["summary_index"],
                "part": {"type": "summary_text", "text": text},
            }),
        );
        self.emit(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item,
            }),
        );
    }

    async fn on_text(&mut self, delta: String) {
        self.close_reasoning_item().await;
        self.text_parts.push_str(&delta);
        if !self.message_opened {
            self.message_opened = true;
            let item_id = self.message_item_id.clone();
            let index = self.allocate_index(&item_id).await;
            self.message_output_index = Some(index);
            let item = json!({
                "id": item_id,
                "type": "message",
                "status": "in_progress",
                "role": "assistant",
                "content": [],
            });
            self.insert_item(index, item.clone());
            self.emit(
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": index,
                    "item": item,
                }),
            );
        }
        let index = self.message_output_index.unwrap_or(0);
        let item_id = self.message_item_id.clone();
        self.emit(
            "response.output_text.delta",
            json!({
                "type": "response.output_text.delta",
                "item_id": item_id,
                "output_index": index,
                "content_index": 0,
                "delta": delta,
                "logprobs": [],
            }),
        );
    }

    async fn on_tool_started(&mut self, id: String, name: String) {
        if name.starts_with('_') {
            return;
        }
        self.close_reasoning_item().await;
        self.call_counter += 1;
        let call = self
            .calls
            .lock()
            .ok()
            .and_then(|calls| calls.get(&id).cloned());
        let arguments = call.map(|call| call.arguments).unwrap_or_else(|| json!({}));
        let arguments = if let Some(text) = arguments.as_str() {
            text.to_owned()
        } else {
            arguments.to_string()
        };
        let call_id = if id.is_empty() {
            format!(
                "call_{}_{}",
                self.response_id
                    .strip_prefix("resp_")
                    .unwrap_or(&self.response_id),
                self.call_counter
            )
        } else {
            id
        };
        let item_id = self.next_item_id("function_call", Some(&call_id));
        let index = self.allocate_index(&item_id).await;
        let item = json!({
            "id": item_id,
            "type": "function_call",
            "status": "in_progress",
            "name": name,
            "call_id": call_id,
            "arguments": arguments,
        });
        self.insert_item(index, item.clone());
        self.pending_calls.insert(
            call_id.clone(),
            PendingCall {
                item_id,
                output_index: index,
                name,
                arguments,
                call_id,
            },
        );
        self.emit(
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": item,
            }),
        );
    }

    async fn on_tool_finished(&mut self, id: String) {
        let Some(pending) = self.pending_calls.remove(&id) else {
            return;
        };
        let done_item = json!({
            "id": pending.item_id,
            "type": "function_call",
            "status": "completed",
            "name": pending.name,
            "call_id": pending.call_id,
            "arguments": pending.arguments,
        });
        if let Some((_, item)) = self
            .output_items
            .iter_mut()
            .find(|(index, _)| *index == pending.output_index)
        {
            *item = done_item.clone();
        }
        self.emit(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": pending.output_index,
                "item": done_item,
            }),
        );
        let result = self
            .results
            .lock()
            .ok()
            .and_then(|mut results| results.remove(&id))
            .unwrap_or_default();
        let output_parts = vec![json!({"type": "input_text", "text": result})];
        let fco_id = self.next_item_id("function_call_output", Some(&pending.call_id));
        let index = self.allocate_index(&fco_id).await;
        let output_item = json!({
            "id": fco_id,
            "type": "function_call_output",
            "call_id": pending.call_id,
            "output": output_parts,
            "status": "completed",
        });
        self.insert_item(index, output_item.clone());
        for event in ["response.output_item.added", "response.output_item.done"] {
            self.emit(
                event,
                json!({
                    "type": event,
                    "output_index": index,
                    "item": output_item,
                }),
            );
        }
    }

    async fn close_message(&mut self, final_text: &str) {
        let content = vec![json!({"type": "output_text", "text": final_text})];
        if let Some(index) = self.message_output_index {
            if let Some((_, item)) = self
                .output_items
                .iter_mut()
                .find(|(slot, _)| *slot == index)
            {
                item["status"] = json!("completed");
                item["content"] = json!(content);
            }
            let item_id = self.message_item_id.clone();
            self.emit(
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "item_id": item_id,
                    "output_index": index,
                    "content_index": 0,
                    "text": final_text,
                    "logprobs": [],
                }),
            );
            let item = json!({
                "id": item_id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": content,
            });
            self.emit(
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": index,
                    "item": item,
                }),
            );
            return;
        }
        let item_id = self.message_item_id.clone();
        let index = self.allocate_index(&item_id).await;
        let item = json!({
            "id": item_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": content,
        });
        self.insert_item(index, item);
    }

    async fn finalize(&mut self) {
        let task_result = if let Some(task) = self.task.task.as_mut() {
            let result = task.await;
            self.task.task.take();
            Some(result)
        } else {
            None
        };
        let (success, final_text, error_message, messages) = match task_result {
            Some(Ok(ResponseTaskResult {
                committed: Ok(turn),
                messages,
            })) => (true, turn.response, None, messages),
            Some(Ok(ResponseTaskResult {
                committed: Err(error),
                messages,
            })) => (false, String::new(), Some(error.to_string()), messages),
            _ => (
                false,
                String::new(),
                Some("The configured model request failed".to_owned()),
                Vec::new(),
            ),
        };
        let display_text = if success {
            final_text.clone()
        } else if !self.text_parts.is_empty() {
            self.text_parts.clone()
        } else {
            redact(
                error_message
                    .as_deref()
                    .unwrap_or("The configured model request failed"),
            )
        };
        self.close_reasoning_item().await;
        if success && !self.message_opened && !display_text.is_empty() {
            self.on_text(display_text.clone()).await;
        }
        self.close_message(&display_text).await;
        let output = self.sorted_output();
        let status = if success { "completed" } else { "failed" };
        let response_data = response_envelope(
            &self.response_id,
            &self.model,
            self.created_at,
            status,
            output,
            self.usage,
            if success {
                None
            } else {
                error_message.as_deref()
            },
            self.durable.is_some(),
        );
        let history = full_history(&self.prior_history, &messages, self.before_len);
        if self.store_snapshot {
            let snapshot = snapshot_value(
                &response_data,
                history,
                &self.instructions,
                &self.session_id,
            );
            save_snapshot(
                Arc::clone(&self.store),
                self.response_id.clone(),
                snapshot,
                self.conversation.clone(),
            )
            .await;
        }
        self.terminal_persisted = true;
        let terminal_event = format!("response.{status}");
        self.emit(
            &terminal_event,
            json!({
                "type": terminal_event,
                "response": response_data,
            }),
        );
        if let Some(durable) = &self.durable {
            let record = json!({
                "fingerprint": durable.fingerprint,
                "response": response_data,
                "headers": headers_json(&self.session_id, self.session_key.as_deref()),
                "events": self.recorded_events,
            });
            store_replay(Arc::clone(&self.store), durable.key.clone(), record).await;
        }
        self.finished = true;
    }

    async fn next_event(&mut self) -> Option<Event> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(frame.into_event());
            }
            if self.done {
                return None;
            }
            if !self.created_sent {
                self.created_sent = true;
                let env = json!({
                    "id": self.response_id,
                    "object": "response",
                    "status": "in_progress",
                    "created_at": self.created_at,
                    "model": self.model,
                    "output": [],
                });
                self.emit(
                    "response.created",
                    json!({"type": "response.created", "response": env}),
                );
                continue;
            }
            if self.finished {
                self.done = true;
                return None;
            }
            enum Step {
                Event(Option<TurnEvent>),
                Approval(Value),
            }
            let step = tokio::select! {
                event = self.receiver.recv() => Step::Event(event),
                Some(payload) = self.approval_events.recv() => Step::Approval(payload),
            };
            match step {
                Step::Approval(payload) => {
                    let name = payload
                        .get("event")
                        .and_then(Value::as_str)
                        .unwrap_or("approval.request")
                        .to_owned();
                    self.emit_frame(&name, payload);
                }
                Step::Event(Some(TurnEvent::Text { delta })) if !delta.is_empty() => {
                    self.on_text(delta).await;
                }
                Step::Event(Some(TurnEvent::Reasoning { delta }))
                    if !delta.is_empty() && self.show_reasoning =>
                {
                    self.on_reasoning(delta).await;
                }
                Step::Event(Some(TurnEvent::Usage { counts })) => {
                    self.usage = merge_usage(self.usage, counts);
                }
                Step::Event(Some(TurnEvent::ToolStarted { id, name })) => {
                    self.on_tool_started(id, name).await;
                }
                Step::Event(Some(TurnEvent::ToolFinished { id }))
                | Step::Event(Some(TurnEvent::ToolBlocked { id })) => {
                    self.on_tool_finished(id).await;
                }
                Step::Event(Some(_)) => {}
                Step::Event(None) => {
                    self.finalize().await;
                }
            }
        }
    }
}

impl Drop for ResponseSse {
    fn drop(&mut self) {
        if self.terminal_persisted || !self.store_snapshot {
            return;
        }
        let text = self.text_parts.clone();
        let mut output = self.sorted_output();
        if let Some(item) = output
            .iter_mut()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        {
            item["status"] = json!("completed");
            item["content"] = json!([{"type": "output_text", "text": text}]);
        } else if !text.is_empty() {
            output.push(message_item(&text));
        }
        let response = response_envelope(
            &self.response_id,
            &self.model,
            self.created_at,
            "incomplete",
            output,
            self.usage,
            None,
            self.durable.is_some(),
        );
        let mut history = self.prior_history.clone();
        history.push(json!({"role": "user", "content": self.user_message}));
        if !text.is_empty() {
            history.push(json!({"role": "assistant", "content": text}));
        }
        let snapshot = snapshot_value(&response, history, &self.instructions, &self.session_id);
        let store = Arc::clone(&self.store);
        let response_id = self.response_id.clone();
        let conversation = self.conversation.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                save_snapshot(store, response_id, snapshot, conversation).await;
            });
        }
    }
}
