//! ACP Agent server core over newline-delimited JSON-RPC 2.0.
//!
//! The server owns ACP session state, streams `session/update` notifications from the native turn
//! event channel, bridges runtime approvals to `session/request_permission`, replays persisted
//! history on `session/load`/`session/resume`, and cleans sessions up on disconnect.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hermes_config::model::ModelConfig;
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_rpc::backend::{CompressRunRequest, PromptClient, RouteInfo, TurnOutcome};
use hermes_runtime::SteerQueue;
use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};
use hermes_sqlite::{
    SessionFilters, SessionPatch, SessionRoute, get_session_api, list_sessions,
    merge_session_model_config, patch_session_api, session_history_messages, session_model_config,
    set_session_route, set_session_title,
};
use hermes_tools::clarify::{ClarifyQuestion, ClarifyReply};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::commands as slash_commands;
use crate::content::{NormalizedPrompt, normalize_prompt_blocks, prompt_display_text};
use crate::editor_mcp::{
    EditorMcpSelection, EditorMcpServer, ValidatedEditorMcp, validate_editor_mcp_config,
};
use crate::elicitation::{
    ELICITATION_METHOD, build_clarify_elicitation, capabilities_support_form_elicitation,
    parse_elicitation_response,
};
use crate::fs::{FsCapability, LocalFsCapability};
use crate::logging::{AcpLogger, redact_log_line};
use crate::model_catalog::{
    ModelCatalogSource, context_window, estimate_context_tokens, model_state_with_source,
    validate_model_choice,
};
use crate::permissions::{
    ApprovalPrompt, PermissionOutcome, PermissionRequest, build_permission_tool_call,
    build_request_permission_params, close_permission_tool_call, map_outcome_to_choice,
    next_permission_tool_call_id, parse_permission_response,
};
use crate::protocol::{
    AUTH_REQUIRED, ERROR_KIND_SESSION_BUSY, PROTOCOL_VERSION, RpcError, RpcRequest, acp_error,
    acp_invalid_params, acp_method_not_found, acp_parse_error, acp_session_busy, acp_success,
    acp_typed_error, error_frame, normalize_acp_request, optional_string, required_string,
};
use crate::runner::{AcpRunner, AcpTurnRequest, ProfileTurnRunner};
use crate::session_config::{
    EDIT_APPROVAL_POLICY_CONFIG_ID, REASONING_CONFIG_ID, SERVICE_TIER_CONFIG_ID,
    config_options as build_config_options, effective_service_tier, mode_for_policy,
    reasoning_value, service_tier_supported, service_tier_value,
};
use crate::staging::{RemoteImageFetcher, stage_prompt_images};
use crate::updates::{
    AssistantMessageIdAllocator, agent_message_update, history_updates, session_info_update,
    thought_update, tool_complete_update, tool_start_update, usage_update, user_message_update,
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const LIST_SESSIONS_PAGE_SIZE: usize = 50;
const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_UNACKED: usize = 64;
const MAX_LOST: usize = 256;
const MAX_QUEUED_PROMPTS: usize = 64;

/// Bounded per-session `session/update` replay retention for reconnecting WebSocket viewers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayReplayLimits {
    pub max_events: usize,
    pub max_bytes: usize,
}

impl Default for RelayReplayLimits {
    fn default() -> Self {
        Self {
            max_events: 512,
            max_bytes: 4 * 1024 * 1024,
        }
    }
}

struct ReplayEvent {
    seq: u64,
    params: Value,
    size: usize,
}

#[derive(Default)]
struct SessionReplay {
    next_seq: u64,
    evicted_through: u64,
    events: VecDeque<ReplayEvent>,
    bytes: usize,
}

impl SessionReplay {
    fn record(&mut self, params: Value, max_events: usize, max_bytes: usize) -> u64 {
        let seq = self.next_seq + 1;
        self.next_seq = seq;
        let size = serde_json::to_vec(&params).map_or(0, |bytes| bytes.len());
        if size > max_bytes {
            self.events.clear();
            self.bytes = 0;
            self.evicted_through = seq;
            return seq;
        }
        self.events.push_back(ReplayEvent { seq, params, size });
        self.bytes = self.bytes.saturating_add(size);
        while self.events.len() > max_events.max(1) || self.bytes > max_bytes.max(1) {
            let Some(evicted) = self.events.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.size);
            self.evicted_through = self.evicted_through.max(evicted.seq);
        }
        seq
    }
}

struct ReplayState {
    epoch: String,
    sessions: HashMap<String, SessionReplay>,
}

impl ReplayState {
    fn new() -> Self {
        Self {
            epoch: Uuid::new_v4().simple().to_string(),
            sessions: HashMap::new(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Modes exposed by `session/new` (edit approval policy, upstream `acp_adapter/modes.py`).
pub const MODES: &[(&str, &str, &str)] = &[
    ("default", "Default", "Ask before edits."),
    (
        "accept_edits",
        "Accept Edits",
        "Auto-allow workspace and temp-dir edits; still asks for sensitive paths.",
    ),
    (
        "dont_ask",
        "Don't Ask",
        "Auto-allow file edits for this session except sensitive paths.",
    ),
];
const DEFAULT_MODE: &str = "default";

fn mode_for_policy_compat(policy: &str) -> &'static str {
    match policy.trim() {
        "workspace_session" => "accept_edits",
        "session" => "dont_ask",
        _ => mode_for_policy(policy),
    }
}

impl ClientCapabilities {
    fn fs_read(&self) -> bool {
        self.fs_read
    }

    fn fs_write(&self) -> bool {
        self.fs_write
    }

    fn terminal(&self) -> bool {
        self.terminal
    }

    fn elicitation_form(&self) -> bool {
        self.elicitation_form
    }

    fn client_name(&self) -> Option<&str> {
        self.client_name.as_deref()
    }
}

fn modes_value(current: &str) -> Value {
    let current = if MODES.iter().any(|(id, _, _)| *id == current) {
        current
    } else {
        DEFAULT_MODE
    };
    let available: Vec<Value> = MODES
        .iter()
        .map(|(id, name, description)| json!({"id": id, "name": name, "description": description}))
        .collect();
    json!({
        "currentModeId": current,
        "availableModes": available,
    })
}

#[derive(Clone)]
pub struct AcpServerConfig {
    pub profile_root: Option<PathBuf>,
    pub approval_prompt: Option<Arc<dyn ApprovalPrompt>>,
    /// Optional host file capability; `None` uses the client-advertised `fs/*` capability when
    /// available and otherwise confines access to the session cwd with [`LocalFsCapability`].
    pub fs: Option<Arc<dyn FsCapability>>,
    pub provider: Option<String>,
    pub version: String,
    pub logger: AcpLogger,
    /// Whether editor-supplied `mcpServers` selections are accepted (validated and fingerprinted).
    pub allow_editor_mcp: bool,
    pub replay_limits: RelayReplayLimits,
    /// Optional live/cached model catalog seam; `None` uses the profile's on-disk cache only.
    pub model_catalog: Option<Arc<dyn ModelCatalogSource>>,
    /// Optional remote image fetch seam for ACP prompt `http(s)` image URLs; `None` uses the
    /// shared SSRF/redirect/size guarded media downloader.
    pub remote_image_fetcher: Option<Arc<dyn RemoteImageFetcher>>,
}

impl Default for AcpServerConfig {
    fn default() -> Self {
        Self {
            profile_root: None,
            approval_prompt: None,
            fs: None,
            provider: None,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            logger: AcpLogger::default(),
            allow_editor_mcp: true,
            replay_limits: RelayReplayLimits::default(),
            model_catalog: None,
            remote_image_fetcher: None,
        }
    }
}

impl AcpServerConfig {
    pub fn with_profile_root(mut self, root: PathBuf) -> Self {
        self.profile_root = Some(root);
        self
    }

    pub fn with_approval_prompt(mut self, prompt: Arc<dyn ApprovalPrompt>) -> Self {
        self.approval_prompt = Some(prompt);
        self
    }

    pub fn with_fs(mut self, fs: Arc<dyn FsCapability>) -> Self {
        self.fs = Some(fs);
        self
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    pub fn with_logger(mut self, logger: AcpLogger) -> Self {
        self.logger = logger;
        self
    }

    pub fn with_editor_mcp_allowed(mut self, allowed: bool) -> Self {
        self.allow_editor_mcp = allowed;
        self
    }

    pub fn with_replay_limits(mut self, limits: RelayReplayLimits) -> Self {
        self.replay_limits = limits;
        self
    }

    pub fn with_model_catalog(mut self, catalog: Arc<dyn ModelCatalogSource>) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_remote_image_fetcher(mut self, fetcher: Arc<dyn RemoteImageFetcher>) -> Self {
        self.remote_image_fetcher = Some(fetcher);
        self
    }
}

#[derive(Clone, Default)]
struct ClientCapabilities {
    fs_read: bool,
    fs_write: bool,
    terminal: bool,
    elicitation_form: bool,
    client_name: Option<String>,
}

struct SessionState {
    id: String,
    inner: Mutex<SessionInner>,
}

struct CommandOpGuard<'a> {
    session: &'a SessionState,
}

impl Drop for CommandOpGuard<'_> {
    fn drop(&mut self) {
        lock(&self.session.inner).command_op = false;
    }
}

struct SessionInner {
    cwd: PathBuf,
    mode: String,
    command_op: bool,
    drain_active: bool,
    model: String,
    provider: String,
    config: HashMap<String, String>,
    history: Vec<Message>,
    title: Option<String>,
    usage: TokenUsage,
    last_context_tokens: u64,
    running: bool,
    cancel: Option<CancellationToken>,
    current_prompt_text: String,
    interrupted_prompt_text: String,
    active_input_id: Option<String>,
    queued: VecDeque<String>,
    steer: SteerQueue,
    message_ids: AssistantMessageIdAllocator,
    last_active: f64,
    editor_mcp: Option<EditorMcpSelection>,
    editor_mcp_servers: Vec<EditorMcpServer>,
    /// Current internal Hermes head when a runner reports a compression rotation.
    current_hermes_session_id: Option<String>,
}

impl SessionInner {
    fn new(cwd: PathBuf, route: &RouteInfo) -> Self {
        Self {
            cwd,
            mode: DEFAULT_MODE.to_owned(),
            command_op: false,
            drain_active: false,
            model: route.model.clone(),
            provider: route.provider.clone(),
            config: HashMap::new(),
            history: Vec::new(),
            title: None,
            usage: TokenUsage::default(),
            last_context_tokens: 0,
            running: false,
            cancel: None,
            current_prompt_text: String::new(),
            interrupted_prompt_text: String::new(),
            active_input_id: None,
            queued: VecDeque::new(),
            steer: SteerQueue::default(),
            message_ids: AssistantMessageIdAllocator::new(),
            last_active: now_secs(),
            editor_mcp: None,
            editor_mcp_servers: Vec::new(),
            current_hermes_session_id: None,
        }
    }
}

#[derive(Clone)]
struct UnackedPrompt {
    fingerprint: String,
    input_id: String,
    completed: Option<CachedCompletion>,
}

#[derive(Clone)]
struct CachedCompletion {
    result: Value,
    final_text: Option<String>,
}

#[derive(Clone)]
struct LostTurn {
    admission_id: String,
}

#[derive(Default)]
struct UnackedState {
    entries: HashMap<String, UnackedPrompt>,
    order: VecDeque<String>,
}

#[derive(Default)]
struct LostState {
    entries: HashMap<String, LostTurn>,
    order: VecDeque<String>,
}

#[derive(Clone, Debug)]
enum ClientRequestError {
    Unavailable,
    Timeout,
    Rpc(RpcError),
}

struct PendingClientRequest {
    sender: oneshot::Sender<Result<Value, RpcError>>,
    session_id: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingPermission {
    session_id: String,
    viewers: Vec<u64>,
    option_ids: Vec<String>,
}

struct Connection {
    id: u64,
    tx: mpsc::UnboundedSender<Value>,
    pending: Mutex<HashMap<String, PendingClientRequest>>,
    next_request_id: AtomicU64,
    closed: CancellationToken,
}

impl Connection {
    fn new(id: u64, tx: mpsc::UnboundedSender<Value>, closed: CancellationToken) -> Self {
        Self {
            id,
            tx,
            pending: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            closed,
        }
    }

    fn send_frame(&self, frame: Value) -> bool {
        !self.closed.is_cancelled() && self.tx.send(frame).is_ok()
    }

    fn send_notification(&self, method: &str, params: Value) -> bool {
        self.send_frame(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn resolve_response(&self, frame: &Value) {
        let Some(id) = frame.get("id") else {
            return;
        };
        let key = id.to_string();
        let Some(pending) = lock(&self.pending).remove(&key) else {
            return;
        };
        let result = if let Some(error) = frame.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603) as i32;
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("client request failed")
                .to_owned();
            let mut rpc_error = RpcError::new(code, message);
            if let Some(data) = error.get("data") {
                rpc_error = rpc_error.with_data(data.clone());
            }
            Err(rpc_error)
        } else {
            Ok(frame.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = pending.sender.send(result);
    }

    fn start_request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Option<(String, oneshot::Receiver<Result<Value, RpcError>>)> {
        if self.closed.is_cancelled() {
            return None;
        }
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let key = Value::from(id).to_string();
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(
            key.clone(),
            PendingClientRequest {
                sender,
                session_id: session_id.map(str::to_owned),
            },
        );
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if self.tx.send(frame).is_err() {
            lock(&self.pending).remove(&key);
            return None;
        }
        Some((key, receiver))
    }

    fn withdraw_request(&self, key: &str) {
        lock(&self.pending).remove(key);
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, ClientRequestError> {
        let Some((key, receiver)) = self.start_request(method, params, session_id) else {
            return Err(ClientRequestError::Unavailable);
        };
        match tokio::time::timeout(timeout, receiver).await {
            Err(_) => {
                lock(&self.pending).remove(&key);
                Err(ClientRequestError::Timeout)
            }
            Ok(Err(_)) => Err(ClientRequestError::Unavailable),
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(ClientRequestError::Rpc(error)),
        }
    }

    fn cancel_session(&self, session_id: &str) {
        lock(&self.pending).retain(|_, pending| {
            !pending
                .session_id
                .as_deref()
                .is_some_and(|id| id == session_id)
        });
    }

    fn close(&self) {
        self.closed.cancel();
        lock(&self.pending).clear();
    }
}

struct Inner {
    runner: Arc<dyn AcpRunner>,
    config: AcpServerConfig,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    connections: Mutex<HashMap<u64, Arc<Connection>>>,
    viewers: Mutex<HashMap<String, HashSet<u64>>>,
    prompt_connections: Mutex<HashMap<String, Arc<Connection>>>,
    replay: Mutex<ReplayState>,
    next_connection_id: AtomicU64,
    client_capabilities: Mutex<ClientCapabilities>,
    unacked: Mutex<UnackedState>,
    lost: Mutex<LostState>,
    pending_permissions: Mutex<HashMap<String, PendingPermission>>,
}

#[derive(Clone)]
pub struct AcpServer {
    inner: Arc<Inner>,
}

impl AcpServer {
    pub fn new(runner: Arc<dyn AcpRunner>, config: AcpServerConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                runner,
                config,
                sessions: Mutex::new(HashMap::new()),
                connections: Mutex::new(HashMap::new()),
                viewers: Mutex::new(HashMap::new()),
                prompt_connections: Mutex::new(HashMap::new()),
                replay: Mutex::new(ReplayState::new()),
                next_connection_id: AtomicU64::new(1),
                client_capabilities: Mutex::new(ClientCapabilities::default()),
                unacked: Mutex::new(UnackedState::default()),
                lost: Mutex::new(LostState::default()),
                pending_permissions: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Build a server backed by the profile's native turn runner (`hermes-rpc` profile backend).
    pub fn with_profile_backend(profile_root: PathBuf) -> Self {
        let runner = Arc::new(ProfileTurnRunner::new(profile_root.clone()));
        let config = AcpServerConfig::default().with_profile_root(profile_root);
        Self::new(runner, config)
    }

    /// Build a server whose native runner replays a scripted fixture instead of calling a model.
    pub fn with_fixture(profile_root: PathBuf, fixture: PathBuf) -> Self {
        let runner = Arc::new(ProfileTurnRunner::new(profile_root.clone()).with_fixture(fixture));
        let config = AcpServerConfig::default().with_profile_root(profile_root);
        Self::new(runner, config)
    }

    pub fn config(&self) -> &AcpServerConfig {
        &self.inner.config
    }

    /// Number of live in-memory sessions (disconnect cleanup empties this).
    pub fn session_count(&self) -> usize {
        lock(&self.inner.sessions).len()
    }

    /// Current retained unacked submission id for a session, if any.
    pub fn retained_input_id(&self, session_id: &str) -> Option<String> {
        lock(&self.inner.unacked)
            .entries
            .get(session_id)
            .map(|entry| entry.input_id.clone())
    }

    pub fn lost_turn_id(&self, session_id: &str) -> Option<String> {
        lock(&self.inner.lost)
            .entries
            .get(session_id)
            .map(|entry| entry.admission_id.clone())
    }

    /// Stable replay epoch for this server process (rotates on restart).
    pub fn replay_epoch(&self) -> String {
        lock(&self.inner.replay).epoch.clone()
    }

    /// Credential-free relay status for gateway diagnostics/HTTP routes.
    pub fn relay_snapshot(&self) -> Value {
        let connections = lock(&self.inner.connections).len();
        let viewers = lock(&self.inner.viewers).clone();
        let pending_permissions = lock(&self.inner.pending_permissions).clone();
        let replay = lock(&self.inner.replay);
        let sessions = lock(&self.inner.sessions);
        let mut rows: Vec<Value> = sessions
            .iter()
            .map(|(session_id, session)| {
                let inner = lock(&session.inner);
                let replay_row = replay.sessions.get(session_id);
                let viewer_ids: Vec<u64> = viewers
                    .get(session_id)
                    .map(|ids| {
                        let mut ids: Vec<u64> = ids.iter().copied().collect();
                        ids.sort_unstable();
                        ids
                    })
                    .unwrap_or_default();
                let mut permission_rows: Vec<Value> = pending_permissions
                    .iter()
                    .filter(|(_, pending)| pending.session_id == *session_id)
                    .map(|(tool_call_id, pending)| {
                        json!({
                            "session_id": pending.session_id,
                            "tool_call_id": tool_call_id,
                            "viewers": pending.viewers,
                            "option_ids": pending.option_ids,
                        })
                    })
                    .collect();
                permission_rows.sort_by(|left, right| {
                    left["tool_call_id"]
                        .as_str()
                        .unwrap_or_default()
                        .cmp(right["tool_call_id"].as_str().unwrap_or_default())
                });
                json!({
                    "session_id": session_id,
                    "viewers": viewer_ids,
                    "running": inner.running,
                    "mode": inner.mode,
                    "model": inner.model,
                    "provider": inner.provider,
                    "editor_mcp": inner.editor_mcp.as_ref().map(EditorMcpSelection::meta),
                    "editor_mcp_servers": inner
                        .editor_mcp_servers
                        .iter()
                        .map(EditorMcpServer::meta)
                        .collect::<Vec<_>>(),
                    "pending_permissions": permission_rows,
                    "replay": {
                        "latest_seq": replay_row.map_or(0, |ring| ring.next_seq),
                        "evicted_through": replay_row.map_or(0, |ring| ring.evicted_through),
                        "buffered": replay_row.map_or(0, |ring| ring.events.len()),
                    },
                })
            })
            .collect();
        rows.sort_by(|left, right| {
            left["session_id"]
                .as_str()
                .unwrap_or_default()
                .cmp(right["session_id"].as_str().unwrap_or_default())
        });
        json!({
            "object": "hermes.acp.relay",
            "replay_epoch": replay.epoch,
            "connections": connections,
            "sessions": rows,
        })
    }

    /// Bounded page of the credential-free relay snapshot (`total`/`limit`/`offset`/`has_more`).
    pub fn relay_snapshot_page(&self, limit: usize, offset: usize) -> Value {
        let mut snapshot = self.relay_snapshot();
        let all = snapshot
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = all.len();
        let page: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
        let count = page.len();
        if let Some(object) = snapshot.as_object_mut() {
            object.insert("sessions".to_owned(), Value::Array(page));
            object.insert("total".to_owned(), json!(total));
            object.insert("limit".to_owned(), json!(limit));
            object.insert("offset".to_owned(), json!(offset));
            object.insert(
                "has_more".to_owned(),
                json!(offset.saturating_add(count) < total),
            );
        }
        snapshot
    }

    /// Credential-free relay snapshot row for one session (dashboard detail routes).
    pub fn relay_session(&self, session_id: &str) -> Option<Value> {
        self.relay_snapshot()
            .get("sessions")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row.get("session_id").and_then(Value::as_str) == Some(session_id))
                    .cloned()
            })
    }

    /// Advertised client capabilities captured from `initialize` (`fs.readTextFile`/`writeTextFile`).
    pub fn client_fs_capabilities(&self) -> (bool, bool) {
        let capabilities = lock(&self.inner.client_capabilities);
        (capabilities.fs_read(), capabilities.fs_write())
    }

    /// Whether the client advertised `terminal: true` in `initialize`.
    pub fn client_terminal_capability(&self) -> bool {
        lock(&self.inner.client_capabilities).terminal()
    }

    /// Whether the client advertised `elicitation.form` in `initialize`.
    pub fn client_supports_elicitation(&self) -> bool {
        lock(&self.inner.client_capabilities).elicitation_form()
    }

    /// Client implementation name captured from `initialize`, if advertised.
    pub fn client_name(&self) -> Option<String> {
        lock(&self.inner.client_capabilities)
            .client_name()
            .map(str::to_owned)
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.inner.runner.invoke_hook(name, payload).await
    }

    async fn emit_session_open(&self, session_id: &str, reason: &str, cwd: &Path) {
        let _ = self
            .invoke_hook(
                "on_session_open",
                json!({
                    "session_id": session_id,
                    "platform": "acp",
                    "reason": reason,
                    "cwd": cwd.to_string_lossy(),
                }),
            )
            .await;
    }

    fn logger(&self) -> &AcpLogger {
        &self.inner.config.logger
    }

    async fn configured_provider(&self) -> Option<String> {
        if let Some(provider) = &self.inner.config.provider {
            let provider = provider.trim().to_ascii_lowercase();
            if !provider.is_empty() {
                return Some(provider);
            }
        }
        let root = self.inner.config.profile_root.as_ref()?;
        let root = root.clone();
        tokio::task::spawn_blocking(move || detect_provider(&root))
            .await
            .ok()
            .flatten()
    }

    fn auth_methods(provider: Option<&str>) -> Vec<Value> {
        let mut methods = Vec::new();
        if let Some(provider) = provider {
            methods.push(json!({
                "id": provider,
                "name": format!("{provider} runtime credentials"),
                "description": format!(
                    "Authenticate Hermes using the currently configured {provider} runtime credentials."
                ),
            }));
        }
        methods.push(json!({
            "id": "hermes-setup",
            "name": "Configure Hermes provider",
            "type": "terminal",
            "args": ["--setup"],
            "description": "Open Hermes' interactive model/provider setup in a terminal. Use this when Hermes has not been configured on this machine yet.",
        }));
        methods
    }

    fn resolve_cwd(&self, raw: &str) -> Result<PathBuf, RpcError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(acp_invalid_params(
                "invalid params: cwd must be a non-empty string",
            ));
        }
        let path = PathBuf::from(raw);
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|error| acp_invalid_params(format!("invalid cwd: {error}")))?
                .join(path)
        };
        match path.canonicalize() {
            Ok(canonical) => {
                if !canonical.is_dir() {
                    return Err(acp_invalid_params(format!(
                        "invalid params: cwd is not a directory: {}",
                        canonical.display()
                    )));
                }
                Ok(canonical)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(error) => Err(acp_invalid_params(format!("invalid cwd: {error}"))),
        }
    }

    fn new_session_state(&self, cwd: PathBuf) -> Arc<SessionState> {
        let route = self.inner.runner.route_info();
        let id = Uuid::new_v4().to_string();
        let session = Arc::new(SessionState {
            id: id.clone(),
            inner: Mutex::new(SessionInner::new(cwd, &route)),
        });
        lock(&self.inner.sessions).insert(id, Arc::clone(&session));
        session
    }

    fn get_session(&self, session_id: &str) -> Option<Arc<SessionState>> {
        lock(&self.inner.sessions).get(session_id).cloned()
    }

    /// Persist session metadata (route, ACP mode/config, title) for an existing profile row.
    async fn persist_session_state(&self, session: &SessionState) {
        let Some(root) = self.inner.config.profile_root.clone() else {
            return;
        };
        let (cwd, model, provider, mode, config, title) = {
            let inner = lock(&session.inner);
            (
                inner.cwd.clone(),
                inner.model.trim().to_owned(),
                inner.provider.trim().to_owned(),
                inner.mode.clone(),
                inner.config.clone(),
                inner.title.clone(),
            )
        };
        let id_text = session.id.clone();
        let Ok(id) = id_text.parse::<SessionId>() else {
            return;
        };
        let root_exists = root.clone();
        let id_exists = id_text.clone();
        let stored = tokio::task::spawn_blocking(move || {
            get_session_api(&root_exists, &id_exists).ok().flatten()
        })
        .await
        .ok()
        .flatten();
        let Some(stored) = stored else {
            return;
        };
        if stored
            .source
            .as_deref()
            .is_some_and(|source| source != "acp")
        {
            return;
        }
        let _ = hermes_sqlite::set_session_identity(
            root.clone(),
            id.clone(),
            "acp",
            Some(cwd.to_string_lossy().as_ref()),
        )
        .await;
        if !model.is_empty() {
            let _ = set_session_route(
                root.clone(),
                id.clone(),
                SessionRoute {
                    model,
                    provider: (!provider.is_empty()).then_some(provider),
                    base_url: None,
                    api_mode: None,
                },
            )
            .await;
        }
        let mut acp = Map::new();
        acp.insert("mode".to_owned(), json!(mode));
        acp.insert(
            "config".to_owned(),
            Value::Object(
                config
                    .into_iter()
                    .map(|(key, value)| (key, json!(value)))
                    .collect(),
            ),
        );
        let mut patch = Map::new();
        patch.insert("acp".to_owned(), Value::Object(acp));
        let root_patch = root.clone();
        let id_patch = id_text.clone();
        let _ = tokio::task::spawn_blocking(move || {
            merge_session_model_config(&root_patch, &id_patch, &patch)
        })
        .await;
        if let Some(title) = title
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty())
        {
            let _ = set_session_title(root, id, &title).await;
        }
    }

