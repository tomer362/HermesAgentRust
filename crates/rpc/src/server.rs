//! JSON-RPC dispatcher and core session/chat methods.
//!
//! The wire surface mirrors the pinned `tui_gateway` subset needed by a terminal
//! client: handshake/liveness, session create/list/resume/close/delete/status,
//! prompt submission with streamed events, stop/steer, and event replay. Methods
//! outside this bounded core answer upstream's `-32601` unknown-method error.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};
use hermes_runtime::{Session, SteerQueue};
use hermes_sqlite::{
    SessionFilters, SessionNotFound, SessionTargetLookup, SqliteSession, list_sessions,
    lookup_session_target,
};
use hermes_tools::clarify::{ClarifyQuestion as ToolClarifyQuestion, ClarifyReply};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    ProfileBackend, PromptClient, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner,
};
use crate::protocol::{
    INVALID_CWD, METHOD_NOT_FOUND, RpcError, RpcRequest, SESSION_ACTIVE, SESSION_BUSY,
    SESSION_DELETE_FAILED, SESSION_ID_REQUIRED, SESSION_LIST_FAILED, SESSION_NOT_FOUND,
    SESSION_NOT_LIVE, SESSION_OPERATION_FAILED, TEXT_REQUIRED, UNKNOWN_PARAMS_KEY, error_response,
    event_frame, normalize_request, success_response, unknown_method_message,
    validate_unknown_params,
};
use crate::replay::ReplayBuffer;
use crate::server_requests::{
    CancelNotice, LockOutcome, PromptResolution, SUPPORTED_SERVER_REQUESTS, ServerRequestRegistry,
    is_response_frame, lock_answer_value,
};
use crate::transport::Peer;

const IDEMPOTENCY_TTL: f64 = 600.0;
const DESKTOP_BACKEND_CONTRACT: u32 = 8;
/// Concurrent in-memory live sessions kept by one gateway before idle ones are evicted.
pub const MAX_LIVE_SESSIONS: usize = 64;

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
struct QueuedPrompt {
    text: String,
    peer_id: Option<u64>,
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
    reasoning_effort: String,
    parent_session_id: Option<String>,
    messages: Vec<Message>,
    queued: VecDeque<QueuedPrompt>,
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
    requests: ServerRequestRegistry,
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
                requests: ServerRequestRegistry::default(),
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
        let notices = self.inner.requests.cancel_peer(id, "shutdown");
        self.emit_cancels(notices);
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
        // Client responses to server→client requests are peer-to-peer frames with
        // no `method`; route them before JSON-RPC request validation and emit
        // no reply (upstream `resolve_response`).
        if is_response_frame(&frame) {
            self.inner
                .requests
                .resolve_response(peer.map(|peer| peer.id), &frame);
            return DispatchOutcome::silent();
        }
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
            "client.capabilities" => self.client_capabilities(params, peer)?,
            "session.create" => self.session_create(params, peer).await?,
            "session.list" => self.session_list(params).await?,
            "session.resume" => self.session_resume(params, peer).await?,
            "session.status" => self.session_status(params).await?,
            "session.interrupt" => self.session_interrupt(params)?,
            "session.steer" => self.session_steer(params)?,
            "session.redirect" => self.session_redirect(params)?,
            "session.close" => self.session_close(params)?,
            "session.delete" => self.session_delete(params).await?,
            "session.active_list" => self.session_active_list(params)?,
            "session.events.since" => self.session_events_since(params)?,
            "session.events.stats" => self.inner.replay.stats(),
            "session.branch" | "session.fork" => self.session_branch(params, peer, false).await?,
            "session.branch_whole" => self.session_branch(params, peer, true).await?,
            "session.branch_stored" => self.session_branch_stored(params, peer).await?,
            "session.mutate" => self.session_mutate(params, peer).await?,
            "config.get" => self.config_get(params).await?,
            "config.set" => self.config_set(params).await?,
            "clarify.lock" => self.clarify_lock(params)?,
            "request.answer" => self.request_answer(params)?,
            "approval.pending" => self.approval_pending(params)?,
            "approval.received" => self.approval_received(params)?,
            "approval.respond" => self.approval_respond(params)?,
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

