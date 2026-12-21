//! JSON-RPC dispatcher and core session/chat methods.
//!
//! The wire surface mirrors the pinned `tui_gateway` subset needed by a terminal
//! client: handshake/liveness, session create/list/resume/close/delete/status,
//! prompt submission with streamed events, stop/steer, and event replay. Methods
//! outside this bounded core answer upstream's `-32601` unknown-method error.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_runtime::{Session, SteerQueue};
use hermes_sqlite::{
    SessionFilters, SessionNotFound, SessionTargetLookup, SqliteSession, list_sessions,
    lookup_session_target,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backend::{ProfileBackend, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use crate::protocol::{
    INVALID_CWD, METHOD_NOT_FOUND, RpcError, RpcRequest, SESSION_ACTIVE, SESSION_BUSY,
    SESSION_DELETE_FAILED, SESSION_ID_REQUIRED, SESSION_LIST_FAILED, SESSION_NOT_FOUND,
    SESSION_NOT_LIVE, SESSION_OPERATION_FAILED, TEXT_REQUIRED, UNKNOWN_PARAMS_KEY, error_response,
    event_frame, normalize_request, success_response, unknown_method_message,
    validate_unknown_params,
};
use crate::replay::ReplayBuffer;
use crate::transport::Peer;

const IDEMPOTENCY_TTL: f64 = 600.0;
const DESKTOP_BACKEND_CONTRACT: u32 = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_i64().is_some_and(|value| value != 0),
        Value::String(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
        Value::Null => false,
    }
}

fn param_flag(params: &Map<String, Value>, key: &str) -> bool {
    params.get(key).is_some_and(truthy)
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn default_cwd() -> String {
    std::env::var("TERMINAL_CWD")
        .ok()
        .map(|cwd| cwd.trim().to_owned())
        .filter(|cwd| !cwd.is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "/".to_owned())
}

fn resolve_cwd(raw: &str) -> Result<String, RpcError> {
    let path = Path::new(raw);
    match std::fs::canonicalize(path) {
        Ok(resolved) if resolved.is_dir() => Ok(resolved.to_string_lossy().into_owned()),
        _ => Err(RpcError::new(
            INVALID_CWD,
            format!("working directory does not exist: {raw}"),
        )),
    }
}

#[derive(Clone)]
struct LiveState {
    cwd: String,
    source: String,
    title: Option<String>,
    created_at: f64,
    last_active: f64,
    running: bool,
    turn_started_at: Option<f64>,
    cancel: Option<CancellationToken>,
    steer: Option<SteerQueue>,
    model: Option<String>,
    provider: Option<String>,
    messages: Vec<Message>,
    subscribers: HashSet<u64>,
}

struct LiveSession {
    id: String,
    state: Mutex<LiveState>,
}

struct Inner {
    profile_root: PathBuf,
    runner: Arc<dyn TurnRunner>,
    replay: ReplayBuffer,
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    idempotency: Mutex<HashMap<String, (String, f64)>>,
    peers: Mutex<HashMap<u64, Peer>>,
    next_peer_id: AtomicU64,
}

#[derive(Clone)]
pub struct RpcServer {
    inner: Arc<Inner>,
}

pub(crate) struct DispatchOutcome {
    pub(crate) response: Option<Value>,
    pub(crate) action: Option<BoxFuture<'static, ()>>,
}

impl DispatchOutcome {
    fn response(response: Value) -> Self {
        Self {
            response: Some(response),
            action: None,
        }
    }

    fn silent() -> Self {
        Self {
            response: None,
            action: None,
        }
    }
}

impl RpcServer {
    pub fn new(profile_root: PathBuf, runner: Arc<dyn TurnRunner>) -> Self {
        Self {
            inner: Arc::new(Inner {
                profile_root,
                runner,
                replay: ReplayBuffer::default(),
                sessions: Mutex::new(HashMap::new()),
                idempotency: Mutex::new(HashMap::new()),
                peers: Mutex::new(HashMap::new()),
                next_peer_id: AtomicU64::new(1),
            }),
        }
    }

    pub fn with_profile_backend(profile_root: PathBuf) -> Self {
        let runner = Arc::new(ProfileBackend::new(profile_root.clone()));
        Self::new(profile_root, runner)
    }

    pub fn with_fixture(profile_root: PathBuf, fixture: PathBuf) -> Self {
        let runner = Arc::new(ProfileBackend::new(profile_root.clone()).with_fixture(fixture));
        Self::new(profile_root, runner)
    }

    pub fn profile_root(&self) -> &Path {
        &self.inner.profile_root
    }

    pub fn replay_epoch(&self) -> &str {
        self.inner.replay.epoch()
    }

    /// First event frame sent on every connection, matching upstream
    /// `gateway.ready` (WebSocket adds `heartbeat`).
    pub fn ready_frame(&self, websocket: bool) -> Value {
        let mut payload = Map::new();
        payload.insert("skin".to_owned(), json!({}));
        payload.insert("change_events".to_owned(), json!(false));
        payload.insert("replay_epoch".to_owned(), json!(self.replay_epoch()));
        if websocket {
            payload.insert("heartbeat".to_owned(), json!(true));
        }
        event_frame("gateway.ready", None, Some(Value::Object(payload)))
    }

    pub(crate) fn open_peer(&self, capacity: usize) -> (Peer, mpsc::Receiver<Value>) {
        let id = self.inner.next_peer_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(capacity);
        let peer = Peer::new(id, tx);
        lock(&self.inner.peers).insert(id, peer.clone());
        (peer, rx)
    }

    pub(crate) fn close_peer(&self, id: u64) {
        if let Some(peer) = lock(&self.inner.peers).remove(&id) {
            peer.closed.cancel();
        }
        let sessions = lock(&self.inner.sessions);
        for session in sessions.values() {
            lock(&session.state).subscribers.remove(&id);
        }
    }

    /// Dispatch one frame without a connection, returning the response frame
    /// (or `None` for notifications). Streaming actions are spawned.
    pub async fn dispatch(&self, frame: Value) -> Option<Value> {
        let outcome = self.dispatch_outcome(frame, None).await;
        if let Some(action) = outcome.action {
            tokio::spawn(action);
        }
        outcome.response
    }

    pub(crate) async fn dispatch_for_peer(&self, frame: Value, peer: &Peer) -> DispatchOutcome {
        self.dispatch_outcome(frame, Some(peer)).await
    }

    async fn dispatch_outcome(&self, frame: Value, peer: Option<&Peer>) -> DispatchOutcome {
        let request = match normalize_request(&frame) {
            Ok(request) => request,
            Err(response) => return DispatchOutcome::response(response),
        };
        let Some(allowed) = allowed_keys(&request.method) else {
            if request.notification {
                return DispatchOutcome::silent();
            }
            return DispatchOutcome::response(error_response(
                request.id,
                &RpcError::new(METHOD_NOT_FOUND, unknown_method_message(&request.method)),
            ));
        };
        if let Err(error) = validate_unknown_params(&request.method, &request.params, allowed) {
            if request.notification {
                return DispatchOutcome::silent();
            }
            return DispatchOutcome::response(error_response(request.id, &error));
        }
        let (result, action) = match self.handle_method(&request, peer).await {
            Ok(output) => output,
            Err(error) => {
                let response = if request.notification {
                    None
                } else {
                    Some(error_response(request.id, &error))
                };
                return DispatchOutcome {
                    response,
                    action: None,
                };
            }
        };
        let response = if request.notification {
            None
        } else {
            Some(success_response(request.id, result))
        };
        DispatchOutcome { response, action }
    }

    async fn handle_method(
        &self,
        request: &RpcRequest,
        peer: Option<&Peer>,
    ) -> Result<(Value, Option<BoxFuture<'static, ()>>), RpcError> {
        let params = &request.params;
        let result = match request.method.as_str() {
            "ping" => json!({ "pong": true }),
            "gateway.ping" => json!({ "ok": true }),
            "gateway.capabilities" => json!({ "per_session_exclusive_submit": true }),
            "client.capabilities" => self.client_capabilities(params)?,
            "session.create" => self.session_create(params, peer).await?,
            "session.list" => self.session_list(params).await?,
            "session.resume" => self.session_resume(params, peer).await?,
            "session.status" => self.session_status(params).await?,
            "session.interrupt" => self.session_interrupt(params)?,
            "session.steer" => self.session_steer(params)?,
            "session.close" => self.session_close(params)?,
            "session.delete" => self.session_delete(params).await?,
            "session.active_list" => self.session_active_list(params)?,
            "session.events.since" => self.session_events_since(params)?,
            "session.events.stats" => self.inner.replay.stats(),
            "prompt.submit" => {
                return self.prompt_submit(request, peer).await;
            }
            _ => {
                return Err(RpcError::new(
                    METHOD_NOT_FOUND,
                    unknown_method_message(&request.method),
                ));
            }
        };
        Ok((result, None))
    }

    fn client_capabilities(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        if let Some(client) = params.get("client").filter(|value| !value.is_null()) {
            let Some(object) = client.as_object() else {
                return Err(RpcError::new(4001, "client must be an object"));
            };
            if let Some(key) = object
                .keys()
                .find(|key| !matches!(key.as_str(), "name" | "version" | "kind"))
            {
                return Err(RpcError::new(
                    UNKNOWN_PARAMS_KEY,
                    format!(
                        "invalid params for client.capabilities: client.{key}: Extra inputs are not permitted"
                    ),
                ));
            }
        }
        Ok(json!({
            "server_requests": [],
            "declines_not_shown": true,
            "canonical_clarify_batch": false,
            "client_activity": false,
        }))
    }

    fn subscribe(&self, peer: Option<&Peer>, session_id: &str) {
        let Some(peer) = peer else {
            return;
        };
        lock(&self.inner.peers)
            .entry(peer.id)
            .or_insert_with(|| peer.clone());
        let session = lock(&self.inner.sessions).get(session_id).cloned();
        if let Some(session) = session {
            lock(&session.state).subscribers.insert(peer.id);
        }
    }

    fn live_session(&self, session_id: &str) -> Option<Arc<LiveSession>> {
        lock(&self.inner.sessions).get(session_id).cloned()
    }

    fn resolve_live(&self, params: &Map<String, Value>) -> Result<Arc<LiveSession>, RpcError> {
        let session_id = param_string(params, "session_id");
        if session_id.is_empty() {
            return Err(RpcError::new(SESSION_NOT_LIVE, "session not found"));
        }
        self.live_session(&session_id)
            .ok_or_else(|| RpcError::new(SESSION_NOT_LIVE, "session not found"))
    }

    fn session_info(&self, session_id: &str, state: &LiveState) -> Value {
        let default_route = self.inner.runner.route_info();
        let model = state
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .unwrap_or(default_route.model);
        let provider = state
            .provider
            .clone()
            .filter(|provider| !provider.is_empty())
            .unwrap_or(default_route.provider);
        json!({
            "model": model,
            "provider": provider,
            "reasoning_effort": "",
            "reasoning_effort_wire": "",
            "service_tier": "",
            "fast": false,
            "yolo": false,
            "approval_mode": "manual",
            "tools": {},
            "skills": {},
            "cwd": state.cwd,
            "branch": "",
            "project": null,
            "terminal_backend": "",
            "personality": "",
            "running": state.running,
            "turn_started_at": state.turn_started_at,
            "title": state.title.clone().unwrap_or_default(),
            "stored_session_id": session_id,
            "desktop_contract": DESKTOP_BACKEND_CONTRACT,
            "version": env!("CARGO_PKG_VERSION"),
            "release_date": "",
            "update_behind": null,
            "update_command": "",
            "usage": {},
            "profile_name": null,
            "mcp_servers": [],
            "system_prompt": null,
            "lazy": true,
        })
    }

    fn session_snapshot(
        &self,
        session: &LiveSession,
        resumed: Option<&str>,
        omit_messages: bool,
    ) -> Value {
        let state = lock(&session.state).clone();
        let projected = project_messages(&state.messages);
        let message_count = if omit_messages {
            state.messages.len()
        } else {
            projected.len()
        };
        let messages = if omit_messages { Vec::new() } else { projected };
        let status = if state.running { "working" } else { "idle" };
        json!({
            "session_id": session.id,
            "resumed": resumed,
            "message_count": message_count,
            "messages": messages,
            "messages_omitted": omit_messages,
            "info": self.session_info(&session.id, &state),
            "inflight": null,
            "running": state.running,
            "turn_started_at": state.turn_started_at,
            "session_key": session.id,
            "stored_session_id": session.id,
            "started_at": state.created_at,
            "status": status,
        })
    }

    fn session_create_result(&self, session: &LiveSession) -> Value {
        let state = lock(&session.state).clone();
        let projected = project_messages(&state.messages);
        json!({
            "session_id": session.id,
            "stored_session_id": session.id,
            "message_count": projected.len(),
            "messages": projected,
            "info": self.session_info(&session.id, &state),
        })
    }

    async fn session_create(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        if let Some(messages) = params.get("messages").filter(|value| !value.is_null())
            && messages
                .as_array()
                .is_none_or(|messages| !messages.is_empty())
        {
            return Err(RpcError::new(
                UNKNOWN_PARAMS_KEY,
                "create-time seed messages are not supported by this port yet",
            ));
        }
        if params
            .get("parent_session_id")
            .and_then(Value::as_str)
            .is_some_and(|parent| !parent.trim().is_empty())
        {
            return Err(RpcError::new(
                UNKNOWN_PARAMS_KEY,
                "parent_session_id branching is not supported by this port yet",
            ));
        }
        let cwd = match params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
        {
            Some(raw) => resolve_cwd(raw)?,
            None => default_cwd(),
        };
        let idempotency_key = param_string(params, "idempotency_key");
        if !idempotency_key.is_empty() {
            let now = now_secs();
            let mut keys = lock(&self.inner.idempotency);
            keys.retain(|_, (_, timestamp)| now - *timestamp <= IDEMPOTENCY_TTL);
            if let Some((session_id, _timestamp)) = keys.get(&idempotency_key).cloned() {
                if let Some(session) = self.live_session(&session_id) {
                    keys.insert(idempotency_key, (session_id.clone(), now));
                    drop(keys);
                    lock(&session.state).last_active = now;
                    self.subscribe(peer, &session_id);
                    return Ok(self.session_create_result(&session));
                }
                keys.remove(&idempotency_key);
            }
        }
        let id = SessionId::new_interactive().to_string();
        let source = {
            let explicit = param_string(params, "source");
            if explicit.is_empty() {
                "tui".to_owned()
            } else {
                explicit
            }
        };
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let model = params
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_owned);
        let now = now_secs();
        let session = Arc::new(LiveSession {
            id: id.clone(),
            state: Mutex::new(LiveState {
                cwd,
                source,
                title,
                created_at: now,
                last_active: now,
                running: false,
                turn_started_at: None,
                cancel: None,
                steer: None,
                model,
                provider,
                messages: Vec::new(),
                subscribers: HashSet::new(),
            }),
        });
        lock(&self.inner.sessions).insert(id.clone(), Arc::clone(&session));
        if !idempotency_key.is_empty() {
            lock(&self.inner.idempotency).insert(idempotency_key, (id.clone(), now));
        }
        self.subscribe(peer, &id);
        Ok(self.session_create_result(&session))
    }

    async fn session_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let limit = parse_limit(params.get("limit"));
        let root = self.inner.profile_root.clone();
        let filters = SessionFilters {
            limit,
            title: title.clone(),
            ..SessionFilters::default()
        };
        let entries = tokio::task::spawn_blocking(move || list_sessions(&root, &filters))
            .await
            .map_err(|error| RpcError::new(SESSION_LIST_FAILED, error.to_string()))?
            .map_err(|error| RpcError::new(SESSION_LIST_FAILED, error.to_string()))?;
        let sessions: Vec<Value> = entries
            .into_iter()
            .filter(|entry| {
                title
                    .as_deref()
                    .is_none_or(|wanted| entry.title.as_deref() == Some(wanted))
            })
            .map(|entry| {
                json!({
                    "id": entry.session_id,
                    "title": entry.title.unwrap_or_default(),
                    "preview": entry.preview.unwrap_or_default(),
                    "started_at": entry.last_active,
                    "message_count": entry.message_count,
                    "source": entry.source.unwrap_or_default(),
                    "_lineage_root_id": null,
                })
            })
            .collect();
        Ok(json!({ "sessions": sessions }))
    }

    async fn session_resume(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let target = param_string(params, "session_id");
        if target.is_empty() {
            return Err(RpcError::new(SESSION_ID_REQUIRED, "session_id required"));
        }
        let omit_messages = param_flag(params, "omit_messages");
        if let Some(session) = self.live_session(&target) {
            lock(&session.state).last_active = now_secs();
            self.subscribe(peer, &session.id);
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages));
        }
        let live_by_title = {
            let sessions = lock(&self.inner.sessions);
            sessions
                .values()
                .find(|session| lock(&session.state).title.as_deref() == Some(target.as_str()))
                .cloned()
        };
        if let Some(session) = live_by_title {
            lock(&session.state).last_active = now_secs();
            self.subscribe(peer, &session.id);
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages));
        }
        let root = self.inner.profile_root.clone();
        let lookup_target = target.clone();
        let lookup =
            tokio::task::spawn_blocking(move || lookup_session_target(&root, &lookup_target))
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| {
                    RpcError::new(SESSION_OPERATION_FAILED, format!("resume failed: {error}"))
                })?;
        let stored_id = match lookup {
            SessionTargetLookup::Resolved(id) => id,
            SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                return Err(RpcError::new(SESSION_NOT_FOUND, "session not found"));
            }
        };
        if let Some(session) = self.live_session(&stored_id) {
            lock(&session.state).last_active = now_secs();
            self.subscribe(peer, &session.id);
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages));
        }
        let session_id: SessionId = stored_id
            .parse()
            .map_err(|_| RpcError::new(SESSION_NOT_FOUND, "session not found"))?;
        let root = self.inner.profile_root.clone();
        let session = match SqliteSession::open(root.clone(), session_id.clone(), true).await {
            Ok(session) => session,
            Err(error) if error.as_ref().downcast_ref::<SessionNotFound>().is_some() => {
                return Err(RpcError::new(SESSION_NOT_FOUND, "session not found"));
            }
            Err(error) => {
                return Err(RpcError::new(
                    SESSION_OPERATION_FAILED,
                    format!("resume failed: {error}"),
                ));
            }
        };
        let messages = session.load().await.map_err(|error| {
            RpcError::new(SESSION_OPERATION_FAILED, format!("resume failed: {error}"))
        })?;
        let stored_title = session.title().await.ok().flatten();
        drop(session);
        let metadata = hermes_sqlite::session_export_metadata(root, session_id.clone())
            .await
            .ok()
            .flatten();
        let now = now_secs();
        let source = metadata
            .as_ref()
            .and_then(|metadata| metadata.source.clone())
            .filter(|source| !source.is_empty())
            .unwrap_or_else(|| "tui".to_owned());
        let cwd = metadata
            .as_ref()
            .and_then(|metadata| metadata.cwd.clone())
            .filter(|cwd| !cwd.trim().is_empty())
            .unwrap_or_else(default_cwd);
        let title = stored_title
            .or_else(|| {
                metadata
                    .as_ref()
                    .and_then(|metadata| metadata.title.clone())
            })
            .filter(|title| !title.is_empty());
        let created_at = metadata
            .as_ref()
            .and_then(|metadata| metadata.started_at.or(metadata.last_active))
            .unwrap_or(now);
        let session = Arc::new(LiveSession {
            id: stored_id.clone(),
            state: Mutex::new(LiveState {
                cwd,
                source,
                title,
                created_at,
                last_active: now,
                running: false,
                turn_started_at: None,
                cancel: None,
                steer: None,
                model: metadata
                    .as_ref()
                    .and_then(|metadata| metadata.model.clone()),
                provider: metadata
                    .as_ref()
                    .and_then(|metadata| metadata.provider.clone()),
                messages,
                subscribers: HashSet::new(),
            }),
        });
        lock(&self.inner.sessions).insert(stored_id.clone(), Arc::clone(&session));
        self.subscribe(peer, &stored_id);
        Ok(self.session_snapshot(&session, Some(&target), omit_messages))
    }

    async fn session_status(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let state = lock(&session.state).clone();
        let default_route = self.inner.runner.route_info();
        let model = state
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .unwrap_or(default_route.model);
        let provider = state
            .provider
            .clone()
            .filter(|provider| !provider.is_empty())
            .unwrap_or(default_route.provider);
        let metadata = match session.id.parse::<SessionId>() {
            Ok(id) => hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), id)
                .await
                .ok()
                .flatten(),
            Err(_) => None,
        };
        let message_count = project_messages(&state.messages).len();
        let status = if state.running { "working" } else { "idle" };
        let input_tokens = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.input_tokens);
        let output_tokens = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.output_tokens);
        let mut output = String::new();
        output.push_str(&format!("Session: {}\n", session.id));
        if let Some(title) = state.title.as_deref().filter(|title| !title.is_empty()) {
            output.push_str(&format!("Title: {title}\n"));
        }
        if provider.is_empty() {
            output.push_str(&format!("Model: {model}\n"));
        } else {
            output.push_str(&format!("Model: {model} ({provider})\n"));
        }
        output.push_str(&format!("CWD: {}\n", state.cwd));
        output.push_str(&format!("Messages: {message_count}\n"));
        output.push_str(&format!("Status: {status}\n"));
        output.push_str(&format!(
            "Tokens: {input_tokens} in / {output_tokens} out\n"
        ));
        Ok(json!({ "output": output }))
    }

    fn session_interrupt(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        if params
            .get("expected_hosted_task_id")
            .and_then(Value::as_str)
            .is_some_and(|expected| !expected.trim().is_empty())
        {
            return Ok(json!({"status": "not_interrupted", "interrupted": false}));
        }
        let cancel = {
            let mut state = lock(&session.state);
            state.last_active = now_secs();
            if state.running {
                state.cancel.clone()
            } else {
                None
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        Ok(json!({ "status": "interrupted" }))
    }

    fn session_steer(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "text is required"))?;
        let session = self.resolve_live(params)?;
        let state = lock(&session.state);
        let status = if state.running {
            match &state.steer {
                Some(steer) if steer.push(&text) => "queued",
                _ => "rejected",
            }
        } else {
            "rejected"
        };
        Ok(json!({ "status": status, "text": text }))
    }

    fn session_close(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = param_string(params, "session_id");
        let removed = if session_id.is_empty() {
            None
        } else {
            lock(&self.inner.sessions).remove(&session_id)
        };
        let Some(session) = removed else {
            return Ok(json!({ "closed": false, "messages": [] }));
        };
        {
            let mut state = lock(&session.state);
            if let Some(cancel) = state.cancel.take() {
                cancel.cancel();
            }
            state.subscribers.clear();
        }
        self.inner.replay.forget_session(&session.id);
        Ok(json!({ "closed": true, "messages": [] }))
    }

    async fn session_delete(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let target = param_string(params, "session_id");
        if target.is_empty() {
            return Err(RpcError::new(SESSION_ID_REQUIRED, "session_id required"));
        }
        let live_ids: Vec<String> = lock(&self.inner.sessions).keys().cloned().collect();
        if live_ids.iter().any(|id| id == &target) {
            return Err(RpcError::new(
                SESSION_ACTIVE,
                "cannot delete an active session",
            ));
        }
        let root = self.inner.profile_root.clone();
        let lookup_target = target.clone();
        let lookup =
            tokio::task::spawn_blocking(move || lookup_session_target(&root, &lookup_target))
                .await
                .map_err(|error| {
                    RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}"))
                })?
                .map_err(|error| {
                    RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}"))
                })?;
        let resolved = match lookup {
            SessionTargetLookup::Resolved(id) => id,
            SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                return Err(RpcError::new(SESSION_NOT_FOUND, "session not found"));
            }
        };
        if live_ids.iter().any(|id| id == &resolved) {
            return Err(RpcError::new(
                SESSION_ACTIVE,
                "cannot delete an active session",
            ));
        }
        let root = self.inner.profile_root.clone();
        let delete_id = resolved.clone();
        tokio::task::spawn_blocking(move || {
            hermes_sqlite::delete_session_records(&root, &delete_id)
        })
        .await
        .map_err(|error| RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}")))?
        .map_err(|error| RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}")))?;
        self.inner.replay.forget_session(&resolved);
        if resolved != target {
            self.inner.replay.forget_session(&target);
        }
        Ok(json!({ "deleted": target }))
    }

    fn session_active_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let current = param_string(params, "current_session_id");
        let sessions = lock(&self.inner.sessions);
        let default_route = self.inner.runner.route_info();
        let rows: Vec<Value> = sessions
            .values()
            .map(|session| {
                let state = lock(&session.state).clone();
                let preview = state
                    .messages
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        Message::User { content } | Message::Assistant { content, .. } => {
                            Some(content.clone())
                        }
                        _ => None,
                    })
                    .map(|text| {
                        let collapsed: String =
                            text.split_whitespace().collect::<Vec<_>>().join(" ");
                        collapsed.chars().take(160).collect::<String>()
                    })
                    .unwrap_or_default();
                let model = state
                    .model
                    .clone()
                    .filter(|model| !model.is_empty())
                    .unwrap_or_else(|| default_route.model.clone());
                json!({
                    "current": session.id == current,
                    "id": session.id,
                    "last_active": state.last_active,
                    "message_count": project_messages(&state.messages).len(),
                    "model": model,
                    "preview": preview,
                    "session_key": session.id,
                    "source": state.source,
                    "started_at": state.created_at,
                    "status": if state.running { "working" } else { "idle" },
                    "title": state.title.unwrap_or_default(),
                })
            })
            .collect();
        Ok(json!({ "sessions": rows }))
    }

    fn session_events_since(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = param_string(params, "session_id");
        let last_seen = match params.get("last_seen") {
            None | Some(Value::Null) => 0,
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_u64().map(|value| value as i64))
                .ok_or_else(|| {
                    RpcError::invalid_params("invalid params: last_seen must be an integer")
                })?
                .max(0) as u64,
            Some(Value::String(text)) => text
                .trim()
                .parse::<i64>()
                .map(|value| value.max(0) as u64)
                .map_err(|_| {
                    RpcError::invalid_params("invalid params: last_seen must be an integer")
                })?,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "invalid params: last_seen must be an integer",
                ));
            }
        };
        let events = self.inner.replay.events_since(&session_id, last_seen);
        Ok(json!({
            "events": events,
            "latest_seq": self.inner.replay.latest_seq(&session_id),
            "truncated": self.inner.replay.is_truncated(&session_id, last_seen),
            "count": events.len(),
            "epoch": self.inner.replay.epoch(),
            "open_requests": [],
        }))
    }

    async fn prompt_submit(
        &self,
        request: &RpcRequest,
        peer: Option<&Peer>,
    ) -> Result<(Value, Option<BoxFuture<'static, ()>>), RpcError> {
        let params = &request.params;
        if [
            "truncate_before_user_ordinal",
            "truncate_before_row_id",
            "truncate_before_message_id",
            "confirm_truncate",
            "confirm_empty_truncate",
            "confirm_deep_truncate",
            "rebind_survivor_row_ids",
        ]
        .iter()
        .any(|key| params.get(*key).is_some_and(|value| !value.is_null()))
        {
            return Err(RpcError::new(
                UNKNOWN_PARAMS_KEY,
                "history truncation is not supported by this port yet",
            ));
        }
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "text is required"))?;
        let session = self.resolve_live(params)?;
        let cancel = CancellationToken::new();
        let (cwd, source, title, model, provider, steer) = {
            let mut state = lock(&session.state);
            if state.running {
                return Err(RpcError::new(SESSION_BUSY, "session busy"));
            }
            let steer = SteerQueue::default();
            state.running = true;
            state.turn_started_at = Some(now_secs());
            state.last_active = now_secs();
            state.cancel = Some(cancel.clone());
            state.steer = Some(steer.clone());
            (
                state.cwd.clone(),
                state.source.clone(),
                state.title.clone(),
                state.model.clone(),
                state.provider.clone(),
                steer,
            )
        };
        self.subscribe(peer, &session.id);
        let session_id: SessionId = session
            .id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let request = TurnRunRequest {
            session_id,
            cwd,
            source,
            title,
            text,
            model,
            provider,
            steer,
        };
        let server = self.clone();
        let session_for_task = Arc::clone(&session);
        let action: BoxFuture<'static, ()> = Box::pin(async move {
            server
                .run_streaming_turn(session_for_task, request, cancel)
                .await;
        });
        Ok((json!({ "status": "streaming" }), Some(action)))
    }

    fn emit(&self, session_id: &str, event: &str, payload: Option<Value>) {
        let mut frame = event_frame(event, Some(session_id), payload);
        self.inner.replay.stamp_event(&mut frame);
        let subscriber_ids: Vec<u64> = {
            let sessions = lock(&self.inner.sessions);
            sessions
                .get(session_id)
                .map(|session| lock(&session.state).subscribers.iter().copied().collect())
                .unwrap_or_default()
        };
        if subscriber_ids.is_empty() {
            return;
        }
        let peers: Vec<(u64, Peer)> = {
            let registry = lock(&self.inner.peers);
            subscriber_ids
                .iter()
                .filter_map(|id| registry.get(id).cloned().map(|peer| (*id, peer)))
                .collect()
        };
        let mut dropped = Vec::new();
        for (id, peer) in peers {
            match peer.tx.try_send(frame.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    peer.closed.cancel();
                    dropped.push(id);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => dropped.push(id),
            }
        }
        if !dropped.is_empty() {
            {
                let mut registry = lock(&self.inner.peers);
                for id in &dropped {
                    if let Some(peer) = registry.remove(id) {
                        peer.closed.cancel();
                    }
                }
            }
            let sessions = lock(&self.inner.sessions);
            for session in sessions.values() {
                let mut state = lock(&session.state);
                for id in &dropped {
                    state.subscribers.remove(id);
                }
            }
        }
    }

    async fn run_streaming_turn(
        self,
        session: Arc<LiveSession>,
        request: TurnRunRequest,
        cancel: CancellationToken,
    ) {
        let sid = session.id.clone();
        let prompt_text = request.text.clone();
        let runner = Arc::clone(&self.inner.runner);
        let (events, mut receiver) = mpsc::channel::<TurnEvent>(64);
        let run = runner.run(request, events, cancel.clone());
        let mut usage = TokenUsage::default();
        let mut usage_calls = 0_u64;
        let mut streamed = false;
        let mut tool_names: HashMap<String, String> = HashMap::new();
        let drain = async {
            while let Some(event) = receiver.recv().await {
                match event {
                    TurnEvent::Text { delta } => {
                        if !delta.is_empty() {
                            streamed = true;
                            self.emit(&sid, "message.delta", Some(json!({ "text": delta })));
                        }
                    }
                    TurnEvent::Usage { counts } => {
                        add_usage(&mut usage, counts);
                        usage_calls += 1;
                    }
                    TurnEvent::ToolStarted { id, name } => {
                        tool_names.insert(id.clone(), name.clone());
                        self.emit(
                            &sid,
                            "tool.start",
                            Some(json!({ "tool_id": id, "name": name })),
                        );
                    }
                    TurnEvent::ToolFinished { id } => {
                        let name = tool_names.remove(&id).unwrap_or_default();
                        self.emit(
                            &sid,
                            "tool.complete",
                            Some(json!({ "tool_id": id, "name": name })),
                        );
                    }
                    TurnEvent::ToolBlocked { id } => {
                        self.emit(
                            &sid,
                            "tool.complete",
                            Some(json!({
                                "tool_id": id,
                                "name": "",
                                "result": { "blocked": true },
                            })),
                        );
                    }
                    TurnEvent::Committed { .. } => {}
                }
            }
        };
        self.emit(&sid, "message.start", None);
        let (result, ()) = tokio::join!(run, drain);
        let route = runner.route_info();
        let now = now_secs();
        match result {
            Ok(outcome) => {
                let TurnOutcome {
                    response,
                    usage: outcome_usage,
                    model,
                    provider: _provider,
                    transcript,
                } = outcome;
                if usage_calls == 0 {
                    usage = outcome_usage;
                }
                let model_label = if model.is_empty() { route.model } else { model };
                {
                    let mut state = lock(&session.state);
                    state.running = false;
                    state.turn_started_at = None;
                    state.cancel = None;
                    state.steer = None;
                    state.last_active = now;
                    if let Some(transcript) = transcript {
                        state.messages = transcript;
                    } else {
                        state.messages.push(Message::User {
                            content: prompt_text,
                        });
                        if !response.is_empty() {
                            state.messages.push(Message::Assistant {
                                content: response.clone(),
                                reasoning: Vec::new(),
                            });
                        }
                    }
                }
                let mut payload = json!({
                    "text": response,
                    "usage": usage_json(&model_label, usage, usage_calls.max(1)),
                    "status": "complete",
                });
                if streamed {
                    payload["response_previewed"] = json!(true);
                }
                self.emit(&sid, "message.complete", Some(payload));
            }
            Err(failure) => {
                let TurnFailure {
                    cancelled,
                    message,
                    transcript,
                } = failure;
                let status = if cancelled { "interrupted" } else { "error" };
                let payload_text = if cancelled {
                    String::new()
                } else {
                    message.clone()
                };
                {
                    let mut state = lock(&session.state);
                    state.running = false;
                    state.turn_started_at = None;
                    state.cancel = None;
                    state.steer = None;
                    state.last_active = now;
                    if let Some(transcript) = transcript {
                        state.messages = transcript;
                    } else {
                        state.messages.push(Message::User {
                            content: prompt_text,
                        });
                    }
                }
                let mut payload = json!({
                    "text": payload_text,
                    "usage": usage_json(&route.model, usage, usage_calls.max(1)),
                    "status": status,
                });
                if !cancelled {
                    payload["error"] = json!(message);
                    payload["recoverable"] = json!(true);
                }
                self.emit(&sid, "message.complete", Some(payload));
            }
        }
    }
}