    /// Consume the interrupted prompt text once an idle session is given follow-up guidance.
    fn take_interrupted_prompt(&self, session_id: &str) -> Option<String> {
        let session = self.get_session(session_id)?;
        let mut inner = lock(&session.inner);
        if inner.running {
            return None;
        }
        let text = std::mem::take(&mut inner.interrupted_prompt_text);
        (!text.trim().is_empty()).then_some(text)
    }

    /// Upstream `_rewrite_prompt_for_interrupt`: keep a cancelled request attached to the editor's
    /// next text-only correction (plain follow-up or idle `/steer`).
    fn rewrite_prompt_for_interrupt(&self, session_id: &str, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if let Some(rest) = trimmed.strip_prefix("/steer")
            && (rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
        {
            let guidance = rest.trim();
            if guidance.is_empty() {
                return None;
            }
            if let Some(interrupted) = self.take_interrupted_prompt(session_id) {
                return Some(attach_interrupted_prompt(&interrupted, guidance));
            }
            return Some(guidance.to_owned());
        }
        if !trimmed.starts_with('/')
            && let Some(interrupted) = self.take_interrupted_prompt(session_id)
        {
            return Some(attach_interrupted_prompt(&interrupted, trimmed));
        }
        None
    }

    fn attach_viewer(&self, session_id: &str, connection_id: u64) {
        lock(&self.inner.viewers)
            .entry(session_id.to_owned())
            .or_default()
            .insert(connection_id);
    }

    fn viewer_connections(&self, session_id: &str) -> Vec<Arc<Connection>> {
        let mut ids: Vec<u64> = lock(&self.inner.viewers)
            .get(session_id)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default();
        ids.sort_unstable();
        let connections = lock(&self.inner.connections);
        ids.into_iter()
            .filter_map(|id| connections.get(&id).cloned())
            .collect()
    }

    /// Record one `session/update` in the bounded replay ring and broadcast it to every viewer
    /// attached to the session. Returns whether at least one frame was queued.
    fn broadcast_session_update(&self, session_id: &str, update: Value) -> bool {
        let limits = self.inner.config.replay_limits;
        let params = {
            let mut replay = lock(&self.inner.replay);
            let epoch = replay.epoch.clone();
            let ring = replay.sessions.entry(session_id.to_owned()).or_default();
            let seq = ring.next_seq + 1;
            let params = json!({
                "sessionId": session_id,
                "update": update,
                "_meta": {"hermes": {"seq": seq, "replayEpoch": epoch}},
            });
            let recorded_seq = ring.record(params.clone(), limits.max_events, limits.max_bytes);
            debug_assert_eq!(recorded_seq, seq);
            params
        };
        let mut sent = false;
        for connection in self.viewer_connections(session_id) {
            sent |= connection.send_notification("session/update", params.clone());
        }
        sent
    }

    fn replay_meta(&self, session_id: &str) -> Value {
        let replay = lock(&self.inner.replay);
        let ring = replay.sessions.get(session_id);
        json!({
            "replayEpoch": replay.epoch,
            "latestSeq": ring.map_or(0, |ring| ring.next_seq),
        })
    }

    fn notify_replay_gap(
        &self,
        connection: &Connection,
        session_id: &str,
        requested_seq: u64,
        reason: &str,
    ) {
        let (epoch, latest, oldest) = {
            let replay = lock(&self.inner.replay);
            let ring = replay.sessions.get(session_id);
            (
                replay.epoch.clone(),
                ring.map_or(0, |ring| ring.next_seq),
                ring.map_or(0, |ring| ring.evicted_through.saturating_add(1)),
            )
        };
        connection.send_notification(
            "session/replay_gap",
            json!({
                "sessionId": session_id,
                "requestedSeq": requested_seq,
                "oldestSeq": oldest,
                "latestSeq": latest,
                "replayEpoch": epoch,
                "reason": reason,
            }),
        );
    }

    /// Replay retained updates after `last_seen`, or emit `session/replay_gap`. Returns whether the
    /// caller should fall back to full history replay (gap or ahead cursor).
    fn replay_since(&self, connection: &Connection, session_id: &str, last_seen: u64) -> bool {
        let (latest, evicted, events) = {
            let replay = lock(&self.inner.replay);
            let ring = replay.sessions.get(session_id);
            (
                ring.map_or(0, |ring| ring.next_seq),
                ring.map_or(0, |ring| ring.evicted_through),
                ring.map(|ring| {
                    ring.events
                        .iter()
                        .filter(|event| event.seq > last_seen)
                        .map(|event| event.params.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            )
        };
        if last_seen > latest {
            self.notify_replay_gap(connection, session_id, last_seen, "ahead");
            return true;
        }
        if last_seen < evicted {
            self.notify_replay_gap(connection, session_id, last_seen, "evicted");
            return true;
        }
        for params in events {
            if !connection.send_notification("session/update", params) {
                break;
            }
        }
        false
    }

    fn parse_last_seen(params: &Map<String, Value>) -> Option<u64> {
        let direct = params.get("lastSeenSeq").or_else(|| params.get("lastSeq"));
        let nested = params
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("hermes"))
            .and_then(Value::as_object)
            .and_then(|hermes| hermes.get("lastSeenSeq").or_else(|| hermes.get("lastSeq")));
        direct.or(nested).and_then(Value::as_u64)
    }

    fn session_editor_mcp(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Option<ValidatedEditorMcp>, RpcError> {
        let Some(servers) = params.get("mcpServers").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        if !self.inner.config.allow_editor_mcp {
            return Err(RpcError::new(
                -32602,
                "invalid params: editor MCP servers are disabled on this gateway",
            ));
        }
        let selection = validate_editor_mcp_config(servers)?;
        Ok(Some(selection))
    }

    fn model_state(&self, model: &str, provider: &str) -> Option<Value> {
        let route = self.inner.runner.route_info();
        let model = if model.trim().is_empty() {
            route.model.trim()
        } else {
            model.trim()
        };
        if model.is_empty() {
            return None;
        }
        let provider = if provider.trim().is_empty() {
            route.provider.trim()
        } else {
            provider.trim()
        };
        model_state_with_source(
            model,
            provider,
            self.inner.config.profile_root.as_deref(),
            self.inner.config.model_catalog.as_deref(),
        )
    }

    /// Context indicator (`usage_update`) for the session's current route and transcript.
    fn usage_update_value(&self, session: &SessionState) -> Option<Value> {
        let (model, provider, history, last_context_tokens) = {
            let inner = lock(&session.inner);
            (
                inner.model.clone(),
                inner.provider.clone(),
                inner.history.clone(),
                inner.last_context_tokens,
            )
        };
        let size = context_window(self.inner.config.profile_root.as_deref(), &model, &provider)?;
        let used = estimate_context_tokens(&history).max(last_context_tokens);
        Some(usage_update(size, used))
    }

    /// Broadcast the Zed context indicator (`usage_update`) for the session's current route.
    fn send_usage_update(&self, session: &SessionState) {
        let Some(update) = self.usage_update_value(session) else {
            return;
        };
        self.broadcast_session_update(&session.id, update);
    }

    /// Attach-time context indicator scheduled after a session reply for the attaching viewer.
    fn send_attach_usage_update(&self, connection: &Connection, session_id: &str) {
        let Some(session) = self.get_session(session_id) else {
            return;
        };
        let Some(update) = self.usage_update_value(&session) else {
            return;
        };
        connection.send_notification(
            "session/update",
            json!({ "sessionId": session_id, "update": update }),
        );
    }

    fn session_config_options(&self, session: &SessionState) -> Vec<Value> {
        let inner = lock(&session.inner);
        let models = self.model_state(&inner.model, &inner.provider);
        let mut config = inner.config.clone();
        config
            .entry(SERVICE_TIER_CONFIG_ID.to_owned())
            .or_insert_with(|| {
                effective_service_tier(self.inner.config.profile_root.as_deref(), &inner.config)
            });
        build_config_options(models.as_ref(), &inner.mode, &config)
    }

    fn broadcast_config_update(&self, session_id: &str) {
        let Some(session) = self.get_session(session_id) else {
            return;
        };
        let options = self.session_config_options(&session);
        self.broadcast_session_update(
            session_id,
            json!({
                "sessionUpdate": "config_option_update",
                "configOptions": options,
            }),
        );
    }

    fn session_provenance_meta(&self, session: &SessionState, previous: Option<&str>) -> Value {
        let current = lock(&session.inner)
            .current_hermes_session_id
            .clone()
            .unwrap_or_else(|| session.id.clone());
        crate::provenance::session_provenance_meta(
            self.inner.config.profile_root.as_deref(),
            &session.id,
            &current,
            previous,
        )
    }

    fn session_response(&self, session: &SessionState) -> Value {
        let (cwd, model, provider, mode, editor_mcp, config) = {
            let inner = lock(&session.inner);
            (
                inner.cwd.clone(),
                inner.model.clone(),
                inner.provider.clone(),
                inner.mode.clone(),
                inner.editor_mcp.clone(),
                inner.config.clone(),
            )
        };
        let _ = cwd;
        let models = self.model_state(&model, &provider);
        let mut config = config;
        let service_tier_default =
            effective_service_tier(self.inner.config.profile_root.as_deref(), &config);
        config
            .entry(SERVICE_TIER_CONFIG_ID.to_owned())
            .or_insert(service_tier_default);
        let options = build_config_options(models.as_ref(), &mode, &config);
        let mut response = Map::new();
        response.insert("sessionId".to_owned(), json!(session.id));
        response.insert("modes".to_owned(), modes_value(&mode));
        if let Some(models) = &models {
            response.insert("models".to_owned(), models.clone());
        }
        response.insert("configOptions".to_owned(), json!(options));
        let mut meta = self.session_provenance_meta(session, None);
        if let Some(hermes) = meta.get_mut("hermes").and_then(Value::as_object_mut) {
            hermes.insert("relay".to_owned(), self.replay_meta(&session.id));
            if let Some(selection) = editor_mcp {
                hermes.insert("editorMcp".to_owned(), selection.meta());
            }
        }
        response.insert("_meta".to_owned(), meta);
        Value::Object(response)
    }

    fn retire_unacked(&self, session_id: &str) {
        let mut state = lock(&self.inner.unacked);
        if state.entries.remove(session_id).is_some() {
            state.order.retain(|id| id != session_id);
        }
    }

    fn record_unacked(&self, session_id: &str, entry: UnackedPrompt) {
        let mut state = lock(&self.inner.unacked);
        if state.entries.insert(session_id.to_owned(), entry).is_none() {
            state.order.push_back(session_id.to_owned());
        }
        while state.entries.len() > MAX_UNACKED {
            let Some(victim) = state.order.pop_front() else {
                break;
            };
            state.entries.remove(&victim);
        }
    }

    fn record_lost(&self, session_id: &str, admission_id: &str) {
        let mut state = lock(&self.inner.lost);
        if state
            .entries
            .insert(
                session_id.to_owned(),
                LostTurn {
                    admission_id: admission_id.to_owned(),
                },
            )
            .is_none()
        {
            state.order.push_back(session_id.to_owned());
        }
        while state.entries.len() > MAX_LOST {
            let Some(victim) = state.order.pop_front() else {
                break;
            };
            state.entries.remove(&victim);
        }
    }

    fn lost_turn(&self, session_id: &str) -> Option<String> {
        lock(&self.inner.lost)
            .entries
            .get(session_id)
            .map(|entry| entry.admission_id.clone())
    }

    fn clear_lost(&self, session_id: &str, admission_id: &str) -> bool {
        let mut state = lock(&self.inner.lost);
        let matches = state
            .entries
            .get(session_id)
            .is_some_and(|entry| entry.admission_id == admission_id);
        if matches {
            state.entries.remove(session_id);
            state.order.retain(|id| id != session_id);
        }
        matches
    }

    fn unknown_recovery(&self, session_id: &str, admission_id: &str, submitted: bool) -> String {
        let state = if submitted {
            "your input is accepted and kept"
        } else {
            "nothing was submitted"
        };
        format!(
            "unknown_execution: do not resend accepted input; a turn in this session was lost when the gateway restarted and its outcome is unknown ({state}). Send `/discard {admission_id}` here (or `hermes sessions discard {session_id}` in a terminal), then continue."
        )
    }

    fn send_chunk_with_id(
        &self,
        _connection: &Connection,
        session: &SessionState,
        update_builder: impl FnOnce(Option<&str>) -> Value,
    ) -> bool {
        let message_id = {
            let mut inner = lock(&session.inner);
            inner.message_ids.current()
        };
        let update = update_builder(Some(&message_id));
        self.broadcast_session_update(&session.id, update)
    }

    fn send_agent_text(
        &self,
        connection: &Connection,
        session: &SessionState,
        text: &str,
        close_after: bool,
    ) -> bool {
        if text.is_empty() {
            return true;
        }
        let sent =
            self.send_chunk_with_id(connection, session, |id| agent_message_update(text, id));
        if close_after {
            lock(&session.inner).message_ids.close();
        }
        sent
    }

    fn broadcast_agent_text_no_id(&self, session_id: &str, text: &str) -> bool {
        self.broadcast_session_update(session_id, agent_message_update(text, None))
    }

    fn send_agent_text_no_id(connection: &Connection, session_id: &str, text: &str) -> bool {
        connection.send_notification(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": agent_message_update(text, None),
            }),
        )
    }

    fn spawn_drain_if_needed(&self, connection: Arc<Connection>, session_id: String) {
        let Some(session) = self.get_session(&session_id) else {
            return;
        };
        {
            let mut inner = lock(&session.inner);
            if inner.drain_active || inner.running || inner.command_op || inner.queued.is_empty() {
                return;
            }
            inner.drain_active = true;
        }
        let server = self.clone();
        tokio::spawn(async move {
            loop {
                let Some(session) = server.get_session(&session_id) else {
                    return;
                };
                let next = {
                    let mut inner = lock(&session.inner);
                    if inner.running || inner.command_op {
                        break;
                    }
                    inner.queued.pop_front()
                };
                let Some(text) = next else {
                    break;
                };
                server.broadcast_session_update(&session_id, user_message_update(&text));
                let params = json!({
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": text }],
                });
                let Some(params) = params.as_object() else {
                    break;
                };
                match server.prompt(&connection, params).await {
                    Ok(completion) => {
                        if let (Some(session_id), Some(input_id)) = (
                            completion.session_id.as_deref(),
                            completion.input_id.as_deref(),
                        ) {
                            server.ack_prompt(session_id, input_id);
                        }
                    }
                    Err(error) => {
                        server.logger().warn(&format!(
                            "Queued prompt failed on session {session_id}: {}",
                            error.message
                        ));
                    }
                }
            }
            if let Some(session) = server.get_session(&session_id) {
                let more = {
                    let mut inner = lock(&session.inner);
                    inner.drain_active = false;
                    !inner.running && !inner.command_op && !inner.queued.is_empty()
                };
                if more {
                    server.spawn_drain_if_needed(Arc::clone(&connection), session_id);
                }
            }
        });
    }

    fn replay_history(&self, connection: &Connection, session: &SessionState) {
        let history = lock(&session.inner).history.clone();
        for update in history_updates(&history) {
            if !connection.send_notification(
                "session/update",
                json!({ "sessionId": session.id, "update": update }),
            ) {
                break;
            }
        }
    }

    fn notify_lost(&self, connection: &Connection, session_id: &str) {
        if let Some(admission_id) = self.lost_turn(session_id) {
            let notice = self
                .unknown_recovery(session_id, &admission_id, false)
                .strip_prefix("unknown_execution: ")
                .unwrap_or_default()
                .to_owned()
                + "\n";
            Self::send_agent_text_no_id(connection, session_id, &notice);
        }
    }

    async fn restore_persisted_session(
        &self,
        session_id: &str,
        cwd: PathBuf,
    ) -> Option<Arc<SessionState>> {
        if let Some(session) = self.get_session(session_id) {
            return Some(session);
        }
        // A lost-turn marker survives disconnect cleanup so a reattached editor gets the same
        // unknown-execution notice and `/discard` recovery even when the runner has no store.
        if self.lost_turn(session_id).is_some() {
            let route = self.inner.runner.route_info();
            let session = Arc::new(SessionState {
                id: session_id.to_owned(),
                inner: Mutex::new(SessionInner::new(cwd, &route)),
            });
            lock(&self.inner.sessions).insert(session_id.to_owned(), Arc::clone(&session));
            return Some(session);
        }
        let root = self.inner.config.profile_root.clone()?;
        let id = session_id.to_owned();
        let stored = tokio::task::spawn_blocking(move || {
            let api = get_session_api(&root, &id).ok().flatten();
            let history_values = session_history_messages(&root, &id).unwrap_or_default();
            if api.is_none() && history_values.is_empty() {
                return None;
            }
            let model_config = session_model_config(&root, &id).ok().flatten();
            Some((api, history_values, model_config))
        })
        .await
        .ok()??;
        let (stored_api, history_values, stored_config) = stored;
        let history: Vec<Message> = history_values
            .into_iter()
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let route = self.inner.runner.route_info();
        let mut inner = SessionInner::new(cwd, &route);
        inner.history = history;
        if let Some(api) = &stored_api {
            if let Some(model) = api
                .model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                inner.model = model.to_owned();
            }
            if let Some(title) = api
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                inner.title = Some(title.to_owned());
            }
        }
        if let Some(config) = &stored_config {
            let provider = config.get("provider").and_then(Value::as_str).or_else(|| {
                config
                    .pointer("/gateway_runtime/provider")
                    .and_then(Value::as_str)
            });
            if let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) {
                inner.provider = provider.to_owned();
            }
            if inner.model.trim().is_empty()
                && let Some(model) = config
                    .pointer("/gateway_runtime/model")
                    .and_then(Value::as_str)
                    .or_else(|| config.get("model").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
            {
                inner.model = model.to_owned();
            }
            if let Some(acp) = config.get("acp").and_then(Value::as_object) {
                if let Some(mode) = acp.get("mode").and_then(Value::as_str) {
                    inner.mode = if MODES.iter().any(|(id, _, _)| *id == mode) {
                        mode.to_owned()
                    } else {
                        DEFAULT_MODE.to_owned()
                    };
                }
                if let Some(config_map) = acp.get("config").and_then(Value::as_object) {
                    for (key, value) in config_map {
                        if let Some(text) = value.as_str() {
                            inner.config.insert(key.clone(), text.to_owned());
                        }
                    }
                }
            }
        }
        let session = Arc::new(SessionState {
            id: session_id.to_owned(),
            inner: Mutex::new(inner),
        });
        lock(&self.inner.sessions).insert(session_id.to_owned(), Arc::clone(&session));
        let root = self.inner.config.profile_root.clone()?;
        let id = session_id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = hermes_sqlite::reopen_session(&root, &id);
        })
        .await;
        Some(session)
    }

    async fn initialize(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        if let Some(version) = params.get("protocolVersion")
            && !version.is_null()
            && version.as_u64().is_none()
        {
            return Err(acp_invalid_params(
                "invalid params: protocolVersion must be an integer",
            ));
        }
        let capabilities = params.get("clientCapabilities").and_then(Value::as_object);
        let fs = capabilities
            .and_then(|caps| caps.get("fs"))
            .and_then(Value::as_object);
        let fs_read = fs
            .and_then(|fs| fs.get("readTextFile"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fs_write = fs
            .and_then(|fs| fs.get("writeTextFile"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let terminal = capabilities
            .and_then(|caps| caps.get("terminal"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let elicitation_form = capabilities_support_form_elicitation(capabilities)
            || params
                .get("capabilities")
                .and_then(Value::as_object)
                .is_some_and(|caps| {
                    caps.get("elicitation")
                        .and_then(Value::as_object)
                        .and_then(|elicitation| elicitation.get("form"))
                        .is_some_and(|form| !form.is_null())
                });
        let client_name = params
            .get("clientInfo")
            .and_then(Value::as_object)
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        *lock(&self.inner.client_capabilities) = ClientCapabilities {
            fs_read,
            fs_write,
            terminal,
            elicitation_form,
            client_name: client_name.clone(),
        };
        let provider = self.configured_provider().await;
        self.logger().info(&format!(
            "Initialize from {} (protocol v{})",
            client_name.as_deref().unwrap_or("unknown"),
            params
                .get("protocolVersion")
                .and_then(Value::as_u64)
                .unwrap_or(PROTOCOL_VERSION),
        ));
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentInfo": { "name": "hermes-agent", "version": self.inner.config.version },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {
                    "image": true,
                    "embeddedContext": true,
                },
                "sessionCapabilities": {
                    "fork": {},
                    "list": {},
                    "resume": {},
                },
            },
            "authMethods": Self::auth_methods(provider.as_deref()),
        }))
    }

    async fn authenticate(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let method_id = required_string(params, "methodId")?
            .trim()
            .to_ascii_lowercase();
        let provider = self.configured_provider().await;
        if method_id == "hermes-setup" {
            return if provider.is_some() {
                Ok(json!({}))
            } else {
                Err(RpcError::new(
                    AUTH_REQUIRED,
                    "Hermes provider is not configured; run `hermes model` or `hermes acp --setup`.",
                ))
            };
        }
        if provider
            .as_deref()
            .is_some_and(|provider| provider == method_id)
        {
            Ok(json!({}))
        } else {
            Err(RpcError::new(
                AUTH_REQUIRED,
                format!("unsupported authentication method: {method_id}"),
            ))
        }
    }

    #[allow(dead_code)]
    async fn session_new(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        self.session_new_with(params, None).await
    }

    async fn session_new_with(
        &self,
        params: &Map<String, Value>,
        connection: Option<&Arc<Connection>>,
    ) -> Result<Value, RpcError> {
        let cwd_raw = required_string(params, "cwd")?;
        let editor_mcp = self.session_editor_mcp(params)?;
        let cwd = self.resolve_cwd(cwd_raw)?;
        let session = self.new_session_state(cwd.clone());
        if let Some(validated) = editor_mcp {
            let mut inner = lock(&session.inner);
            inner.editor_mcp = Some(validated.selection);
            inner.editor_mcp_servers = validated.servers;
        }
        if let Some(connection) = connection {
            self.attach_viewer(&session.id, connection.id);
        }
        self.logger()
            .info(&format!("Created ACP session {}", session.id));
        self.emit_session_open(&session.id, "create", &cwd).await;
        Ok(self.session_response(&session))
    }

    async fn session_load_with(
        &self,
        params: &Map<String, Value>,
        connection: Option<&Arc<Connection>>,
    ) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?.to_owned();
        let editor_mcp = self.session_editor_mcp(params)?;
        self.apply_editor_mcp_on_attach(&session_id, editor_mcp.clone())?;
        let cwd = self.resolve_cwd(required_string(params, "cwd")?)?;
        let Some(session) = self
            .restore_persisted_session(&session_id, cwd.clone())
            .await
        else {
            self.logger()
                .warn(&format!("load_session: session {session_id} not found"));
            return Ok(Value::Null);
        };
        self.apply_editor_mcp_on_attach(&session_id, editor_mcp)?;
        lock(&session.inner).cwd = cwd.clone();
        self.retire_unacked(&session_id);
        self.persist_session_state(&session).await;
        if let Some(connection) = connection {
            self.attach_viewer(&session_id, connection.id);
            self.replay_after_attach(connection, &session, Self::parse_last_seen(params));
        }
        self.emit_session_open(&session_id, "load", &cwd).await;
        Ok(self.session_response(&session))
    }

    async fn session_resume_with(
        &self,
        params: &Map<String, Value>,
        connection: Option<&Arc<Connection>>,
    ) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?.to_owned();
        let editor_mcp = self.session_editor_mcp(params)?;
        if self.get_session(&session_id).is_some() {
            self.apply_editor_mcp_on_attach(&session_id, editor_mcp.clone())?;
        }
        let cwd = self.resolve_cwd(required_string(params, "cwd")?)?;
        let session = match self
            .restore_persisted_session(&session_id, cwd.clone())
            .await
        {
            Some(session) => {
                lock(&session.inner).cwd = cwd.clone();
                session
            }
            None => self.new_session_state(cwd.clone()),
        };
        if let Some(validated) = editor_mcp {
            let mut inner = lock(&session.inner);
            if inner.editor_mcp.is_none() && !validated.selection.names.is_empty() {
                inner.editor_mcp = Some(validated.selection);
                inner.editor_mcp_servers = validated.servers;
            }
        }
        self.retire_unacked(&session.id);
        self.persist_session_state(&session).await;
        if let Some(connection) = connection {
            self.attach_viewer(&session.id, connection.id);
            self.replay_after_attach(connection, &session, Self::parse_last_seen(params));
        }
        self.emit_session_open(&session.id, "resume", &cwd).await;
        Ok(self.session_response(&session))
    }

    async fn session_fork_with(
        &self,
        params: &Map<String, Value>,
        connection: Option<&Arc<Connection>>,
    ) -> Result<Value, RpcError> {
        let source_id = required_string(params, "sessionId")?.to_owned();
        let cwd_raw = optional_string(params, "cwd")?;
        let requested_mcp = self.session_editor_mcp(params)?;
        let Some(source) = self.get_session(&source_id) else {
            return Ok(json!({ "sessionId": "" }));
        };
        let cwd = match cwd_raw {
            Some(cwd) => self.resolve_cwd(&cwd)?,
            None => lock(&source.inner).cwd.clone(),
        };
        self.retire_unacked(&source_id);
        let route = self.inner.runner.route_info();
        let new_id = Uuid::new_v4().to_string();
        let source_snapshot = {
            let inner = lock(&source.inner);
            (
                inner.mode.clone(),
                inner.model.clone(),
                inner.provider.clone(),
                inner.config.clone(),
                inner.history.clone(),
                inner.editor_mcp.clone(),
                inner.editor_mcp_servers.clone(),
            )
        };
        let mut inner = SessionInner::new(cwd.clone(), &route);
        inner.mode = source_snapshot.0;
        if !source_snapshot.1.trim().is_empty() {
            inner.model = source_snapshot.1;
        }
        if !source_snapshot.2.trim().is_empty() {
            inner.provider = source_snapshot.2;
        }
        inner.config = source_snapshot.3;
        inner.history = source_snapshot.4;
        match requested_mcp {
            Some(validated) => {
                inner.editor_mcp = Some(validated.selection);
                inner.editor_mcp_servers = validated.servers;
            }
            None => {
                inner.editor_mcp = source_snapshot.5;
                inner.editor_mcp_servers = source_snapshot.6;
            }
        }
        let forked = Arc::new(SessionState {
            id: new_id.clone(),
            inner: Mutex::new(inner),
        });
        lock(&self.inner.sessions).insert(new_id.clone(), Arc::clone(&forked));
        if let Some(connection) = connection {
            self.attach_viewer(&new_id, connection.id);
        }
        self.logger()
            .info(&format!("Forked session {source_id} -> {}", forked.id));
        self.emit_session_open(&new_id, "fork", &cwd).await;
        Ok(self.session_response(&forked))
    }

    fn apply_editor_mcp_on_attach(
        &self,
        session_id: &str,
        validated: Option<ValidatedEditorMcp>,
    ) -> Result<(), RpcError> {
        let Some(validated) = validated else {
            return Ok(());
        };
        if validated.selection.names.is_empty() {
            return Ok(());
        }
        let Some(session) = self.get_session(session_id) else {
            return Ok(());
        };
        let mut inner = lock(&session.inner);
        match &inner.editor_mcp {
            None => {
                inner.editor_mcp = Some(validated.selection);
                inner.editor_mcp_servers = validated.servers;
                Ok(())
            }
            Some(existing) if existing.fingerprint == validated.selection.fingerprint => Ok(()),
            Some(_) => Err(RpcError::new(
                -32602,
                "invalid params: acp_mcp_policy_conflict",
            )),
        }
    }

    fn replay_after_attach(
        &self,
        connection: &Connection,
        session: &SessionState,
        last_seen: Option<u64>,
    ) {
        if let Some(last_seen) = last_seen
            && !self.replay_since(connection, &session.id, last_seen)
        {
            self.notify_lost(connection, &session.id);
            return;
        }
        self.replay_history(connection, session);
        self.notify_lost(connection, &session.id);
    }

    async fn session_set_editor_mcp(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?.to_owned();
        let Some(session) = self.get_session(&session_id) else {
            return Err(acp_invalid_params(format!(
                "session/{session_id} not found"
            )));
        };
        let selection = self
            .session_editor_mcp(params)?
            .ok_or_else(|| acp_invalid_params("invalid params: mcpServers is required"))?;
        if lock(&session.inner).running {
            return Err(acp_session_busy(
                "session_busy: editor MCP changes apply when the session is idle",
            ));
        }
        {
            let mut inner = lock(&session.inner);
            if selection.selection.names.is_empty() {
                inner.editor_mcp = None;
                inner.editor_mcp_servers.clear();
            } else {
                inner.editor_mcp = Some(selection.selection);
                inner.editor_mcp_servers = selection.servers;
            }
        }
        self.retire_unacked(&session_id);
        Ok(self.session_response(&session))
    }

    async fn session_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let cursor = optional_string(params, "cursor")?;
        let cwd_filter = match optional_string(params, "cwd")? {
            Some(cwd) if !cwd.trim().is_empty() => Some(normalize_cwd_for_compare(&cwd)),
            _ => None,
        };
        let mut rows: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        {
            let sessions = lock(&self.inner.sessions);
            for session in sessions.values() {
                let inner = lock(&session.inner);
                if inner.history.is_empty() {
                    continue;
                }
                if cwd_filter.as_ref().is_some_and(|filter| {
                    normalize_cwd_for_compare(&inner.cwd.to_string_lossy()) != *filter
                }) {
                    continue;
                }
                seen.insert(session.id.clone());
                rows.push(json!({
                    "sessionId": session.id,
                    "cwd": inner.cwd.to_string_lossy(),
                    "title": inner.title.as_deref(),
                    "updatedAt": inner.last_active.to_string(),
                }));
            }
        }
        if let Some(root) = self.inner.config.profile_root.clone() {
            let listings = tokio::task::spawn_blocking(move || {
                list_sessions(
                    &root,
                    &SessionFilters {
                        limit: 1000,
                        show_all: true,
                        include_hidden: true,
                        ..SessionFilters::default()
                    },
                )
                .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            for entry in listings {
                if entry.message_count == 0 || seen.contains(&entry.session_id) {
                    continue;
                }
                let cwd = entry.workspace.unwrap_or_else(|| ".".to_owned());
                if cwd_filter
                    .as_ref()
                    .is_some_and(|filter| normalize_cwd_for_compare(&cwd) != *filter)
                {
                    continue;
                }
                seen.insert(entry.session_id.clone());
                rows.push(json!({
                    "sessionId": entry.session_id,
                    "cwd": cwd,
                    "title": entry.title,
                    "updatedAt": entry.last_active.to_string(),
                }));
            }
        }
        rows.sort_by(|left, right| {
            let left_key = left
                .get("updatedAt")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(f64::NEG_INFINITY);
            let right_key = right
                .get("updatedAt")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(f64::NEG_INFINITY);
            right_key.total_cmp(&left_key)
        });
        if let Some(cursor) = cursor {
            match rows.iter().position(|row| {
                row.get("sessionId").and_then(Value::as_str) == Some(cursor.as_str())
            }) {
                Some(index) => rows = rows.into_iter().skip(index + 1).collect(),
                None => rows.clear(),
            }
        }
        let has_more = rows.len() > LIST_SESSIONS_PAGE_SIZE;
        rows.truncate(LIST_SESSIONS_PAGE_SIZE);
        let next_cursor = if has_more {
            rows.last().and_then(|row| row.get("sessionId")).cloned()
        } else {
            None
        };
        let mut result = Map::new();
        result.insert("sessions".to_owned(), Value::Array(rows));
        if let Some(next_cursor) = next_cursor {
            result.insert("nextCursor".to_owned(), next_cursor);
        }
        Ok(Value::Object(result))
    }

    async fn session_set_mode(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?;
        let mode_id = required_string(params, "modeId")?;
        let Some(session) = self.get_session(session_id) else {
            return Err(acp_invalid_params(format!(
                "session/{session_id} not found"
            )));
        };
        let normalized = if MODES.iter().any(|(id, _, _)| *id == mode_id) {
            mode_id
        } else {
            DEFAULT_MODE
        };
        lock(&session.inner).mode = normalized.to_owned();
        self.retire_unacked(session_id);
        self.broadcast_session_update(
            session_id,
            json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": normalized,
            }),
        );
        self.broadcast_config_update(session_id);
        self.persist_session_state(&session).await;
        Ok(json!({}))
    }

    async fn session_set_config_option(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?.to_owned();
        let config_id = required_string(params, "configId")?;
        let value = params.get("value").cloned().unwrap_or(Value::Null);
        let Some(session) = self.get_session(&session_id) else {
            return Err(acp_invalid_params(format!(
                "session/{session_id} not found"
            )));
        };
        match config_id {
            EDIT_APPROVAL_POLICY_CONFIG_ID => {
                if let Some(policy) = value.as_str() {
                    lock(&session.inner).mode = mode_for_policy_compat(policy).to_owned();
                }
            }
            "model" => {
                let Some(model_id) = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    return Err(acp_invalid_params(
                        "invalid params: model config value must be a non-empty string",
                    ));
                };
                self.apply_model_choice(&session, model_id).await?;
            }
            REASONING_CONFIG_ID => {
                let Some(level) = value.as_str() else {
                    return Err(acp_invalid_params(
                        "invalid params: reasoning_effort must be a string",
                    ));
                };
                if !reasoning_value(level) {
                    return Err(acp_invalid_params(format!(
                        "invalid params: unsupported reasoning effort: {level}"
                    )));
                }
                let mut inner = lock(&session.inner);
                if level == "default" {
                    inner.config.remove(REASONING_CONFIG_ID);
                } else {
                    inner
                        .config
                        .insert(REASONING_CONFIG_ID.to_owned(), level.to_owned());
                }
            }
            SERVICE_TIER_CONFIG_ID => {
                let Some(level) = value.as_str() else {
                    return Err(acp_invalid_params(
                        "invalid params: service_tier must be a string",
                    ));
                };
                let (model, provider) = {
                    let inner = lock(&session.inner);
                    (inner.model.clone(), inner.provider.clone())
                };
                if !service_tier_supported(&model, &provider) || !service_tier_value(level) {
                    return Err(acp_invalid_params(format!(
                        "invalid params: service tier {level} is not available on this route"
                    )));
                }
                lock(&session.inner)
                    .config
                    .insert(SERVICE_TIER_CONFIG_ID.to_owned(), level.to_owned());
            }
            other => {
                let value_text = match value {
                    Value::String(text) => text,
                    other => other.to_string(),
                };
                lock(&session.inner)
                    .config
                    .insert(other.to_owned(), value_text);
            }
        }
        self.retire_unacked(&session_id);
        if config_id == EDIT_APPROVAL_POLICY_CONFIG_ID {
            let mode = lock(&session.inner).mode.clone();
            self.broadcast_session_update(
                &session_id,
                json!({
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": mode,
                }),
            );
        }
        self.persist_session_state(&session).await;
        let options = self.session_config_options(&session);
        self.broadcast_session_update(
            &session_id,
            json!({
                "sessionUpdate": "config_option_update",
                "configOptions": options,
            }),
        );
        Ok(json!({ "configOptions": options }))
    }

    async fn apply_model_choice(
        &self,
        session: &SessionState,
        model_id: &str,
    ) -> Result<(), RpcError> {
        let current_provider = lock(&session.inner).provider.clone();
        let (provider, model) = validate_model_choice(
            model_id,
            &current_provider,
            self.inner.config.profile_root.as_deref(),
        )
        .map_err(|detail| {
            acp_invalid_params(detail.clone()).with_data(json!({"details": detail}))
        })?;
        {
            let mut inner = lock(&session.inner);
            inner.model = model;
            if !provider.trim().is_empty() {
                inner.provider = provider;
            }
        }
        self.retire_unacked(&session.id);
        self.persist_session_state(session).await;
        Ok(())
    }

    async fn session_set_model(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_string(params, "sessionId")?;
        if let Some(session) = self.get_session(session_id) {
            {
                let inner = lock(&session.inner);
                if inner.running || inner.command_op {
                    return Err(acp_typed_error(
                        -32603,
                        ERROR_KIND_SESSION_BUSY,
                        "Session is busy; switch models while the session is idle",
                    ));
                }
            }
            let model_id = required_string(params, "modelId")?;
            self.apply_model_choice(&session, model_id).await?;
            self.broadcast_config_update(session_id);
            Ok(json!({}))
        } else {
            Ok(Value::Null)
        }
    }

    fn cancel_session(&self, session_id: &str) {
        if let Some(session) = self.get_session(session_id) {
            let token = {
                let mut inner = lock(&session.inner);
                if inner.running && !inner.current_prompt_text.is_empty() {
                    inner.interrupted_prompt_text = inner.current_prompt_text.clone();
                }
                inner.cancel.clone()
            };
            if let Some(token) = token {
                token.cancel();
            }
        }
        let mut connections: Vec<Arc<Connection>> =
            lock(&self.inner.connections).values().cloned().collect();
        if let Some(connection) = self.current_connection()
            && !connections
                .iter()
                .any(|existing| existing.id == connection.id)
        {
            connections.push(connection);
        }
        for connection in connections {
            connection.cancel_session(session_id);
        }
        lock(&self.inner.pending_permissions).retain(|_, pending| pending.session_id != session_id);
        self.logger()
            .info(&format!("Cancelled session {session_id}"));
    }

    fn current_connection(&self) -> Option<Arc<Connection>> {
        lock(&self.inner.connections)
            .iter()
            .max_by_key(|(id, _)| **id)
            .map(|(_, connection)| Arc::clone(connection))
    }

    fn prompt_connection(&self, session_id: &str) -> Option<Arc<Connection>> {
        if let Some(connection) = lock(&self.inner.prompt_connections)
            .get(session_id)
            .cloned()
        {
            return Some(connection);
        }
        self.viewer_connections(session_id)
            .into_iter()
            .next()
            .or_else(|| self.current_connection())
    }

    async fn ask_approval(
        &self,
        session_id: &str,
        request: &ApprovalRequest<'_>,
        timeout: Duration,
    ) -> PromptChoice {
        let (allow_permanent, allow_session) = match request.scope {
            ApprovalScope::Permanent(_) => (true, true),
            ApprovalScope::Session(_) => (false, true),
            ApprovalScope::Once => (false, false),
        };
        let mut permission_request = PermissionRequest::new(session_id, request.description)
            .tool_name(request.tool_name)
            .allow_permanent(allow_permanent)
            .allow_session(allow_session);
        if permission_request.description.trim().is_empty() {
            permission_request.description = request.tool_name.to_owned();
        }
        self.ask_permission_request(permission_request, timeout)
            .await
    }

    async fn ask_edit_approval(
        &self,
        session_id: &str,
        proposal: &hermes_tools::edit_approval::EditProposal,
        timeout: Duration,
    ) -> PromptChoice {
        let permission_request = PermissionRequest::edit(session_id, proposal);
        self.ask_permission_request(permission_request, timeout)
            .await
    }

    async fn ask_permission_request(
        &self,
        permission_request: PermissionRequest,
        timeout: Duration,
    ) -> PromptChoice {
        let session_id_owned = permission_request.session_id.clone();
        let session_id = session_id_owned.as_str();
        if let Some(prompt) = self.inner.config.approval_prompt.clone() {
            return match tokio::time::timeout(
                timeout,
                prompt.request_permission(&permission_request),
            )
            .await
            {
                Err(_) => PromptChoice::TimedOut,
                Ok(outcome) => {
                    let allowed: Vec<String> = permission_request
                        .options()
                        .into_iter()
                        .map(|option| option.option_id)
                        .collect();
                    map_outcome_to_choice(&outcome, &allowed)
                }
            };
        }
        let mut candidates: Vec<Arc<Connection>> = Vec::new();
        if let Some(connection) = lock(&self.inner.prompt_connections)
            .get(session_id)
            .cloned()
        {
            candidates.push(connection);
        }
        for connection in self.viewer_connections(session_id) {
            if !candidates
                .iter()
                .any(|existing| existing.id == connection.id)
            {
                candidates.push(connection);
            }
        }
        if candidates.is_empty()
            && let Some(connection) = self.current_connection()
        {
            candidates.push(connection);
        }
        if candidates.is_empty() {
            return PromptChoice::Unavailable;
        }
        let tool_call_id = next_permission_tool_call_id();
        let tool_call = build_permission_tool_call(&permission_request, &tool_call_id);
        let params =
            build_request_permission_params(&permission_request, &tool_call_id, &tool_call);
        let (sender, mut receiver) =
            mpsc::unbounded_channel::<(u64, String, Result<Value, ClientRequestError>)>();
        let mut handles = Vec::new();
        let mut pending_keys: Vec<(Arc<Connection>, String)> = Vec::new();
        let mut viewers = Vec::new();
        for connection in candidates {
            let Some((key, response)) = connection.start_request(
                "session/request_permission",
                params.clone(),
                Some(session_id),
            ) else {
                continue;
            };
            viewers.push(connection.id);
            pending_keys.push((Arc::clone(&connection), key.clone()));
            let sender = sender.clone();
            let id = connection.id;
            handles.push(tokio::spawn(async move {
                let result = match response.await {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(ClientRequestError::Rpc(error)),
                    Err(_) => Err(ClientRequestError::Unavailable),
                };
                let _ = sender.send((id, key, result));
            }));
        }
        drop(sender);
        let outstanding = pending_keys.len();
        if outstanding == 0 {
            return PromptChoice::Unavailable;
        }
        let option_ids: Vec<String> = permission_request
            .options()
            .into_iter()
            .map(|option| option.option_id)
            .collect();
        lock(&self.inner.pending_permissions).insert(
            tool_call_id.clone(),
            PendingPermission {
                session_id: session_id.to_owned(),
                viewers,
                option_ids,
            },
        );
        enum QuorumOutcome {
            Value(Value),
            Exhausted { rpc_error: bool },
        }
        let outcome = tokio::time::timeout(timeout, async {
            let mut remaining = outstanding;
            let mut rpc_error = false;
            while remaining > 0 {
                match receiver.recv().await {
                    Some((_id, _key, Ok(value))) => return QuorumOutcome::Value(value),
                    Some((_id, _key, Err(ClientRequestError::Rpc(_)))) => {
                        rpc_error = true;
                        remaining -= 1;
                    }
                    Some((_id, _key, Err(_))) => {
                        remaining -= 1;
                    }
                    None => break,
                }
            }
            QuorumOutcome::Exhausted { rpc_error }
        })
        .await;
        for (connection, key) in &pending_keys {
            connection.withdraw_request(key);
        }
        for handle in &handles {
            handle.abort();
        }
        lock(&self.inner.pending_permissions).remove(&tool_call_id);
        let allowed: Vec<String> = permission_request
            .options()
            .into_iter()
            .map(|option| option.option_id)
            .collect();
        match outcome {
            Ok(QuorumOutcome::Value(value)) => {
                let outcome = parse_permission_response(&value);
                let choice = if matches!(outcome, PermissionOutcome::Cancelled) {
                    PromptChoice::Deny
                } else {
                    map_outcome_to_choice(&outcome, &allowed)
                };
                self.send_permission_close(session_id, &tool_call_id, outcome.is_allowed());
                choice
            }
            Ok(QuorumOutcome::Exhausted { rpc_error }) => {
                self.send_permission_close(session_id, &tool_call_id, false);
                if rpc_error {
                    self.logger().warn(&format!(
                        "Permission request failed on session {session_id}"
                    ));
                    PromptChoice::Deny
                } else {
                    PromptChoice::Unavailable
                }
            }
            Err(_) => {
                self.send_permission_close(session_id, &tool_call_id, false);
                PromptChoice::TimedOut
            }
        }
    }

    fn send_permission_close(&self, session_id: &str, tool_call_id: &str, allowed: bool) -> bool {
        self.broadcast_session_update(
            session_id,
            close_permission_tool_call(tool_call_id, allowed),
        )
    }

    async fn ask_clarify(
        &self,
        questions: &[ClarifyQuestion],
        timeout: Option<Duration>,
    ) -> ClarifyReply {
        let timeout = timeout.unwrap_or(DEFAULT_APPROVAL_TIMEOUT);
        if questions.is_empty() {
            return ClarifyReply {
                answers: HashMap::new(),
                outcome: "cancelled".to_owned(),
                notice: Some("no questions provided".to_owned()),
            };
        }
        let session_id = lock(&self.inner.sessions)
            .values()
            .find(|session| lock(&session.inner).running)
            .map(|session| session.id.clone())
            .unwrap_or_default();
        let connection = if session_id.is_empty() {
            self.current_connection()
        } else {
            self.prompt_connection(&session_id)
        };
        let Some(connection) = connection else {
            return ClarifyReply {
                answers: HashMap::new(),
                outcome: "undelivered".to_owned(),
                notice: Some("no ACP client connection is available".to_owned()),
            };
        };
        let request_session = (!session_id.is_empty()).then_some(session_id.as_str());
        if self.client_supports_elicitation() {
            let mut answers = HashMap::new();
            for question in questions {
                let params = build_clarify_elicitation(&session_id, question);
                match connection
                    .request(ELICITATION_METHOD, params, request_session, timeout)
                    .await
                {
                    Ok(result) => match parse_elicitation_response(&result) {
                        Some(Some(answer)) => {
                            answers.insert(question.qid.clone(), Some(answer));
                        }
                        Some(None) | None => {
                            answers.entry(question.qid.clone()).or_insert(None);
                            return ClarifyReply {
                                answers,
                                outcome: "undelivered".to_owned(),
                                notice: Some(
                                    "clarify elicitation response was not valid".to_owned(),
                                ),
                            };
                        }
                    },
                    Err(_) => {
                        answers.entry(question.qid.clone()).or_insert(None);
                        return ClarifyReply {
                            answers,
                            outcome: "undelivered".to_owned(),
                            notice: Some(
                                "clarify elicitation request was not answered by the ACP client"
                                    .to_owned(),
                            ),
                        };
                    }
                }
            }
            return ClarifyReply {
                answers,
                outcome: "submitted".to_owned(),
                notice: None,
            };
        }
        let mut answers = HashMap::new();
        for question in questions {
            let tool_call_id = format!("clarify-{}", Uuid::new_v4().simple());
            let choices = question.choices.clone().unwrap_or_default();
            let tool_call = json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "title": question.question,
                "kind": "other",
                "status": "pending",
                "content": [{
                    "type": "content",
                    "content": { "type": "text", "text": question.question },
                }],
                "rawInput": {
                    "question": question.question,
                    "choices": choices,
                },
            });
            let mut options: Vec<Value> = choices
                .iter()
                .enumerate()
                .map(|(index, choice)| {
                    json!({
                        "optionId": format!("choice-{index}"),
                        "kind": "allow_once",
                        "name": choice,
                    })
                })
                .collect();
            options.push(json!({
                "optionId": "skip",
                "kind": "reject_once",
                "name": "Skip",
            }));
            let params = json!({
                "sessionId": session_id,
                "toolCall": tool_call,
                "options": options,
            });
            match connection
                .request(
                    "session/request_permission",
                    params,
                    if session_id.is_empty() {
                        None
                    } else {
                        Some(session_id.as_str())
                    },
                    timeout,
                )
                .await
            {
                Ok(result) => {
                    let outcome = parse_permission_response(&result);
                    let answer = match &outcome {
                        PermissionOutcome::Selected { option_id, .. } => option_id
                            .strip_prefix("choice-")
                            .and_then(|index| index.parse::<usize>().ok())
                            .and_then(|index| choices.get(index).cloned()),
                        PermissionOutcome::Cancelled => None,
                    };
                    answers.insert(question.qid.clone(), answer);
                    self.send_permission_close(&session_id, &tool_call_id, outcome.is_allowed());
                }
                Err(_) => {
                    answers.entry(question.qid.clone()).or_insert(None);
                    return ClarifyReply {
                        answers,
                        outcome: "undelivered".to_owned(),
                        notice: Some(
                            "clarify request was not answered by the ACP client".to_owned(),
                        ),
                    };
                }
            }
        }
        ClarifyReply {
            answers,
            outcome: "submitted".to_owned(),
            notice: None,
        }
    }

    async fn handle_request(
        &self,
        connection: &Arc<Connection>,
        request: &RpcRequest,
    ) -> Result<Value, RpcError> {
        match request.method.as_str() {
            "initialize" => self.initialize(&request.params).await,
            "authenticate" => self.authenticate(&request.params).await,
            "session/new" => {
                self.session_new_with(&request.params, Some(connection))
                    .await
            }
            "session/load" => {
                self.session_load_with(&request.params, Some(connection))
                    .await
            }
            "session/resume" => {
                self.session_resume_with(&request.params, Some(connection))
                    .await
            }
            "session/fork" => {
                self.session_fork_with(&request.params, Some(connection))
                    .await
            }
            "session/list" => self.session_list(&request.params).await,
            "session/set_mode" => self.session_set_mode(&request.params).await,
            "session/set_config_option" => self.session_set_config_option(&request.params).await,
            "session/set_model" => self.session_set_model(&request.params).await,
            "session/set_editor_mcp" => self.session_set_editor_mcp(&request.params).await,
            "session/cancel" => {
                let session_id = required_string(&request.params, "sessionId")?;
                self.cancel_session(session_id);
                Ok(Value::Null)
            }
            "session/prompt" => {
                // Prompt requests are spawned concurrently by serve_stdio; direct callers still work.
                let completion = self.prompt(connection, &request.params).await?;
                let result = completion.result.clone();
                if let (Some(session_id), Some(input_id)) =
                    (completion.session_id.clone(), completion.input_id.clone())
                {
                    self.ack_prompt(&session_id, &input_id);
                }
                Ok(result)
            }
            other => Err(acp_method_not_found(other)),
        }
    }

    fn ack_prompt(&self, session_id: &str, input_id: &str) {
        let mut state = lock(&self.inner.unacked);
        if state
            .entries
            .get(session_id)
            .is_some_and(|entry| entry.input_id == input_id)
        {
            state.entries.remove(session_id);
            state.order.retain(|id| id != session_id);
        }
    }

    fn fail_delivery(&self, completion: &PromptCompletion) {
        let (Some(session_id), Some(input_id), Some(fingerprint)) = (
            completion.session_id.as_deref(),
            completion.input_id.as_deref(),
            completion.fingerprint.as_deref(),
        ) else {
            return;
        };
        let stop_reason = completion
            .result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if stop_reason == "end_turn" || stop_reason == "refusal" {
            self.record_unacked(
                session_id,
                UnackedPrompt {
                    fingerprint: fingerprint.to_owned(),
                    input_id: input_id.to_owned(),
                    completed: Some(CachedCompletion {
                        result: completion.result.clone(),
                        final_text: completion.final_text.clone(),
                    }),
                },
            );
        } else {
            let mut state = lock(&self.inner.unacked);
            state.entries.remove(session_id);
            state.order.retain(|id| id != session_id);
            drop(state);
            self.record_lost(session_id, input_id);
        }
    }

    async fn prompt(
        &self,
        connection: &Arc<Connection>,
        params: &Map<String, Value>,
    ) -> Result<PromptCompletion, RpcError> {
        let session_id = required_string(params, "sessionId")?.to_owned();
        let Some(prompt_value) = params.get("prompt") else {
            return Err(acp_invalid_params("invalid params: prompt is required"));
        };
        let Some(session) = self.get_session(&session_id) else {
            self.logger()
                .warn(&format!("prompt: session {session_id} not found"));
            return Ok(PromptCompletion::simple(json!({"stopReason": "refusal"})));
        };
        self.attach_viewer(&session_id, connection.id);
        let cwd = lock(&session.inner).cwd.clone();
        let mut normalized = normalize_prompt_blocks(prompt_value, Some(&cwd))?;
        if normalized.is_empty() {
            return Ok(PromptCompletion::simple(json!({"stopReason": "end_turn"})));
        }
        let mut text = normalized.text.clone();
        let trimmed = text.trim();
        if normalized.text_only && trimmed.starts_with("/discard") {
            let target = trimmed.trim_start_matches("/discard").trim().to_owned();
            let lost = self.lost_turn(&session_id);
            let cleared = lost.as_deref().is_some_and(|admission_id| {
                (target.is_empty() || target == admission_id)
                    && self.clear_lost(&session_id, admission_id)
            });
            let message = if cleared {
                format!("Discarded lost turn {}.", target.trim())
            } else if let Some(admission_id) = lost {
                format!(
                    "Lost turn in this session is '{admission_id}'; send `/discard {admission_id}`."
                )
            } else {
                "No lost turn to discard in this session.".to_owned()
            };
            self.emit_quick_reply(connection, &session, &message);
            return Ok(PromptCompletion::for_session(
                &session_id,
                json!({"stopReason": "end_turn"}),
            ));
        }
        if let Some(admission_id) = self.lost_turn(&session_id) {
            return Err(RpcError::new(
                -32000,
                self.unknown_recovery(&session_id, &admission_id, false),
            ));
        }
        if normalized.text_only
            && let Some(rewritten) = self.rewrite_prompt_for_interrupt(&session_id, &text)
        {
            text = rewritten;
            normalized =
                normalize_prompt_blocks(&json!([{"type": "text", "text": text}]), Some(&cwd))?;
        }
        if normalized.text_only
            && let Some(parsed) = slash_commands::parse_command_full(&text)
        {
            match self
                .run_slash_command(
                    &session,
                    connection,
                    &parsed.name,
                    &parsed.alias_used,
                    &parsed.argument,
                )
                .await
            {
                SlashOutcome::Answer(reply) => {
                    self.emit_quick_reply(connection, &session, &reply);
                    return Ok(PromptCompletion::for_session(
                        &session_id,
                        json!({"stopReason": "end_turn"}),
                    ));
                }
                SlashOutcome::Submit(replacement) => {
                    let replacement = replacement.trim().to_owned();
                    if replacement.is_empty() {
                        self.emit_quick_reply(connection, &session, "Empty prompt.");
                        return Ok(PromptCompletion::for_session(
                            &session_id,
                            json!({"stopReason": "end_turn"}),
                        ));
                    }
                    text = replacement;
                    normalized = normalize_prompt_blocks(
                        &json!([{"type": "text", "text": text}]),
                        Some(&cwd),
                    )?;
                }
            }
        }
        // Claim the turn or steer/queue behind a running turn (or a mutating slash command).
        {
            let mut inner = lock(&session.inner);
            if inner.running || inner.command_op {
                if inner.running && normalized.text_only && inner.steer.push(&text) {
                    inner.last_active = now_secs();
                    self.emit_quick_reply(
                        connection,
                        &session,
                        "Redirected the active turn with your correction.",
                    );
                    return Ok(PromptCompletion::simple(json!({"stopReason": "end_turn"})));
                }
                if inner.queued.len() >= MAX_QUEUED_PROMPTS {
                    return Err(RpcError::new(-32000, "session prompt queue is full"));
                }
                inner.queued.push_back(text.clone());
                let count = inner.queued.len();
                self.emit_quick_reply(
                    connection,
                    &session,
                    &format!("Queued for the next turn. ({count} queued)"),
                );
                return Ok(PromptCompletion::simple(json!({"stopReason": "end_turn"})));
            }
        }
        let fingerprint = prompt_fingerprint(&session_id, &normalized);
        let cached_hit: Option<CachedCompletion>;
        let input_id = {
            let mut state = lock(&self.inner.unacked);
            let previous = state.entries.remove(&session_id);
            state.order.retain(|id| id != &session_id);
            let (input_id, cached) = match previous {
                Some(previous) if previous.fingerprint == fingerprint => {
                    (previous.input_id, previous.completed)
                }
                Some(_) => (Uuid::new_v4().to_string(), None),
                None => (Uuid::new_v4().to_string(), None),
            };
            let entry = UnackedPrompt {
                fingerprint: fingerprint.clone(),
                input_id: input_id.clone(),
                completed: cached.clone(),
            };
            if state.entries.insert(session_id.clone(), entry).is_none() {
                state.order.push_back(session_id.clone());
            }
            while state.entries.len() > MAX_UNACKED {
                let Some(victim) = state.order.pop_front() else {
                    break;
                };
                state.entries.remove(&victim);
            }
            cached_hit = cached;
            input_id
        };
        if let Some(cached) = cached_hit {
            if let Some(text) = cached.final_text.as_deref().filter(|text| !text.is_empty()) {
                self.send_agent_text(connection, &session, text, true);
            }
            return Ok(PromptCompletion {
                result: cached.result,
                final_text: cached.final_text,
                session_id: Some(session_id),
                input_id: Some(input_id),
                fingerprint: Some(fingerprint),
            });
        }
        let staged_attachments = stage_prompt_images(
            &mut normalized,
            self.inner.config.profile_root.as_deref(),
            self.inner.config.remote_image_fetcher.as_deref(),
        )
        .await?;
        text = normalized.text.clone();
        let cancel = CancellationToken::new();
        let steer = {
            let mut inner = lock(&session.inner);
            inner.running = true;
            inner.cancel = Some(cancel.clone());
            inner.current_prompt_text = text.clone();
            inner.active_input_id = Some(input_id.clone());
            inner.message_ids.close();
            inner.steer.clone()
        };
        let (model, provider, reasoning_effort, service_tier, title, editor_mcp_servers, mode) = {
            let inner = lock(&session.inner);
            (
                inner.model.clone(),
                inner.provider.clone(),
                inner.config.get(REASONING_CONFIG_ID).cloned(),
                inner.config.get(SERVICE_TIER_CONFIG_ID).cloned(),
                inner.title.clone(),
                inner.editor_mcp_servers.clone(),
                inner.mode.clone(),
            )
        };
        lock(&self.inner.prompt_connections).insert(session_id.clone(), Arc::clone(connection));
        self.logger().info(&format!(
            "Prompt on session {session_id}: {}",
            redact_log_line(
                &prompt_display_text(prompt_value)
                    .chars()
                    .take(100)
                    .collect::<String>()
            )
        ));
        let prompts: Arc<dyn PromptClient> = Arc::new(AcpPromptBridge {
            server: self.clone(),
        });
        let session_id_parsed: SessionId = session_id
            .parse()
            .map_err(|_| acp_invalid_params("invalid session id"))?;
        let request = AcpTurnRequest {
            session_id: session_id_parsed,
            cwd: cwd.to_string_lossy().into_owned(),
            text: text.clone(),
            input_id: input_id.clone(),
            model: (!model.trim().is_empty()).then_some(model),
            provider: (!provider.trim().is_empty()).then_some(provider),
            reasoning_effort,
            service_tier,
            title,
            steer,
            prompts: Some(prompts),
            mcp_servers: editor_mcp_servers,
            attachments: staged_attachments,
            edit_approval: Some(hermes_tools::edit_approval::EditApprovalPolicy::parse(
                mode_for_policy(&mode),
            )),
        };
        let (events_tx, mut events_rx) = mpsc::channel::<TurnEvent>(256);
        let runner = Arc::clone(&self.inner.runner);
        let cancel_for_runner = cancel.clone();
        let join =
            tokio::spawn(async move { runner.run(request, events_tx, cancel_for_runner).await });
        let mut streamed = String::new();
        let mut usage_event: Option<TokenUsage> = None;
        let mut open_tools: HashMap<String, String> = HashMap::new();
        let mut committed_head: Option<String> = None;
        while let Some(event) = events_rx.recv().await {
            match event {
                TurnEvent::Text { delta } => {
                    if delta.is_empty() {
                        continue;
                    }
                    streamed.push_str(&delta);
                    self.send_chunk_with_id(connection, &session, |id| {
                        agent_message_update(&delta, id)
                    });
                }
                TurnEvent::Reasoning { delta } => {
                    if delta.is_empty() {
                        continue;
                    }
                    self.send_chunk_with_id(connection, &session, |id| thought_update(&delta, id));
                }
                TurnEvent::Usage { counts } => {
                    usage_event = Some(match usage_event {
                        Some(total) => total.merge(counts),
                        None => counts,
                    });
                }
                TurnEvent::ToolStarted { id, name } => {
                    open_tools.insert(id.clone(), name.clone());
                    self.broadcast_session_update(&session.id, tool_start_update(&id, &name));
                }
                TurnEvent::ToolFinished { id } => {
                    if let Some(name) = open_tools.remove(&id) {
                        self.broadcast_session_update(
                            &session.id,
                            tool_complete_update(&id, &name, "completed"),
                        );
                    }
                }
                TurnEvent::ToolBlocked { id } => {
                    let name = open_tools.remove(&id).unwrap_or_else(|| "tool".to_owned());
                    self.broadcast_session_update(
                        &session.id,
                        tool_complete_update(&id, &name, "failed"),
                    );
                }
                TurnEvent::Committed { session_id, .. } => {
                    let head = session_id.as_str().to_owned();
                    if head != session.id {
                        committed_head = Some(head);
                    }
                }
            }
        }
        let joined = join.await;
        let was_cancelled = cancel.is_cancelled();
        let mut stop_reason = "end_turn".to_owned();
        let mut final_text: Option<String> = None;
        let usage: TokenUsage;
        let mut error_text: Option<String> = None;
        match joined {
            Ok(Ok(outcome)) => {
                let TurnOutcome {
                    response,
                    usage: outcome_usage,
                    transcript,
                    ..
                } = outcome;
                usage = if token_usage_nonzero(outcome_usage) {
                    outcome_usage
                } else {
                    usage_event.unwrap_or_default()
                };
                if was_cancelled {
                    stop_reason = "cancelled".to_owned();
                }
                final_text = Some(response.clone());
                let mut inner = lock(&session.inner);
                inner.last_active = now_secs();
                match transcript {
                    Some(transcript) => inner.history = transcript,
                    None => {
                        inner.history.push(Message::User {
                            content: text.clone(),
                        });
                        if !response.trim().is_empty() {
                            inner.history.push(Message::Assistant {
                                content: response.clone(),
                                reasoning: Vec::new(),
                            });
                        }
                    }
                }
            }
            Ok(Err(failure)) => {
                usage = usage_event.unwrap_or_default();
                let cancelled = was_cancelled || failure.cancelled;
                if cancelled {
                    stop_reason = "cancelled".to_owned();
                } else {
                    error_text = Some(format!("Error: {}", failure.message));
                }
                let mut inner = lock(&session.inner);
                inner.last_active = now_secs();
                match failure.transcript {
                    Some(transcript) => inner.history = transcript,
                    None => {
                        inner.history.push(Message::User {
                            content: text.clone(),
                        });
                        if !cancelled {
                            inner.history.push(Message::Assistant {
                                content: error_text.clone().unwrap_or_default(),
                                reasoning: Vec::new(),
                            });
                        }
                    }
                }
            }
            Err(join_error) => {
                usage = usage_event.unwrap_or_default();
                if was_cancelled {
                    stop_reason = "cancelled".to_owned();
                } else {
                    error_text = Some(format!("Error: runner task failed: {join_error}"));
                }
            }
        }
        lock(&self.inner.prompt_connections).remove(&session_id);
        {
            let mut inner = lock(&session.inner);
            inner.running = false;
            inner.cancel = None;
            inner.active_input_id = None;
            inner.usage = accumulate_usage(inner.usage, usage);
            inner.last_context_tokens = if token_usage_nonzero(usage) {
                usage.input_tokens.saturating_add(usage.output_tokens)
            } else {
                0
            };
            if was_cancelled && inner.interrupted_prompt_text.is_empty() {
                inner.interrupted_prompt_text = inner.current_prompt_text.clone();
            }
            inner.current_prompt_text.clear();
        }
        for (id, name) in open_tools.drain() {
            self.broadcast_session_update(&session.id, tool_complete_update(&id, &name, "failed"));
        }
        // Final text exactly once: streamed deltas already carried it unless transformed/missing.
        let final_chunk = if let Some(error) = &error_text {
            Some(error.clone())
        } else if let Some(text) = final_text.as_deref() {
            if text.is_empty() {
                None
            } else if streamed.is_empty() {
                Some(text.to_owned())
            } else if text.starts_with(&streamed) {
                let rest = &text[streamed.len()..];
                (!rest.is_empty()).then(|| rest.to_owned())
            } else if text.trim() != streamed.trim() {
                Some(format!("\n\n{text}"))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(chunk) = final_chunk.as_deref() {
            self.send_agent_text(connection, &session, chunk, true);
        } else {
            lock(&session.inner).message_ids.close();
        }
        if error_text.is_some() {
            final_text = error_text;
        }
        if let Some(new_head) = committed_head {
            let previous_head = {
                let mut inner = lock(&session.inner);
                let previous = inner
                    .current_hermes_session_id
                    .clone()
                    .unwrap_or_else(|| session.id.clone());
                inner.current_hermes_session_id = Some(new_head.clone());
                previous
            };
            if previous_head != new_head {
                let title = lock(&session.inner).title.clone();
                let meta = self.session_provenance_meta(&session, Some(&previous_head));
                self.broadcast_session_update(
                    &session.id,
                    session_info_update(
                        title.as_deref(),
                        Some(&chrono::Utc::now().to_rfc3339()),
                        Some(meta),
                    ),
                );
            }
        }
        self.send_usage_update(&session);
        self.persist_session_state(&session).await;
        let mut result = Map::new();
        result.insert("stopReason".to_owned(), json!(stop_reason));
        if let Some(usage_json) = usage_json(usage) {
            result.insert("usage".to_owned(), usage_json);
        }
        let result = Value::Object(result);
        self.logger().info(&format!(
            "Turn finished on session {session_id}: {stop_reason}"
        ));
        Ok(PromptCompletion {
            result,
            final_text,
            session_id: Some(session_id),
            input_id: Some(input_id),
            fingerprint: Some(fingerprint),
        })
    }

    async fn run_slash_command(
        &self,
        session: &Arc<SessionState>,
        _connection: &Connection,
        command: &str,
        alias_used: &str,
        arg: &str,
    ) -> SlashOutcome {
        let _ = self
            .invoke_hook(
                "pre_command",
                json!({
                    "surface": "acp",
                    "command": command,
                    "alias_used": alias_used,
                    "args_raw": arg,
                    "session_key": session.id,
                    "platform": "acp",
                }),
            )
            .await;
        let snapshot = {
            let inner = lock(&session.inner);
            (
                inner.running,
                inner.command_op,
                inner.model.clone(),
                inner.provider.clone(),
                inner.cwd.clone(),
                inner.title.clone(),
                inner.usage,
                inner.history.clone(),
                inner
                    .editor_mcp
                    .as_ref()
                    .map(|selection| selection.names.clone())
                    .unwrap_or_default(),
            )
        };
        let (running, command_op, model, provider, cwd, title, usage, history, editor_mcp_names) =
            snapshot;
        let busy = |name: &str| {
            SlashOutcome::Answer(format!(
                "⏳ Session is busy; /{name} only works while the session is idle. Wait for the current response or cancel first."
            ))
        };
        let mutating = matches!(command, "reset" | "compress" | "model");
        let _command_guard = if mutating {
            let mut inner = lock(&session.inner);
            if inner.running || inner.command_op {
                drop(inner);
                return busy(command);
            }
            inner.command_op = true;
            Some(CommandOpGuard { session })
        } else {
            None
        };
        let idle_busy = running || command_op;
        match command {
            "help" => SlashOutcome::Answer(slash_commands::help_text()),
            "version" => {
                SlashOutcome::Answer(format!("Hermes Agent v{}", self.inner.config.version))
            }
            "tools" => SlashOutcome::Answer(slash_commands::tools_text_with_mcp(&editor_mcp_names)),
            "status" => {
                let running_label = if running { "running" } else { "idle" };
                let mut lines = vec![
                    format!("Session: {}", session.id),
                    format!("Cwd: {}", cwd.display()),
                    format!("Model: {model}"),
                    format!(
                        "Provider: {}",
                        if provider.is_empty() {
                            "auto"
                        } else {
                            &provider
                        }
                    ),
                    format!("State: {running_label}"),
                    format!("Messages: {}", history.len()),
                ];
                if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                    lines.insert(1, format!("Title: {title}"));
                }
                SlashOutcome::Answer(lines.join("\n"))
            }
            "usage" => {
                let total = usage.input_tokens.saturating_add(usage.output_tokens);
                if total == 0
                    && usage.cache_read_tokens == 0
                    && usage.cache_write_tokens == 0
                    && usage.reasoning_tokens == 0
                {
                    return SlashOutcome::Answer("No token usage recorded yet.".to_owned());
                }
                let mut lines = vec![
                    format!("Input tokens: {}", usage.input_tokens),
                    format!("Output tokens: {}", usage.output_tokens),
                    format!("Total tokens: {total}"),
                ];
                if usage.cache_read_tokens > 0 {
                    lines.push(format!("Cache read tokens: {}", usage.cache_read_tokens));
                }
                if usage.cache_write_tokens > 0 {
                    lines.push(format!("Cache write tokens: {}", usage.cache_write_tokens));
                }
                if usage.reasoning_tokens > 0 {
                    lines.push(format!("Reasoning tokens: {}", usage.reasoning_tokens));
                }
                SlashOutcome::Answer(lines.join("\n"))
            }
            "context" => {
                let mut user = 0usize;
                let mut assistant = 0usize;
                let mut tool = 0usize;
                let mut chars = 0usize;
                for message in &history {
                    match message {
                        Message::User { content } => {
                            user += 1;
                            chars += content.len();
                        }
                        Message::Assistant { content, .. } => {
                            assistant += 1;
                            chars += content.len();
                        }
                        Message::AssistantToolCalls { content, .. } => {
                            assistant += 1;
                            chars += content.as_deref().unwrap_or("").len();
                        }
                        Message::Tool { content, .. } => {
                            tool += 1;
                            chars += content.len();
                        }
                    }
                }
                let count = history.len();
                let mut lines = vec![if count == 0 {
                    "Conversation is empty (no messages yet).".to_owned()
                } else {
                    format!("Conversation: {count} messages")
                }];
                lines.push(format!(
                    "  user: {user}, assistant: {assistant}, tool: {tool}"
                ));
                lines.push(format!("Model: {model}"));
                lines.push(format!(
                    "Provider: {}",
                    if provider.is_empty() {
                        "auto"
                    } else {
                        &provider
                    }
                ));
                let approx_tokens = chars.div_ceil(4);
                if approx_tokens > 0 {
                    lines.push(format!("Context usage: ~{approx_tokens} tokens"));
                }
                lines.push(
                    "Tip: run /compress to compress manually before the threshold.".to_owned(),
                );
                SlashOutcome::Answer(lines.join("\n"))
            }
            "model" => {
                if arg.trim().is_empty() {
                    return SlashOutcome::Answer(format!(
                        "Current model: {model}\nProvider: {}",
                        if provider.is_empty() {
                            "auto"
                        } else {
                            &provider
                        }
                    ));
                }
                if let Err(error) = self.apply_model_choice(session, arg).await {
                    return SlashOutcome::Answer(format!("Model switch failed: {}", error.message));
                }
                self.broadcast_config_update(&session.id);
                let (new_model, new_provider) = {
                    let inner = lock(&session.inner);
                    (inner.model.clone(), inner.provider.clone())
                };
                self.logger().info(&format!(
                    "Session {}: model switched to {new_model}",
                    session.id
                ));
                SlashOutcome::Answer(format!(
                    "Model switched to: {new_model}\nProvider: {}",
                    if new_provider.is_empty() {
                        "auto"
                    } else {
                        &new_provider
                    }
                ))
            }
            "reset" => {
                {
                    let mut inner = lock(&session.inner);
                    inner.history.clear();
                    inner.last_context_tokens = 0;
                    inner.message_ids.close();
                }
                self.retire_unacked(&session.id);
                let _ = self
                    .invoke_hook(
                        "on_session_reset",
                        json!({
                            "session_id": session.id,
                            "old_session_id": session.id,
                            "new_session_id": session.id,
                            "reason": "new_session",
                            "session_key": session.id,
                            "platform": "acp",
                        }),
                    )
                    .await;
                self.persist_session_state(session).await;
                self.send_usage_update(session);
                SlashOutcome::Answer("Conversation history cleared.".to_owned())
            }
            "compress" => {
                let parsed = hermes_runtime::manual_compress::parse_compress_args(arg);
                if parsed.aggressive {
                    return SlashOutcome::Answer(
                        hermes_runtime::manual_compress::AGGRESSIVE_UNSUPPORTED.to_owned(),
                    );
                }
                if history.is_empty() {
                    return SlashOutcome::Answer(
                        "Nothing to compress — conversation is empty.".to_owned(),
                    );
                }
                let Ok(session_id_parsed) = session.id.parse::<SessionId>() else {
                    return SlashOutcome::Answer(
                        "Compression failed: invalid session id".to_owned(),
                    );
                };
                let request = CompressRunRequest {
                    session_id: session_id_parsed,
                    cwd: cwd.to_string_lossy().into_owned(),
                    source: "acp".to_owned(),
                    transcript: history,
                    focus_topic: (!arg.trim().is_empty()).then(|| arg.trim().to_owned()),
                };
                match self.inner.runner.compress(request).await {
                    Err(error) if error.contains("not supported") => SlashOutcome::Answer(
                        "Context compression is not available in this ACP session; use `hermes chat` for manual /compress."
                            .to_owned(),
                    ),
                    Err(error) => SlashOutcome::Answer(format!("Compression failed: {error}")),
                    Ok(outcome) => {
                        let reply = if outcome.status == "preview" {
                            outcome
                                .preview_lines
                                .as_ref()
                                .map(|lines| lines.join("\n"))
                                .filter(|text| !text.is_empty())
                                .or_else(|| outcome.message.clone())
                                .unwrap_or_else(|| "Preview — no changes made.".to_owned())
                        } else if outcome.status == "aborted" {
                            outcome
                                .message
                                .clone()
                                .unwrap_or_else(|| "Compression aborted.".to_owned())
                        } else if outcome.compressed {
                            format!(
                                "Context compressed: {} -> {} messages\n~{} -> ~{} tokens",
                                outcome.before_messages,
                                outcome.after_messages,
                                format_thousands(outcome.before_tokens),
                                format_thousands(outcome.after_tokens)
                            )
                        } else {
                            outcome
                                .message
                                .clone()
                                .unwrap_or_else(|| "No changes from compression.".to_owned())
                        };
                        let mut history_replaced = false;
                        if let Some(messages) = outcome.messages {
                            let mut inner = lock(&session.inner);
                            inner.history = messages;
                            inner.last_context_tokens = 0;
                            inner.message_ids.close();
                            inner.last_active = now_secs();
                            history_replaced = true;
                        }
                        self.retire_unacked(&session.id);
                        self.persist_session_state(session).await;
                        if history_replaced {
                            self.send_usage_update(session);
                        }
                        SlashOutcome::Answer(reply)
                    }
                }
            }
            "steer" => {
                let guidance = arg.trim();
                if guidance.is_empty() {
                    return SlashOutcome::Answer("Usage: /steer <guidance>".to_owned());
                }
                if running {
                    let pushed = lock(&session.inner).steer.push(guidance);
                    if pushed {
                        let preview: String = guidance.chars().take(80).collect();
                        let suffix = if guidance.chars().count() > 80 {
                            "..."
                        } else {
                            ""
                        };
                        return SlashOutcome::Answer(format!(
                            "⏩ Steer queued for the active turn: {preview}{suffix}"
                        ));
                    }
                }
                SlashOutcome::Submit(guidance.to_owned())
            }
            "queue" => {
                let prompt = arg.trim();
                if prompt.is_empty() {
                    return SlashOutcome::Answer("Usage: /queue <prompt>".to_owned());
                }
                if running {
                    let mut inner = lock(&session.inner);
                    if inner.queued.len() >= MAX_QUEUED_PROMPTS {
                        return SlashOutcome::Answer("session prompt queue is full".to_owned());
                    }
                    inner.queued.push_back(prompt.to_owned());
                    let count = inner.queued.len();
                    return SlashOutcome::Answer(format!(
                        "Queued for the next turn. ({count} queued)"
                    ));
                }
                SlashOutcome::Submit(prompt.to_owned())
            }
            "title" => {
                if idle_busy {
                    return busy("title");
                }
                if arg.trim().is_empty() {
                    return SlashOutcome::Answer(
                        title.unwrap_or_else(|| "No title set.".to_owned()),
                    );
                }
                let new_title = arg.trim().to_owned();
                if let Some(root) = self.inner.config.profile_root.clone()
                    && let Ok(id) = session.id.parse::<SessionId>()
                {
                    match set_session_title(root, id, &new_title).await {
                        Ok(Some(owner)) => {
                            return SlashOutcome::Answer(format!(
                                "Session title is already in use by session {owner}."
                            ));
                        }
                        Ok(None) => {}
                        Err(error) => {
                            return SlashOutcome::Answer(format!(
                                "Could not save session title: {error}"
                            ));
                        }
                    }
                }
                lock(&session.inner).title = Some(new_title.clone());
                let meta = self.session_provenance_meta(session, None);
                self.broadcast_session_update(
                    &session.id,
                    session_info_update(
                        Some(&new_title),
                        Some(&chrono::Utc::now().to_rfc3339()),
                        Some(meta),
                    ),
                );
                SlashOutcome::Answer(format!("Session title set: {new_title}"))
            }
            "undo" => {
                if idle_busy {
                    return busy("undo");
                }
                let turns = if arg.trim().is_empty() {
                    1usize
                } else {
                    match arg.trim().parse::<usize>() {
                        Ok(value) if value > 0 => value,
                        _ => return SlashOutcome::Answer("Usage: /undo [N]".to_owned()),
                    }
                };
                let (removed, removed_message) = {
                    let mut inner = lock(&session.inner);
                    let user_indices: Vec<usize> = inner
                        .history
                        .iter()
                        .enumerate()
                        .filter_map(|(index, message)| {
                            matches!(message, Message::User { .. }).then_some(index)
                        })
                        .collect();
                    if user_indices.is_empty() {
                        return SlashOutcome::Answer("No user message to undo.".to_owned());
                    }
                    let start = user_indices[user_indices.len().saturating_sub(turns)];
                    let removed = inner.history.len() - start;
                    let removed_message = inner
                        .history
                        .get(start)
                        .and_then(|message| match message {
                            Message::User { content } => Some(content.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    inner.history.truncate(start);
                    inner.message_ids.close();
                    (removed, removed_message)
                };
                self.retire_unacked(&session.id);
                self.persist_session_state(session).await;
                let mut reply = format!("Undid {turns} turn(s) ({removed} message(s)).");
                if !removed_message.trim().is_empty() {
                    reply.push_str(&format!("\nRemoved message: {removed_message}"));
                }
                SlashOutcome::Answer(reply)
            }
            "retry" => {
                if idle_busy {
                    return busy("retry");
                }
                let last = {
                    let inner = lock(&session.inner);
                    inner.history.iter().enumerate().rev().find_map(
                        |(index, message)| match message {
                            Message::User { content } => Some((index, content.clone())),
                            _ => None,
                        },
                    )
                };
                let Some((index, content)) = last else {
                    return SlashOutcome::Answer("No user message to retry.".to_owned());
                };
                if slash_commands::parse_command(&content).is_some() {
                    return SlashOutcome::Answer("Cannot retry a slash command.".to_owned());
                }
                if content.contains("[Attached image:")
                    || content.contains("[Image omitted:")
                    || content.contains("[Attached file:")
                    || content.contains("[Binary file omitted:")
                {
                    return SlashOutcome::Answer(
                        "/retry: retry does not support media or unknown content parts".to_owned(),
                    );
                }
                {
                    let mut inner = lock(&session.inner);
                    inner.history.truncate(index);
                    inner.message_ids.close();
                }
                self.retire_unacked(&session.id);
                SlashOutcome::Submit(content)
            }
            other => SlashOutcome::Answer(format!("Unknown command: /{other}")),
        }
    }

    fn emit_quick_reply(&self, _connection: &Connection, session: &SessionState, text: &str) {
        let _ = self.broadcast_agent_text_no_id(&session.id, text);
    }

    /// Server-side file capability: an injected [`FsCapability`] wins, then the client's
    /// advertised `fs.readTextFile` capability over the live connection, then the confined local
    /// bridge.
    pub async fn read_text_file(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let Some(session) = self.get_session(session_id) else {
            return Err(acp_invalid_params("unknown session"));
        };
        let cwd = lock(&session.inner).cwd.clone();
        let params = params
            .as_object()
            .ok_or_else(|| acp_invalid_params("invalid params: expected an object"))?;
        if let Some(fs) = self.inner.config.fs.clone() {
            return fs.read_text_file(&cwd, session_id, params);
        }
        if self.client_fs_capabilities().0
            && let Some(connection) = self.current_connection()
        {
            let result = connection
                .request(
                    "fs/read_text_file",
                    Value::Object(params.clone()),
                    Some(session_id),
                    Duration::from_secs(30),
                )
                .await;
            return match result {
                Ok(value) => Ok(value),
                Err(ClientRequestError::Rpc(error)) => Err(error),
                Err(ClientRequestError::Timeout) => Err(RpcError::new(
                    -32000,
                    "fs/read_text_file timed out waiting for the ACP client",
                )),
                Err(ClientRequestError::Unavailable) => {
                    LocalFsCapability.read_text_file(&cwd, session_id, params)
                }
            };
        }
        LocalFsCapability.read_text_file(&cwd, session_id, params)
    }

    pub async fn write_text_file(
        &self,
        session_id: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let Some(session) = self.get_session(session_id) else {
            return Err(acp_invalid_params("unknown session"));
        };
        let cwd = lock(&session.inner).cwd.clone();
        let params = params
            .as_object()
            .ok_or_else(|| acp_invalid_params("invalid params: expected an object"))?;
        if let Some(fs) = self.inner.config.fs.clone() {
            return fs.write_text_file(&cwd, session_id, params);
        }
        if self.client_fs_capabilities().1
            && let Some(connection) = self.current_connection()
        {
            let result = connection
                .request(
                    "fs/write_text_file",
                    Value::Object(params.clone()),
                    Some(session_id),
                    Duration::from_secs(30),
                )
                .await;
            return match result {
                Ok(value) => Ok(value),
                Err(ClientRequestError::Rpc(error)) => Err(error),
                Err(ClientRequestError::Timeout) => Err(RpcError::new(
                    -32000,
                    "fs/write_text_file timed out waiting for the ACP client",
                )),
                Err(ClientRequestError::Unavailable) => {
                    LocalFsCapability.write_text_file(&cwd, session_id, params)
                }
            };
        }
        LocalFsCapability.write_text_file(&cwd, session_id, params)
    }

    fn attach_connection(&self, connection: Arc<Connection>) {
        lock(&self.inner.connections).insert(connection.id, connection);
    }

    /// Detach one viewer. Sessions still watched by another connection stay live and keep
    /// their turn/replay state; sessions that lose their last viewer end with
    /// `session/ended` notification (`acp_disconnect` policy end stamp).
    fn detach_connection(&self, connection_id: u64) -> Vec<String> {
        let active = lock(&self.inner.connections).remove(&connection_id);
        if let Some(connection) = active {
            connection.close();
        }
        lock(&self.inner.prompt_connections).retain(|_, connection| connection.id != connection_id);
        {
            let mut pending = lock(&self.inner.pending_permissions);
            pending.retain(|_, permission| {
                permission.viewers.retain(|id| *id != connection_id);
                !permission.viewers.is_empty()
            });
        }
        let connections_empty = lock(&self.inner.connections).is_empty();
        let owned_sessions: Vec<String> = {
            let mut viewers = lock(&self.inner.viewers);
            let mut owned = Vec::new();
            for (session_id, ids) in viewers.iter_mut() {
                ids.remove(&connection_id);
                if ids.is_empty() {
                    owned.push(session_id.clone());
                }
            }
            owned
        };
        let sessions: Vec<Arc<SessionState>> = {
            let mut table = lock(&self.inner.sessions);
            let mut ended = Vec::new();
            if connections_empty {
                for (_session_id, session) in table.drain() {
                    ended.push(session);
                }
            } else {
                for session_id in &owned_sessions {
                    if let Some(session) = table.remove(session_id) {
                        ended.push(session);
                    }
                }
            }
            ended
        };
        let mut ids = Vec::new();
        for session in sessions {
            ids.push(session.id.clone());
            let active_input = {
                let mut inner = lock(&session.inner);
                if let Some(token) = inner.cancel.take() {
                    token.cancel();
                }
                if inner.running {
                    inner.running = false;
                    inner.active_input_id.take()
                } else {
                    None
                }
            };
            if let Some(input_id) = active_input {
                self.record_lost(&session.id, &input_id);
            }
            self.retire_unacked(&session.id);
        }
        if connections_empty && !ids.is_empty() {
            lock(&self.inner.replay).sessions.clear();
            lock(&self.inner.viewers).clear();
            lock(&self.inner.prompt_connections).clear();
        } else {
            let mut viewers = lock(&self.inner.viewers);
            let mut replay = lock(&self.inner.replay);
            for session_id in &ids {
                viewers.remove(session_id);
                replay.sessions.remove(session_id);
            }
        }
        if !ids.is_empty() {
            let remaining: Vec<Arc<Connection>> =
                lock(&self.inner.connections).values().cloned().collect();
            for session_id in &ids {
                for connection in &remaining {
                    connection.send_notification(
                        "session/ended",
                        json!({"sessionId": session_id, "reason": "acp_disconnect"}),
                    );
                }
            }
        }
        ids
    }

    async fn mark_sessions_ended(&self, session_ids: Vec<String>) {
        if let Some(root) = self.inner.config.profile_root.clone() {
            let ids = session_ids.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for session_id in ids {
                    let _ = patch_session_api(
                        &root,
                        &session_id,
                        SessionPatch {
                            end_reason: Some("acp_disconnect".to_owned()),
                            ..SessionPatch::default()
                        },
                    );
                }
            })
            .await;
        }
        for session_id in session_ids {
            let _ = self
                .invoke_hook(
                    "on_session_finalize",
                    json!({
                        "session_id": session_id,
                        "platform": "acp",
                        "reason": "acp_disconnect",
                    }),
                )
                .await;
        }
    }
}

fn attach_interrupted_prompt(interrupted_prompt: &str, guidance: &str) -> String {
    format!(
        "{}\n\nUser correction/guidance after interrupt: {}",
        interrupted_prompt.trim(),
        guidance.trim()
    )
}

fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

enum SlashOutcome {
    Answer(String),
    Submit(String),
}

#[derive(Debug)]
struct PromptCompletion {
    result: Value,
    final_text: Option<String>,
    session_id: Option<String>,
    input_id: Option<String>,
    fingerprint: Option<String>,
}

impl PromptCompletion {
    fn simple(result: Value) -> Self {
        Self {
            result,
            final_text: None,
            session_id: None,
            input_id: None,
            fingerprint: None,
        }
    }

    fn for_session(session_id: &str, result: Value) -> Self {
        Self {
            result,
            final_text: None,
            session_id: Some(session_id.to_owned()),
            input_id: None,
            fingerprint: None,
        }
    }
}

fn token_usage_nonzero(usage: TokenUsage) -> bool {
    usage.input_tokens > 0
        || usage.output_tokens > 0
        || usage.cache_read_tokens > 0
        || usage.cache_write_tokens > 0
        || usage.reasoning_tokens > 0
        || usage.cache_write_1h_tokens > 0
}

fn accumulate_usage(total: TokenUsage, add: TokenUsage) -> TokenUsage {
    total.merge(add)
}

fn usage_json(usage: TokenUsage) -> Option<Value> {
    if !token_usage_nonzero(usage) {
        return None;
    }
    let mut object = Map::new();
    object.insert("inputTokens".to_owned(), json!(usage.input_tokens));
    object.insert("outputTokens".to_owned(), json!(usage.output_tokens));
    object.insert(
        "totalTokens".to_owned(),
        json!(usage.input_tokens.saturating_add(usage.output_tokens)),
    );
    if usage.reasoning_tokens > 0 {
        object.insert("thoughtTokens".to_owned(), json!(usage.reasoning_tokens));
    }
    if usage.cache_read_tokens > 0 {
        object.insert(
            "cachedReadTokens".to_owned(),
            json!(usage.cache_read_tokens),
        );
    }
    Some(Value::Object(object))
}

fn prompt_fingerprint(session_id: &str, normalized: &NormalizedPrompt) -> String {
    let mut digest = Sha256::new();
    digest.update(session_id.as_bytes());
    digest.update([0]);
    let content = serde_json::to_string(&normalized.openai_content()).unwrap_or_default();
    digest.update(content.as_bytes());
    let bytes = digest.finalize();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn normalize_cwd_for_compare(raw: &str) -> String {
    let path = PathBuf::from(raw.trim());
    match path.canonicalize() {
        Ok(canonical) => canonical.to_string_lossy().into_owned(),
        Err(_) => {
            let mut normalized = PathBuf::new();
            for component in path.components() {
                match component {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        normalized.pop();
                    }
                    other => normalized.push(other.as_os_str()),
                }
            }
            normalized.to_string_lossy().into_owned()
        }
    }
}

fn detect_provider(root: &Path) -> Option<String> {
    let raw = hermes_config::profile_config::read_config(root).ok()?;
    let config = ModelConfig::parse_for_profile(root, &raw).ok()?;
    let route = hermes_providers::custom::main_route(&config, None, None);
    let route_exists = route.is_some();
    let provider = route
        .map(|route| route.provider)
        .or_else(|| config.provider.clone())?
        .trim()
        .to_ascii_lowercase();
    if provider.is_empty() || provider == "auto" {
        return None;
    }
    // Only advertise an authenticated runtime provider when the profile actually names a model,
    // endpoint or route; a bare profile still gets the terminal setup method.
    if route_exists
        || config
            .model
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty())
        || config
            .base_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
        || config
            .native
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    {
        Some(provider)
    } else {
        None
    }
}