    fn client_capabilities(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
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
        if let Some(peer) = peer
            && params.contains_key("server_requests")
        {
            self.inner
                .requests
                .advertise(peer.id, param_flag(params, "server_requests"));
        }
        Ok(json!({
            "server_requests": SUPPORTED_SERVER_REQUESTS,
            "declines_not_shown": true,
            "canonical_clarify_batch": true,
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

    /// Insert a live session while bounding the in-memory session table. Idle, unsubscribed
    /// sessions are evicted oldest-first; when every slot is busy the caller gets `SESSION_BUSY`.
    fn insert_live_session(&self, id: String, session: Arc<LiveSession>) -> Result<(), RpcError> {
        let mut sessions = lock(&self.inner.sessions);
        if !sessions.contains_key(&id) && sessions.len() >= MAX_LIVE_SESSIONS {
            let victim = sessions
                .values()
                .filter_map(|candidate| {
                    let state = lock(&candidate.state);
                    (!state.running && state.subscribers.is_empty())
                        .then_some((candidate.id.clone(), state.last_active))
                })
                .min_by(|left, right| left.1.total_cmp(&right.1))
                .map(|(id, _)| id);
            let Some(victim) = victim else {
                return Err(RpcError::new(
                    SESSION_BUSY,
                    format!("too many live sessions (max {MAX_LIVE_SESSIONS})"),
                ));
            };
            sessions.remove(&victim);
            self.inner.replay.forget_session(&victim);
        }
        sessions.insert(id, session);
        Ok(())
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
            "reasoning_effort": state.reasoning_effort,
            "reasoning_effort_wire": state.reasoning_effort,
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
        let open_requests = self.inner.requests.open_requests(&session.id);
        let pending_approval = self
            .inner
            .requests
            .pending_approval(&session.id)
            .unwrap_or(Value::Null);
        let status = if !open_requests.is_empty() {
            "waiting"
        } else if state.running {
            "working"
        } else {
            "idle"
        };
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
            "pending_approval": pending_approval,
            "open_requests": open_requests,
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
        let raw_reasoning = params
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Some(raw) = &raw_reasoning
            && hermes_config::model::parse_reasoning_effort_value(raw).is_none()
        {
            return Err(RpcError::new(
                TEXT_REQUIRED,
                format!("unknown reasoning value: {raw}"),
            ));
        }
        let reasoning_effort = raw_reasoning
            .as_deref()
            .map(|raw| {
                create_reasoning_effort(&Map::from_iter([(
                    "reasoning_effort".to_owned(),
                    json!(raw),
                )]))
            })
            .unwrap_or_default();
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
                reasoning_effort,
                parent_session_id: None,
                messages: Vec::new(),
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
            }),
        });
        self.insert_live_session(id.clone(), Arc::clone(&session))?;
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
                reasoning_effort: String::new(),
                parent_session_id: metadata
                    .as_ref()
                    .and_then(|metadata| metadata.parent_session_id.clone()),
                messages,
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
            }),
        });
        self.insert_live_session(stored_id.clone(), Arc::clone(&session))?;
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
            state.queued.clear();
            if state.running {
                state.cancel.clone()
            } else {
                None
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        let notices = self
            .inner
            .requests
            .cancel_session(&session.id, "interrupted");
        self.emit_cancels(notices);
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

    fn session_redirect(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "text is required"))?;
        let session = self.resolve_live(params)?;
        let state = lock(&session.state);
        if !state.running {
            return Ok(json!({ "status": "rejected", "text": text }));
        }
        // The port has no active-turn redirect primitive; the runtime's steer
        // queue delivers the correction after the current atomic tool action and
        // the wire status stays within the upstream CorrectionStatus enum.
        let status = match &state.steer {
            Some(steer) if steer.push(&text) => "redirected",
            _ => "rejected",
        };
        Ok(json!({ "status": status, "text": text }))
    }

    fn session_close(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = param_string(params, "session_id");
        if session_id.is_empty() {
            return Ok(json!({ "closed": false, "messages": [] }));
        }
        let session = lock(&self.inner.sessions).get(&session_id).cloned();
        let Some(session) = session else {
            return Ok(json!({ "closed": false, "messages": [] }));
        };
        let notices = self
            .inner
            .requests
            .cancel_session(&session.id, "session_closed");
        self.emit_cancels(notices);
        lock(&self.inner.sessions).remove(&session_id);
        {
            let mut state = lock(&session.state);
            if let Some(cancel) = state.cancel.take() {
                cancel.cancel();
            }
            state.queued.clear();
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
            "open_requests": self.inner.requests.open_requests(&session_id),
        }))
    }

    async fn parent_metadata(
        &self,
        parent: &str,
    ) -> Result<Option<hermes_sqlite::SessionExportMetadata>, RpcError> {
        let root = self.inner.profile_root.clone();
        let target = parent.to_owned();
        let lookup = tokio::task::spawn_blocking(move || lookup_session_target(&root, &target))
            .await
            .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
            .map_err(|error| {
                RpcError::new(SESSION_OPERATION_FAILED, format!("branch failed: {error}"))
            })?;
        let SessionTargetLookup::Resolved(id) = lookup else {
            return Ok(None);
        };
        let Ok(session_id) = id.parse::<SessionId>() else {
            return Ok(None);
        };
        hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), session_id)
            .await
            .map_err(|error| {
                RpcError::new(SESSION_OPERATION_FAILED, format!("branch failed: {error}"))
            })
    }

    fn branch_result(
        &self,
        session: &LiveSession,
        parent: Option<String>,
        omit_messages: bool,
    ) -> Value {
        let state = lock(&session.state).clone();
        let messages = if omit_messages {
            Vec::new()
        } else {
            project_messages(&state.messages)
        };
        let mut result = json!({
            "session_id": session.id,
            "stored_session_id": session.id,
            "title": state.title.clone().unwrap_or_default(),
            "parent": parent.or(state.parent_session_id.clone()),
            "message_count": state.messages.len(),
            "info": self.session_info(&session.id, &state),
        });
        if omit_messages {
            result["messages_omitted"] = json!(true);
        } else {
            result["messages"] = json!(messages);
        }
        result
    }

    async fn create_branch_session(
        &self,
        seed: BranchSeed,
        peer: Option<&Peer>,
    ) -> Result<Arc<LiveSession>, RpcError> {
        let BranchSeed {
            parent_key,
            history,
            title,
            source,
            cwd,
            model,
            provider,
            reasoning_effort,
            idempotency_key,
        } = seed;
        let id = SessionId::new_interactive().to_string();
        let session_id: SessionId = id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let system_prompt = self
            .parent_metadata(&parent_key)
            .await
            .ok()
            .flatten()
            .and_then(|metadata| metadata.system_prompt);
        let final_title = hermes_sqlite::seed_session(
            self.inner.profile_root.clone(),
            hermes_sqlite::SeedSession {
                id: session_id,
                source: source.clone(),
                cwd: Some(cwd.clone()),
                title: title.clone(),
                model: model.clone(),
                provider: provider.clone(),
                parent_session_id: Some(parent_key.clone()),
                system_prompt,
                messages: history.clone(),
            },
        )
        .await
        .map_err(|error| {
            RpcError::new(SESSION_OPERATION_FAILED, format!("branch failed: {error}"))
        })?;
        let now = now_secs();
        let session = Arc::new(LiveSession {
            id,
            state: Mutex::new(LiveState {
                cwd,
                source,
                title: final_title.or(title),
                created_at: now,
                last_active: now,
                running: false,
                turn_started_at: None,
                cancel: None,
                steer: None,
                model,
                provider,
                reasoning_effort,
                parent_session_id: Some(parent_key),
                messages: history,
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
            }),
        });
        self.insert_live_session(session.id.clone(), Arc::clone(&session))?;
        if let Some(key) = idempotency_key {
            lock(&self.inner.idempotency).insert(key, (session.id.clone(), now));
        }
        self.subscribe(peer, &session.id);
        Ok(session)
    }

    async fn session_branch(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
        omit_messages: bool,
    ) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let idempotency_key = param_string(params, "idempotency_key");
        if !idempotency_key.is_empty() {
            let now = now_secs();
            let mut keys = lock(&self.inner.idempotency);
            keys.retain(|_, (_, timestamp)| now - *timestamp <= IDEMPOTENCY_TTL);
            if let Some((session_id, _)) = keys.get(&idempotency_key).cloned()
                && let Some(existing) = self.live_session(&session_id)
            {
                keys.insert(idempotency_key, (session_id, now));
                drop(keys);
                return Ok(self.branch_result(&existing, None, omit_messages));
            }
        }
        let parent_key = session.id.clone();
        let (mut history, parent_title, source, cwd, model, provider, reasoning_effort) = {
            let state = lock(&session.state);
            (
                visible_branch_history(&state.messages),
                state.title.clone(),
                state.source.clone(),
                state.cwd.clone(),
                state.model.clone(),
                state.provider.clone(),
                state.reasoning_effort.clone(),
            )
        };
        if let Some(count) = params.get("count").and_then(Value::as_i64)
            && count > 0
        {
            history.truncate(count as usize);
        }
        if history.is_empty() {
            return Err(RpcError::new(
                4008,
                "nothing to branch — send a message first",
            ));
        }
        let requested_name = params
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let title = requested_name.unwrap_or_else(|| {
            format!(
                "{} (branch)",
                parent_title
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| "branch".to_owned())
            )
        });
        let child = self
            .create_branch_session(
                BranchSeed {
                    parent_key,
                    history,
                    title: Some(title),
                    source,
                    cwd,
                    model,
                    provider,
                    reasoning_effort,
                    idempotency_key: (!idempotency_key.is_empty()).then_some(idempotency_key),
                },
                peer,
            )
            .await?;
        Ok(self.branch_result(&child, None, omit_messages))
    }

    async fn session_branch_stored(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let parent = param_string(params, "parent_session_id");
        if parent.is_empty() {
            return Err(RpcError::new(
                4008,
                "parent_session_id is required when copying parent history",
            ));
        }
        let idempotency_key = param_string(params, "idempotency_key");
        if !idempotency_key.is_empty() {
            let now = now_secs();
            let mut keys = lock(&self.inner.idempotency);
            keys.retain(|_, (_, timestamp)| now - *timestamp <= IDEMPOTENCY_TTL);
            if let Some((session_id, _)) = keys.get(&idempotency_key).cloned()
                && let Some(existing) = self.live_session(&session_id)
            {
                keys.insert(idempotency_key, (session_id, now));
                drop(keys);
                return Ok(self.branch_result(&existing, None, true));
            }
        }
        let root = self.inner.profile_root.clone();
        let lookup_target = parent.clone();
        let lookup =
            tokio::task::spawn_blocking(move || lookup_session_target(&root, &lookup_target))
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| {
                    RpcError::new(SESSION_OPERATION_FAILED, format!("branch failed: {error}"))
                })?;
        let resolved = match lookup {
            SessionTargetLookup::Resolved(id) => id,
            SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                return Err(RpcError::new(4008, "nothing to branch — session not found"));
            }
        };
        let metadata = self
            .parent_metadata(&resolved)
            .await?
            .ok_or_else(|| RpcError::new(4008, "nothing to branch — session not found"))?;
        let history = if let Some(live) = self.live_session(&resolved) {
            visible_branch_history(&lock(&live.state).messages)
        } else {
            let session_id: SessionId = resolved
                .parse()
                .map_err(|_| RpcError::new(4008, "nothing to branch — session not found"))?;
            let session = SqliteSession::open(self.inner.profile_root.clone(), session_id, true)
                .await
                .map_err(|error| RpcError::new(4008, format!("nothing to branch — {error}")))?;
            let messages = session
                .load()
                .await
                .map_err(|error| RpcError::new(4008, format!("nothing to branch — {error}")))?;
            visible_branch_history(&messages)
        };
        if history.is_empty() {
            return Err(RpcError::new(
                4008,
                "nothing to branch — send a message first",
            ));
        }
        let source = {
            let explicit = param_string(params, "source");
            if explicit.is_empty() {
                metadata
                    .source
                    .clone()
                    .filter(|source| !source.trim().is_empty())
                    .unwrap_or_else(|| "tui".to_owned())
            } else {
                explicit
            }
        };
        let cwd = match params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
        {
            Some(raw) => resolve_cwd(raw)?,
            None => metadata
                .cwd
                .clone()
                .filter(|cwd| !cwd.trim().is_empty())
                .unwrap_or_else(default_cwd),
        };
        let title = format!(
            "{} (branch)",
            metadata
                .title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or("branch")
        );
        let child = self
            .create_branch_session(
                BranchSeed {
                    parent_key: resolved,
                    history,
                    title: Some(title),
                    source,
                    cwd,
                    model: metadata.model.clone(),
                    provider: metadata.provider.clone(),
                    reasoning_effort: String::new(),
                    idempotency_key: (!idempotency_key.is_empty()).then_some(idempotency_key),
                },
                peer,
            )
            .await?;
        Ok(self.branch_result(&child, None, true))
    }

    async fn apply_model_change(
        &self,
        session: &Arc<LiveSession>,
        model: Option<String>,
        provider: Option<String>,
    ) -> Result<(String, String), RpcError> {
        let default_route = self.inner.runner.route_info();
        let (resolved_model, resolved_provider) = {
            let mut state = lock(&session.state);
            match model {
                Some(model) if !model.is_empty() => state.model = Some(model),
                Some(_) => {
                    state.model = None;
                    state.provider = provider.clone();
                }
                None => {}
            }
            if provider.is_some() {
                state.provider = provider;
            }
            state.last_active = now_secs();
            let model = state
                .model
                .clone()
                .filter(|model| !model.is_empty())
                .unwrap_or_else(|| default_route.model.clone());
            let provider = state
                .provider
                .clone()
                .filter(|provider| !provider.is_empty())
                .unwrap_or_else(|| default_route.provider.clone());
            (model, provider)
        };
        let info = {
            let state = lock(&session.state);
            self.session_info(&session.id, &state)
        };
        self.emit(&session.id, "session.info", Some(info));
        if let Ok(id) = session.id.parse::<SessionId>()
            && hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), id.clone())
                .await
                .ok()
                .flatten()
                .is_some()
        {
            let _ = hermes_sqlite::set_session_route(
                self.inner.profile_root.clone(),
                id,
                hermes_sqlite::SessionRoute {
                    model: resolved_model.clone(),
                    provider: (!resolved_provider.is_empty()).then(|| resolved_provider.clone()),
                    base_url: None,
                    api_mode: None,
                },
            )
            .await;
        }
        Ok((resolved_model, resolved_provider))
    }

    async fn apply_reasoning_change(
        &self,
        session: &Arc<LiveSession>,
        raw: &str,
    ) -> Result<String, RpcError> {
        let parsed = hermes_config::model::parse_reasoning_effort_value(raw).ok_or_else(|| {
            RpcError::new(TEXT_REQUIRED, format!("unknown reasoning value: {raw}"))
        })?;
        let label = match parsed {
            hermes_config::model::ReasoningConfig::Disabled => "none".to_owned(),
            hermes_config::model::ReasoningConfig::Effort(effort) => effort.to_ascii_lowercase(),
        };
        {
            let mut state = lock(&session.state);
            state.reasoning_effort = label.clone();
            state.last_active = now_secs();
        }
        let info = {
            let state = lock(&session.state);
            self.session_info(&session.id, &state)
        };
        self.emit(&session.id, "session.info", Some(info));
        Ok(label)
    }

    async fn config_get(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let key = param_string(params, "key");
        match key.as_str() {
            "model" => {
                let session_id = param_string(params, "session_id");
                if !session_id.is_empty() {
                    let session = self.resolve_live(params)?;
                    let state = lock(&session.state);
                    let route = self.inner.runner.route_info();
                    return Ok(json!({
                        "key": "model",
                        "value": state.model.clone().filter(|m| !m.is_empty()).unwrap_or(route.model),
                        "provider": state.provider.clone().filter(|p| !p.is_empty()).unwrap_or(route.provider),
                    }));
                }
                let route = self.inner.runner.route_info();
                Ok(json!({"key": "model", "value": route.model, "provider": route.provider}))
            }
            "reasoning" => {
                let session_id = param_string(params, "session_id");
                let value = if !session_id.is_empty() {
                    let session = self.resolve_live(params)?;
                    lock(&session.state).reasoning_effort.clone()
                } else {
                    String::new()
                };
                Ok(json!({"key": "reasoning", "value": value}))
            }
            "busy" => Ok(json!({
                "key": "busy",
                "value": self.busy_input_mode().await,
            })),
            other => Err(RpcError::new(
                TEXT_REQUIRED,
                format!("unknown config key: {other}"),
            )),
        }
    }

    async fn config_set(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let key = param_string(params, "key");
        let value = params.get("value").cloned().unwrap_or(Value::Null);
        match key.as_str() {
            "model" => {
                let session_id = param_string(params, "session_id");
                if session_id.is_empty() {
                    return Err(RpcError::new(
                        SESSION_NOT_LIVE,
                        "config.set model requires a live session",
                    ));
                }
                let session = self.resolve_live(params)?;
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "model value required"))?;
                let (model, provider) = parse_model_value(raw)?;
                let was_running = lock(&session.state).running;
                let (model, provider) = self
                    .apply_model_change(&session, Some(model), provider)
                    .await?;
                Ok(json!({
                    "key": "model",
                    "value": model,
                    "provider": provider,
                    "scope": "session",
                    "deferred": was_running,
                }))
            }
            "reasoning" => {
                let session_id = param_string(params, "session_id");
                if session_id.is_empty() {
                    return Err(RpcError::new(
                        SESSION_NOT_LIVE,
                        "config.set reasoning requires a live session",
                    ));
                }
                let session = self.resolve_live(params)?;
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "reasoning value required"))?;
                let value = self.apply_reasoning_change(&session, raw).await?;
                Ok(json!({
                    "key": "reasoning",
                    "value": value,
                    "scope": "session",
                }))
            }
            "busy" => {
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if raw.is_empty() || raw == "status" {
                    return Ok(json!({
                        "key": "busy",
                        "value": self.busy_input_mode().await,
                    }));
                }
                if !matches!(raw.as_str(), "queue" | "steer" | "interrupt") {
                    return Err(RpcError::new(
                        TEXT_REQUIRED,
                        format!("unknown busy mode: {}", value.as_str().unwrap_or_default()),
                    ));
                }
                let root = self.inner.profile_root.clone();
                let mode = raw.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root,
                        "display",
                        "busy_input_mode",
                        &mode,
                    )
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| {
                    RpcError::new(
                        SESSION_OPERATION_FAILED,
                        format!("write config failed: {error}"),
                    )
                })?;
                Ok(json!({"key": "busy", "value": raw, "scope": "global"}))
            }
            other => Err(RpcError::new(
                TEXT_REQUIRED,
                format!("unknown config key: {other}"),
            )),
        }
    }

    async fn session_mutate(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let operation = param_string(params, "operation");
        if operation.is_empty() {
            return Err(RpcError::new(TEXT_REQUIRED, "operation is required"));
        }
        let payload = params
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let session = self.resolve_live(params)?;
        match operation.as_str() {
            "model" => {
                let model = payload
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "model is required"))?
                    .to_owned();
                let provider = payload
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|provider| !provider.is_empty())
                    .map(str::to_owned);
                let (model, provider) = self
                    .apply_model_change(&session, Some(model), provider)
                    .await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "model",
                    "revision": null,
                    "model": model,
                    "provider": provider,
                    "value": model,
                }))
            }
            "reasoning" => {
                let raw = payload
                    .get("effort")
                    .or_else(|| payload.get("reasoning"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|effort| !effort.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "effort is required"))?;
                let value = self.apply_reasoning_change(&session, raw).await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "reasoning",
                    "revision": null,
                    "value": value,
                    "reasoning_effort": value,
                }))
            }
            "branch" => {
                let mut branch_params = payload;
                branch_params.insert("session_id".to_owned(), json!(session.id));
                let child = self.session_branch(&branch_params, peer, false).await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "branch",
                    "revision": null,
                    "branched_session_id": child.get("session_id").cloned().unwrap_or(Value::Null),
                    "title": child.get("title").cloned().unwrap_or(Value::Null),
                    "message_count": child.get("message_count").cloned().unwrap_or(Value::Null),
                }))
            }
            "rewind" => {
                if lock(&session.state).running {
                    return Err(RpcError::new(SESSION_BUSY, "session busy"));
                }
                let turns = payload
                    .get("turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let sid: SessionId = session
                    .id
                    .parse()
                    .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
                let mut sqlite = SqliteSession::open(self.inner.profile_root.clone(), sid, true)
                    .await
                    .map_err(|error| {
                        RpcError::new(SESSION_OPERATION_FAILED, format!("rewind failed: {error}"))
                    })?;
                let rewound = sqlite.rewind_user_turns(turns).await.map_err(|error| {
                    RpcError::new(SESSION_OPERATION_FAILED, format!("rewind failed: {error}"))
                })?;
                let messages = sqlite.load().await.unwrap_or_default();
                drop(sqlite);
                {
                    let mut state = lock(&session.state);
                    state.messages = messages;
                    state.last_active = now_secs();
                }
                Ok(json!({
                    "session_id": session.id,
                    "operation": "rewind",
                    "revision": null,
                    "turns_undone": rewound.turns_undone,
                    "removed": rewound.removed.len(),
                }))
            }
            other => Err(RpcError::new(
                TEXT_REQUIRED,
                format!("unknown session.mutate operation: {other}"),
            )),
        }
    }

    fn emit_cancels(&self, notices: Vec<CancelNotice>) {
        for notice in notices {
            self.emit(
                &notice.session_id,
                "request.cancel",
                Some(json!({
                    "id": notice.id,
                    "method": notice.method,
                    "reason": notice.reason,
                })),
            );
        }
    }

    fn cancel_pending(&self, id: &str, reason: &str) {
        if let Some(notice) = self.inner.requests.cancel_request(id, reason) {
            self.emit_cancels(vec![notice]);
        }
    }

    fn prompt_client_for(
        &self,
        session_id: &str,
        peer_id: Option<u64>,
    ) -> Option<Arc<dyn PromptClient>> {
        let peer_id = peer_id.filter(|id| self.inner.requests.is_answerable(*id))?;
        Some(Arc::new(RpcPromptClient {
            server: self.clone(),
            session_id: session_id.to_owned(),
            peer_id: Some(peer_id),
        }))
    }

    async fn ask_request(
        &self,
        session_id: &str,
        peer_id: Option<u64>,
        method: &str,
        params: Value,
        qids: Option<Vec<String>>,
        timeout: Option<Duration>,
    ) -> PromptResolution {
        let Some(peer_id) = peer_id else {
            return PromptResolution::Unavailable;
        };
        if !self.inner.requests.is_answerable(peer_id) {
            return PromptResolution::Unavailable;
        }
        let peer = lock(&self.inner.peers).get(&peer_id).cloned();
        let Some(peer) = peer else {
            return PromptResolution::Unavailable;
        };
        let Some((id, wire_params, mut receiver)) = self
            .inner
            .requests
            .register(session_id, method, params, peer_id, qids)
        else {
            return PromptResolution::Unavailable;
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": wire_params,
        });
        let guard = PendingRequestGuard {
            server: self.clone(),
            id: id.clone(),
        };
        if let Err(error) = peer.tx.try_send(frame) {
            if matches!(error, mpsc::error::TrySendError::Full(_)) {
                peer.closed.cancel();
            }
            self.cancel_pending(&id, "interrupted");
            return PromptResolution::Unavailable;
        }
        let resolution = match timeout {
            Some(limit) => match tokio::time::timeout(limit, &mut receiver).await {
                Ok(resolution) => resolution.unwrap_or(PromptResolution::Unavailable),
                Err(_) => {
                    self.cancel_pending(&id, "timeout");
                    match receiver.try_recv() {
                        Ok(resolution) => resolution,
                        Err(_) => PromptResolution::Cancelled {
                            reason: "timeout".to_owned(),
                            locked: BTreeMap::new(),
                        },
                    }
                }
            },
            None => receiver.await.unwrap_or(PromptResolution::Unavailable),
        };
        drop(guard);
        resolution
    }

    async fn busy_input_mode(&self) -> String {
        let root = self.inner.profile_root.clone();
        tokio::task::spawn_blocking(move || {
            let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
            hermes_config::document::merged_config(&raw)
                .ok()
                .and_then(|config| {
                    hermes_config::document::get_path(&config, "display.busy_input_mode")
                        .ok()
                        .flatten()
                        .cloned()
                })
                .and_then(|value| value.as_str().map(str::to_owned))
                .map(|mode| mode.trim().to_ascii_lowercase())
                .filter(|mode| matches!(mode.as_str(), "queue" | "steer" | "interrupt"))
                .unwrap_or_else(|| "interrupt".to_owned())
        })
        .await
        .unwrap_or_else(|_| "interrupt".to_owned())
    }

    fn next_queued_turn(
        &self,
        session: &Arc<LiveSession>,
    ) -> Option<(TurnRunRequest, CancellationToken)> {
        let (text, peer_id, cwd, source, title, model, provider, reasoning_effort, cancel, steer) = {
            let mut state = lock(&session.state);
            if state.running || state.cancel.is_some() {
                return None;
            }
            let queued = state.queued.pop_front()?;
            let cancel = CancellationToken::new();
            let steer = SteerQueue::default();
            state.running = true;
            state.turn_started_at = Some(now_secs());
            state.last_active = now_secs();
            state.cancel = Some(cancel.clone());
            state.steer = Some(steer.clone());
            (
                queued.text,
                queued.peer_id,
                state.cwd.clone(),
                state.source.clone(),
                state.title.clone(),
                state.model.clone(),
                state.provider.clone(),
                state.reasoning_effort.clone(),
                cancel,
                steer,
            )
        };
        let session_id = session.id.parse::<SessionId>().ok()?;
        let prompts = self.prompt_client_for(&session.id, peer_id);
        Some((
            TurnRunRequest {
                session_id,
                cwd,
                source,
                title,
                text,
                model,
                provider,
                reasoning_effort: (!reasoning_effort.is_empty()).then_some(reasoning_effort),
                steer,
                prompts,
            },
            cancel,
        ))
    }

    fn clarify_lock(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let request_id = param_string(params, "request_id");
        let question_id = param_string(params, "question_id");
        if request_id.is_empty() || question_id.is_empty() {
            return Err(RpcError::new(
                TEXT_REQUIRED,
                "request_id and question_id required",
            ));
        }
        let answer = lock_answer_value(params.get("answer"));
        match self
            .inner
            .requests
            .lock_answer(&request_id, &question_id, answer)
        {
            Ok(LockOutcome::Expired) => Ok(json!({ "status": "expired" })),
            Ok(LockOutcome::Remaining(remaining)) => {
                Ok(json!({ "status": "ok", "remaining": remaining }))
            }
            Err(message) => Err(RpcError::new(TEXT_REQUIRED, message)),
        }
    }

    fn request_answer(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let id = param_string(params, "id");
        let result = params.get("result").filter(|value| value.is_object());
        let (Some(id), Some(result)) = (Some(id).filter(|id| !id.is_empty()), result) else {
            return Err(RpcError::new(
                TEXT_REQUIRED,
                "id and an object result required",
            ));
        };
        let answered = self.inner.requests.answer_by_id(&id, result.clone());
        Ok(json!({ "status": if answered { "ok" } else { "expired" } }))
    }

    fn approval_pending(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let approvals = self.inner.requests.open_params(&session.id, "approval");
        Ok(json!({ "approvals": approvals }))
    }

    fn approval_received(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let request_id = param_string(params, "request_id");
        if request_id.is_empty() {
            return Err(RpcError::new(SESSION_ID_REQUIRED, "request_id required"));
        }
        let acknowledged = self
            .inner
            .requests
            .open_params(&session.id, "approval")
            .iter()
            .any(|approval| {
                approval.get("request_id").and_then(Value::as_str) == Some(&request_id)
            });
        Ok(json!({ "acknowledged": acknowledged }))
    }

    fn approval_respond(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let choice = params
            .get("choice")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|choice| !choice.is_empty())
            .unwrap_or("deny")
            .to_ascii_lowercase();
        if !matches!(choice.as_str(), "once" | "session" | "always" | "deny") {
            return Err(RpcError::new(
                TEXT_REQUIRED,
                "invalid approval choice; expected once, session, always or deny",
            ));
        }
        let request_id = param_string(params, "request_id");
        let request_id = (!request_id.is_empty()).then_some(request_id);
        let result = json!({ "choice": choice, "all": param_flag(params, "all") });
        let resolved = if param_flag(params, "all") && request_id.is_none() {
            let ids: Vec<String> = self
                .inner
                .requests
                .open_params(&session.id, "approval")
                .iter()
                .filter_map(|approval| {
                    approval
                        .get("request_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            let mut count = 0;
            for id in ids {
                count +=
                    self.inner
                        .requests
                        .resolve_approval(&session.id, Some(&id), result.clone());
            }
            count
        } else {
            self.inner
                .requests
                .resolve_approval(&session.id, request_id.as_deref(), result)
        };
        Ok(json!({ "resolved": resolved }))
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
        let busy_mode = self.busy_input_mode().await;
        let cancel = CancellationToken::new();
        let (cwd, source, title, model, provider, reasoning_effort, steer) = {
            let mut state = lock(&session.state);
            if state.running {
                if param_flag(params, "queued") || busy_mode == "queue" {
                    if state.queued.len() >= 16 {
                        return Err(RpcError::new(SESSION_BUSY, "session busy"));
                    }
                    state.queued.push_back(QueuedPrompt {
                        text,
                        peer_id: peer.map(|peer| peer.id),
                    });
                    return Ok((json!({ "status": "queued" }), None));
                }
                if busy_mode == "steer"
                    && let Some(steer) = &state.steer
                    && steer.push(&text)
                {
                    return Ok((json!({ "status": "steered" }), None));
                }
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
                state.reasoning_effort.clone(),
                steer,
            )
        };
        self.subscribe(peer, &session.id);
        let session_id: SessionId = session
            .id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let prompts = self.prompt_client_for(&session.id, peer.map(|peer| peer.id));
        let request = TurnRunRequest {
            session_id,
            cwd,
            source,
            title,
            text,
            model,
            provider,
            reasoning_effort: (!reasoning_effort.is_empty()).then_some(reasoning_effort),
            steer,
            prompts,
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
        let mut next = Some((request, cancel));
        while let Some((request, cancel)) = next.take() {
            self.clone()
                .run_one_streaming_turn(Arc::clone(&session), request, cancel)
                .await;
            if self.live_session(&session.id).is_none() {
                break;
            }
            next = self.next_queued_turn(&session);
        }
    }

    async fn run_one_streaming_turn(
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

struct BranchSeed {
    parent_key: String,
    history: Vec<Message>,
    title: Option<String>,
    source: String,
    cwd: String,
    model: Option<String>,
    provider: Option<String>,
    reasoning_effort: String,
    idempotency_key: Option<String>,
}

struct PendingRequestGuard {
    server: RpcServer,
    id: String,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        self.server.cancel_pending(&self.id, "interrupted");
    }
}

/// Bridges runtime/tool prompt hooks onto pinned server→client JSON-RPC requests.
struct RpcPromptClient {
    server: RpcServer,
    session_id: String,
    peer_id: Option<u64>,
}

#[async_trait]
impl PromptClient for RpcPromptClient {
    async fn approval(
        &self,
        _session: &SessionId,
        request: &ApprovalRequest<'_>,
        timeout: Duration,
    ) -> PromptChoice {
        let (allow_session, allow_permanent) = match request.scope {
            ApprovalScope::Once => (false, false),
            ApprovalScope::Session(_) => (true, false),
            ApprovalScope::Permanent(_) => (true, true),
        };
        let choices: Vec<&str> = if !allow_session {
            vec!["once", "deny"]
        } else if allow_permanent {
            vec!["once", "session", "always", "deny"]
        } else {
            vec!["once", "session", "deny"]
        };
        let params = json!({
            "command": request.description,
            "description": request.description,
            "choices": choices,
            "allow_session": allow_session,
            "allow_permanent": allow_permanent,
            "smart_denied": false,
            "tool_name": request.tool_name,
            "gateway_session_id": _session.as_str(),
            "kind": "command",
        });
        let deadline = if timeout > Duration::from_millis(10) {
            timeout - Duration::from_millis(10)
        } else {
            timeout
        };
        match self
            .server
            .ask_request(
                &self.session_id,
                self.peer_id,
                "approval",
                params,
                None,
                Some(deadline),
            )
            .await
        {
            PromptResolution::Answered(value) => match value
                .get("choice")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("deny")
            {
                "once" => PromptChoice::Once,
                "session" if allow_session => PromptChoice::Session,
                "always" if allow_permanent => PromptChoice::Always,
                _ => PromptChoice::Deny,
            },
            PromptResolution::Cancelled { reason, .. } if reason == "timeout" => {
                PromptChoice::TimedOut
            }
            PromptResolution::Declined
            | PromptResolution::Cancelled { .. }
            | PromptResolution::Unavailable => PromptChoice::Unavailable,
        }
    }

    async fn clarify(
        &self,
        questions: &[ToolClarifyQuestion],
        timeout: Option<Duration>,
    ) -> ClarifyReply {
        let qids: Vec<String> = questions
            .iter()
            .map(|question| question.qid.clone())
            .collect();
        let wire: Vec<Value> = questions
            .iter()
            .map(|question| {
                json!({
                    "qid": question.qid,
                    "question": question.question,
                    "choices": question.choices,
                    "multi_select": question.multi_select,
                })
            })
            .collect();
        let resolution = self
            .server
            .ask_request(
                &self.session_id,
                self.peer_id,
                "clarify",
                json!({ "questions": wire }),
                Some(qids),
                timeout,
            )
            .await;
        let mut reply = ClarifyReply {
            answers: std::collections::HashMap::new(),
            outcome: "cancelled".to_owned(),
            notice: None,
        };
        match resolution {
            PromptResolution::Answered(value) => {
                if let Some(answers) = value.get("answers").and_then(Value::as_object) {
                    for (qid, answer) in answers {
                        match answer {
                            Value::String(text) => {
                                reply.answers.insert(qid.clone(), Some(text.clone()));
                            }
                            Value::Null => {
                                reply.answers.insert(qid.clone(), None);
                            }
                            other => {
                                reply.answers.insert(qid.clone(), Some(other.to_string()));
                            }
                        }
                    }
                }
                if let Some(outcome) = value.get("outcome").and_then(Value::as_str) {
                    reply.outcome = outcome.to_owned();
                }
            }
            PromptResolution::Declined | PromptResolution::Unavailable => {
                reply.outcome = "undelivered".to_owned();
                reply.notice = Some("The clarify prompt could not be delivered.".to_owned());
            }
            PromptResolution::Cancelled { reason, locked } => {
                for (qid, answer) in locked {
                    reply.answers.insert(qid, answer);
                }
                reply.outcome = if reason == "timeout" {
                    "timed_out".to_owned()
                } else {
                    "cancelled".to_owned()
                };
                if reason == "timeout" {
                    reply.notice =
                        Some("The user did not respond before the time limit.".to_owned());
                }
            }
        }
        reply
    }

    async fn prompt_value(&self, method: &str, params: Value, timeout: Duration) -> Option<String> {
        let resolution = self
            .server
            .ask_request(
                &self.session_id,
                self.peer_id,
                method,
                params,
                None,
                Some(timeout),
            )
            .await;
        match resolution {
            PromptResolution::Answered(value) => value
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
    }
}

fn create_reasoning_effort(params: &Map<String, Value>) -> String {
    let raw = params
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return String::new();
    }
    hermes_config::model::parse_reasoning_effort_value(raw)
        .map(|config| match config {
            hermes_config::model::ReasoningConfig::Disabled => "none".to_owned(),
            hermes_config::model::ReasoningConfig::Effort(level) => level.to_ascii_lowercase(),
        })
        .unwrap_or_default()
}

fn visible_branch_history(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content } if !content.trim().is_empty() => Some(message.clone()),
            Message::Assistant { content, reasoning } if !content.trim().is_empty() => {
                Some(Message::Assistant {
                    content: content.clone(),
                    reasoning: reasoning.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn parse_model_value(raw: &str) -> Result<(String, Option<String>), RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::new(TEXT_REQUIRED, "model value required"));
    }
    if trimmed.eq_ignore_ascii_case("reset") {
        return Ok((String::new(), None));
    }
    let mut tokens = trimmed.split_whitespace();
    let model = tokens.next().unwrap_or_default().to_owned();
    let mut provider = None;
    while let Some(token) = tokens.next() {
        match token {
            "--provider" => {
                let Some(value) = tokens.next() else {
                    return Err(RpcError::new(
                        TEXT_REQUIRED,
                        "--provider requires a provider name",
                    ));
                };
                provider = Some(value.to_owned());
            }
            "--session" => {}
            other => {
                return Err(RpcError::new(
                    TEXT_REQUIRED,
                    format!("unsupported model option in config.set: {other}"),
                ));
            }
        }
    }
    Ok((model, provider))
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
        "session.redirect" => Some(&["session_id", "profile", "text"]),
        "session.branch" | "session.fork" => {
            Some(&["session_id", "profile", "name", "count", "idempotency_key"])
        }
        "session.branch_whole" => {
            Some(&["session_id", "profile", "name", "count", "idempotency_key"])
        }
        "session.branch_stored" => Some(&[
            "parent_session_id",
            "profile",
            "cols",
            "source",
            "cwd",
            "idempotency_key",
        ]),
        "session.mutate" => Some(&[
            "session_id",
            "profile",
            "request_id",
            "expected_revision",
            "operation",
            "payload",
            "expected_generation",
        ]),
        "config.get" => Some(&["profile", "key", "session_id"]),
        "config.set" => Some(&[
            "profile",
            "key",
            "value",
            "session_id",
            "scope",
            "confirm_expensive_model",
        ]),
        "clarify.lock" => Some(&["request_id", "question_id", "answer", "profile"]),
        "request.answer" => Some(&["id", "result", "profile"]),
        "approval.pending" => Some(&["session_id", "profile"]),
        "approval.received" => Some(&["session_id", "profile", "request_id"]),
        "approval.respond" => Some(&[
            "session_id",
            "profile",
            "choice",
            "all",
            "request_id",
            "reason",
        ]),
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