fn parse_limit(value: Option<&Value>) -> u32 {
    let parsed = match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .or_else(|| number.as_i64().map(|value| value.max(0) as u32)),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .ok()
            .map(|value| value.max(0) as u32),
        _ => None,
    };
    parsed.unwrap_or(200).min(100_000)
}

fn add_usage(total: &mut TokenUsage, counts: TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(counts.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(counts.output_tokens);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(counts.cache_read_tokens);
    total.cache_write_tokens = total
        .cache_write_tokens
        .saturating_add(counts.cache_write_tokens);
    total.reasoning_tokens = total
        .reasoning_tokens
        .saturating_add(counts.reasoning_tokens);
    total.cache_write_1h_tokens = total
        .cache_write_1h_tokens
        .saturating_add(counts.cache_write_1h_tokens);
}

fn usage_json(model: &str, usage: TokenUsage, calls: u64) -> Value {
    let prompt = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    let total = prompt.saturating_add(usage.output_tokens);
    json!({
        "model": model,
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "reasoning": usage.reasoning_tokens,
        "prompt": prompt,
        "completion": usage.output_tokens,
        "total": total,
        "calls": calls,
        "cache_read": usage.cache_read_tokens,
        "cache_write": usage.cache_write_tokens,
    })
}

fn project_messages(messages: &[Message]) -> Vec<Value> {
    let mut projected = Vec::new();
    let mut tool_calls: HashMap<String, (String, Value)> = HashMap::new();
    for message in messages {
        match message {
            Message::User { content } => {
                projected.push(json!({ "role": "user", "text": content }));
            }
            Message::Assistant { content, .. } => {
                projected.push(json!({ "role": "assistant", "text": content }));
            }
            Message::AssistantToolCalls { calls, content, .. } => {
                for call in calls {
                    tool_calls.insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
                }
                if let Some(content) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    projected.push(json!({ "role": "assistant", "text": content }));
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                let (name, args) = tool_calls
                    .get(tool_call_id)
                    .cloned()
                    .unwrap_or_else(|| ("tool".to_owned(), Value::Object(Map::new())));
                let mut row = Map::new();
                row.insert("role".to_owned(), json!("tool"));
                row.insert("name".to_owned(), json!(name));
                row.insert("tool_call_id".to_owned(), json!(tool_call_id));
                if !args.is_null() {
                    row.insert("args".to_owned(), args);
                }
                if matches!(
                    name.as_str(),
                    "write_file" | "patch" | "skill_manage" | "clarify"
                ) {
                    row.insert("content".to_owned(), json!(content));
                }
                projected.push(Value::Object(row));
            }
        }
    }
    projected
}

fn allowed_keys(method: &str) -> Option<&'static [&'static str]> {
    match method {
        "ping" | "gateway.ping" | "gateway.capabilities" => Some(&[]),
        "client.capabilities" => Some(&["server_requests", "desktop_local", "client"]),
        "session.create" => Some(&[
            "profile",
            "cols",
            "source",
            "cwd",
            "cwd_explicit",
            "messages",
            "parent_session_id",
            "title",
            "model",
            "provider",
            "reasoning_effort",
            "fast",
            "service_tier",
            "close_on_disconnect",
            "hidden",
            "room_plumbing",
            "follow_profile_config",
            "idempotency_key",
        ]),
        "session.list" => Some(&["profile", "title", "limit", "include_hidden"]),
        "session.resume" => Some(&[
            "session_id",
            "profile",
            "cols",
            "source",
            "lazy",
            "defer_history",
            "omit_messages",
            "eager_build",
            "close_on_disconnect",
            "inline_images",
        ]),
        "session.status" => Some(&["session_id", "profile"]),
        "session.interrupt" => {
            Some(&["session_id", "profile", "expected_hosted_task_id", "resume"])
        }
        "session.steer" => Some(&["session_id", "profile", "text"]),
        "session.close" => Some(&["session_id", "profile"]),
        "session.delete" => Some(&["session_id", "profile"]),
        "session.active_list" => Some(&["profile", "current_session_id"]),
        "session.events.since" => Some(&["session_id", "profile", "last_seen", "replay_epoch"]),
        "session.events.stats" => Some(&["profile"]),
        "prompt.submit" => Some(&[
            "session_id",
            "profile",
            "text",
            "display_kind",
            "interrupted",
            "queued",
            "surface",
            "voice_context",
            "voice_turn",
            "title_preview",
            "truncate_before_user_ordinal",
            "truncate_before_row_id",
            "truncate_before_message_id",
            "confirm_truncate",
            "confirm_empty_truncate",
            "confirm_deep_truncate",
            "rebind_survivor_row_ids",
            "_hosted_task",
            "_turn_author",
            "_hosted_terminal_callback",
            "_hosted_images",
        ]),
        _ => None,
    }
}