struct AcpPromptBridge {
    server: AcpServer,
}

#[async_trait]
impl PromptClient for AcpPromptBridge {
    async fn approval(
        &self,
        session: &SessionId,
        request: &ApprovalRequest<'_>,
        timeout: Duration,
    ) -> PromptChoice {
        self.server
            .ask_approval(session.as_str(), request, timeout)
            .await
    }

    async fn clarify(
        &self,
        questions: &[ClarifyQuestion],
        timeout: Option<Duration>,
    ) -> ClarifyReply {
        self.server.ask_clarify(questions, timeout).await
    }

    async fn edit_approval(
        &self,
        session: &SessionId,
        proposal: &hermes_tools::edit_approval::EditProposal,
        timeout: Duration,
    ) -> PromptChoice {
        self.server
            .ask_edit_approval(session.as_str(), proposal, timeout)
            .await
    }
}

/// Serve one ACP connection over newline-delimited JSON-RPC on any async reader/writer.
pub async fn serve_stdio<R, W>(server: AcpServer, reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let closed = CancellationToken::new();
    let connection_id = server
        .inner
        .next_connection_id
        .fetch_add(1, Ordering::Relaxed);
    let connection = Arc::new(Connection::new(connection_id, tx, closed.clone()));
    server.attach_connection(Arc::clone(&connection));
    let writer_closed = closed.clone();
    let mut writer_task = tokio::spawn(async move {
        let mut writer = writer;
        loop {
            let frame = tokio::select! {
                biased;
                () = writer_closed.cancelled() => break,
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            let mut line = serde_json::to_string(&frame).unwrap_or_else(|error| {
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32603,\"message\":\"response serialization error: {error}\"}}}}"
                )
            });
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        writer_closed.cancel();
        let _ = writer.shutdown().await;
    });
    let mut reader = BufReader::new(reader);
    loop {
        let line: Vec<u8> = tokio::select! {
            biased;
            () = closed.cancelled() => break,
            line = read_bounded_line(&mut reader, MAX_FRAME_BYTES) => match line {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    connection.send_frame(error_frame(
                        Value::Null,
                        -32700,
                        format!("frame error: {error}"),
                    ));
                    break;
                }
            },
        };
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let frame: Value = match serde_json::from_str(text) {
            Ok(frame) => frame,
            Err(_) => {
                connection.send_frame(acp_parse_error("parse error"));
                continue;
            }
        };
        if let Value::Object(object) = &frame
            && !object.contains_key("method")
            && object.contains_key("id")
            && (object.contains_key("result") || object.contains_key("error"))
        {
            connection.resolve_response(&frame);
            continue;
        }
        let request = match normalize_acp_request(&frame) {
            Ok(request) => request,
            Err(response) => {
                connection.send_frame(response);
                continue;
            }
        };
        if request.method == "session/cancel" {
            if let Ok(session_id) = required_string(&request.params, "sessionId") {
                server.cancel_session(session_id);
            }
            if !request.notification {
                connection.send_frame(acp_success(request.id, Value::Null));
            }
            continue;
        }
        if request.notification {
            continue;
        }
        if request.method == "session/prompt" {
            let connection = Arc::clone(&connection);
            let server = server.clone();
            tokio::spawn(async move {
                handle_prompt_task(server, connection, request).await;
            });
            continue;
        }
        let method = request.method.clone();
        let response = match server.handle_request(&connection, &request).await {
            Ok(result) => acp_success(request.id.clone(), result),
            Err(error) => acp_error(request.id.clone(), &error),
        };
        let attach_session_id = if matches!(
            method.as_str(),
            "session/new" | "session/load" | "session/resume" | "session/fork"
        ) {
            response
                .pointer("/result/sessionId")
                .and_then(Value::as_str)
                .filter(|session_id| !session_id.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        connection.send_frame(response);
        if let Some(session_id) = attach_session_id {
            connection.send_notification(
                "session/update",
                json!({
                    "sessionId": session_id,
                    "update": slash_commands::available_commands_update(),
                }),
            );
            server.send_attach_usage_update(&connection, &session_id);
        }
    }
    let ended = server.detach_connection(connection_id);
    server.mark_sessions_ended(ended).await;
    drop(connection);
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    Ok(())
}

async fn handle_prompt_task(server: AcpServer, connection: Arc<Connection>, request: RpcRequest) {
    match server.prompt(&connection, &request.params).await {
        Ok(completion) => {
            let sent =
                connection.send_frame(acp_success(request.id.clone(), completion.result.clone()));
            if let (Some(session_id), Some(input_id)) = (
                completion.session_id.as_deref(),
                completion.input_id.as_deref(),
            ) {
                if sent {
                    server.ack_prompt(session_id, input_id);
                } else {
                    server.fail_delivery(&completion);
                }
            }
            if let Some(session_id) = completion.session_id.clone() {
                server.spawn_drain_if_needed(Arc::clone(&connection), session_id);
            }
        }
        Err(error) => {
            connection.send_frame(acp_error(request.id.clone(), &error));
        }
    }
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncBufRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok((!out.is_empty()).then_some(out));
        }
        if let Some(position) = buf.iter().position(|byte| *byte == b'\n') {
            if out.len().saturating_add(position) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds maximum size",
                ));
            }
            out.extend_from_slice(&buf[..position]);
            reader.consume(position + 1);
            if out.ends_with(b"\r") {
                out.pop();
            }
            return Ok(Some(out));
        }
        let length = buf.len();
        if out.len().saturating_add(length) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame exceeds maximum size",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_rpc::backend::TurnFailure;
    use std::sync::atomic::AtomicUsize;

    struct CountingRunner {
        calls: AtomicUsize,
        run: fn(&str) -> Result<TurnOutcome, TurnFailure>,
    }

    #[async_trait]
    impl AcpRunner for CountingRunner {
        fn route_info(&self) -> RouteInfo {
            RouteInfo {
                model: "fake-model".to_owned(),
                provider: "fake".to_owned(),
            }
        }

        async fn run(
            &self,
            request: AcpTurnRequest,
            _events: mpsc::Sender<TurnEvent>,
            _cancel: CancellationToken,
        ) -> Result<TurnOutcome, TurnFailure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            (self.run)(&request.text)
        }
    }

    fn reply(text: &str) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            response: text.to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object params")
    }

    fn test_connection() -> (Arc<Connection>, mpsc::UnboundedReceiver<Value>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Connection::new(1, tx, CancellationToken::new())),
            rx,
        )
    }

    #[tokio::test]
    async fn unacked_identity_is_reused_for_same_prompt_retry_and_cached_result_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(CountingRunner {
            calls: AtomicUsize::new(0),
            run: |_text| reply("done"),
        });
        let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
        let (connection, _rx) = test_connection();
        server.attach_connection(Arc::clone(&connection));
        let created = server
            .session_new(&params(
                json!({"cwd": dir.path().to_string_lossy(), "mcpServers": []}),
            ))
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        let prompt_params = params(json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "same words"}],
        }));
        let first = server.prompt(&connection, &prompt_params).await.unwrap();
        let first_input = first.input_id.clone().unwrap();
        assert_eq!(runner.calls.load(Ordering::Relaxed), 1);
        // Simulate the response never reaching the client (lost transport/ack).
        server.fail_delivery(&first);
        assert_eq!(
            server.retained_input_id(&session_id).as_deref(),
            Some(first_input.as_str())
        );
        let retry = server.prompt(&connection, &prompt_params).await.unwrap();
        assert_eq!(retry.input_id.as_deref(), Some(first_input.as_str()));
        assert_eq!(retry.result["stopReason"], "end_turn");
        // The cached completion is returned without running a second turn.
        assert_eq!(runner.calls.load(Ordering::Relaxed), 1);
        // Other work retires the retained identity; the same text later is new work.
        server.ack_prompt(&session_id, &first_input);
        let mut other = prompt_params.clone();
        other.insert(
            "prompt".to_owned(),
            json!([{"type": "text", "text": "other"}]),
        );
        let _ = server.prompt(&connection, &other).await.unwrap();
        let fresh = server.prompt(&connection, &prompt_params).await.unwrap();
        assert_ne!(fresh.input_id.as_deref(), Some(first_input.as_str()));
        assert_eq!(runner.calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn lost_turn_refuses_prompt_until_discard_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(CountingRunner {
            calls: AtomicUsize::new(0),
            run: |_text| reply("ok"),
        });
        let server = AcpServer::new(runner, AcpServerConfig::default());
        let (connection, mut rx) = test_connection();
        server.attach_connection(Arc::clone(&connection));
        let created = server
            .session_new(&params(
                json!({"cwd": dir.path().to_string_lossy(), "mcpServers": []}),
            ))
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        server.record_lost(&session_id, "lost-1");
        let refused = server
            .prompt(
                &connection,
                &params(json!({
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": "next input"}],
                })),
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, -32000);
        assert!(refused.message.contains("do not resend"));
        assert!(refused.message.contains("/discard lost-1"));
        assert!(refused.message.contains("sessions discard"));
        let discarded = server
            .prompt(
                &connection,
                &params(json!({
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": "/discard lost-1"}],
                })),
            )
            .await
            .unwrap();
        assert_eq!(discarded.result["stopReason"], "end_turn");
        assert_eq!(server.lost_turn_id(&session_id), None);
        // The discard emitted an agent notice.
        let mut saw_notice = false;
        while let Ok(frame) = rx.try_recv() {
            if frame
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("agent_message_chunk")
                && frame
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains("Discarded lost turn"))
            {
                saw_notice = true;
            }
        }
        assert!(saw_notice);
        let accepted = server
            .prompt(
                &connection,
                &params(json!({
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": "next input"}],
                })),
            )
            .await
            .unwrap();
        assert_eq!(accepted.result["stopReason"], "end_turn");
    }

    struct FakeFs {
        seen: Mutex<Vec<(String, String)>>,
    }

    impl FsCapability for FakeFs {
        fn read_text_file(
            &self,
            cwd: &Path,
            session_id: &str,
            params: &Map<String, Value>,
        ) -> Result<Value, RpcError> {
            self.seen.lock().unwrap().push((
                session_id.to_owned(),
                format!(
                    "read:{}:{}",
                    cwd.display(),
                    params["path"].as_str().unwrap_or_default()
                ),
            ));
            Ok(json!({"content": "sentinel-read"}))
        }

        fn write_text_file(
            &self,
            cwd: &Path,
            session_id: &str,
            params: &Map<String, Value>,
        ) -> Result<Value, RpcError> {
            self.seen.lock().unwrap().push((
                session_id.to_owned(),
                format!(
                    "write:{}:{}",
                    cwd.display(),
                    params["path"].as_str().unwrap_or_default()
                ),
            ));
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn fs_capability_seam_is_injectable_and_receives_session_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(CountingRunner {
            calls: AtomicUsize::new(0),
            run: |_text| reply("ok"),
        });
        let fs = Arc::new(FakeFs {
            seen: Mutex::new(Vec::new()),
        });
        let server = AcpServer::new(runner, AcpServerConfig::default().with_fs(fs.clone()));
        let created = server
            .session_new(&params(
                json!({"cwd": dir.path().to_string_lossy(), "mcpServers": []}),
            ))
            .await
            .unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        let read = server
            .read_text_file(&session_id, &json!({"path": "note.txt"}))
            .await
            .unwrap();
        assert_eq!(read["content"], "sentinel-read");
        let _ = server
            .write_text_file(&session_id, &json!({"path": "out.txt", "content": "x"}))
            .await
            .unwrap();
        let seen = fs.seen.lock().unwrap().clone();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            seen,
            vec![
                (
                    session_id.clone(),
                    format!("read:{}:note.txt", cwd.display())
                ),
                (session_id, format!("write:{}:out.txt", cwd.display())),
            ]
        );
    }
}
