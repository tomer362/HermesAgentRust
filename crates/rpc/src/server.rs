//! JSON-RPC dispatcher and core session/chat methods.
//!
//! The wire surface mirrors the pinned `tui_gateway` subset needed by a terminal
//! client: handshake/liveness, session create/list/resume/close/delete/status,
//! prompt submission with streamed events, stop/steer, and event replay. Methods
//! outside this bounded core answer upstream's `-32601` unknown-method error.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use hermes_config::auxiliary_task::PluginAuxiliaryTask;
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_providers::auxiliary_client::AuxiliaryTaskClient;
use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};
use hermes_runtime::automation::{IdleWakeKind, poll_idle};
use hermes_runtime::clock::SystemClock;
use hermes_runtime::compaction::CompactionPolicy;
use hermes_runtime::goal::{GoalManager, SystemGateRunner, UnavailableGoalJudge};
use hermes_runtime::heartbeat::{
    HeartbeatManager, HeartbeatState, dispatch_heartbeat_command, load_heartbeat,
};
use hermes_runtime::loops::{
    LoopConfig, LoopManager, LoopState, dispatch_loop_command, heartbeat_control_output, load_loop,
};
use hermes_runtime::reliability::context::{self, ContextInputs, compute_context_breakdown};
use hermes_runtime::state_meta::StateMetaStore;
use hermes_runtime::{Session, SteerQueue};
use hermes_sqlite::{
    SessionFilters, SessionNotFound, SessionTargetLookup, SqliteSession, list_sessions,
    lookup_session_target,
};
use hermes_tools::clarify::{ClarifyQuestion as ToolClarifyQuestion, ClarifyReply};
use hermes_tools::command_runner::{CommandRunner, ProcessCommandRunner, child_env};
use hermes_tools::registry::{ALL as TOOL_ENTRIES, TOOLSETS};
use serde_json::{Map, Value, json};
use sha2::Digest;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backend::{
    ProfileBackend, PromptClient, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner,
};
use crate::commands as slash_commands;
use crate::protocol::{
    CWD_REQUIRED, EMPTY_COMMAND, INVALID_CWD, METHOD_NOT_FOUND, RpcError, RpcRequest,
    SESSION_ACTIVE, SESSION_BUSY, SESSION_DELETE_FAILED, SESSION_ID_REQUIRED, SESSION_KEY_REQUIRED,
    SESSION_LIST_FAILED, SESSION_NOT_FOUND, SESSION_NOT_LIVE, SESSION_OPERATION_FAILED,
    TEXT_REQUIRED, TITLE_CONFLICT, TITLE_REQUIRED, UNKNOWN_COMMAND, UNKNOWN_PARAMS_KEY,
    error_response, event_frame, normalize_request, success_response, unknown_method_message,
    validate_unknown_params,
};
use crate::replay::ReplayBuffer;
use crate::server_requests::{
    CancelNotice, LockOutcome, PromptResolution, SUPPORTED_SERVER_REQUESTS, ServerRequestRegistry,
    is_response_frame, lock_answer_value,
};
use crate::side_agent::{
    AuxiliarySideAgent, BACKGROUND_TASK, ONESHOT_INSTRUCTIONS, SIDE_QUESTION_TASK, SideAgentRunner,
    side_question_user_prompt, side_task_id,
};
use crate::transport::Peer;

const IDEMPOTENCY_TTL: f64 = 600.0;
const DESKTOP_BACKEND_CONTRACT: u32 = 8;
/// Concurrent in-memory live sessions kept by one gateway before idle ones are evicted.
pub const MAX_LIVE_SESSIONS: usize = 64;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn format_timestamp(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "unknown".to_owned();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds.trunc() as i64, 0)
        .map(|timestamp| timestamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| format!("{seconds:.0}"))
}

pub(crate) fn truthy(value: &Value) -> bool {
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

pub(crate) fn param_flag(params: &Map<String, Value>, key: &str) -> bool {
    params.get(key).is_some_and(truthy)
}

pub(crate) fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn prompt_status_response(status: &str, include_admission_id: bool, admission_id: &str) -> Value {
    if include_admission_id {
        json!({"status": status, "admission_id": admission_id})
    } else {
        json!({"status": status})
    }
}

pub(crate) fn live_running(session: &Arc<LiveSession>) -> bool {
    lock(&session.state).running
}

fn groups_changed_rooms(
    method: &str,
    params: &Map<String, Value>,
    result: &Value,
) -> Option<Option<Vec<String>>> {
    let rooms = |room_id: String| {
        if room_id.is_empty() {
            None
        } else {
            Some(vec![room_id])
        }
    };
    let from_params = || rooms(param_string(params, "room_id"));
    let from_pointer = |pointer: &str| {
        rooms(
            result
                .pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )
    };
    match method {
        "groups.create" | "groups.rename" => {
            Some(from_pointer("/room/room_id").or_else(from_params))
        }
        "groups.send" | "groups.context" | "groups.continue" => {
            Some(from_pointer("/event/room_id").or_else(from_params))
        }
        "groups.stop"
        | "groups.disband"
        | "groups.retry"
        | "groups.discard"
        | "groups.approve"
        | "groups.peer.register"
        | "groups.replicate" => Some(from_params()),
        "groups.promote" | "groups.demote" => {
            Some(from_pointer("/room/room_id").or_else(from_params))
        }
        "groups.driver" => {
            let action = param_string(params, "action");
            if !matches!(
                action.as_str(),
                "task.admit"
                    | "task.start"
                    | "task.settle"
                    | "task.cancel"
                    | "task.cancel.begin"
                    | "task.cancel.complete"
                    | "task.resolve"
                    | "task.requeue"
                    | "task.defer"
            ) {
                return None;
            }
            Some(
                from_pointer("/task/room_id")
                    .or_else(|| from_pointer("/attempt/identity/room_id"))
                    .or_else(|| from_pointer("/lease/room_id"))
                    .or_else(from_params),
            )
        }
        _ => None,
    }
}

pub(crate) fn default_cwd() -> String {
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
pub(crate) struct QueuedPrompt {
    pub(crate) text: String,
    pub(crate) peer_id: Option<u64>,
    pub(crate) admission_id: String,
}

enum TurnEnd {
    Completed(String),
    Cancelled,
    Failed,
}

#[derive(Clone)]
pub(crate) struct LiveState {
    pub(crate) cwd: String,
    pub(crate) source: String,
    pub(crate) title: Option<String>,
    pub(crate) created_at: f64,
    pub(crate) last_active: f64,
    pub(crate) running: bool,
    pub(crate) finalizing: bool,
    pub(crate) turn_started_at: Option<f64>,
    pub(crate) cancel: Option<CancellationToken>,
    pub(crate) steer: Option<SteerQueue>,
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) reasoning_effort: String,
    pub(crate) show_reasoning: bool,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) close_on_disconnect: bool,
    pub(crate) messages: Vec<Message>,
    pub(crate) queued: VecDeque<QueuedPrompt>,
    pub(crate) subscribers: HashSet<u64>,
    pub(crate) inflight_user: Option<String>,
    pub(crate) inflight_assistant: String,
    pub(crate) attached_images: Vec<String>,
    pub(crate) cols: u32,
    pub(crate) subscriptions: HashMap<u64, String>,
    pub(crate) next_subscription: u64,
    pub(crate) current_admission_id: Option<String>,
    pub(crate) current_generation: Option<i64>,
}

pub(crate) struct LiveSession {
    pub(crate) id: String,
    pub(crate) state: Mutex<LiveState>,
}

pub(crate) struct Inner {
    pub(crate) profile_root: PathBuf,
    pub(crate) runner: Arc<dyn TurnRunner>,
    pub(crate) replay: ReplayBuffer,
    pub(crate) sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    pub(crate) idempotency: Mutex<HashMap<String, (String, f64)>>,
    pub(crate) peers: Mutex<HashMap<u64, Peer>>,
    pub(crate) next_peer_id: AtomicU64,
    pub(crate) requests: ServerRequestRegistry,
    pub(crate) mcp_flows: hermes_tools::mcp::OAuthFlowRegistry,
    pub(crate) mcp_host: Arc<hermes_tools::mcp::HostInteractiveRegistry>,
    pub(crate) subagents:
        Arc<Mutex<Option<Arc<hermes_runtime::subagent::BackgroundSubagentRegistry>>>>,
    pub(crate) plugin_tasks: Mutex<Vec<PluginAuxiliaryTask>>,
    pub(crate) groups_broadcast_counter: AtomicU64,
    pub(crate) foreign_roots: Mutex<hermes_sqlite::foreign_sessions::ForeignRoots>,
    pub(crate) paste_counter: AtomicU64,
    pub(crate) side_agent: Mutex<Option<Arc<dyn crate::side_agent::SideAgentRunner>>>,
    pub(crate) vault_runtime: Mutex<Arc<hermes_config::vault::VaultRuntime>>,
    pub(crate) vault_preview: Mutex<Arc<dyn hermes_config::vault::PreviewPageBackend>>,
    pub(crate) instance_id: String,
    pub(crate) authority_epoch: u64,
    pub(crate) clipboard_source: Mutex<Option<Arc<dyn crate::attachments::ClipboardImageSource>>>,
    pub(crate) pdf_renderer: Mutex<Option<Arc<dyn crate::attachments::PdfRenderer>>>,
    pub(crate) shell_executor: Mutex<Option<Arc<dyn crate::shell::ShellExecutor>>>,
    pub(crate) voice_state: Mutex<crate::voice::VoiceRuntimeState>,
    pub(crate) voice_backend: Mutex<Option<Arc<dyn crate::voice::VoiceBackend>>>,
    pub(crate) display_state: Mutex<crate::display::DisplayRuntimeState>,
    pub(crate) display_backend: Mutex<Option<Arc<dyn crate::display::DisplayBackend>>>,
    pub(crate) connector_registry: Mutex<Arc<dyn crate::connectors::ConnectorRegistry>>,
    pub(crate) billing_backend: Mutex<Arc<dyn crate::billing::BillingBackend>>,
    pub(crate) browser_state: Mutex<crate::browser::BrowserRuntimeState>,
    pub(crate) browser_controller: Mutex<Option<Arc<dyn crate::browser::BrowserController>>>,
    pub(crate) profile_write_lock: Mutex<()>,
    pub(crate) delegation_paused: Arc<AtomicBool>,
    pub(crate) free_tier_state: Mutex<crate::free_tier::FreeTierState>,
    pub(crate) free_tier_backend: Mutex<Arc<dyn crate::free_tier::FreeTierBackend>>,
    pub(crate) shared_metrics_state: Mutex<crate::shared_metrics::SharedMetricsState>,
    pub(crate) shared_metrics_backend: Mutex<Arc<dyn crate::shared_metrics::SharedMetricsBackend>>,
    pub(crate) diagnostics_backend: Mutex<Arc<dyn crate::diagnostics::DiagnosticsBackend>>,
    pub(crate) image_backend: Mutex<Arc<dyn crate::image::ImageBackend>>,
    pub(crate) cli_executor: Mutex<Option<Arc<dyn crate::cli_ops::CliExecutor>>>,
    pub(crate) battery_backend: Mutex<Arc<dyn crate::host::BatteryBackend>>,
    pub(crate) env_cache: Mutex<HashMap<PathBuf, BTreeMap<String, String>>>,
    pub(crate) pet_state: Mutex<crate::pets::PetRuntimeState>,
    pub(crate) pet_backend: Mutex<Arc<dyn crate::pets::PetBackend>>,
    pub(crate) worker_probe: Mutex<Arc<dyn crate::workers::WorkerProcessProbe>>,
}

#[derive(Clone)]
pub struct RpcServer {
    pub(crate) inner: Arc<Inner>,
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
        Self::new_with_parts(
            profile_root,
            runner,
            Arc::new(Mutex::new(None)),
            hermes_tools::mcp::HostInteractiveRegistry::new(),
        )
    }

    /// Test helper: construct a server without the background idle automation poller so
    /// post-turn notice admission tests are deterministic.
    #[doc(hidden)]
    pub fn new_without_idle_poller(profile_root: PathBuf, runner: Arc<dyn TurnRunner>) -> Self {
        let paused = Arc::new(AtomicBool::new(false));
        Self::new_with_parts_inner(
            profile_root,
            runner,
            Arc::new(Mutex::new(None)),
            hermes_tools::mcp::HostInteractiveRegistry::new(),
            paused,
            false,
        )
    }

    fn new_with_parts(
        profile_root: PathBuf,
        runner: Arc<dyn TurnRunner>,
        subagents: Arc<Mutex<Option<Arc<hermes_runtime::subagent::BackgroundSubagentRegistry>>>>,
        mcp_host: Arc<hermes_tools::mcp::HostInteractiveRegistry>,
    ) -> Self {
        let paused = Arc::new(AtomicBool::new(false));
        Self::new_with_parts_inner(profile_root, runner, subagents, mcp_host, paused, true)
    }

    fn new_with_parts_inner(
        profile_root: PathBuf,
        runner: Arc<dyn TurnRunner>,
        subagents: Arc<Mutex<Option<Arc<hermes_runtime::subagent::BackgroundSubagentRegistry>>>>,
        mcp_host: Arc<hermes_tools::mcp::HostInteractiveRegistry>,
        delegation_paused: Arc<AtomicBool>,
        spawn_idle_poller: bool,
    ) -> Self {
        let inner = Arc::new(Inner {
            profile_root,
            runner,
            replay: ReplayBuffer::default(),
            sessions: Mutex::new(HashMap::new()),
            idempotency: Mutex::new(HashMap::new()),
            peers: Mutex::new(HashMap::new()),
            next_peer_id: AtomicU64::new(1),
            requests: ServerRequestRegistry::default(),
            mcp_flows: hermes_tools::mcp::OAuthFlowRegistry::new(),
            mcp_host,
            subagents,
            plugin_tasks: Mutex::new(Vec::new()),
            groups_broadcast_counter: AtomicU64::new(1),
            foreign_roots: Mutex::new(hermes_sqlite::foreign_sessions::ForeignRoots::default()),
            paste_counter: AtomicU64::new(0),
            side_agent: Mutex::new(None),
            vault_runtime: Mutex::new(Arc::new(hermes_config::vault::VaultRuntime::new())),
            vault_preview: Mutex::new(Arc::new(hermes_config::vault::UnavailablePreviewBackend)),
            instance_id: uuid::Uuid::new_v4().simple().to_string(),
            authority_epoch: 1,
            clipboard_source: Mutex::new(None),
            pdf_renderer: Mutex::new(None),
            shell_executor: Mutex::new(None),
            voice_state: Mutex::new(crate::voice::VoiceRuntimeState::default()),
            voice_backend: Mutex::new(None),
            display_state: Mutex::new(crate::display::DisplayRuntimeState::default()),
            display_backend: Mutex::new(None),
            connector_registry: Mutex::new(Arc::new(
                crate::connectors_portal::PortalConnectorRegistry::new(),
            )),
            billing_backend: Mutex::new(Arc::new(
                crate::billing_portal::ProfileBillingBackend::new(),
            )),
            browser_state: Mutex::new(crate::browser::BrowserRuntimeState::default()),
            browser_controller: Mutex::new(None),
            profile_write_lock: Mutex::new(()),
            delegation_paused,
            free_tier_state: Mutex::new(crate::free_tier::FreeTierState::default()),
            free_tier_backend: Mutex::new(Arc::new(crate::free_tier::UnavailableFreeTierBackend)),
            shared_metrics_state: Mutex::new(crate::shared_metrics::SharedMetricsState::default()),
            shared_metrics_backend: Mutex::new(Arc::new(
                crate::shared_metrics::NoopSharedMetricsBackend,
            )),
            diagnostics_backend: Mutex::new(Arc::new(
                crate::diagnostics::UnavailableDiagnosticsBackend,
            )),
            image_backend: Mutex::new(Arc::new(crate::image::ProfileImageBackend)),
            cli_executor: Mutex::new(None),
            battery_backend: Mutex::new(Arc::new(crate::host::LocalBatteryBackend)),
            env_cache: Mutex::new(HashMap::new()),
            pet_state: Mutex::new(crate::pets::PetRuntimeState::default()),
            pet_backend: Mutex::new(Arc::new(crate::pets::UnavailablePetBackend)),
            worker_probe: Mutex::new(Arc::new(crate::workers::LocalWorkerProcessProbe)),
        });
        // One idle poller per server instance; a Weak keeps it from pinning the server after
        // tests/hosts drop every handle.
        if spawn_idle_poller && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&inner);
            handle.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(250));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    let Some(strong) = weak.upgrade() else {
                        break;
                    };
                    RpcServer { inner: strong }.poll_idle_sessions().await;
                }
            });
        }
        Self { inner }
    }

    /// Shared host/UI registry for server-initiated MCP sampling and elicitation requests.
    /// Embedders inject [`hermes_tools::mcp::HostSamplingHandler`] /
    /// [`hermes_tools::mcp::HostElicitationHandler`] backed by this registry into MCP clients.
    pub fn mcp_host(&self) -> Arc<hermes_tools::mcp::HostInteractiveRegistry> {
        Arc::clone(&self.inner.mcp_host)
    }

    pub fn with_profile_backend(profile_root: PathBuf) -> Self {
        Self::with_profile_backend_and_poller(profile_root, true)
    }

    /// Profile backend without the background idle-automation poller (deterministic driver tests
    /// that invoke `session.automation` calls explicitly).
    #[doc(hidden)]
    pub fn with_profile_backend_without_idle_poller(profile_root: PathBuf) -> Self {
        Self::with_profile_backend_and_poller(profile_root, false)
    }

    fn with_profile_backend_and_poller(profile_root: PathBuf, spawn_idle_poller: bool) -> Self {
        let slot = Arc::new(Mutex::new(None));
        let mcp_host = hermes_tools::mcp::HostInteractiveRegistry::new();
        let paused = Arc::new(AtomicBool::new(false));
        let runner = Arc::new(
            ProfileBackend::new(profile_root.clone())
                .with_mcp_host(Arc::clone(&mcp_host))
                .with_subagent_registry_slot(Arc::clone(&slot))
                .with_delegation_pause(Arc::clone(&paused)),
        );
        Self::new_with_parts_inner(
            profile_root,
            runner,
            slot,
            mcp_host,
            paused,
            spawn_idle_poller,
        )
    }

    pub fn with_fixture(profile_root: PathBuf, fixture: PathBuf) -> Self {
        let slot = Arc::new(Mutex::new(None));
        let mcp_host = hermes_tools::mcp::HostInteractiveRegistry::new();
        let paused = Arc::new(AtomicBool::new(false));
        let runner = Arc::new(
            ProfileBackend::new(profile_root.clone())
                .with_fixture(fixture)
                .with_mcp_host(Arc::clone(&mcp_host))
                .with_subagent_registry_slot(Arc::clone(&slot))
                .with_delegation_pause(Arc::clone(&paused)),
        );
        Self::new_with_parts_inner(profile_root, runner, slot, mcp_host, paused, true)
    }

    /// Inject a background subagent registry (tests/embeddings). Keeps the built-in
    /// synchronous delegation default when omitted.
    pub fn with_subagent_registry(
        self,
        registry: Arc<hermes_runtime::subagent::BackgroundSubagentRegistry>,
    ) -> Self {
        *lock(&self.inner.subagents) = Some(registry);
        self
    }

    /// Inject the vault command runtime (external manager CLI runner + in-memory sessions).
    pub fn with_vault_runtime(self, runtime: Arc<hermes_config::vault::VaultRuntime>) -> Self {
        *lock(&self.inner.vault_runtime) = runtime;
        self
    }

    /// Inject the preview-page transport used by `vault.preview.fill`.
    pub fn with_vault_preview(
        self,
        backend: Arc<dyn hermes_config::vault::PreviewPageBackend>,
    ) -> Self {
        *lock(&self.inner.vault_preview) = backend;
        self
    }

    /// Supply plugin auxiliary-task registrations for goal judge / draft route resolution.
    pub fn with_plugin_tasks(self, tasks: impl IntoIterator<Item = PluginAuxiliaryTask>) -> Self {
        *lock(&self.inner.plugin_tasks) = tasks.into_iter().collect();
        self
    }

    /// Override the Claude Code / Codex CLI roots used by `session.foreign.*` (tests/embedders).
    pub fn with_foreign_roots(self, roots: hermes_sqlite::foreign_sessions::ForeignRoots) -> Self {
        *lock(&self.inner.foreign_roots) = roots;
        self
    }

    /// Substitute the side-agent runner used by `prompt.btw` / `prompt.background`.
    pub fn with_side_agent(self, runner: Arc<dyn crate::side_agent::SideAgentRunner>) -> Self {
        *lock(&self.inner.side_agent) = Some(runner);
        self
    }

    /// Inject the host clipboard image reader used by `clipboard.paste`.
    pub fn with_clipboard_image_source(
        self,
        source: Arc<dyn crate::attachments::ClipboardImageSource>,
    ) -> Self {
        *lock(&self.inner.clipboard_source) = Some(source);
        self
    }

    /// Inject the PDF renderer used by `pdf.attach`.
    pub fn with_pdf_renderer(self, renderer: Arc<dyn crate::attachments::PdfRenderer>) -> Self {
        *lock(&self.inner.pdf_renderer) = Some(renderer);
        self
    }

    /// Inject the shell executor used by `shell.exec`.
    pub fn with_shell_executor(self, executor: Arc<dyn crate::shell::ShellExecutor>) -> Self {
        *lock(&self.inner.shell_executor) = Some(executor);
        self
    }

    /// Inject the audio backend used by voice/wake RPCs.
    pub fn with_voice_backend(self, backend: Arc<dyn crate::voice::VoiceBackend>) -> Self {
        *lock(&self.inner.voice_backend) = Some(backend);
        self
    }

    /// Inject the Bot Desktop runtime used by `display.*`.
    pub fn with_display_backend(self, backend: Arc<dyn crate::display::DisplayBackend>) -> Self {
        *lock(&self.inner.display_backend) = Some(backend);
        self
    }

    /// Consume a single-use display ticket minted by `display.observe` (used by `/api/display/ws`).
    pub fn consume_display_ticket(
        &self,
        ticket: &str,
    ) -> Option<crate::display::DisplayTicketInfo> {
        crate::display::DisplayRuntimeState::consume_ticket(
            &mut lock(&self.inner.display_state),
            ticket,
        )
    }

    /// Inject the hosted connector registry used by `connectors.*` / `connection.respond`.
    pub fn with_connector_registry(
        self,
        registry: Arc<dyn crate::connectors::ConnectorRegistry>,
    ) -> Self {
        *lock(&self.inner.connector_registry) = registry;
        self
    }

    /// Inject the billing portal backend used by `billing.*` / `subscription.*` / `usage.bars`.
    pub fn with_billing_backend(self, backend: Arc<dyn crate::billing::BillingBackend>) -> Self {
        *lock(&self.inner.billing_backend) = backend;
        self
    }

    /// Inject the CDP browser controller used by `browser.manage`.
    pub fn with_browser_controller(
        self,
        controller: Arc<dyn crate::browser::BrowserController>,
    ) -> Self {
        *lock(&self.inner.browser_controller) = Some(controller);
        self
    }

    /// Inject the Nous free-tier provider seam used by `free_tier.*` / `billing.state`.
    pub fn with_free_tier_backend(
        self,
        backend: Arc<dyn crate::free_tier::FreeTierBackend>,
    ) -> Self {
        *lock(&self.inner.free_tier_backend) = backend;
        self
    }

    /// Inject the shared-metrics event sink used by `shared_metrics.*`.
    pub fn with_shared_metrics_backend(
        self,
        backend: Arc<dyn crate::shared_metrics::SharedMetricsBackend>,
    ) -> Self {
        *lock(&self.inner.shared_metrics_backend) = backend;
        self
    }

    /// Inject the diagnostics upload seam used by `diagnostics.share_nous`.
    pub fn with_diagnostics_backend(
        self,
        backend: Arc<dyn crate::diagnostics::DiagnosticsBackend>,
    ) -> Self {
        *lock(&self.inner.diagnostics_backend) = backend;
        self
    }

    /// Inject the image-generation seam used by `image.generate`.
    pub fn with_image_backend(self, backend: Arc<dyn crate::image::ImageBackend>) -> Self {
        *lock(&self.inner.image_backend) = backend;
        self
    }

    /// Inject the CLI runner seam used by `cli.exec`.
    pub fn with_cli_executor(self, executor: Arc<dyn crate::cli_ops::CliExecutor>) -> Self {
        *lock(&self.inner.cli_executor) = Some(executor);
        self
    }

    /// Inject the host battery source used by `system.battery`.
    pub fn with_battery_backend(self, backend: Arc<dyn crate::host::BatteryBackend>) -> Self {
        *lock(&self.inner.battery_backend) = backend;
        self
    }

    /// Inject the petdex/generation seam used by `pet.*` (manifest, install, thumb source,
    /// generation/hatch). The default fails closed with no network/provider access.
    pub fn with_pet_backend(self, backend: Arc<dyn crate::pets::PetBackend>) -> Self {
        *lock(&self.inner.pet_backend) = backend;
        self
    }

    /// Inject the managed-worker process proof used by `worker.*` (tests/hosts substitute a
    /// deterministic claim check). The default verifies same-host pid liveness and start time.
    pub fn with_worker_probe(self, probe: Arc<dyn crate::workers::WorkerProcessProbe>) -> Self {
        *lock(&self.inner.worker_probe) = probe;
        self
    }

    pub(crate) fn profile_root_for_params(
        &self,
        params: &Map<String, Value>,
    ) -> Result<PathBuf, RpcError> {
        let profile = param_string(params, "profile");
        crate::host::resolve_profile_root(&self.inner.profile_root, &profile).ok_or_else(|| {
            crate::protocol::refusal_detail(
                "profile_mismatch",
                "profile_mismatch",
                Some("profile"),
                None,
            )
        })
    }

    pub(crate) fn profile_write_lock(&self) -> MutexGuard<'_, ()> {
        lock(&self.inner.profile_write_lock)
    }

    pub(crate) fn inner_runner_route(&self) -> crate::backend::RouteInfo {
        self.inner.runner.route_info()
    }

    pub(crate) fn inner_requests(&self) -> &ServerRequestRegistry {
        &self.inner.requests
    }

    pub(crate) async fn stored_transcript_public(&self, id: &str) -> Option<Vec<Message>> {
        self.stored_transcript(id).await
    }

    pub(crate) fn checkpoint_manager_public(
        &self,
        session_id: &str,
    ) -> Option<Arc<hermes_tools::checkpoints::CheckpointManager>> {
        self.checkpoint_manager_for(session_id)
    }

    pub(crate) fn live_sessions_snapshot(&self) -> Vec<String> {
        lock(&self.inner.sessions).keys().cloned().collect()
    }

    pub(crate) async fn load_goal_state_public(&self, session_key: &str) -> Option<Value> {
        self.load_goal_state(session_key).await
    }

    pub(crate) async fn load_loop_state_public(&self, session_id: &str) -> Option<LoopState> {
        self.load_loop_state(session_id).await
    }

    pub(crate) async fn load_heartbeat_state_public(
        &self,
        session_id: &str,
    ) -> Option<HeartbeatState> {
        self.load_heartbeat_state(session_id).await
    }

    pub(crate) fn goal_manager_public(&self, session_id: &str) -> GoalManager {
        self.goal_manager_for(session_id)
    }

    pub(crate) fn loop_manager_public(&self, session_id: &str) -> LoopManager {
        self.loop_manager_for(session_id)
    }

    pub(crate) fn heartbeat_manager_public(&self, session_id: &str) -> HeartbeatManager {
        self.heartbeat_manager_for(session_id)
    }

    pub(crate) async fn publish_control_update_public(&self, session_id: &str) {
        self.publish_control_update(session_id).await;
    }

    pub(crate) fn delegation_paused_public(&self) -> bool {
        self.inner.delegation_paused.load(Ordering::Relaxed)
    }

    pub(crate) fn set_delegation_paused_public(&self, paused: bool) {
        self.inner
            .delegation_paused
            .store(paused, Ordering::Relaxed);
        if let Some(registry) = self.subagent_registry() {
            registry.set_spawn_paused(paused);
        }
    }

    pub(crate) fn update_env_snapshot(
        &self,
        root: &Path,
        values: &BTreeMap<String, String>,
    ) -> usize {
        let mut cache = lock(&self.inner.env_cache);
        let previous = cache.get(root).cloned().unwrap_or_default();
        let mut updated = 0usize;
        let mut keys: HashSet<&String> = previous.keys().collect();
        keys.extend(values.keys());
        for key in keys {
            let before = previous
                .get(key)
                .cloned()
                .or_else(|| std::env::var(key).ok());
            let after = values.get(key).cloned().or_else(|| std::env::var(key).ok());
            if before != after {
                updated += 1;
            }
        }
        cache.insert(root.to_path_buf(), values.clone());
        updated
    }

    pub(crate) fn auxiliary_task_client(
        &self,
        session_id: &str,
        task: &str,
    ) -> AuxiliaryTaskClient {
        let client = AuxiliaryTaskClient::new(
            self.inner.profile_root.clone(),
            Some(session_id.to_owned()),
            task,
        )
        .with_plugin_tasks(lock(&self.inner.plugin_tasks).clone());
        match self.inner.runner.auxiliary_call_observer() {
            Some(observer) => client.with_aux_hooks(observer),
            None => client,
        }
    }

    pub fn subagent_registry(
        &self,
    ) -> Option<Arc<hermes_runtime::subagent::BackgroundSubagentRegistry>> {
        lock(&self.inner.subagents).clone()
    }

    pub fn profile_root(&self) -> &Path {
        &self.inner.profile_root
    }

    pub(crate) async fn invoke_plugin_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.inner.runner.invoke_hook(name, payload).await
    }

    /// Fire `on_session_delete` for a delete committed by another gateway surface (dashboard,
    /// bulk/empty sweeps, gateway session routes), mirroring `session_retention.emit_session_deleted`:
    /// sorted deduped ids, `session_id` falls back to the first deleted id, and `deleted_ids` rides
    /// along only for multi-row deletes.
    pub async fn notify_session_deleted(
        &self,
        session_id: &str,
        deleted_ids: &[String],
        reason: &str,
        profile: &str,
    ) {
        let mut ids: Vec<String> = deleted_ids
            .iter()
            .filter(|id| !id.trim().is_empty())
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return;
        }
        let primary = if ids.iter().any(|id| id == session_id) {
            session_id.to_owned()
        } else {
            ids[0].clone()
        };
        let mut payload = json!({
            "session_id": primary,
            "reason": reason,
            "profile": profile,
        });
        if ids.len() > 1 {
            payload["deleted_ids"] = json!(ids);
        }
        let _ = self.invoke_plugin_hook("on_session_delete", payload).await;
    }

    pub(crate) async fn emit_session_open(&self, session_id: &str, platform: &str, reason: &str) {
        let _ = self
            .invoke_plugin_hook(
                "on_session_open",
                json!({
                    "session_id": session_id,
                    "platform": platform,
                    "reason": reason,
                }),
            )
            .await;
    }

    pub fn replay_epoch(&self) -> &str {
        self.inner.replay.epoch()
    }

    /// First event frame sent on every connection, matching upstream
    /// `gateway.ready` (WebSocket adds `heartbeat`).
    pub fn ready_frame(&self, websocket: bool) -> Value {
        let mut payload = Map::new();
        payload.insert(
            "skin".to_owned(),
            crate::skin::resolve_skin(&self.inner.profile_root),
        );
        payload.insert("change_events".to_owned(), json!(true));
        payload.insert("replay_epoch".to_owned(), json!(self.replay_epoch()));
        if websocket {
            payload.insert("heartbeat".to_owned(), json!(true));
        }
        event_frame("gateway.ready", None, Some(Value::Object(payload)))
    }

    /// Broadcast one `groups.changed` push frame to every connected socket. `room_ids` names the
    /// rooms that moved; `None` asks every open room view to re-read process-wide state.
    pub fn broadcast_groups_changed(&self, room_ids: Option<Vec<String>>) -> Value {
        let payload = match room_ids {
            Some(ids) if !ids.is_empty() => {
                let mut ids = ids;
                ids.sort();
                ids.dedup();
                json!({"room_ids": ids})
            }
            _ => json!({}),
        };
        let counter = self
            .inner
            .groups_broadcast_counter
            .fetch_add(1, Ordering::Relaxed);
        let mut payload = payload;
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "broadcast_id".to_owned(),
                json!(format!("{}:{counter}", self.replay_epoch())),
            );
        }
        let frame = event_frame("groups.changed", None, Some(payload));
        let peers: Vec<(u64, Peer)> = lock(&self.inner.peers)
            .iter()
            .map(|(id, peer)| (*id, peer.clone()))
            .collect();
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
            let mut registry = lock(&self.inner.peers);
            for id in &dropped {
                if let Some(peer) = registry.remove(id) {
                    peer.closed.cancel();
                }
            }
        }
        frame
    }

    /// Broadcast one session-less global event (`skin.changed`, ...) to every connected socket.
    /// Global events are not sequenced into any session replay ring.
    pub fn broadcast_global_event(&self, event: &str, payload: Value) -> Value {
        let mut frame = event_frame(event, None, Some(payload));
        self.inner.replay.stamp_event(&mut frame);
        let peers: Vec<(u64, Peer)> = lock(&self.inner.peers)
            .iter()
            .map(|(id, peer)| (*id, peer.clone()))
            .collect();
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
            let mut registry = lock(&self.inner.peers);
            for id in &dropped {
                if let Some(peer) = registry.remove(id) {
                    peer.closed.cancel();
                }
            }
        }
        frame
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
        let reaped: Vec<Arc<LiveSession>> = {
            let mut sessions = lock(&self.inner.sessions);
            for session in sessions.values() {
                lock(&session.state).subscribers.remove(&id);
            }
            let doomed: Vec<String> = sessions
                .iter()
                .filter_map(|(session_id, session)| {
                    let state = lock(&session.state);
                    (state.close_on_disconnect && state.subscribers.is_empty())
                        .then(|| session_id.clone())
                })
                .collect();
            doomed
                .into_iter()
                .filter_map(|session_id| sessions.remove(&session_id))
                .collect()
        };
        for session in reaped {
            let notices = self
                .inner
                .requests
                .cancel_session(&session.id, "ws_disconnect");
            self.emit_cancels(notices);
            {
                let mut state = lock(&session.state);
                if let Some(cancel) = state.cancel.take() {
                    cancel.cancel();
                }
                state.queued.clear();
                state.subscribers.clear();
            }
            self.inner.replay.forget_session(&session.id);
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
            "session.activate" => self.session_activate(params, peer).await?,
            "session.status" => self.session_status(params).await?,
            "session.title" => self.session_title(params).await?,
            "session.set_hidden" => self.session_set_hidden(params).await?,
            "session.archive" => self.session_archive(params).await?,
            "session.most_recent" => self.session_most_recent(params).await?,
            "session.history" => self.session_history(params).await?,
            "session.usage" => self.session_usage(params).await?,
            "session.stats" => self.session_stats(params).await?,
            "session.undo" => self.session_undo(params).await?,
            "session.cwd.set" => self.session_cwd_set(params).await?,
            "session.workspace.move" => self.session_workspace_move(params).await?,
            "session.interrupt" => self.session_interrupt(params).await?,
            "session.steer" => self.session_steer(params)?,
            "session.redirect" => self.session_redirect(params)?,
            "session.close" => self.session_close(params).await?,
            "session.delete" => self.session_delete(params).await?,
            "session.active_list" => self.session_active_list(params)?,
            "session.events.since" => self.session_events_since(params)?,
            "session.events.stats" => self.inner.replay.stats(),
            "session.branch" | "session.fork" => self.session_branch(params, peer, false).await?,
            "session.branch_whole" => self.session_branch(params, peer, true).await?,
            "session.branch_stored" => self.session_branch_stored(params, peer).await?,
            "session.mutate" => self.session_mutate(params, peer).await?,
            "session.compress" => self.session_compress(params).await?,
            "session.info" => crate::session_ops::info(self, params).await?,
            "session.transcript" => crate::session_ops::transcript(self, params).await?,
            "session.context_breakdown" => {
                crate::session_ops::context_breakdown(self, params).await?
            }
            "session.account_usage" => crate::session_ops::account_usage(self, params).await?,
            "session.export" | "session.save" => {
                crate::session_export::handle(self, &request.method, params).await?
            }
            "session.prune" => crate::session_ops::prune(self, params).await?,
            "session.detach" => crate::session_ops::detach(self, params).await?,
            "session.automation" => crate::session_ops::automation(self, params).await?,
            "terminal.resize" => crate::session_ops::terminal_resize(self, params).await?,
            "rollback.session_diff" => {
                crate::session_ops::rollback_session_diff(self, params).await?
            }
            "clarify.respond" => crate::session_ops::clarify_respond(self, params).await?,
            "command.observe" => crate::cli_ops::command_observe(self, params).await?,
            "message.react" => {
                let root = self.profile_root_for_params(params)?;
                let session_id = param_string(params, "session_id");
                crate::reactions::react(&root, &session_id, params).await?
            }
            "insights.get" => {
                let root = self.profile_root_for_params(params)?;
                crate::insights::get(&root, params).await?
            }
            "profiles.create" => {
                let _guard = self.profile_write_lock();
                crate::profiles_admin::create(&self.inner.profile_root, params)?
            }
            "profiles.describe" => {
                crate::profiles_admin::describe(&self.inner.profile_root, params)?
            }
            "profiles.configure" => {
                let _guard = self.profile_write_lock();
                crate::profiles_admin::configure(&self.inner.profile_root, params)?
            }
            "profiles.get_asset" => {
                crate::profiles_admin::get_asset(&self.inner.profile_root, params)?
            }
            "profiles.set_asset" => {
                let _guard = self.profile_write_lock();
                crate::profiles_admin::set_asset(&self.inner.profile_root, params)?
            }
            "tools.show" => crate::tools_ops::show(self, params).await?,
            "tools.configure" => crate::tools_ops::configure(self, params).await?,
            "reload.env" => crate::tools_ops::reload_env(self, params).await?,
            "reload.mcp" => crate::tools_ops::reload_mcp(self, params).await?,
            "cli.exec" => {
                let executor = lock(&self.inner.cli_executor).clone();
                crate::cli_ops::cli_exec(&self.inner.profile_root, params, executor).await?
            }
            "llm.oneshot" => {
                let injected = lock(&self.inner.side_agent).clone();
                crate::side_agent::llm_oneshot(self.inner.profile_root.clone(), injected, params)
                    .await?
            }
            "agents.list" => crate::shell::agents_list(self.inner.runner.as_ref(), params)?,
            "system.battery" => {
                let backend = lock(&self.inner.battery_backend).clone();
                crate::host::system_battery(backend.as_ref())
            }
            "diagnostics.share_nous" => {
                let backend = lock(&self.inner.diagnostics_backend).clone();
                crate::diagnostics::share_nous(&self.inner.profile_root, params, backend.as_ref())
            }
            "delegation.status" => {
                crate::delegation_handoff::delegation_status(self, params).await?
            }
            "delegation.pause" => crate::delegation_handoff::delegation_pause(self, params).await?,
            "handoff.request" => crate::delegation_handoff::handoff_request(self, params).await?,
            "handoff.state" => crate::delegation_handoff::handoff_state(self, params).await?,
            "handoff.fail" => crate::delegation_handoff::handoff_fail(self, params).await?,
            "image.generate" => {
                let backend = lock(&self.inner.image_backend).clone();
                crate::image::generate(&self.inner.profile_root, params, backend.as_ref()).await?
            }
            "image.render" => crate::image::render(&self.inner.profile_root, params)?,
            method if method.starts_with("free_tier.") => {
                let root = self.profile_root_for_params(params)?;
                let mut state = lock(&self.inner.free_tier_state);
                let backend = lock(&self.inner.free_tier_backend).clone();
                crate::free_tier::handle(&root, method, params, &mut state, backend.as_ref())?
            }
            method if method.starts_with("shared_metrics.") => {
                let root = self.profile_root_for_params(params)?;
                let mut state = lock(&self.inner.shared_metrics_state);
                let backend = lock(&self.inner.shared_metrics_backend).clone();
                crate::shared_metrics::handle(&root, method, params, &mut state, backend.as_ref())?
            }
            "session.foreign.list" => {
                let roots = lock(&self.inner.foreign_roots).clone();
                crate::foreign::list(&roots, params)?
            }
            "session.foreign.preview" => {
                let roots = lock(&self.inner.foreign_roots).clone();
                crate::foreign::preview(&self.inner.profile_root, &roots, params)?
            }
            "session.foreign.import" => {
                let roots = lock(&self.inner.foreign_roots).clone();
                crate::foreign::import(&self.inner.profile_root, &roots, params).await?
            }
            "spawn_tree.save" => crate::spawn_tree::save(&self.inner.profile_root, params)?,
            "spawn_tree.list" => crate::spawn_tree::list(&self.inner.profile_root, params)?,
            "spawn_tree.load" => crate::spawn_tree::load(&self.inner.profile_root, params)?,
            "project.facts" => crate::workspace::project_facts(params)?,
            "verification.status" => self.verification_status(params).await?,
            "machine.facts" => crate::host::machine_facts(),
            "setup.status" => crate::host::setup_status(&self.inner.profile_root, params),
            "setup.runtime_check" => {
                crate::host::setup_runtime_check(&self.inner.profile_root, params)
            }
            "paste.collapse" => {
                crate::paste::collapse(&self.inner.profile_root, &self.inner.paste_counter, params)?
            }
            "clipboard.paste" => self.clipboard_paste(params)?,
            "image.attach" => self.image_attach(params)?,
            "image.attach_bytes" => self.image_attach_bytes(params)?,
            "pdf.attach" => self.pdf_attach(params)?,
            "file.attach" => self.file_attach(params)?,
            "image.detach" => self.image_detach(params)?,
            "input.detect_drop" => self.input_detect_drop(params)?,
            "onboarding.state" => crate::onboarding::state(&self.inner.profile_root, params)?,
            "onboarding.set_run" => crate::onboarding::set_run(&self.inner.profile_root, params)?,
            "onboarding.start" => self.onboarding_start(params, peer).await?,
            "onboarding.skip" => self.onboarding_skip(params).await?,
            "client.activity" => self.client_activity(params)?,
            "browser.manage" => {
                let mut state = lock(&self.inner.browser_state);
                let controller = lock(&self.inner.browser_controller).clone();
                crate::browser::handle(
                    &self.inner.profile_root,
                    params,
                    &mut state,
                    controller.as_deref(),
                )?
            }
            "model.save_key" => {
                let current = self.inner.runner.route_info().provider;
                crate::model_keys::save_key(&self.inner.profile_root, params, &current)?
            }
            "model.disconnect" => crate::model_keys::disconnect(&self.inner.profile_root, params)?,
            "shell.exec" => {
                let executor = lock(&self.inner.shell_executor).clone();
                crate::shell::shell_exec(&self.inner.profile_root, params, executor.as_ref())
                    .await?
            }
            "process.list" => crate::shell::process_list(self.inner.runner.as_ref(), params)?,
            "process.kill" => {
                crate::shell::process_kill(self.inner.runner.as_ref(), params).await?
            }
            "process.stop" => crate::shell::process_stop(self.inner.runner.as_ref(), params)?,
            "runtime.describe" => crate::shell::runtime_describe(
                &self.inner.profile_root,
                &self.inner.instance_id,
                self.inner.authority_epoch,
            ),
            "cron.manage" => crate::cron::manage(&self.inner.profile_root, params).await?,
            "cron.submit" => crate::cron::submit(&self.inner.profile_root, params).await?,
            "cron.status" => crate::cron::status(&self.inner.profile_root, params)?,
            "cron.cancel" => crate::cron::cancel(&self.inner.profile_root, params)?,
            "cron.recover" => crate::cron::recover(&self.inner.profile_root, params)?,
            method if method.starts_with("projects.") => {
                crate::projects::handle(&self.inner.profile_root, method, params)?
            }
            method if method.starts_with("i18n.") => {
                crate::i18n::handle(
                    &self.inner.profile_root,
                    method,
                    params,
                    self.inner.runner.as_ref(),
                )
                .await?
            }
            method if method.starts_with("plugins.") => {
                crate::plugins::handle(&self.inner.profile_root, method, params)?
            }
            method if method.starts_with("voice.") || method.starts_with("wake.") => {
                let mut state = lock(&self.inner.voice_state);
                let backend = lock(&self.inner.voice_backend).clone();
                crate::voice::handle(
                    &self.inner.profile_root,
                    method,
                    params,
                    &mut state,
                    backend.as_deref(),
                    peer.map(|peer| peer.id),
                )?
            }
            method if method.starts_with("display.") => {
                let mut state = lock(&self.inner.display_state);
                let backend = lock(&self.inner.display_backend).clone();
                let (result, event) = crate::display::handle(
                    &self.inner.profile_root,
                    method,
                    params,
                    &mut state,
                    backend.as_deref(),
                    peer.map(|peer| peer.id),
                )?;
                drop(state);
                if let Some(payload) = event {
                    let _ = self.broadcast_global_event("display.lease", payload);
                }
                result
            }
            method if method.starts_with("connectors.") || method == "connection.respond" => {
                let registry = lock(&self.inner.connector_registry).clone();
                let live_session = |session_id: &str| self.live_session(session_id).is_some();
                crate::connectors::handle(
                    &self.inner.profile_root,
                    method,
                    params,
                    registry.as_ref(),
                    &live_session,
                )?
            }
            method
                if method.starts_with("billing.")
                    || method.starts_with("subscription.")
                    || method == "usage.bars" =>
            {
                let root = self.profile_root_for_params(params)?;
                if method == "billing.state"
                    && let Some(overridden) = crate::free_tier::billing_state_override(&root)
                {
                    overridden
                } else {
                    let backend = lock(&self.inner.billing_backend).clone();
                    let method_owned = method.to_owned();
                    let params_owned = params.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::billing::handle(
                            &root,
                            &method_owned,
                            &params_owned,
                            backend.as_ref(),
                        )
                    })
                    .await
                    .map_err(|error| {
                        RpcError::new(crate::protocol::INTERNAL_ERROR, error.to_string())
                    })??
                }
            }
            "rollback.list" => self.rollback_list(params).await?,
            "rollback.diff" => self.rollback_diff(params).await?,
            "rollback.restore" => self.rollback_restore(params).await?,
            "session.control.read" => self.session_control_read(params).await?,
            "session.control" => self.session_control(params).await?,
            "config.get" => self.config_get(params).await?,
            "config.set" => self.config_set(params).await?,
            "config.show" => self.config_show(params).await?,
            "profiles.list" => self.profiles_list(params).await?,
            "model.options" => self.model_options(params).await?,
            "tools.list" => self.tools_list(params, true).await?,
            "toolsets.list" => self.tools_list(params, false).await?,
            "mcp.catalog" => crate::mcp::catalog(&self.inner.profile_root, params)?,
            "mcp.servers.list" => crate::mcp::servers_list(&self.inner.profile_root, params)?,
            "mcp.servers.add" => crate::mcp::servers_add(&self.inner.profile_root, params)?,
            "mcp.servers.set_api_key" => {
                crate::mcp::servers_set_api_key(&self.inner.profile_root, params)?
            }
            "mcp.servers.test" => {
                crate::mcp::servers_test(&self.inner.profile_root, params).await?
            }
            "mcp.servers.remove" => crate::mcp::servers_remove(&self.inner.profile_root, params)?,
            "mcp.servers.status" => crate::mcp::servers_status(&self.inner.profile_root, params)?,
            "mcp.servers.oauth.start" => {
                crate::mcp::oauth_start(&self.inner.profile_root, &self.inner.mcp_flows, params)
                    .await?
            }
            "mcp.servers.oauth.poll" => {
                crate::mcp::oauth_poll(&self.inner.profile_root, &self.inner.mcp_flows, params)?
            }
            "mcp.servers.oauth.cancel" => {
                crate::mcp::oauth_cancel(&self.inner.profile_root, &self.inner.mcp_flows, params)?
            }
            "mcp.servers.oauth.callback" => {
                crate::mcp::oauth_callback(&self.inner.profile_root, &self.inner.mcp_flows, params)?
            }
            "mcp.interactive.pending" => {
                crate::mcp::interactive_pending(&self.inner.mcp_host, params)?
            }
            "mcp.interactive.respond" => {
                crate::mcp::interactive_respond(&self.inner.mcp_host, params)?
            }
            "mcp.interactive.cancel" => {
                crate::mcp::interactive_cancel(&self.inner.mcp_host, params)?
            }
            "skills.manage" => self.skills_manage(params).await?,
            "skills.reload" => self.skills_reload(params).await?,
            "commands.catalog" => self.commands_catalog(params).await?,
            "command.resolve" => self.command_resolve(params).await?,
            "complete.slash" => self.complete_slash(params).await?,
            "complete.path" => self.complete_path(params)?,
            "command.dispatch" => self.command_dispatch(params, peer).await?,
            "slash.exec" => self.slash_exec(params, peer).await?,
            "clarify.lock" => self.clarify_lock(params)?,
            "request.answer" => self.request_answer(params)?,
            "approval.pending" => self.approval_pending(params)?,
            "approval.received" => self.approval_received(params)?,
            "approval.respond" => self.approval_respond(params)?,
            "subagent.list" => self.subagent_list(params)?,
            "subagent.roster" => self.subagent_roster(params)?,
            "subagent.tail" => self.subagent_tail(params)?,
            "subagent.steer" => self.subagent_steer(params)?,
            "subagent.interrupt" => self.subagent_interrupt(params)?,
            "subagent.continue" => self.subagent_continue(params)?,
            "bot_relay.roster.sync" => self.bot_relay_roster_sync(params)?,
            "bot_relay.outbox.drain" => self.bot_relay_outbox_drain(params)?,
            "bot_relay.reply" => self.bot_relay_reply(params)?,
            "bot_relay.deliver" => self.bot_relay_deliver(params)?,
            "bot_delivery.list" => self.bot_delivery_list(params)?,
            method if method.starts_with("vault.") => self.vault_method(method, params).await?,
            method if method.starts_with("groups.") => {
                let result =
                    crate::groups::handle(&self.inner.profile_root, method, params).await?;
                if let Some(room_ids) = groups_changed_rooms(method, params, &result) {
                    let _ = self.broadcast_groups_changed(room_ids);
                }
                result
            }
            "learning.frames" | "learning.detail" | "learning.delete" | "learning.edit" => {
                crate::learning::handle(&self.inner.profile_root, &request.method, params).await?
            }
            "inbox.list" | "inbox.read" => {
                let root = self.profile_root_for_params(params)?;
                crate::inbox::handle(&root, &request.method, params).await?
            }
            "prompt.receipt"
            | "prompt.cancel"
            | "prompt.resolve_unknown"
            | "prompt.steer_queued"
            | "prompt.replace_queued" => {
                crate::admissions::handle(self, &request.method, params).await?
            }
            "worker.register" | "worker.adopt" | "worker.persist" => {
                let probe = lock(&self.inner.worker_probe).clone();
                crate::workers::handle(
                    &self.inner.profile_root,
                    self.inner.authority_epoch as i64,
                    probe.as_ref(),
                    &request.method,
                    params,
                )
                .await?
            }
            "a2a.forward" => crate::producers::a2a_forward(self, peer, params).await?,
            "kanban.run" => crate::producers::kanban_run(self, peer, params).await?,
            method if method.starts_with("pet.") => {
                let root = self.profile_root_for_params(params)?;
                let backend = lock(&self.inner.pet_backend).clone();
                let server = self.clone();
                let emit = move |event: &str, payload: Value| {
                    let _ = server.broadcast_global_event(event, payload);
                };
                crate::pets::handle(
                    &root,
                    &self.inner.profile_write_lock,
                    method,
                    params,
                    &self.inner.pet_state,
                    &backend,
                    &emit,
                )
                .await?
            }
            "preview.restart" => {
                return self.preview_restart(params, peer);
            }
            "prompt.submit" => {
                return self.prompt_submit(request, peer).await;
            }
            "prompt.btw" | "prompt.background" => {
                let kind = if request.method == "prompt.btw" {
                    "btw"
                } else {
                    "background"
                };
                return self.prompt_side_agent(params, peer, kind);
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

    async fn vault_method(
        &self,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, RpcError> {
        let root = self.inner.profile_root.clone();
        let runtime = lock(&self.inner.vault_runtime).clone();
        let preview = lock(&self.inner.vault_preview).clone();
        crate::vault::handle(root, method.to_owned(), params.clone(), runtime, preview).await
    }

    fn clipboard_paste(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let source = lock(&self.inner.clipboard_source).clone();
        let mut state = lock(&session.state);
        crate::attachments::clipboard_paste(
            &self.inner.profile_root,
            &mut state.attached_images,
            source.as_deref(),
        )
    }

    fn image_attach(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let mut state = lock(&session.state);
        let cwd = PathBuf::from(&state.cwd);
        crate::attachments::image_attach(
            &self.inner.profile_root,
            &cwd,
            params,
            &mut state.attached_images,
        )
    }

    fn image_attach_bytes(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let mut state = lock(&session.state);
        crate::attachments::image_attach_bytes(
            &self.inner.profile_root,
            params,
            &mut state.attached_images,
        )
    }

    fn pdf_attach(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let renderer = lock(&self.inner.pdf_renderer).clone();
        let mut state = lock(&session.state);
        let cwd = PathBuf::from(&state.cwd);
        crate::attachments::pdf_attach(
            &self.inner.profile_root,
            &cwd,
            params,
            &mut state.attached_images,
            renderer.as_deref(),
        )
    }

    fn file_attach(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let cwd = lock(&session.state).cwd.clone();
        crate::attachments::file_attach(&self.inner.profile_root, &cwd, params)
    }

    fn image_detach(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let mut state = lock(&session.state);
        crate::attachments::image_detach(params, &mut state.attached_images)
    }

    fn input_detect_drop(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let mut state = lock(&session.state);
        let cwd = PathBuf::from(&state.cwd);
        crate::attachments::input_detect_drop(
            &self.inner.profile_root,
            &cwd,
            params,
            &mut state.attached_images,
        )
    }

    async fn onboarding_start(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let (plan, locale) = crate::onboarding::plan_start(&self.inner.profile_root, params);
        for stale in &plan.stale_sessions {
            crate::onboarding::retire_session(&self.inner.profile_root, stale);
        }
        if plan.resumed
            && let Some(stored) = plan.stored_session_id.as_deref()
            && let Some(session) = self.live_session(stored)
        {
            self.subscribe(peer, &session.id);
            let platform = lock(&session.state).source.clone();
            self.emit_session_open(&session.id, &platform, "resume")
                .await;
            return Ok(json!({
                "session_id": session.id,
                "stored_session_id": stored,
                "resumed": true,
                "run_id": plan.run_id,
            }));
        }
        if let Some(stored) = plan.stored_session_id.as_deref() {
            crate::onboarding::retire_session(&self.inner.profile_root, stored);
        }
        let mut create_params = Map::new();
        create_params.insert("source".to_owned(), json!("desktop"));
        let created = self.session_create(&create_params, peer).await?;
        let stored = created
            .get("stored_session_id")
            .or_else(|| created.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let run_id = crate::onboarding::record_started(
            &self.inner.profile_root,
            &stored,
            locale.as_deref(),
        )?;
        let mut result = json!({
            "session_id": stored,
            "stored_session_id": stored,
            "resumed": false,
            "run_id": run_id,
        });
        if let Some(opening) =
            crate::onboarding::opening_prompt_for(&self.inner.profile_root, &stored)
        {
            result["opening_prompt"] = json!(opening);
            // Admit the hidden opening turn through the normal prompt FIFO with a
            // deterministic submission id so a relaunch/retry cannot duplicate it
            // (`gateway/session_onboarding.py`: `display_kind: "hidden"`,
            // `submission_id: onboarding-opening:<run_id>`).
            let submission_id = format!(
                "onboarding-opening:{}",
                if run_id.is_empty() {
                    stored.as_str()
                } else {
                    run_id.as_str()
                }
            );
            let mut opening_params = Map::new();
            opening_params.insert("session_id".to_owned(), json!(stored));
            opening_params.insert("text".to_owned(), json!(opening));
            opening_params.insert("submission_id".to_owned(), json!(submission_id));
            opening_params.insert("display_kind".to_owned(), json!("hidden"));
            let request = RpcRequest {
                id: Value::Null,
                method: "prompt.submit".to_owned(),
                params: opening_params,
                notification: false,
            };
            if let Ok((_, Some(action))) = self.prompt_submit(&request, peer).await {
                tokio::spawn(action);
            }
        }
        Ok(result)
    }

    async fn onboarding_skip(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        crate::onboarding::skip(&self.inner.profile_root, &session.id)
    }

    fn client_activity(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let Some(sessions) = params.get("sessions") else {
            return Err(RpcError::new(
                4001,
                "sessions must be a list of at most 16 session ids of at most 256 characters",
            ));
        };
        let Some(sessions) = sessions.as_array() else {
            return Err(RpcError::new(
                4001,
                "sessions must be a list of at most 16 session ids of at most 256 characters",
            ));
        };
        if sessions.len() > 16
            || !sessions.iter().all(|session| {
                session
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
            })
        {
            return Err(RpcError::new(
                4001,
                "sessions must be a list of at most 16 session ids of at most 256 characters",
            ));
        }
        let idle_ok = match params.get("idle_seconds") {
            Some(Value::Number(number)) => number
                .as_f64()
                .is_some_and(|value| value.is_finite() && value >= 0.0),
            _ => false,
        };
        if !idle_ok {
            return Err(RpcError::new(4001, "idle_seconds must be a number >= 0"));
        }
        if !matches!(
            params.get("basis").and_then(Value::as_str),
            Some("system" | "page")
        ) {
            return Err(RpcError::new(4001, "basis must be \"system\" or \"page\""));
        }
        for key in ["can_alert", "away"] {
            if let Some(value) = params.get(key)
                && !value.is_boolean()
            {
                return Err(RpcError::new(4001, "can_alert and away must be booleans"));
            }
        }
        Ok(json!({}))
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

    pub(crate) fn subscribe(&self, peer: Option<&Peer>, session_id: &str) {
        let Some(peer) = peer else {
            return;
        };
        lock(&self.inner.peers)
            .entry(peer.id)
            .or_insert_with(|| peer.clone());
        let session = lock(&self.inner.sessions).get(session_id).cloned();
        if let Some(session) = session {
            let mut state = lock(&session.state);
            state.subscribers.insert(peer.id);
            if !state.subscriptions.contains_key(&peer.id) {
                state.next_subscription = state.next_subscription.saturating_add(1);
                let token = if state.next_subscription <= 1 {
                    format!("{}:{}", session.id, peer.id)
                } else {
                    format!("{}:{}:{}", session.id, peer.id, state.next_subscription)
                };
                state.subscriptions.insert(peer.id, token);
            }
        }
    }

    pub(crate) fn live_session(&self, session_id: &str) -> Option<Arc<LiveSession>> {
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

    pub(crate) fn resolve_live(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Arc<LiveSession>, RpcError> {
        let session_id = param_string(params, "session_id");
        if session_id.is_empty() {
            return Err(RpcError::new(SESSION_NOT_LIVE, "session not found"));
        }
        self.live_session(&session_id)
            .ok_or_else(|| RpcError::new(SESSION_NOT_LIVE, "session not found"))
    }

    /// Resolve a live runtime id (or exact live title), else a stored id/title/prefix.
    /// Returns the resolved session key and the live record when the target is live.
    pub(crate) async fn resolve_target(
        &self,
        target: &str,
    ) -> Result<(String, Option<Arc<LiveSession>>), RpcError> {
        if let Some(live) = self.live_session(target) {
            return Ok((live.id.clone(), Some(live)));
        }
        let live_by_title = {
            let sessions = lock(&self.inner.sessions);
            sessions
                .values()
                .find(|session| lock(&session.state).title.as_deref() == Some(target))
                .cloned()
        };
        if let Some(live) = live_by_title {
            return Ok((live.id.clone(), Some(live)));
        }
        let root = self.inner.profile_root.clone();
        let lookup_target = target.to_owned();
        let lookup =
            tokio::task::spawn_blocking(move || lookup_session_target(&root, &lookup_target))
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| {
                    RpcError::new(SESSION_OPERATION_FAILED, format!("lookup failed: {error}"))
                })?;
        match lookup {
            SessionTargetLookup::Resolved(id) => {
                let live = self.live_session(&id);
                Ok((id, live))
            }
            SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                Err(RpcError::new(SESSION_NOT_LIVE, "session not found"))
            }
        }
    }

    async fn profile_skill_rows(&self) -> Result<Vec<(String, String, String)>, RpcError> {
        let root = self.inner.profile_root.clone();
        tokio::task::spawn_blocking(move || {
            let rows = hermes_tools::skills_list::catalog_for_dashboard(&root).unwrap_or_default();
            rows.into_iter()
                .filter_map(|row| {
                    if row.get("enabled").and_then(Value::as_bool) == Some(false) {
                        return None;
                    }
                    let name = row.get("name")?.as_str()?.trim().to_owned();
                    if name.is_empty() {
                        return None;
                    }
                    let description = row
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let category = row
                        .get("category")
                        .and_then(Value::as_str)
                        .filter(|category| !category.trim().is_empty())
                        .unwrap_or("general")
                        .to_owned();
                    Some((name, description, category))
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))
    }

    pub(crate) async fn stored_transcript(&self, id: &str) -> Option<Vec<Message>> {
        let parsed: SessionId = id.parse().ok()?;
        let rows = hermes_sqlite::session_export_messages(self.inner.profile_root.clone(), parsed)
            .await
            .ok()?;
        if rows.is_empty() {
            return None;
        }
        let mut messages = Vec::new();
        for row in rows {
            if let Ok(message) = serde_json::from_str::<Message>(&row.payload) {
                messages.push(message);
            }
        }
        (!messages.is_empty()).then_some(messages)
    }

    pub(crate) fn session_info(&self, session_id: &str, state: &LiveState) -> Value {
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
            "show_reasoning": state.show_reasoning,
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
        peer: Option<&Peer>,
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
        let todo_state = hermes_tools::todo::snapshot_from_history(&state.messages);
        let inflight = if state.running
            || state.inflight_user.is_some()
            || !state.inflight_assistant.is_empty()
        {
            json!({
                "assistant": state.inflight_assistant,
                "streaming": state.running,
                "user": state.inflight_user.clone().unwrap_or_default(),
                "admission_id": state.current_admission_id,
                "execution_generation": state.current_generation,
            })
        } else {
            Value::Null
        };
        let queued = state
            .queued
            .front()
            .map(|queued| {
                json!({
                    "user": queued.text,
                    "admission_id": queued.admission_id,
                })
            })
            .unwrap_or(Value::Null);
        let subscription_id =
            if let Some(id) = peer.and_then(|peer| state.subscriptions.get(&peer.id).cloned()) {
                json!(id)
            } else {
                peer.map_or(Value::Null, |peer| {
                    json!(format!("{}:{}", session.id, peer.id))
                })
            };
        json!({
            "session_id": session.id,
            "subscription_id": subscription_id,
            "resumed": resumed,
            "message_count": message_count,
            "messages": messages,
            "messages_omitted": omit_messages,
            "info": self.session_info(&session.id, &state),
            "inflight": inflight,
            "queued": queued,
            "auto_continue": null,
            "running": state.running,
            "turn_started_at": state.turn_started_at,
            "session_key": session.id,
            "stored_session_id": session.id,
            "started_at": state.created_at,
            "status": status,
            "pending_approval": pending_approval,
            "open_requests": open_requests,
            "todo_state": todo_state,
        })
    }

    fn session_create_result(&self, session: &LiveSession, peer: Option<&Peer>) -> Value {
        let state = lock(&session.state).clone();
        let projected = project_messages(&state.messages);
        let todo_state = hermes_tools::todo::snapshot_from_history(&state.messages);
        let subscription_id =
            if let Some(id) = peer.and_then(|peer| state.subscriptions.get(&peer.id).cloned()) {
                json!(id)
            } else {
                peer.map_or(Value::Null, |peer| {
                    json!(format!("{}:{}", session.id, peer.id))
                })
            };
        json!({
            "session_id": session.id,
            "subscription_id": subscription_id,
            "stored_session_id": session.id,
            "message_count": projected.len(),
            "messages": projected,
            "info": self.session_info(&session.id, &state),
            "todo_state": todo_state,
        })
    }

    async fn session_create(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let seed_messages = coerce_seed_messages(params)?;
        let parent_session_id = param_string(params, "parent_session_id");
        let parent_session_id = (!parent_session_id.is_empty()).then_some(parent_session_id);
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
                    return Ok(self.session_create_result(&session, peer));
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
        let hook_platform = source.clone();
        let mut title = params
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
        let parent_meta = match parent_session_id.as_deref() {
            Some(parent) => self.parent_metadata(parent).await.ok().flatten(),
            None => None,
        };
        if title.is_none()
            && let Some(parent_title) = parent_meta
                .as_ref()
                .and_then(|metadata| metadata.title.clone())
                .filter(|title| !title.trim().is_empty())
        {
            title = Some(format!("{parent_title} (branch)"));
        }
        let system_prompt = parent_meta
            .as_ref()
            .and_then(|metadata| metadata.system_prompt.clone());
        let mut final_title = title.clone();
        if !seed_messages.is_empty() {
            let session_id: SessionId = id
                .parse()
                .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
            let seeded_title = hermes_sqlite::seed_session(
                self.inner.profile_root.clone(),
                hermes_sqlite::SeedSession {
                    id: session_id,
                    source: source.clone(),
                    cwd: Some(cwd.clone()),
                    title: title.clone(),
                    model: model.clone(),
                    provider: provider.clone(),
                    parent_session_id: parent_session_id.clone(),
                    system_prompt,
                    messages: seed_messages.clone(),
                    origin_json: None,
                    profile_name: None,
                },
            )
            .await
            .map_err(|error| RpcError::new(5000, format!("session.create seed failed: {error}")))?;
            if seeded_title.is_some() {
                final_title = seeded_title;
            }
        }
        let now = now_secs();
        let show_reasoning = self.default_show_reasoning();
        let session = Arc::new(LiveSession {
            id: id.clone(),
            state: Mutex::new(LiveState {
                cwd,
                source,
                title: final_title,
                created_at: now,
                last_active: now,
                running: false,
                finalizing: false,
                turn_started_at: None,
                cancel: None,
                steer: None,
                model,
                provider,
                reasoning_effort,
                show_reasoning,
                parent_session_id,
                close_on_disconnect: param_flag(params, "close_on_disconnect"),
                messages: seed_messages,
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
                inflight_user: None,
                inflight_assistant: String::new(),
                attached_images: Vec::new(),
                cols: params
                    .get("cols")
                    .and_then(Value::as_i64)
                    .map(|value| value.clamp(1, 10_000) as u32)
                    .unwrap_or(80),
                subscriptions: HashMap::new(),
                next_subscription: 0,
                current_admission_id: None,
                current_generation: None,
            }),
        });
        self.insert_live_session(id.clone(), Arc::clone(&session))?;
        if !idempotency_key.is_empty() {
            lock(&self.inner.idempotency).insert(idempotency_key, (id.clone(), now));
        }
        self.subscribe(peer, &id);
        self.emit_session_open(&id, &hook_platform, "create").await;
        Ok(self.session_create_result(&session, peer))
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
            include_hidden: param_flag(params, "include_hidden"),
            include_archived: param_flag(params, "include_archived"),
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
                    "pinned": entry.pinned,
                    "archived": entry.archived,
                    "hidden": entry.hidden,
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
            {
                let mut state = lock(&session.state);
                state.last_active = now_secs();
                if param_flag(params, "close_on_disconnect") {
                    state.close_on_disconnect = true;
                }
            }
            self.subscribe(peer, &session.id);
            let platform = lock(&session.state).source.clone();
            self.emit_session_open(&session.id, &platform, "resume")
                .await;
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages, peer));
        }
        let live_by_title = {
            let sessions = lock(&self.inner.sessions);
            sessions
                .values()
                .find(|session| lock(&session.state).title.as_deref() == Some(target.as_str()))
                .cloned()
        };
        if let Some(session) = live_by_title {
            {
                let mut state = lock(&session.state);
                state.last_active = now_secs();
                if param_flag(params, "close_on_disconnect") {
                    state.close_on_disconnect = true;
                }
            }
            self.subscribe(peer, &session.id);
            let platform = lock(&session.state).source.clone();
            self.emit_session_open(&session.id, &platform, "resume")
                .await;
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages, peer));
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
            {
                let mut state = lock(&session.state);
                state.last_active = now_secs();
                if param_flag(params, "close_on_disconnect") {
                    state.close_on_disconnect = true;
                }
            }
            self.subscribe(peer, &session.id);
            let platform = lock(&session.state).source.clone();
            self.emit_session_open(&session.id, &platform, "resume")
                .await;
            return Ok(self.session_snapshot(&session, Some(&target), omit_messages, peer));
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
        let show_reasoning = self.default_show_reasoning();
        let session_platform = source.clone();
        let session = Arc::new(LiveSession {
            id: stored_id.clone(),
            state: Mutex::new(LiveState {
                cwd,
                source,
                title,
                created_at,
                last_active: now,
                running: false,
                finalizing: false,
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
                show_reasoning,
                parent_session_id: metadata
                    .as_ref()
                    .and_then(|metadata| metadata.parent_session_id.clone()),
                close_on_disconnect: param_flag(params, "close_on_disconnect"),
                messages,
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
                inflight_user: None,
                inflight_assistant: String::new(),
                attached_images: Vec::new(),
                cols: 80,
                subscriptions: HashMap::new(),
                next_subscription: 0,
                current_admission_id: None,
                current_generation: None,
            }),
        });
        self.insert_live_session(stored_id.clone(), Arc::clone(&session))?;
        self.subscribe(peer, &stored_id);
        self.emit_session_open(&stored_id, &session_platform, "resume")
            .await;
        Ok(self.session_snapshot(&session, Some(&target), omit_messages, peer))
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
        let scoped = Map::from_iter([("session_id".to_owned(), json!(session.id))]);
        let stats = self.session_stats(&scoped).await.unwrap_or(Value::Null);
        let message_count = project_messages(&state.messages).len();
        let status = if state.running { "working" } else { "idle" };
        let input_tokens = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.input_tokens);
        let output_tokens = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.output_tokens);
        let cache_read = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.cache_read_tokens);
        let cache_write = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.cache_write_tokens);
        let reasoning = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.reasoning_tokens);
        let api_calls = metadata
            .as_ref()
            .map_or(0, |metadata| metadata.api_call_count);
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
        if !state.reasoning_effort.is_empty() {
            output.push_str(&format!("Reasoning: {}\n", state.reasoning_effort));
        }
        output.push_str(&format!("CWD: {}\n", state.cwd));
        if let Some(branch) = metadata
            .as_ref()
            .and_then(|metadata| metadata.git_branch.as_deref())
            .filter(|branch| !branch.trim().is_empty())
        {
            output.push_str(&format!("Branch: {branch}\n"));
        }
        output.push_str(&format!("Messages: {message_count}\n"));
        output.push_str(&format!("Status: {status}\n"));
        output.push_str(&format!(
            "Created: {}\n",
            format_timestamp(state.created_at)
        ));
        output.push_str(&format!(
            "Last activity: {}\n",
            format_timestamp(state.last_active)
        ));
        output.push_str(&format!(
            "Tokens: {input_tokens} in / {output_tokens} out\n"
        ));
        if cache_read > 0 || cache_write > 0 || reasoning > 0 {
            output.push_str(&format!(
                "Cache: {cache_read} read / {cache_write} write / {reasoning} reasoning\n"
            ));
        }
        output.push_str(&format!("API calls: {api_calls}\n"));
        let total = stats
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(input_tokens.saturating_add(output_tokens));
        output.push_str(&format!("Total tokens: {total}\n"));
        if let Some(cost) = metadata
            .as_ref()
            .and_then(|metadata| metadata.actual_cost_usd.or(metadata.estimated_cost_usd))
        {
            output.push_str(&format!("Cost: ${cost:.4}\n"));
        }
        if let (Some(used), Some(length)) = (
            stats.get("context_used").and_then(Value::as_u64),
            stats.get("context_length").and_then(Value::as_u64),
        ) {
            let percent = stats
                .get("context_percent")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            output.push_str(&format!(
                "Context: {used} / {length} tokens ({percent:.1}%)\n"
            ));
        }
        let compressions = stats
            .get("compression_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        output.push_str(&format!("Compressions: {compressions}\n"));
        let configured_mcp = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .ok()
            .and_then(|raw| hermes_config::document::parse_document(&raw).ok())
            .and_then(|config| {
                hermes_config::document::get_path(&config, "mcp_servers")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
                    .map(|servers| servers.keys().cloned().collect::<Vec<_>>())
            })
            .unwrap_or_default();
        if !configured_mcp.is_empty() {
            output.push_str(&format!("MCP servers: {}\n", configured_mcp.join(", ")));
        }
        Ok(json!({ "output": output }))
    }

    async fn session_activate(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let target = param_string(params, "session_id");
        let session = self.resolve_live(params)?;
        let omit_messages = param_flag(params, "omit_messages");
        lock(&session.state).last_active = now_secs();
        self.subscribe(peer, &session.id);
        Ok(self.session_snapshot(&session, Some(&target), omit_messages, peer))
    }

    async fn session_title(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let target = param_string(params, "session_id");
        if target.is_empty() {
            return Err(RpcError::new(SESSION_NOT_LIVE, "session not found"));
        }
        let (session_key, live) = self.resolve_target(&target).await?;
        if let Some(value) = params.get("title") {
            let title = value
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .ok_or_else(|| RpcError::new(TITLE_REQUIRED, "title required"))?
                .to_owned();
            let id: SessionId = session_key
                .parse()
                .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
            let owner =
                hermes_sqlite::set_session_title(self.inner.profile_root.clone(), id, &title)
                    .await
                    .map_err(|error| RpcError::new(5007, error.to_string()))?;
            if let Some(owner) = owner
                && owner != session_key
            {
                return Err(RpcError::new(
                    TITLE_CONFLICT,
                    format!("Title already in use by session {owner}"),
                ));
            }
            if let Some(session) = live.as_ref() {
                {
                    let mut state = lock(&session.state);
                    state.title = Some(title.clone());
                    state.last_active = now_secs();
                }
                let info = {
                    let state = lock(&session.state);
                    self.session_info(&session.id, &state)
                };
                self.emit(&session.id, "session.info", Some(info));
            }
            return Ok(json!({
                "title": title,
                "session_key": session_key,
                "pending": false,
            }));
        }
        let title = if let Some(session) = live {
            let state = lock(&session.state);
            state.title.clone().unwrap_or_default()
        } else {
            let id: SessionId = session_key
                .parse()
                .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
            hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), id)
                .await
                .ok()
                .flatten()
                .and_then(|metadata| metadata.title)
                .unwrap_or_default()
        };
        Ok(json!({"title": title, "session_key": session_key}))
    }

    async fn session_set_hidden(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        if !params.contains_key("hidden") {
            return Err(RpcError::new(TITLE_REQUIRED, "hidden required"));
        }
        let target = param_string(params, "session_id");
        if target.is_empty() {
            return Err(RpcError::new(SESSION_KEY_REQUIRED, "session_id required"));
        }
        let hidden = param_flag(params, "hidden");
        let (key, live) = self.resolve_target(&target).await?;
        let id: SessionId = key
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        hermes_sqlite::set_session_hidden(self.inner.profile_root.clone(), id, hidden)
            .await
            .map_err(|error| RpcError::new(5007, error.to_string()))?;
        if let Some(session) = live {
            lock(&session.state).last_active = now_secs();
        }
        Ok(json!({"hidden": hidden, "session_key": key}))
    }

    async fn session_archive(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let target = {
            let sid = param_string(params, "session_id");
            if sid.is_empty() {
                param_string(params, "session_key")
            } else {
                sid
            }
        };
        if target.is_empty() {
            return Err(RpcError::new(SESSION_KEY_REQUIRED, "session_id required"));
        }
        let archived = params.get("archived").map(truthy).unwrap_or(true);
        let (key, live) = self.resolve_target(&target).await?;
        let id: SessionId = key
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        hermes_sqlite::set_session_archived(self.inner.profile_root.clone(), id, archived)
            .await
            .map_err(|error| RpcError::new(5007, error.to_string()))?;
        if let Some(session) = live {
            lock(&session.state).last_active = now_secs();
        }
        Ok(json!({"archived": archived, "session_key": key}))
    }

    async fn session_most_recent(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = self.inner.profile_root.clone();
        let entries = tokio::task::spawn_blocking(move || {
            list_sessions(
                &root,
                &SessionFilters {
                    limit: 50,
                    show_all: false,
                    include_archived: false,
                    include_hidden: false,
                    ..SessionFilters::default()
                },
            )
        })
        .await;
        let Ok(Ok(entries)) = entries else {
            return Ok(json!({"session_id": null}));
        };
        let Some(row) = entries.into_iter().find(|row| {
            row.source
                .as_deref()
                .map(|source| !source.trim().eq_ignore_ascii_case("unknown"))
                .unwrap_or(true)
        }) else {
            return Ok(json!({"session_id": null}));
        };
        Ok(json!({
            "session_id": row.session_id,
            "title": row.title.unwrap_or_default(),
            "started_at": row.last_active,
            "source": row.source.unwrap_or_default(),
        }))
    }

    async fn session_history(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let target = param_string(params, "session_id");
        if target.is_empty() {
            return Err(RpcError::new(SESSION_NOT_LIVE, "session not found"));
        }
        let (session_key, live) = self.resolve_target(&target).await?;
        let mut messages = if let Some(session) = live {
            lock(&session.state).messages.clone()
        } else {
            Vec::new()
        };
        if messages.is_empty()
            && let Some(stored) = self.stored_transcript(&session_key).await
        {
            messages = stored;
        }
        let projected = project_messages(&messages);
        Ok(json!({
            "count": projected.len(),
            "messages": projected,
        }))
    }

    async fn session_usage(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let state = lock(&session.state).clone();
        let metadata = match session.id.parse::<SessionId>() {
            Ok(id) => hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), id)
                .await
                .ok()
                .flatten(),
            Err(_) => None,
        };
        let default_route = self.inner.runner.route_info();
        let model = state
            .model
            .clone()
            .or_else(|| metadata.as_ref().and_then(|m| m.model.clone()))
            .filter(|model| !model.is_empty())
            .unwrap_or(default_route.model);
        let input = metadata.as_ref().map_or(0, |m| m.input_tokens);
        let output = metadata.as_ref().map_or(0, |m| m.output_tokens);
        let cache_read = metadata.as_ref().map_or(0, |m| m.cache_read_tokens);
        let cache_write = metadata.as_ref().map_or(0, |m| m.cache_write_tokens);
        let reasoning = metadata.as_ref().map_or(0, |m| m.reasoning_tokens);
        let calls = metadata.as_ref().map_or(0, |m| m.api_call_count);
        let prompt = input.saturating_add(cache_read).saturating_add(cache_write);
        let total = prompt.saturating_add(output);
        let mut value = json!({
            "model": model,
            "input": input,
            "output": output,
            "reasoning": reasoning,
            "prompt": prompt,
            "completion": output,
            "total": total,
            "calls": calls,
            "cache_read": cache_read,
            "cache_write": cache_write,
        });
        if let Some(metadata) = metadata.as_ref() {
            if let Some(cost) = metadata.actual_cost_usd.or(metadata.estimated_cost_usd) {
                value["cost_usd"] = json!(cost);
            }
            if let Some(status) = metadata.cost_status.as_ref() {
                value["cost_status"] = json!(status);
            }
        }
        Ok(value)
    }

    async fn session_stats(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let state = lock(&session.state).clone();
        let metadata = match session.id.parse::<SessionId>() {
            Ok(id) => hermes_sqlite::session_export_metadata(self.inner.profile_root.clone(), id)
                .await
                .ok()
                .flatten(),
            Err(_) => None,
        };
        let default_route = self.inner.runner.route_info();
        let model = state
            .model
            .clone()
            .or_else(|| metadata.as_ref().and_then(|m| m.model.clone()))
            .filter(|model| !model.is_empty())
            .unwrap_or(default_route.model);
        let provider = state
            .provider
            .clone()
            .filter(|provider| !provider.is_empty())
            .unwrap_or(default_route.provider);
        let input = metadata.as_ref().map_or(0, |m| m.input_tokens);
        let output = metadata.as_ref().map_or(0, |m| m.output_tokens);
        let cache_read = metadata.as_ref().map_or(0, |m| m.cache_read_tokens);
        let cache_write = metadata.as_ref().map_or(0, |m| m.cache_write_tokens);
        let reasoning = metadata.as_ref().map_or(0, |m| m.reasoning_tokens);
        let calls = metadata.as_ref().map_or(0, |m| m.api_call_count);
        let prompt = input.saturating_add(cache_read).saturating_add(cache_write);
        let total = prompt.saturating_add(output);
        let config = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .ok()
            .and_then(|raw| hermes_config::model::ModelConfig::parse(&raw).ok());
        let context_length = config.as_ref().and_then(|config| config.context_length);
        let policy = CompactionPolicy {
            enabled: config
                .as_ref()
                .and_then(|config| config.compression.enabled)
                .unwrap_or(true),
            threshold_percent: config
                .as_ref()
                .and_then(|config| config.compression.threshold)
                .unwrap_or(0.50),
            threshold_tokens_cap: config
                .as_ref()
                .and_then(|config| config.compression.threshold_tokens),
            protect_first_n: config
                .as_ref()
                .and_then(|config| config.compression.protect_first_n)
                .unwrap_or(3),
            protect_last_n: config
                .as_ref()
                .and_then(|config| config.compression.protect_last_n)
                .unwrap_or(20),
            context_length: context_length.unwrap_or(256_000),
            max_tokens: config.as_ref().and_then(|config| config.max_tokens),
            tail_mode: hermes_runtime::compaction::TailMode::parse(
                config
                    .as_ref()
                    .and_then(|config| config.compression.tail_mode.as_deref())
                    .unwrap_or("lean"),
            ),
            summary_target_ratio: config
                .as_ref()
                .and_then(|config| config.compression.target_ratio)
                .unwrap_or(0.20),
            min_tail_user_messages: config
                .as_ref()
                .and_then(|config| config.compression.min_tail_user_messages)
                .unwrap_or(1),
            model_thresholds: config
                .as_ref()
                .map(|config| config.compression.model_thresholds.clone())
                .unwrap_or_default(),
            model: config.as_ref().and_then(|config| config.model.clone()),
            provider: config.as_ref().and_then(|config| config.provider.clone()),
            micro_compact: config
                .as_ref()
                .and_then(|config| config.compression.micro_compact)
                .unwrap_or(false),
            micro_compact_every_n_turns: config
                .as_ref()
                .and_then(|config| config.compression.micro_compact_every_n_turns)
                .unwrap_or(1),
            micro_compact_defrag_threshold_tokens: config
                .as_ref()
                .and_then(|config| config.compression.micro_compact_defrag_threshold_tokens)
                .unwrap_or(2_000),
            codex_responses_native: config
                .as_ref()
                .and_then(|config| config.compression.codex_responses_native)
                .unwrap_or(false),
            codex_responses_compact_threshold: config
                .as_ref()
                .and_then(|config| config.compression.codex_responses_compact_threshold),
            checkpoint_required: config
                .as_ref()
                .and_then(|config| config.compression.checkpoint_required)
                .unwrap_or(false),
            hygiene_hard_message_limit: config
                .as_ref()
                .and_then(|config| config.compression.hygiene_hard_message_limit)
                .unwrap_or(5_000),
            hygiene_timeout_seconds: config
                .as_ref()
                .and_then(|config| config.compression.hygiene_timeout_seconds)
                .unwrap_or(30.0),
            hygiene_total_ceiling_seconds: config
                .as_ref()
                .and_then(|config| config.compression.hygiene_total_ceiling_seconds)
                .unwrap_or(600.0),
            hygiene_failure_cooldown_seconds: config
                .as_ref()
                .and_then(|config| config.compression.hygiene_failure_cooldown_seconds)
                .unwrap_or(300.0),
            hygiene_max_turn_hold_seconds: config
                .as_ref()
                .and_then(|config| config.compression.hygiene_max_turn_hold_seconds)
                .unwrap_or(10.0),
            context_timeout_seconds: config
                .as_ref()
                .and_then(|config| config.compression.context_timeout_seconds)
                .unwrap_or(120.0),
            context_total_ceiling_seconds: config
                .as_ref()
                .and_then(|config| config.compression.context_total_ceiling_seconds)
                .unwrap_or(600.0),
            ..CompactionPolicy::default()
        };
        let mut messages = state.messages.clone();
        if messages.is_empty()
            && let Some(stored) = self.stored_transcript(&session.id).await
        {
            messages = stored;
        }
        let system_prompt = metadata
            .as_ref()
            .and_then(|metadata| metadata.system_prompt.as_deref())
            .unwrap_or("");
        let definitions =
            crate::session_ops::pinned_tool_definitions(&self.inner.profile_root, &session.id)
                .await;
        let breakdown = compute_context_breakdown(&ContextInputs {
            model: Some(&model),
            system_prompt,
            tools: &definitions,
            messages: &messages,
            context_length: policy.context_length,
            max_tokens: policy.max_tokens,
            ..ContextInputs::default()
        });
        let budget = context::context_budget_with_request(
            &policy,
            &messages,
            None,
            system_prompt,
            &definitions,
        );
        let cwd = if state.cwd.trim().is_empty() {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.cwd.clone())
                .unwrap_or_default()
        } else {
            state.cwd.clone()
        };
        let context_files = crate::session_ops::session_context_file_sources(
            &self.inner.profile_root,
            &cwd,
            policy.context_length,
        );
        let route_store = self
            .inner
            .profile_root
            .join("cache")
            .join("prompt_cache_routes.json");
        let prompt_cache = crate::session_ops::stored_prompt_cache_payload_with(
            metadata.as_ref(),
            &session.id,
            &provider,
            "",
            &model,
            config
                .as_ref()
                .map_or(hermes_config::model::CacheTtl::Auto, |config| {
                    config.cache_ttl
                }),
            Some(&route_store),
            None,
        );
        drop(definitions);
        Ok(json!({
            "input_tokens": input,
            "output_tokens": output,
            "cache_read_tokens": cache_read,
            "cache_write_tokens": cache_write,
            "prompt_tokens": prompt,
            "completion_tokens": output,
            "total_tokens": total,
            "reasoning_tokens": reasoning,
            "api_calls": calls,
            "last_prompt_tokens": 0,
            "context_tokens": breakdown.context_used,
            "context_length": policy.context_length,
            "config_context_length": context_length,
            "context_source": breakdown.context_source.as_str(),
            "context_used": breakdown.context_used,
            "context_percent": breakdown.context_percent,
            "context_estimated": breakdown.context_estimated,
            "context_breakdown": breakdown.to_json(),
            "context_files": context_files,
            "prompt_cache": prompt_cache,
            "context_budget": budget.to_json(),
            "compression_count": 0,
            "last_turn_tokens": 0,
            "active_subagents": 0,
            "model": model,
            "provider": provider,
            "fallback_model": null,
            "rate_limit": null,
        }))
    }

    pub(crate) fn checkpoint_manager_for(
        &self,
        session_id: &str,
    ) -> Option<Arc<hermes_tools::checkpoints::CheckpointManager>> {
        let source = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        hermes_tools::checkpoints::CheckpointManager::from_profile_config(
            &self.inner.profile_root,
            &source,
            Some(session_id),
        )
    }

    fn session_cwd_and_id(session: &Arc<LiveSession>) -> (String, String) {
        let state = lock(&session.state);
        (state.cwd.clone(), session.id.clone())
    }

    fn undo_hint_for(&self, session: &Arc<LiveSession>, since: Option<f64>) -> Option<Value> {
        let since = since?;
        let (cwd, session_id) = Self::session_cwd_and_id(session);
        let manager = self.checkpoint_manager_for(&session_id)?;
        hermes_tools::checkpoints::undo_hint_payload(Some(&manager), &cwd, Some(since))
            .map(|hint| hint.to_json())
    }

    async fn undo_span_before(&self, id: &SessionId, turns: usize) -> Option<f64> {
        let rows =
            hermes_sqlite::session_export_messages(self.inner.profile_root.clone(), id.clone())
                .await
                .ok()?;
        let mut stamps = Vec::with_capacity(rows.len());
        let mut user_indices = Vec::new();
        for row in &rows {
            let Ok(message) = serde_json::from_str::<Message>(&row.payload) else {
                continue;
            };
            if matches!(message, Message::User { .. }) {
                user_indices.push(stamps.len());
            }
            stamps.push(hermes_tools::checkpoints::UndoMessageStamp {
                timestamp: row.timestamp,
                compaction_summary: false,
            });
        }
        if user_indices.is_empty() {
            return None;
        }
        let cut = user_indices.len().saturating_sub(turns.max(1));
        let target_index = user_indices[cut];
        let target_timestamp = stamps.get(target_index).and_then(|stamp| stamp.timestamp);
        hermes_tools::checkpoints::undo_span_start(
            target_timestamp,
            stamps[..target_index].iter().map(|stamp| stamp.timestamp),
        )
    }

    async fn rollback_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let (cwd, session_id) = Self::session_cwd_and_id(&session);
        let Some(manager) = self.checkpoint_manager_for(&session_id) else {
            return Ok(json!({"enabled": false, "checkpoints": []}));
        };
        let source = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        let backend_refusal =
            hermes_tools::checkpoints::unsupported_backend_reason_from_config(&source);
        let checkpoints = manager
            .list_checkpoints(&cwd)
            .into_iter()
            .map(|entry| {
                json!({
                    "hash": entry.hash,
                    "timestamp": entry.timestamp,
                    "message": entry.reason,
                })
            })
            .collect::<Vec<_>>();
        let mut result = json!({"enabled": true, "checkpoints": checkpoints});
        if let Some(reason) = &backend_refusal {
            result["reason"] = json!(reason);
        }
        if backend_refusal.is_none()
            && let Some(since) = params.get("undo_since").and_then(Value::as_f64)
            && let Some(hint) =
                hermes_tools::checkpoints::undo_hint_payload(Some(&manager), &cwd, Some(since))
        {
            result["undo_hint"] = hint.to_json();
        }
        Ok(result)
    }

    async fn rollback_diff(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let (cwd, session_id) = Self::session_cwd_and_id(&session);
        let target = param_string(params, "hash");
        if target.is_empty() {
            return Err(RpcError::new(TEXT_REQUIRED, "hash required"));
        }
        let Some(manager) = self.checkpoint_manager_for(&session_id) else {
            return Ok(
                json!({"success": false, "stat": "", "diff": "", "error": "Checkpoints are not enabled."}),
            );
        };
        let source = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        if let Some(reason) =
            hermes_tools::checkpoints::unsupported_backend_reason_from_config(&source)
        {
            return Ok(json!({"success": false, "stat": "", "diff": "", "error": reason}));
        }
        let resolved = hermes_tools::checkpoints::resolve_checkpoint_ref(
            &manager.list_checkpoints(&cwd),
            &target,
        )
        .map_err(|error| RpcError::new(TEXT_REQUIRED, error))?;
        let result = tokio::task::spawn_blocking(move || manager.diff(&cwd, &resolved))
            .await
            .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        Ok(result.to_json())
    }

    async fn rollback_restore(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let target = param_string(params, "hash");
        if target.is_empty() {
            return Err(RpcError::new(TEXT_REQUIRED, "hash required"));
        }
        let all = match params.get("all") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(
                    RpcError::invalid_params("invalid params: all must be a boolean").with_data(
                        json!({
                            "reason": "invalid_params",
                            "field": "all",
                            "detail": "must be a boolean"
                        }),
                    ),
                );
            }
        };
        let file_path = params
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
        let (cwd, session_id) = Self::session_cwd_and_id(&session);
        let running = lock(&session.state).running;
        if file_path.is_none() && running {
            return Err(RpcError::new(SESSION_BUSY, "session busy"));
        }
        let Some(manager) = self.checkpoint_manager_for(&session_id) else {
            return Ok(json!({"success": false, "error": "Checkpoints are not enabled."}));
        };
        let source = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        if let Some(reason) =
            hermes_tools::checkpoints::unsupported_backend_reason_from_config(&source)
        {
            return Ok(json!({"success": false, "error": reason}));
        }
        let resolved = hermes_tools::checkpoints::resolve_checkpoint_ref(
            &manager.list_checkpoints(&cwd),
            &target,
        )
        .map_err(|error| RpcError::new(TEXT_REQUIRED, error))?;
        let taken = if file_path.is_none() {
            hermes_tools::checkpoints::checkpoint_taken_at(&manager, &cwd, &resolved)
        } else {
            None
        };
        let restore_manager = Arc::clone(&manager);
        let restore_cwd = cwd.clone();
        let restore_hash = resolved.clone();
        let restore_path = file_path.clone();
        let safe = file_path.is_none() && !all;
        let mut result = tokio::task::spawn_blocking(move || {
            restore_manager.restore(&restore_cwd, &restore_hash, restore_path.as_deref(), safe)
        })
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
        .to_json();
        if result.get("success").and_then(Value::as_bool) == Some(true) && file_path.is_none() {
            let mut history_removed = 0usize;
            let rows = hermes_sqlite::session_export_messages(
                self.inner.profile_root.clone(),
                session_id
                    .parse::<SessionId>()
                    .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?,
            )
            .await
            .unwrap_or_default();
            let mut stamps = Vec::with_capacity(rows.len());
            let mut user_indices = Vec::new();
            for row in &rows {
                let Ok(message) = serde_json::from_str::<Message>(&row.payload) else {
                    continue;
                };
                if matches!(message, Message::User { .. }) {
                    user_indices.push(stamps.len());
                }
                stamps.push(hermes_tools::checkpoints::UndoMessageStamp {
                    timestamp: row.timestamp,
                    compaction_summary: false,
                });
            }
            if hermes_tools::checkpoints::rollback_rewinds_newest_turn(
                &stamps,
                &user_indices,
                taken,
            ) && let Ok(mut sqlite) = SqliteSession::open(
                self.inner.profile_root.clone(),
                session_id
                    .parse::<SessionId>()
                    .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?,
                true,
            )
            .await
                && let Ok(rewound) = sqlite.rewind_user_turns(1).await
            {
                history_removed = rewound.removed.len();
                let messages = sqlite.load().await.unwrap_or_default();
                {
                    let mut state = lock(&session.state);
                    state.messages = messages;
                    state.last_active = now_secs();
                }
            }
            result["history_removed"] = json!(history_removed);
        }
        Ok(result)
    }

    async fn undo_turns(
        &self,
        session: &Arc<LiveSession>,
        turns: usize,
    ) -> Result<(usize, Option<String>, Option<f64>), RpcError> {
        if lock(&session.state).running {
            return Err(RpcError::new(SESSION_BUSY, "session busy"));
        }
        let turns = turns.max(1);
        let id: SessionId = session
            .id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let undo_since = self.undo_span_before(&id, turns).await;
        match SqliteSession::open(self.inner.profile_root.clone(), id, true).await {
            Ok(mut sqlite) => {
                let rewound = sqlite.rewind_user_turns(turns).await.map_err(|error| {
                    let message = format!("undo: {error}");
                    let code = if message.contains("no user message") {
                        EMPTY_COMMAND
                    } else {
                        5008
                    };
                    RpcError::new(code, message)
                })?;
                let prefill = rewound.removed.iter().find_map(|message| match message {
                    Message::User { content } => Some(content.clone()),
                    _ => None,
                });
                let messages = sqlite.load().await.unwrap_or_default();
                drop(sqlite);
                {
                    let mut state = lock(&session.state);
                    state.messages = messages;
                    state.last_active = now_secs();
                }
                Ok((rewound.removed.len(), prefill, undo_since))
            }
            Err(error) if error.as_ref().downcast_ref::<SessionNotFound>().is_some() => {
                let mut state = lock(&session.state);
                let user_indices: Vec<usize> = state
                    .messages
                    .iter()
                    .enumerate()
                    .filter_map(|(index, message)| {
                        matches!(message, Message::User { .. }).then_some(index)
                    })
                    .collect();
                if user_indices.is_empty() {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "undo: no user messages to undo",
                    ));
                }
                let take_from = user_indices.len().saturating_sub(turns);
                let start = user_indices[take_from];
                let removed: Vec<Message> = state.messages.drain(start..).collect();
                let prefill = removed.iter().find_map(|message| match message {
                    Message::User { content } => Some(content.clone()),
                    _ => None,
                });
                state.last_active = now_secs();
                Ok((removed.len(), prefill, None))
            }
            Err(error) => Err(RpcError::new(5008, format!("undo: {error}"))),
        }
    }

    async fn session_undo(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let intent = param_string(params, "intent");
        let (removed, prefill, undo_since) = self.undo_turns(&session, 1).await?;
        let mut result = json!({
            "removed": removed,
            "prefill": prefill.unwrap_or_default(),
            "turns_undone": 1,
            "intent": intent,
        });
        if let Some(hint) = self.undo_hint_for(&session, undo_since) {
            result["undo_hint"] = hint;
        }
        Ok(result)
    }

    async fn session_cwd_set(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        if lock(&session.state).running {
            return Err(RpcError::new(SESSION_BUSY, "session busy"));
        }
        let raw = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .ok_or_else(|| RpcError::new(CWD_REQUIRED, "cwd required"))?;
        let cwd = resolve_cwd(raw)?;
        {
            let mut state = lock(&session.state);
            state.cwd = cwd.clone();
            state.last_active = now_secs();
        }
        if let Ok(id) = session.id.parse::<SessionId>() {
            hermes_sqlite::set_session_cwd(self.inner.profile_root.clone(), id, &cwd)
                .await
                .map_err(|error| RpcError::new(5007, error.to_string()))?;
        }
        let info = {
            let state = lock(&session.state);
            self.session_info(&session.id, &state)
        };
        self.emit(&session.id, "session.info", Some(info.clone()));
        Ok(info)
    }

    async fn session_workspace_move(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let key = param_string(params, "session_key");
        if key.is_empty() {
            return Err(RpcError::new(SESSION_NOT_FOUND, "session_key required"));
        }
        let raw = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .ok_or_else(|| RpcError::new(CWD_REQUIRED, "cwd required"))?;
        let cwd = resolve_cwd(raw)?;
        let (resolved, live) = match self.resolve_target(&key).await {
            Ok(found) => found,
            Err(_) => return Err(RpcError::new(SESSION_NOT_FOUND, "session not found")),
        };
        if let Some(session) = live {
            {
                let mut state = lock(&session.state);
                state.cwd = cwd.clone();
                state.last_active = now_secs();
            }
            let info = {
                let state = lock(&session.state);
                self.session_info(&session.id, &state)
            };
            self.emit(&session.id, "session.info", Some(info));
        }
        if let Ok(id) = resolved.parse::<SessionId>() {
            hermes_sqlite::set_session_cwd(self.inner.profile_root.clone(), id, &cwd)
                .await
                .map_err(|error| RpcError::new(5007, format!("move failed: {error}")))?;
        }
        Ok(json!({"cwd": cwd, "branch": null, "git_repo_root": null}))
    }

    async fn tools_list(
        &self,
        params: &Map<String, Value>,
        with_tools: bool,
    ) -> Result<Value, RpcError> {
        let platform = params
            .get("session_id")
            .and_then(Value::as_str)
            .and_then(|id| self.live_session(id))
            .map(|session| lock(&session.state).source.clone())
            .filter(|source| !source.trim().is_empty())
            .unwrap_or_else(|| "tui".to_owned());
        let root = self.inner.profile_root.clone();
        let raw = tokio::task::spawn_blocking(move || {
            hermes_config::profile_config::read_config(&root).unwrap_or_default()
        })
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        let enabled = enabled_toolset_names(&raw, &platform);
        let mut toolsets: Vec<&hermes_tools::registry::Toolset> = TOOLSETS.iter().collect();
        toolsets.sort_by_key(|toolset| toolset.name());
        let rows: Vec<Value> = toolsets
            .into_iter()
            .map(|toolset| {
                let name = toolset.name();
                let names: Vec<&str> = TOOL_ENTRIES
                    .iter()
                    .filter(|entry| entry.offers(*toolset))
                    .map(|entry| entry.name)
                    .collect();
                let mut row = Map::new();
                row.insert("name".to_owned(), json!(name));
                row.insert("description".to_owned(), json!(toolset_label(name)));
                row.insert("tool_count".to_owned(), json!(names.len()));
                row.insert(
                    "enabled".to_owned(),
                    json!(enabled.iter().any(|entry| entry == name)),
                );
                if with_tools {
                    row.insert("tools".to_owned(), json!(names));
                }
                Value::Object(row)
            })
            .collect();
        Ok(json!({"toolsets": rows}))
    }

    async fn config_show(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = self.inner.profile_root.clone();
        let root_for_task = root.clone();
        let (raw, merged, env) = tokio::task::spawn_blocking(move || {
            let raw =
                hermes_config::profile_config::read_config(&root_for_task).unwrap_or_default();
            let merged = hermes_config::document::merged_config(&raw).unwrap_or_else(|_| json!({}));
            let env = hermes_config::credentials::ProfileEnv::load(&root_for_task);
            (raw, merged, env)
        })
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        let model_config = hermes_config::model::ModelConfig::parse(&raw).unwrap_or_default();
        let model = model_config.model.clone().unwrap_or_default();
        let base_url = model_config
            .base_url
            .clone()
            .or_else(|| {
                hermes_config::document::get_path(&merged, "model.base_url")
                    .ok()
                    .flatten()
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let api_key = env
            .resolve("HERMES_API_KEY", |name| std::env::var(name).ok())
            .or_else(|| {
                hermes_config::document::get_path(&merged, "api_key")
                    .ok()
                    .flatten()
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let masked = if api_key.chars().count() > 4 {
            let tail: String = api_key
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("****{tail}")
        } else {
            "(not set)".to_owned()
        };
        let max_turns = model_config
            .max_turns
            .map(|turns| turns.to_string())
            .unwrap_or_else(|| "unlimited".to_owned());
        let toolsets = hermes_config::document::get_path(&merged, "enabled_toolsets")
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "all".to_owned());
        let verbose = hermes_config::document::get_path(&merged, "verbose")
            .ok()
            .flatten()
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let config_file = root.join("config.yaml").to_string_lossy().into_owned();
        Ok(json!({
            "sections": [
                {"title": "Model", "rows": [
                    ["Model", if model.is_empty() { "(not set)" } else { &model }],
                    ["Base URL", if base_url.is_empty() { "(default)" } else { &base_url }],
                    ["API Key", &masked],
                ]},
                {"title": "Agent", "rows": [
                    ["Max Turns", &max_turns],
                    ["Toolsets", &toolsets],
                    ["Verbose", if verbose { "True" } else { "False" }],
                ]},
                {"title": "Environment", "rows": [
                    ["Working Dir", &cwd],
                    ["Config File", &config_file],
                ]},
            ]
        }))
    }

    async fn profiles_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let include_sessions = params.get("include_sessions").map(truthy).unwrap_or(true);
        let profiles = hermes_config::profiles::Profiles::at(self.inner.profile_root.clone())
            .map_err(|error| RpcError::new(5061, error.to_string()))?;
        let listed = profiles
            .list(None)
            .map_err(|error| RpcError::new(5061, error.to_string()))?;
        let mut rows = Vec::new();
        for (name, selected) in listed {
            let details = profiles
                .show_details(&name)
                .map_err(|error| RpcError::new(5061, error.to_string()))?;
            let meta = profiles.read_meta(&name).unwrap_or_default();
            let raw = hermes_config::profile_config::read_config(&details.path).unwrap_or_default();
            let config = hermes_config::model::ModelConfig::parse(&raw).unwrap_or_default();
            let skill_count = hermes_tools::skills_list::catalog_for_dashboard(&details.path)
                .map(|rows| rows.len())
                .unwrap_or(0);
            let _selected = selected;
            let mut row = Map::new();
            row.insert("name".to_owned(), json!(name));
            row.insert("path".to_owned(), json!(details.path.to_string_lossy()));
            row.insert("is_default".to_owned(), json!(name == "default"));
            row.insert("model".to_owned(), json!(config.model));
            row.insert("provider".to_owned(), json!(config.provider));
            row.insert("description".to_owned(), json!(meta.description));
            row.insert("display_name".to_owned(), json!(meta.display_name));
            row.insert("skill_count".to_owned(), json!(skill_count));
            row.insert("previous_names".to_owned(), json!(meta.previous_names));
            if include_sessions {
                let last_session = list_sessions(
                    &details.path,
                    &SessionFilters {
                        limit: 1,
                        ..SessionFilters::default()
                    },
                )
                .ok()
                .and_then(|entries| entries.into_iter().next())
                .map(|entry| {
                    json!({
                        "id": entry.session_id,
                        "title": entry.title.unwrap_or_default(),
                        "preview": entry.preview.unwrap_or_default(),
                        "started_at": entry.last_active,
                        "last_active": entry.last_active,
                        "message_count": entry.message_count,
                        "live_message_count": null,
                    })
                })
                .unwrap_or(Value::Null);
                row.insert("last_session".to_owned(), last_session);
                row.insert("worker_session".to_owned(), Value::Null);
                row.insert("canonical_session".to_owned(), Value::Null);
            }
            {
                let (ui_meta, ui_meta_revisions, has_avatar) =
                    crate::profiles_admin::roster_ui_fields(&details.path);
                row.insert("ui_meta_revisions".to_owned(), ui_meta_revisions);
                row.insert("ui_meta".to_owned(), ui_meta);
                row.insert("has_avatar".to_owned(), json!(has_avatar));
            }
            rows.push(Value::Object(row));
        }
        Ok(json!({
            "profiles": rows,
            "bot_mode_protocol": true,
            "install_id": "",
        }))
    }

    async fn model_options(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = param_string(params, "session_id");
        let (model, provider) = if !session_id.is_empty()
            && let Some(session) = self.live_session(&session_id)
        {
            let state = lock(&session.state).clone();
            let route = self.inner.runner.route_info();
            (
                state
                    .model
                    .filter(|model| !model.is_empty())
                    .unwrap_or(route.model),
                state
                    .provider
                    .filter(|provider| !provider.is_empty())
                    .unwrap_or(route.provider),
            )
        } else {
            let route = self.inner.runner.route_info();
            (route.model, route.provider)
        };
        let include_unconfigured = param_flag(params, "include_unconfigured");
        let explicit_only = param_flag(params, "explicit_only");
        let root = self.inner.profile_root.clone();
        let env = hermes_config::credentials::ProfileEnv::load(&root);
        let current_provider = provider.trim().to_ascii_lowercase();
        let mut rows = Vec::new();
        for entry in hermes_providers::catalog::canonical_providers() {
            if explicit_only && !include_unconfigured {
                let configured = hermes_providers::registry::profile(entry.slug)
                    .map(|profile| {
                        profile.key_env.is_empty()
                            || env
                                .resolve(profile.key_env, |name| std::env::var(name).ok())
                                .is_some_and(|value| !value.trim().is_empty())
                    })
                    .unwrap_or(false);
                if !configured {
                    continue;
                }
            }
            let profile = hermes_providers::registry::profile(entry.slug)
                .or_else(|| hermes_providers::registry::route_profile(entry.slug));
            let key_env = profile.map(|profile| profile.key_env).unwrap_or("");
            let authenticated = key_env.is_empty()
                || env
                    .resolve(key_env, |name| std::env::var(name).ok())
                    .is_some_and(|value| !value.trim().is_empty());
            let is_current = entry.slug == current_provider
                || hermes_providers::catalog::normalize_provider(&current_provider) == entry.slug;
            if !include_unconfigured && !authenticated && !is_current {
                continue;
            }
            let models: Vec<&str> = hermes_providers::catalog::static_catalog(entry.slug).to_vec();
            rows.push(json!({
                "slug": entry.slug,
                "name": entry.label,
                "description": entry.description,
                "models": models,
                "total_models": models.len(),
                "is_current": is_current,
                "is_user_defined": false,
                "source": "builtin",
                "auth_type": "api_key",
                "authenticated": authenticated,
                "key_env": if key_env.is_empty() { Value::Null } else { json!(key_env) },
            }));
        }
        let raw_config = hermes_config::profile_config::read_config(&root).unwrap_or_default();
        let parsed_config =
            hermes_config::model::ModelConfig::parse_for_profile(&root, &raw_config)
                .unwrap_or_default();
        if let Some(custom) = hermes_providers::custom::main_route_for_profile(
            Some(&root),
            &parsed_config,
            None,
            None,
        ) {
            rows.push(json!({
                "slug": "custom",
                "name": "Custom endpoint",
                "models": [custom.model.clone().unwrap_or_default()],
                "total_models": 1,
                "is_current": current_provider == "custom",
                "is_user_defined": true,
                "source": "custom",
                "authenticated": true,
                "api_url": custom.base_url,
            }));
        }
        Ok(json!({
            "providers": rows,
            "model": model,
            "provider": provider,
        }))
    }

    async fn skills_manage(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|action| !action.is_empty())
            .unwrap_or("list")
            .to_ascii_lowercase();
        match action.as_str() {
            "list" => {
                let rows = self.profile_skill_rows().await?;
                let mut grouped: Map<String, Value> = Map::new();
                for (name, _description, category) in rows {
                    let entry = grouped
                        .entry(category)
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(items) = entry.as_array_mut() {
                        items.push(Value::String(name));
                    }
                }
                Ok(json!({"skills": grouped}))
            }
            "inspect" => {
                let query = param_string(params, "query");
                if query.is_empty() {
                    return Ok(json!({"info": {}}));
                }
                let root = self.inner.profile_root.clone();
                let query_for_task = query.clone();
                let raw = tokio::task::spawn_blocking(move || {
                    hermes_tools::skills_tool::SkillsTool::new(&root)
                        .view(&json!({"name": query_for_task}))
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
                let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                if parsed.get("success").and_then(Value::as_bool) != Some(true) {
                    return Ok(json!({"info": {}}));
                }
                let content = parsed
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(json!({
                    "info": {
                        "name": parsed.get("name").cloned().unwrap_or_else(|| json!(query)),
                        "description": parsed.get("description").cloned().unwrap_or_else(|| json!("")),
                        "source": "local",
                        "identifier": query,
                        "skill_md_preview": content.chars().take(16 * 1024).collect::<String>(),
                    }
                }))
            }
            "search" | "install" | "browse" => Err(RpcError::new(
                4017,
                format!("skills hub action is not available on this backend: {action}"),
            )),
            other => Err(RpcError::new(
                4017,
                format!("unknown skills action: {other}"),
            )),
        }
    }

    async fn skills_reload(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let rows = self.profile_skill_rows().await?;
        let total = rows.len();
        let unchanged: Vec<String> = rows.iter().map(|(name, _, _)| name.clone()).collect();
        let mut lines = vec![
            "Reloading skills...".to_owned(),
            "No new skills detected.".to_owned(),
        ];
        lines.push(format!("{total} skill(s) available"));
        Ok(json!({
            "output": lines.join("\n"),
            "result": {
                "added": [],
                "removed": [],
                "unchanged": unchanged,
                "total": total,
                "commands": 0,
            }
        }))
    }

    async fn skill_pairs(&self) -> Result<Vec<(String, String)>, RpcError> {
        Ok(self
            .profile_skill_rows()
            .await?
            .into_iter()
            .map(|(name, description, _category)| (name, description))
            .collect())
    }

    async fn quick_command_map(&self) -> BTreeMap<String, Value> {
        let root = self.inner.profile_root.clone();
        tokio::task::spawn_blocking(move || {
            let raw = hermes_config::profile_config::read_config(&root).ok()?;
            let merged = hermes_config::document::merged_config(&raw).ok()?;
            let quick = merged.get("quick_commands")?.as_object()?;
            Some(
                quick
                    .iter()
                    .map(|(name, entry)| (name.clone(), entry.clone()))
                    .collect(),
            )
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
    }

    async fn quick_command_pairs(&self) -> Vec<(String, String)> {
        let map = self.quick_command_map().await;
        map.iter()
            .filter(|(_, entry)| entry.is_object())
            .map(|(name, entry)| (name.clone(), quick_command_description(name, entry)))
            .collect()
    }

    async fn find_skill_command(&self, name: &str) -> Option<(String, String, String)> {
        let wanted = normalize_command_key(name);
        if wanted.is_empty() {
            return None;
        }
        self.profile_skill_rows()
            .await
            .ok()?
            .into_iter()
            .find(|(skill_name, _, _)| {
                skill_name.eq_ignore_ascii_case(name) || normalize_command_key(skill_name) == wanted
            })
    }

    async fn dispatch_quick_command(&self, name: &str) -> Option<Result<Value, RpcError>> {
        let quick = self.quick_command_map().await;
        let (_, entry) = lookup_quick_command(&quick, name)?;
        match entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "alias" => {
                let target = entry
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|target| !target.is_empty());
                Some(match target {
                    Some(target) => Ok(json!({
                        "type": "alias",
                        "target": target.trim_start_matches('/'),
                    })),
                    None => Err(RpcError::new(
                        4018,
                        format!("quick command alias /{name} has no target"),
                    )),
                })
            }
            "exec" => {
                let command = entry
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                    .unwrap_or_default()
                    .to_owned();
                if command.is_empty() {
                    return Some(Err(RpcError::new(
                        4018,
                        format!("quick command /{name} has no command"),
                    )));
                }
                let env = child_env(&self.inner.profile_root, &[]);
                let outcome = ProcessCommandRunner
                    .run(&command, Duration::from_secs(30), &env)
                    .await;
                Some(match outcome {
                    Ok(output) => {
                        let raw = match (output.stdout.trim(), output.stderr.trim()) {
                            ("", "") => String::new(),
                            ("", stderr) => stderr.to_owned(),
                            (stdout, "") => stdout.to_owned(),
                            (stdout, stderr) => format!("{stdout}\n{stderr}"),
                        };
                        let bounded: String = raw.chars().take(4000).collect();
                        let redacted = hermes_tools::redact::redact_sensitive_text(&bounded, true);
                        Ok(json!({"type": "exec", "output": redacted}))
                    }
                    Err(error) => {
                        let message =
                            hermes_tools::redact::redact_sensitive_text(&error.message(), true);
                        Err(RpcError::new(4018, message))
                    }
                })
            }
            other => Some(Err(RpcError::new(
                4018,
                format!("unsupported quick command type: {other}"),
            ))),
        }
    }

    async fn commands_catalog(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let skills = self.skill_pairs().await?;
        let quick = self.quick_command_pairs().await;
        Ok(slash_commands::catalog(skills, &quick))
    }

    async fn command_resolve(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let name = param_string(params, "name");
        if let Some(command) = slash_commands::resolve(&name) {
            return Ok(json!({
                "canonical": command.name,
                "description": command.description,
                "category": command.category,
            }));
        }
        let quick = self.quick_command_map().await;
        if let Some((key, entry)) = lookup_quick_command(&quick, &name) {
            return Ok(json!({
                "canonical": key,
                "description": quick_command_description(&key, &entry),
                "category": "User commands",
            }));
        }
        if let Some((skill_name, description, category)) = self.find_skill_command(&name).await {
            return Ok(json!({
                "canonical": skill_name,
                "description": description,
                "category": category,
            }));
        }
        Err(RpcError::new(
            UNKNOWN_COMMAND,
            format!("unknown command: {name}"),
        ))
    }

    async fn complete_slash(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let skills = self.skill_pairs().await?;
        let quick = self.quick_command_pairs().await;
        Ok(slash_commands::completions(text, &skills, &quick))
    }

    fn complete_path(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let word = params
            .get("word")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut root = {
            let cwd = param_string(params, "cwd");
            if !cwd.is_empty() {
                Some(PathBuf::from(cwd))
            } else {
                None
            }
        };
        if root.is_none() {
            let session_id = param_string(params, "session_id");
            if !session_id.is_empty()
                && let Some(session) = self.live_session(&session_id)
            {
                let cwd = lock(&session.state).cwd.clone();
                if !cwd.trim().is_empty() {
                    root = Some(PathBuf::from(cwd));
                }
            }
        }
        let root = root.unwrap_or_else(|| PathBuf::from(default_cwd()));
        let items = crate::completion::complete_path_items(word, &root);
        Ok(json!({ "items": items }))
    }

    async fn command_dispatch(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let name = param_string(params, "name");
        let arg = params
            .get("arg")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        self.run_slash_command(&name, &arg, params, peer, true)
            .await
    }

    async fn slash_exec(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if command.trim_matches('/').trim().is_empty() {
            return Err(RpcError::new(EMPTY_COMMAND, "empty command"));
        }
        let body = command.trim_start_matches('/');
        let mut parts = body.splitn(2, char::is_whitespace);
        let base = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let arg = parts.next().unwrap_or_default().trim().to_owned();
        let mut scoped = params.clone();
        scoped.insert("session_id".to_owned(), json!(session.id));
        let result = self
            .run_slash_command(&base, &arg, &scoped, peer, false)
            .await?;
        if result.get("type").and_then(Value::as_str) == Some("exec") {
            let output = result
                .get("output")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("(no output)")
                .to_owned();
            let mut payload = Map::new();
            payload.insert("output".to_owned(), json!(output));
            for key in ["branched_session_id", "branched_from"] {
                if let Some(value) = result.get(key).filter(|value| !value.is_null()) {
                    payload.insert(key.to_owned(), value.clone());
                }
            }
            return Ok(Value::Object(payload));
        }
        Ok(result)
    }

    async fn run_slash_command(
        &self,
        raw_name: &str,
        arg: &str,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
        strict: bool,
    ) -> Result<Value, RpcError> {
        let name = raw_name.trim().trim_start_matches('/').to_ascii_lowercase();
        let Some(command) = slash_commands::resolve(&name) else {
            if let Some(result) = self.dispatch_quick_command(&name).await {
                return result;
            }
            if let Some(skill) = self.skill_invocation(&name, arg).await? {
                return Ok(skill);
            }
            if strict {
                return Err(RpcError::new(
                    4018,
                    format!("not a quick/plugin/bundle/skill command: {name}"),
                ));
            }
            return Ok(json!({
                "type": "exec",
                "output": format!(
                    "Unknown command /{name} — nothing was sent.\nType /help for the full list."
                ),
            }));
        };
        let live = {
            let sid = param_string(params, "session_id");
            if sid.is_empty() {
                None
            } else {
                self.live_session(&sid)
            }
        };
        let require_live = || -> Result<Arc<LiveSession>, RpcError> {
            live.clone()
                .ok_or_else(|| RpcError::new(SESSION_NOT_LIVE, "no active session"))
        };
        let exec = |output: String| Ok(json!({"type": "exec", "output": output}));
        if !matches!(command.name, "stop" | "quit") {
            let (session_key, platform) = live
                .as_ref()
                .map(|session| {
                    let state = lock(&session.state);
                    (Some(session.id.clone()), state.source.clone())
                })
                .unwrap_or((None, "tui".to_owned()));
            let _ = self
                .invoke_plugin_hook(
                    "pre_command",
                    json!({
                        "surface": "rpc",
                        "command": command.name,
                        "alias_used": name,
                        "args_raw": arg,
                        "session_key": session_key,
                        "platform": platform,
                    }),
                )
                .await;
        }
        match command.name {
            "help" => {
                let filter = arg.trim().to_ascii_lowercase();
                if filter.is_empty() {
                    return exec(slash_commands::help_text());
                }
                let lines: Vec<String> = slash_commands::help_text()
                    .lines()
                    .filter(|line| line.to_ascii_lowercase().contains(&filter))
                    .map(str::to_owned)
                    .collect();
                exec(if lines.is_empty() {
                    "No matching commands.".to_owned()
                } else {
                    lines.join("\n")
                })
            }
            "clear" => {
                exec("Screen clear is terminal-only; desktop/TUI chat left unchanged.".to_owned())
            }
            "new" | "resume" => exec(format!(
                "Use /{} in the TUI to manage sessions.",
                command.name
            )),
            "stop" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                let result = self.session_interrupt(&scoped).await?;
                let status = result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("not_interrupted");
                exec(if status == "interrupted" {
                    "Interrupted the running turn.".to_owned()
                } else {
                    "No active turn to interrupt.".to_owned()
                })
            }
            "status" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                let result = self.session_status(&scoped).await?;
                exec(
                    result
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            }
            "usage" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                let usage = self.session_usage(&scoped).await?;
                exec(format_usage_text(&usage))
            }
            "history" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                let history = self.session_history(&scoped).await?;
                exec(format_history_text(&history))
            }
            "tools" => {
                let first = arg
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(first.as_str(), "enable" | "disable") {
                    return exec(
                        "Changing toolsets from /tools is not supported by this backend yet; use `hermes tools enable|disable <name>` in a terminal.".to_owned(),
                    );
                }
                if !first.is_empty() && first != "list" {
                    return exec("Usage: /tools [list]".to_owned());
                }
                let result = self.tools_list(params, true).await?;
                exec(format_toolsets_text(&result))
            }
            "toolsets" => {
                let result = self.tools_list(params, false).await?;
                exec(format_toolsets_text(&result))
            }
            "config" => {
                let show = self.config_show(params).await?;
                exec(format_config_show_text(&show))
            }
            "profile" => {
                let root = &self.inner.profile_root;
                let name = root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("default");
                exec(format!("Profile: {name}\nPath: {}", root.to_string_lossy()))
            }
            "busy" => {
                let trimmed = arg.trim().to_ascii_lowercase();
                if trimmed.is_empty() || trimmed == "status" {
                    let mode = self.busy_input_mode().await;
                    return exec(format!("Busy input mode: {mode}"));
                }
                let mut scoped = Map::new();
                scoped.insert("key".to_owned(), json!("busy"));
                scoped.insert("value".to_owned(), json!(trimmed));
                let result = self.config_set(&scoped).await?;
                let value = result
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or(&trimmed);
                exec(format!("Busy input mode set to {value}"))
            }
            "model" => {
                if arg.trim().is_empty() {
                    let route = self.inner.runner.route_info();
                    let (model, provider) = if let Some(session) = live.as_ref() {
                        let state = lock(&session.state);
                        (
                            state
                                .model
                                .clone()
                                .filter(|model| !model.is_empty())
                                .unwrap_or(route.model),
                            state
                                .provider
                                .clone()
                                .filter(|provider| !provider.is_empty())
                                .unwrap_or(route.provider),
                        )
                    } else {
                        (route.model, route.provider)
                    };
                    return exec(if provider.is_empty() {
                        format!("Current model: {model}")
                    } else {
                        format!("Current model: {model} ({provider})")
                    });
                }
                let session = require_live()?;
                let (model, provider) = parse_model_value(arg)?;
                let (model, provider) = self
                    .apply_model_change(&session, Some(model), provider)
                    .await?;
                exec(if provider.is_empty() {
                    format!("Model set to {model}")
                } else {
                    format!("Model set to {model} ({provider})")
                })
            }
            "reasoning" => {
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    let value = if let Some(session) = live.as_ref() {
                        lock(&session.state).reasoning_effort.clone()
                    } else {
                        String::new()
                    };
                    let label = if value.is_empty() { "default" } else { &value };
                    return exec(format!("Reasoning effort: {label}"));
                }
                let word = trimmed.to_ascii_lowercase();
                if matches!(
                    word.as_str(),
                    "show"
                        | "on"
                        | "hide"
                        | "off"
                        | "full"
                        | "all"
                        | "clamp"
                        | "collapse"
                        | "short"
                ) {
                    let mut params = Map::new();
                    params.insert("key".to_owned(), json!("reasoning"));
                    params.insert("value".to_owned(), json!(word));
                    if let Some(session) = live.as_ref() {
                        params.insert("session_id".to_owned(), json!(session.id));
                    }
                    let result = self.config_set(&params).await?;
                    let reported = result
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or(word.as_str());
                    return exec(format!("Reasoning display set to {reported}"));
                }
                let session = require_live()?;
                let value = self.apply_reasoning_change(&session, trimmed).await?;
                exec(format!("Reasoning effort set to {value}"))
            }
            "title" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                if arg.trim().is_empty() {
                    let result = self.session_title(&scoped).await?;
                    let title = result
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    return exec(if title.is_empty() {
                        "Current session has no title.".to_owned()
                    } else {
                        format!("Title: {title}")
                    });
                }
                scoped.insert("title".to_owned(), json!(arg.trim()));
                let result = self.session_title(&scoped).await?;
                exec(format!(
                    "Session title set to {}",
                    result
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(arg.trim())
                ))
            }
            "undo" => {
                let session = require_live()?;
                let turns = if arg.trim().is_empty() {
                    1usize
                } else {
                    arg.split_whitespace()
                        .next()
                        .unwrap_or("1")
                        .parse::<usize>()
                        .ok()
                        .filter(|turns| *turns > 0)
                        .ok_or_else(|| {
                            RpcError::new(
                                EMPTY_COMMAND,
                                format!(
                                    "undo: invalid count {:?} — use /undo or /undo N",
                                    arg.trim()
                                ),
                            )
                        })?
                };
                let (removed, prefill, undo_since) = self.undo_turns(&session, turns).await?;
                let turn_word = if turns == 1 { "turn" } else { "turns" };
                let mut notice = format!(
                    "↶ Undid {turns} {turn_word} ({removed} message(s)). Edit and resubmit, or send a new message."
                );
                if let Some(hint) = self.undo_hint_for(&session, undo_since)
                    && let Some(text) = hint.get("text").and_then(Value::as_str)
                {
                    notice.push('\n');
                    notice.push_str(text);
                }
                Ok(json!({
                    "type": "prefill",
                    "message": prefill.unwrap_or_default(),
                    "notice": notice,
                }))
            }
            "rollback" => {
                let session = require_live()?;
                let (cwd, session_id) = Self::session_cwd_and_id(&session);
                let Some(manager) = self.checkpoint_manager_for(&session_id) else {
                    return exec(
                        "Checkpoints are not enabled.\nEnable in config.yaml:\n```\ncheckpoints:\n  enabled: true\n```"
                            .to_owned(),
                    );
                };
                let tokens: Vec<&str> = arg.split_whitespace().collect();
                let restore_all = tokens.iter().any(|token| {
                    matches!(token.to_ascii_lowercase().as_str(), "--all" | "--force")
                });
                let args: Vec<&str> = tokens
                    .into_iter()
                    .filter(|token| {
                        !matches!(token.to_ascii_lowercase().as_str(), "--all" | "--force")
                    })
                    .collect();
                let source = hermes_config::profile_config::read_config(&self.inner.profile_root)
                    .unwrap_or_default();
                if let Some(reason) =
                    hermes_tools::checkpoints::unsupported_backend_reason_from_config(&source)
                {
                    if args.is_empty() {
                        return exec(format!(
                            "{reason}\n{}",
                            hermes_tools::checkpoints::format_checkpoint_list(
                                &manager.list_checkpoints(&cwd),
                                &cwd
                            )
                        ));
                    }
                    return exec(reason);
                }
                if args.is_empty() {
                    return exec(hermes_tools::checkpoints::format_checkpoint_list(
                        &manager.list_checkpoints(&cwd),
                        &cwd,
                    ));
                }
                if args[0].eq_ignore_ascii_case("diff") {
                    if args.len() < 2 {
                        return exec("Usage: /rollback diff <N>".to_owned());
                    }
                    let checkpoints = manager.list_checkpoints(&cwd);
                    if checkpoints.is_empty() {
                        return exec(format!("No checkpoints found for {cwd}"));
                    }
                    let hash = match hermes_tools::checkpoints::resolve_checkpoint_ref(
                        &checkpoints,
                        args[1],
                    ) {
                        Ok(hash) => hash,
                        Err(error) => return exec(error),
                    };
                    let result = manager.diff(&cwd, &hash);
                    if !result.success {
                        return exec(format!(
                            "\u{274c} {}",
                            result
                                .error
                                .unwrap_or_else(|| "Could not generate diff".into())
                        ));
                    }
                    if result.stat.is_empty() && result.diff.is_empty() {
                        return exec("No changes since this checkpoint.".to_owned());
                    }
                    let mut output = String::new();
                    if !result.stat.is_empty() {
                        output.push_str(&result.stat);
                        output.push('\n');
                    }
                    if !result.diff.is_empty() {
                        let lines: Vec<&str> = result.diff.lines().collect();
                        output.push_str(&lines[..lines.len().min(80)].join("\n"));
                        if lines.len() > 80 {
                            output.push_str(&format!(
                                "\n... ({} more lines, showing first 80)",
                                lines.len() - 80
                            ));
                        }
                    }
                    return exec(output);
                }
                let checkpoints = manager.list_checkpoints(&cwd);
                if checkpoints.is_empty() {
                    return exec(format!("No checkpoints found for {cwd}"));
                }
                let hash = match hermes_tools::checkpoints::resolve_checkpoint_ref(
                    &checkpoints,
                    args[0],
                ) {
                    Ok(hash) => hash,
                    Err(error) => return exec(error),
                };
                let file_path = args.get(1).copied();
                let safe = !restore_all && file_path.is_none();
                let result = manager.restore(&cwd, &hash, file_path, safe);
                if !result.success {
                    return exec(format!(
                        "\u{274c} {}",
                        result.error.unwrap_or_else(|| "Restore failed".into())
                    ));
                }
                let restored_to = result.restored_to.unwrap_or_default();
                let reason = result.reason.unwrap_or_default();
                let mut output = match file_path {
                    Some(file) => {
                        format!("\u{2705} Restored {file} from checkpoint {restored_to}: {reason}")
                    }
                    None => format!("Restored to checkpoint {restored_to}: {reason}"),
                };
                for (field, label) in [
                    (&result.skipped_user_edits, "\u{21b7} Kept your hand-edits"),
                    (
                        &result.skipped_oversize,
                        "\u{21b7} Kept (too large for checkpoints, no stored copy to revert to)",
                    ),
                    (
                        &result.failed_deletes,
                        "\u{26a0}\u{fe0f} Could not remove (left in place)",
                    ),
                ] {
                    if let Some(files) = field.as_ref().filter(|files| !files.is_empty()) {
                        let mut shown =
                            files.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
                        if files.len() > 5 {
                            shown.push_str(&format!(" (+{} more)", files.len() - 5));
                        }
                        output.push('\n');
                        output.push_str(&format!("{label}: {shown}"));
                        if label.contains("hand-edits") {
                            output.push_str("\nUse /rollback <N> --all to restore those too.");
                        }
                    }
                }
                output.push_str("\nA pre-rollback snapshot was saved automatically.");
                exec(output)
            }
            "memory" => {
                let root = self.inner.profile_root.clone();
                let enabled = config_flag(&root, "memory.write_approval");
                let args_owned: Vec<String> = arg.split_whitespace().map(str::to_owned).collect();
                let output = tokio::task::spawn_blocking(move || {
                    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
                    let save_root = root.clone();
                    hermes_tools::memory_review::handle(&root, enabled, &args, &|value| {
                        hermes_config::profile_config::set_config_value(
                            &save_root,
                            "memory",
                            "write_approval",
                            &value.to_string(),
                        )
                        .map_err(|error| error.to_string())
                    })
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
                exec(output)
            }
            "skills" => {
                let words: Vec<String> = arg.split_whitespace().map(str::to_owned).collect();
                let review = words.first().is_some_and(|word| {
                    hermes_tools::skill_review::REVIEW_WORDS
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(word))
                });
                if review {
                    let root = self.inner.profile_root.clone();
                    let output = tokio::task::spawn_blocking(move || {
                        let args: Vec<&str> = words.iter().map(String::as_str).collect();
                        hermes_tools::skill_review::handle_gateway(&root, &args)
                    })
                    .await
                    .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
                    return exec(output);
                }
                let first = arg
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !first.is_empty() && first != "list" && first != "show" {
                    return exec(
                        "Unknown /skills subcommand on this platform. Use pending, approve, reject, diff, approval, or list.".to_owned(),
                    );
                }
                let rows = self.profile_skill_rows().await?;
                let cwd = live
                    .as_ref()
                    .map(|session| lock(&session.state).cwd.clone())
                    .filter(|cwd| !cwd.trim().is_empty());
                let root = self.inner.profile_root.clone();
                let output = tokio::task::spawn_blocking(move || {
                    let mut output = format_skills_list_text(&rows);
                    if let Some(notice) = hermes_config::skills::project_skills_notice_for_profile(
                        &root,
                        cwd.as_deref().map(Path::new),
                    ) {
                        output.push('\n');
                        output.push_str(&notice);
                    }
                    output
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
                exec(output)
            }
            "goal" => {
                let result = self.slash_goal(arg, &live).await;
                if let Some(session) = &live {
                    self.publish_control_update(&session.id).await;
                }
                result
            }
            "loop" => {
                let session = require_live()?;
                let mut manager = self.loop_manager_for(&session.id);
                let mut heartbeat = self.heartbeat_manager_for(&session.id);
                let result = dispatch_loop_command(&mut manager, arg, None, Some(&mut heartbeat));
                let mut output = result.output;
                if result.created {
                    let mut goal = self.goal_manager_for(&session.id);
                    if goal.is_active() && goal.blocks_idle_wakeup() {
                        output.push_str(
                            "\nNote: an active /goal is driving this session — loop wakeups defer until the goal finishes, pauses, or parks.",
                        );
                    }
                }
                self.publish_control_update(&session.id).await;
                exec(output)
            }
            "heartbeat" => {
                let session = require_live()?;
                let mut manager = self.heartbeat_manager_for(&session.id);
                let output = dispatch_heartbeat_command(&mut manager, arg);
                self.publish_control_update(&session.id).await;
                exec(output)
            }
            "branch" => {
                let session = require_live()?;
                self.slash_branch(&session.id, arg, peer).await
            }
            "rewind" => {
                let session = require_live()?;
                self.slash_rewind(&session, arg, peer).await
            }
            "compress" => {
                let session = require_live()?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                if !arg.trim().is_empty() {
                    scoped.insert("focus_topic".to_owned(), json!(arg.trim()));
                }
                match self.session_compress(&scoped).await {
                    Ok(result) => {
                        let output = if let Some(lines) =
                            result.get("preview_lines").and_then(Value::as_array)
                        {
                            lines
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            let summary = result.get("summary").cloned().unwrap_or(Value::Null);
                            [
                                summary.get("headline").and_then(Value::as_str),
                                summary.get("token_line").and_then(Value::as_str),
                                summary.get("note").and_then(Value::as_str),
                            ]
                            .into_iter()
                            .flatten()
                            .filter(|line| !line.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                        };
                        exec(output)
                    }
                    Err(error)
                        if error.message
                            == hermes_runtime::manual_compress::AGGRESSIVE_UNSUPPORTED =>
                    {
                        exec(error.message)
                    }
                    Err(error) => Err(error),
                }
            }
            "cron" => self.slash_cron(arg).await,
            "approvals" => {
                let trimmed = arg.trim().to_ascii_lowercase();
                let root = self.inner.profile_root.clone();
                if trimmed.is_empty() {
                    let mode = tokio::task::spawn_blocking(move || {
                        let raw =
                            hermes_config::profile_config::read_config(&root).unwrap_or_default();
                        let merged =
                            hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
                        hermes_config::document::get_path(&merged, "approvals.mode")
                            .ok()
                            .flatten()
                            .and_then(|value| value.as_str().map(str::to_owned))
                            .unwrap_or_else(|| "manual".to_owned())
                    })
                    .await
                    .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
                    return exec(format!(
                        "Approval mode: {mode} (persistent profile setting)."
                    ));
                }
                if !matches!(trimmed.as_str(), "manual" | "smart" | "off") {
                    return exec("Usage: /approvals [manual|smart|off]".to_owned());
                }
                let mode = trimmed.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_approval_mode(&root, &mode)
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| {
                    RpcError::new(
                        SESSION_OPERATION_FAILED,
                        format!("Failed to save approval mode: {error}"),
                    )
                })?;
                exec(format!(
                    "Approval mode: {trimmed} (persistent profile setting)."
                ))
            }
            "quit" => exec("Use /quit in the client to exit the session.".to_owned()),
            other => Err(RpcError::new(
                4018,
                format!("not a quick/plugin/bundle/skill command: {other}"),
            )),
        }
    }

    async fn skill_invocation(&self, name: &str, arg: &str) -> Result<Option<Value>, RpcError> {
        let name = name.trim().trim_start_matches('/').to_ascii_lowercase();
        if name.is_empty() {
            return Ok(None);
        }
        let root = self.inner.profile_root.clone();
        let query = name.clone();
        let found = tokio::task::spawn_blocking(move || {
            let rows = hermes_tools::skills_list::catalog_for_dashboard(&root).ok()?;
            let row = rows.into_iter().find(|row| {
                row.get("enabled").and_then(Value::as_bool) != Some(false)
                    && row
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|skill| skill.eq_ignore_ascii_case(&query))
            })?;
            let skill_name = row.get("name").and_then(Value::as_str)?.to_owned();
            let content = hermes_tools::skills_list::dashboard_skill_content(&root, &skill_name)
                .ok()
                .flatten()?;
            Some((skill_name, content.content))
        })
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        let Some((skill_name, content)) = found else {
            return Ok(None);
        };
        let note = format!(
            "[IMPORTANT: The user has invoked the \"{skill_name}\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]"
        );
        let mut message = format!("{note}\n\n{}", content.trim());
        let instruction = arg.trim();
        if !instruction.is_empty() {
            message.push_str(&format!(
                "\n\nThe user has provided the following instruction alongside the skill invocation: {instruction}"
            ));
        }
        Ok(Some(json!({
            "type": "send",
            "message": message,
            "display": if instruction.is_empty() {
                format!("/{skill_name}")
            } else {
                format!("/{skill_name} {instruction}")
            },
            "notice": format!("Using skill {skill_name}"),
        })))
    }

    pub(crate) async fn load_goal_state(&self, session_key: &str) -> Option<Value> {
        let root = self.inner.profile_root.clone();
        let key = format!("goal:{session_key}");
        tokio::task::spawn_blocking(move || hermes_sqlite::state_meta_get(&root, &key))
            .await
            .ok()
            .and_then(|result| result.ok().flatten())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    }

    pub(crate) async fn save_goal_state(
        &self,
        session_key: &str,
        state: &Value,
    ) -> Result<(), RpcError> {
        let value = serde_json::to_string(state)
            .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        hermes_sqlite::state_meta_set(
            self.inner.profile_root.clone(),
            format!("goal:{session_key}"),
            value,
        )
        .await
        .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))
    }

    pub(crate) fn state_store(&self) -> Arc<dyn StateMetaStore> {
        Arc::new(hermes_sqlite::SqliteStateMeta::new(
            self.inner.profile_root.clone(),
        ))
    }

    fn loops_config(&self) -> LoopConfig {
        let raw = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        let parsed = hermes_config::automation::parse_loops_config(&raw);
        LoopConfig {
            min_interval_seconds: parsed.min_interval_seconds,
            max_ticks: parsed.max_ticks,
            self_paced_floor_seconds: parsed.self_paced_floor_seconds,
            self_paced_ceiling_seconds: parsed.self_paced_ceiling_seconds,
        }
    }

    fn goals_max_turns(&self) -> usize {
        let raw = hermes_config::profile_config::read_config(&self.inner.profile_root)
            .unwrap_or_default();
        hermes_config::automation::parse_goals_max_turns(&raw)
    }

    pub(crate) fn goal_manager_for(&self, session_id: &str) -> GoalManager {
        GoalManager::new(
            session_id.to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
            Arc::new(hermes_runtime::goal::SystemProbes),
        )
        .with_default_max_turns(self.goals_max_turns())
    }

    pub(crate) fn loop_manager_for(&self, session_id: &str) -> LoopManager {
        LoopManager::with_config(
            session_id.to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
            self.loops_config(),
        )
    }

    pub(crate) fn heartbeat_manager_for(&self, session_id: &str) -> HeartbeatManager {
        HeartbeatManager::new(
            session_id.to_owned(),
            self.state_store(),
            Arc::new(SystemClock),
        )
    }

    pub(crate) async fn load_loop_state(&self, session_id: &str) -> Option<LoopState> {
        let store = self.state_store();
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || load_loop(&*store, &session_id))
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn load_heartbeat_state(&self, session_id: &str) -> Option<HeartbeatState> {
        let store = self.state_store();
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || load_heartbeat(&*store, &session_id))
            .await
            .ok()
            .flatten()
    }

    async fn control_snapshot_for(&self, session_id: &str) -> Value {
        let goal = self.load_goal_state(session_id).await;
        let loops = self.load_loop_state(session_id).await;
        let heartbeat = self.load_heartbeat_state(session_id).await;
        Self::goal_control_snapshot(goal.as_ref(), loops.as_ref(), heartbeat.as_ref())
    }

    pub(crate) async fn publish_control_update(&self, session_id: &str) {
        let control = self.control_snapshot_for(session_id).await;
        if control
            .get("revision")
            .and_then(Value::as_str)
            .is_some_and(|revision| !revision.is_empty())
        {
            self.emit(
                session_id,
                "session.control.update",
                Some(json!({ "control": control })),
            );
        }
    }

    fn goal_control_snapshot(
        state: Option<&Value>,
        loop_state: Option<&LoopState>,
        heartbeat_state: Option<&HeartbeatState>,
    ) -> Value {
        let goal = match state {
            Some(value) => {
                let status = value
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                if status == "cleared" {
                    None
                } else {
                    let mut snapshot = Map::new();
                    snapshot.insert(
                        "title".to_owned(),
                        value.get("goal").cloned().unwrap_or_else(|| json!("")),
                    );
                    snapshot.insert("status".to_owned(), json!(status));
                    snapshot.insert(
                        "turns_used".to_owned(),
                        json!(value.get("turns_used").and_then(Value::as_u64).unwrap_or(0)),
                    );
                    snapshot.insert(
                        "max_turns".to_owned(),
                        json!(value.get("max_turns").and_then(Value::as_u64).unwrap_or(20)),
                    );
                    snapshot.insert(
                        "contract".to_owned(),
                        value.get("contract").cloned().unwrap_or_else(|| json!({})),
                    );
                    snapshot.insert(
                        "subgoals".to_owned(),
                        value.get("subgoals").cloned().unwrap_or_else(|| json!([])),
                    );
                    snapshot.insert(
                        "gates".to_owned(),
                        value.get("gates").cloned().unwrap_or_else(|| json!([])),
                    );
                    for key in [
                        "created_at",
                        "updated_at",
                        "paused_reason",
                        "last_verdict",
                        "last_reason",
                        "waiting_on_pid",
                        "waiting_on_session",
                        "waiting_until",
                        "waiting_reason",
                    ] {
                        if let Some(field) = value.get(key).filter(|field| !field.is_null()) {
                            snapshot.insert(key.to_owned(), field.clone());
                        }
                    }
                    let reason = value
                        .get("waiting_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let until = value
                        .get("waiting_until")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let barrier = if until > 0.0 && now_secs() < until {
                        Some(json!({"type": "until", "until_at": until, "reason": reason}))
                    } else if let Some(session) = value
                        .get("waiting_on_session")
                        .and_then(Value::as_str)
                        .filter(|session| !session.is_empty())
                    {
                        Some(json!({"type": "session", "target": session, "reason": reason}))
                    } else {
                        value
                            .get("waiting_on_pid")
                            .and_then(Value::as_u64)
                            .map(|pid| json!({"type": "pid", "target": pid, "reason": reason}))
                    };
                    if let Some(barrier) = barrier {
                        snapshot.insert("wait_barrier".to_owned(), barrier);
                    }
                    Some(Value::Object(snapshot))
                }
            }
            None => None,
        };
        let goal_unparked = goal.as_ref().is_some_and(|goal| {
            goal.get("status").and_then(Value::as_str) == Some("active")
                && goal.get("wait_barrier").is_none()
        });
        let loop_value = loop_state
            .filter(|state| state.status != "cleared")
            .map(|state| {
                let deferred = state.status == "active" && goal_unparked;
                let mut snapshot = Map::new();
                snapshot.insert("prompt".to_owned(), json!(state.prompt));
                snapshot.insert("status".to_owned(), json!(state.status));
                snapshot.insert("mode".to_owned(), json!(state.mode));
                snapshot.insert("interval_seconds".to_owned(), json!(state.interval_seconds));
                snapshot.insert("current_delay".to_owned(), json!(state.current_delay));
                snapshot.insert("times".to_owned(), json!(state.times));
                snapshot.insert("until".to_owned(), json!(state.until));
                snapshot.insert("max_ticks".to_owned(), json!(state.max_ticks));
                snapshot.insert("ticks_fired".to_owned(), json!(state.ticks_fired));
                snapshot.insert("created_at".to_owned(), json!(state.created_at));
                snapshot.insert("last_fired_at".to_owned(), json!(state.last_fired_at));
                snapshot.insert("next_due_at".to_owned(), json!(state.next_due_at));
                snapshot.insert(
                    "awaiting_response".to_owned(),
                    json!(state.awaiting_response),
                );
                snapshot.insert("deferred_by_goal".to_owned(), json!(deferred));
                if let Some(reason) = state
                    .paused_reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())
                {
                    snapshot.insert("paused_reason".to_owned(), json!(reason));
                }
                if let Some(reason) = state
                    .last_stop_reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())
                {
                    snapshot.insert("last_stop_reason".to_owned(), json!(reason));
                }
                Value::Object(snapshot)
            });
        let heartbeat_value = heartbeat_state
            .filter(|state| state.status != "cleared")
            .map(|state| {
                json!({
                    "prompt": state.prompt,
                    "status": state.status,
                    "interval_seconds": state.interval_seconds,
                    "created_at": state.created_at,
                    "last_fired_at": state.last_fired_at,
                    "fire_count": state.fire_count,
                })
            });
        let mut candidates: Vec<f64> = vec![0.0];
        if let Some(value) = state {
            if let Some(created) = value.get("created_at").and_then(Value::as_f64) {
                candidates.push(created);
            }
            if let Some(last_turn) = value.get("last_turn_at").and_then(Value::as_f64) {
                candidates.push(last_turn);
            }
        }
        if let Some(loops) = loop_state {
            candidates.push(loops.created_at.max(loops.last_fired_at));
        }
        if let Some(heartbeat) = heartbeat_state {
            candidates.push(heartbeat.created_at.max(heartbeat.last_fired_at));
        }
        let updated_at = candidates.into_iter().fold(0.0_f64, f64::max);
        let revision = if goal.is_none() && loop_value.is_none() && heartbeat_value.is_none() {
            String::new()
        } else {
            let visible = json!({"goal": goal, "loop": loop_value, "heartbeat": heartbeat_value});
            let mut hasher = sha2::Sha256::new();
            hasher.update(visible.to_string().as_bytes());
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        json!({
            "goal": goal,
            "loop": loop_value,
            "heartbeat": heartbeat_value,
            "revision": revision,
            "updated_at": updated_at,
        })
    }

    fn goal_status_line(state: &Value) -> String {
        let goal = state.get("goal").and_then(Value::as_str).unwrap_or("");
        let status = state
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active");
        let turns_used = state.get("turns_used").and_then(Value::as_u64).unwrap_or(0);
        let max_turns = state.get("max_turns").and_then(Value::as_u64).unwrap_or(20);
        let subgoals = state
            .get("subgoals")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let sub = if subgoals > 0 {
            format!(
                ", {subgoals} subgoal{}",
                if subgoals == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        let gates = state
            .get("gates")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let gat = if gates > 0 {
            format!(", {gates} gate{}", if gates == 1 { "" } else { "s" })
        } else {
            String::new()
        };
        let meta = format!("{turns_used}/{max_turns} turns{sub}{gat}");
        if status == "active" && goal_has_wait(state) {
            let target = if let Some(pid) = state.get("waiting_on_pid").and_then(Value::as_u64) {
                format!("pid {pid}")
            } else if let Some(session) = state.get("waiting_on_session").and_then(Value::as_str) {
                format!("session {session}")
            } else {
                let until = state
                    .get("waiting_until")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                format!("{}s remaining", (until - now_secs()).max(0.0) as i64)
            };
            let reason = state
                .get("waiting_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty())
                .map(|reason| format!(" — {reason}"))
                .unwrap_or_default();
            return format!("⏳ Goal (parked on {target}{reason}, {meta}): {goal}");
        }
        match status {
            "cleared" => "No active goal. Set one with /goal <text>.".to_owned(),
            "active" => format!("⊙ Goal (active, {meta}): {goal}"),
            "paused" => {
                let extra = state
                    .get("paused_reason")
                    .and_then(Value::as_str)
                    .map(|reason| format!(" — {reason}"))
                    .unwrap_or_default();
                format!("⏸ Goal (paused, {meta}{extra}): {goal}")
            }
            "done" => format!("✓ Goal done ({meta}): {goal}"),
            other => format!("Goal ({other}, {meta}): {goal}"),
        }
    }

    async fn slash_branch(
        &self,
        session_id: &str,
        arg: &str,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        let (_, name) = parse_branch_args(arg);
        let mut scoped = Map::new();
        scoped.insert("session_id".to_owned(), json!(session_id));
        if !name.is_empty() {
            scoped.insert("name".to_owned(), json!(name));
        }
        let result = self.session_branch(&scoped, peer, false).await?;
        let child = result
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("branch");
        let count = result
            .get("message_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let noun = if count == 1 {
            "message copied"
        } else {
            "messages copied"
        };
        let output = format!(
            "\u{2442} Branched to {title} ({count} {noun})\nOriginal: {session_id}\nBranch: {child}\nUse /resume to switch back to the original."
        );
        Ok(json!({
            "type": "exec",
            "output": output,
            "branched_session_id": child,
            "branched_from": session_id,
        }))
    }

    async fn slash_rewind(
        &self,
        session: &Arc<LiveSession>,
        arg: &str,
        peer: Option<&Peer>,
    ) -> Result<Value, RpcError> {
        if lock(&session.state).running {
            return Err(RpcError::new(SESSION_BUSY, "session busy"));
        }
        let tokens: Vec<&str> = arg.split_whitespace().collect();
        let fork = tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("fork"));
        let rest = if fork { &tokens[1..] } else { &tokens[..] };
        let messages = lock(&session.state).messages.clone();
        let visible = visible_branch_history(&messages);
        let prompts: Vec<(usize, String)> = visible
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match message {
                Message::User { content } if !content.trim().is_empty() => {
                    Some((index, content.clone()))
                }
                _ => None,
            })
            .collect();
        let exec = |output: String| Ok(json!({"type": "exec", "output": output}));
        if !fork && rest.is_empty() {
            if prompts.is_empty() {
                return exec("(._.) No earlier prompts to rewind to.".to_owned());
            }
            let mut lines = vec!["\u{21ba} Transcript \u{2014} pick a prompt to edit".to_owned()];
            for (index, (_, prompt)) in prompts.iter().enumerate() {
                let preview: String = prompt.chars().take(80).collect();
                lines.push(format!("  {}. {preview}", index + 1));
            }
            lines.push("Usage: /rewind [N | fork N]".to_owned());
            return exec(lines.join("\n"));
        }
        if rest.len() != 1
            || rest[0]
                .parse::<usize>()
                .ok()
                .filter(|number| *number > 0)
                .is_none()
        {
            return exec("Usage: /rewind [N | fork N]".to_owned());
        }
        let number = rest[0].parse::<usize>().unwrap_or(0);
        if prompts.is_empty() {
            return exec("(._.) No earlier prompts to rewind to.".to_owned());
        }
        if number == 0 || number > prompts.len() {
            return exec(format!(
                "(._.) No prompt {number} \u{2014} pick 1 to {}.",
                prompts.len()
            ));
        }
        let (message_index, prompt_text) = prompts[number - 1].clone();
        if fork {
            if message_index == 0 {
                return exec(
                    "Cannot fork before the first prompt: the branch would be empty.".to_owned(),
                );
            }
            let parent = session.id.clone();
            let mut scoped = Map::new();
            scoped.insert("session_id".to_owned(), json!(parent));
            scoped.insert("count".to_owned(), json!(message_index));
            let result = self.session_branch(&scoped, peer, false).await?;
            let child = result
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let notice = format!(
                "\u{2442} Forked before prompt {number}; the original session {parent} is unchanged. Edit the prompt below and press Enter to send."
            );
            return Ok(json!({
                "type": "prefill",
                "message": prompt_text,
                "notice": notice,
                "branched_session_id": child,
                "branched_from": parent,
            }));
        }
        let turns = prompts.len() - number + 1;
        let (removed, prefill, _undo_since) = self.undo_turns(session, turns).await?;
        let notice = format!(
            "\u{21ba} Rewound to prompt {number} ({removed} message(s) archived). Edit and resubmit, or send a new message."
        );
        Ok(json!({
            "type": "prefill",
            "message": prefill.unwrap_or(prompt_text),
            "notice": notice,
        }))
    }

    async fn slash_cron(&self, arg: &str) -> Result<Value, RpcError> {
        let tokens: Vec<&str> = arg.split_whitespace().collect();
        let verb = tokens.first().copied().unwrap_or("").to_ascii_lowercase();
        let exec = |output: String| Ok(json!({"type": "exec", "output": output}));
        match verb.as_str() {
            "" | "list" | "ls" => {
                let include_all = tokens.iter().any(|token| *token == "--all" || *token == "-a");
                let root = self.inner.profile_root.clone();
                let output = tokio::task::spawn_blocking(move || -> Result<String, String> {
                    let path = root.join("cron").join("jobs.json");
                    let raw = match std::fs::read_to_string(&path) {
                        Ok(raw) => raw,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Ok("(._.) No scheduled jobs.".to_owned());
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                    let value: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                    let jobs = value
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .or_else(|| value.as_array().cloned())
                        .unwrap_or_default();
                    let jobs: Vec<Value> = jobs
                        .into_iter()
                        .filter(|job| {
                            include_all
                                || job.get("enabled").and_then(Value::as_bool) == Some(true)
                                || job.get("state").and_then(Value::as_str) == Some("paused")
                        })
                        .collect();
                    if jobs.is_empty() {
                        return Ok("(._.) No scheduled jobs.".to_owned());
                    }
                    let mut lines = vec!["Scheduled Jobs:".to_owned(), "\u{2500}".repeat(80)];
                    for job in jobs {
                        let text = |key: &str| {
                            job.get(key)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned()
                        };
                        lines.push(format!("ID: {}", text("id")));
                        lines.push(format!("Name: {}", text("name")));
                        lines.push(format!(
                            "State: {}",
                            job.get("state")
                                .and_then(Value::as_str)
                                .unwrap_or("scheduled")
                        ));
                        let schedule = job
                            .get("schedule_display")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                            .or_else(|| {
                                job.get("schedule").map(|value| match value {
                                    Value::String(text) => text.clone(),
                                    other => other.to_string(),
                                })
                            })
                            .unwrap_or_default();
                        lines.push(format!("Schedule: {schedule}"));
                        if let Some(next) = job.get("next_run_at").and_then(Value::as_str) {
                            lines.push(format!("Next run: {next}"));
                        }
                        let prompt: String = text("prompt").chars().take(200).collect();
                        lines.push(format!("Prompt: {prompt}"));
                        lines.push(String::new());
                    }
                    Ok(lines.join("\n"))
                })
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error))?;
                exec(output)
            }
            "add" | "create" | "edit" | "pause" | "resume" | "run" | "remove" | "rm"
            | "delete" => exec(
                "Managing cron jobs from /cron is not supported by this backend yet; use `hermes cron ...` in a terminal."
                    .to_owned(),
            ),
            other => exec(format!(
                "(._.) Unknown cron command: {other}\n  Available: list"
            )),
        }
    }

    async fn slash_goal(
        &self,
        arg: &str,
        live: &Option<Arc<LiveSession>>,
    ) -> Result<Value, RpcError> {
        let session = live
            .clone()
            .ok_or_else(|| RpcError::new(SESSION_NOT_LIVE, "no active session for /goal"))?;
        let key = session.id.clone();
        let trimmed = arg.trim();
        let loaded = self.load_goal_state(&key).await;
        let has_goal = |state: &Option<Value>| {
            state.as_ref().is_some_and(|value| {
                matches!(
                    value.get("status").and_then(Value::as_str),
                    Some("active" | "paused")
                )
            })
        };
        let exec = |output: String| Ok(json!({"type": "exec", "output": output}));
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let verb = words.first().copied().unwrap_or("").to_ascii_lowercase();
        match verb.as_str() {
            "" | "status" => {
                if let Some(state) = loaded.as_ref() {
                    return exec(Self::goal_status_line(state));
                }
                exec("No active goal. Set one with /goal <text>.".to_owned())
            }
            "show" => {
                if has_goal(&loaded) {
                    let state = loaded.as_ref().unwrap();
                    let subgoals = state
                        .get("subgoals")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .enumerate()
                                .filter_map(|(index, item)| {
                                    item.as_str().map(|text| format!("- {}. {text}", index + 1))
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .filter(|text| !text.is_empty())
                        .unwrap_or_else(|| "(no subgoals)".to_owned());
                    return exec(format!("{}\n{subgoals}", Self::goal_status_line(state)));
                }
                exec("No active goal. Set one with /goal <text>.".to_owned())
            }
            "pause" => {
                let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("active" | "paused")
                    )
                }) else {
                    return exec("No goal set.".to_owned());
                };
                state["status"] = json!("paused");
                state["paused_reason"] = json!("user-paused");
                clear_goal_wait(&mut state);
                self.save_goal_state(&key, &state).await?;
                exec(format!(
                    "⏸ Goal paused: {}",
                    state.get("goal").and_then(Value::as_str).unwrap_or("")
                ))
            }
            "resume" | "continue" | "unpause" => {
                let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("active" | "paused")
                    )
                }) else {
                    return exec("No goal to resume.".to_owned());
                };
                state["status"] = json!("active");
                state["paused_reason"] = Value::Null;
                state["turns_used"] = json!(0);
                clear_goal_wait(&mut state);
                self.save_goal_state(&key, &state).await?;
                exec(format!(
                    "▶ Goal resumed: {}",
                    state.get("goal").and_then(Value::as_str).unwrap_or("")
                ))
            }
            "clear" | "stop" | "done" => {
                if !has_goal(&loaded) {
                    if let Some(mut state) = loaded {
                        state["status"] = json!("cleared");
                        self.save_goal_state(&key, &state).await?;
                    }
                    return exec("No active goal.".to_owned());
                }
                let mut state = loaded.unwrap();
                state["status"] = json!("cleared");
                self.save_goal_state(&key, &state).await?;
                exec("✓ Goal cleared.".to_owned())
            }
            "add" => {
                if !has_goal(&loaded) {
                    return exec("No active goal. Set one with /goal <text>.".to_owned());
                }
                let text = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .filter(|text| !text.is_empty());
                let Some(text) = text else {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "Usage: /goal add <criterion> (use /goal -- <text> for a goal that starts with 'add')",
                    ));
                };
                let mut state = loaded.unwrap();
                let subgoals = state.get_mut("subgoals").and_then(Value::as_array_mut);
                let length = if let Some(subgoals) = subgoals {
                    subgoals.push(json!(text));
                    subgoals.len()
                } else {
                    state["subgoals"] = json!([text]);
                    1
                };
                self.save_goal_state(&key, &state).await?;
                exec(format!("✓ Added subgoal {length}: {text}"))
            }
            "remove" => {
                if !has_goal(&loaded) {
                    return exec("No active goal. Set one with /goal <text>.".to_owned());
                }
                let target = words.get(1).copied().unwrap_or("");
                let mut state = loaded.unwrap();
                let mut subgoals = state
                    .get("subgoals")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if target.eq_ignore_ascii_case("all") {
                    let count = subgoals.len();
                    state["subgoals"] = json!([]);
                    self.save_goal_state(&key, &state).await?;
                    return exec(if count == 0 {
                        "No subgoals to clear.".to_owned()
                    } else if count == 1 {
                        "✓ Cleared 1 subgoal.".to_owned()
                    } else {
                        format!("✓ Cleared {count} subgoals.")
                    });
                }
                let index = target.parse::<usize>().ok().filter(|index| *index > 0);
                let Some(index) = index else {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "Usage: /goal remove <N|all> (N is the 1-based subgoal number from /goal subgoals; use /goal -- <text> for a goal that starts with 'remove')",
                    ));
                };
                if index > subgoals.len() {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        format!("index out of range (1..{})", subgoals.len()),
                    ));
                }
                let removed = subgoals.remove(index - 1);
                state["subgoals"] = Value::Array(subgoals);
                self.save_goal_state(&key, &state).await?;
                exec(format!(
                    "✓ Removed subgoal {index}: {}",
                    removed.as_str().unwrap_or("")
                ))
            }
            "subgoals" => {
                if !has_goal(&loaded) {
                    return exec("No active goal. Set one with /goal <text>.".to_owned());
                }
                let state = loaded.unwrap();
                let subgoals = state
                    .get("subgoals")
                    .and_then(Value::as_array)
                    .map(|items| {
                        if items.is_empty() {
                            "(no subgoals — use /goal add <criterion> to add criteria)".to_owned()
                        } else {
                            items
                                .iter()
                                .enumerate()
                                .filter_map(|(index, item)| {
                                    item.as_str().map(|text| format!("- {}. {text}", index + 1))
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    })
                    .unwrap_or_else(|| "(no subgoals)".to_owned());
                exec(format!("{}\n{subgoals}", Self::goal_status_line(&state)))
            }
            "wait" => {
                let rest = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                let mut tokens = rest.splitn(2, char::is_whitespace);
                let pid_token = tokens.next().unwrap_or("").trim();
                if pid_token.is_empty() {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "Usage: /goal wait <pid> [reason]",
                    ));
                }
                let Ok(pid) = pid_token.parse::<u32>() else {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "/goal wait: <pid> must be an integer process id.",
                    ));
                };
                let reason = tokens.next().unwrap_or("").trim().to_owned();
                let Some(mut state) = loaded
                    .filter(|value| value.get("status").and_then(Value::as_str) == Some("active"))
                else {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "/goal wait: no active goal to park",
                    ));
                };
                if pid == 0
                    || !hermes_runtime::goal::GoalProbes::pid_alive(
                        &hermes_runtime::goal::SystemProbes,
                        pid,
                    )
                {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "/goal wait: pid is not alive on this host",
                    ));
                }
                state["waiting_on_pid"] = json!(pid);
                state["waiting_reason"] = if reason.is_empty() {
                    Value::Null
                } else {
                    json!(reason)
                };
                state["waiting_since"] = json!(now_secs());
                state["waiting_until"] = json!(0.0);
                state["waiting_on_session"] = Value::Null;
                state["waiting_on_delegations"] = json!(0);
                self.save_goal_state(&key, &state).await?;
                let suffix = if reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({reason})")
                };
                exec(format!(
                    "⏳ Goal parked on pid {pid}{suffix}. Loop pauses until it exits."
                ))
            }
            "unwait" => match loaded {
                Some(mut state) if goal_has_wait(&state) => {
                    clear_goal_wait(&mut state);
                    self.save_goal_state(&key, &state).await?;
                    exec("▶ Wait barrier cleared — goal loop resumes.".to_owned())
                }
                _ => exec("No wait barrier set.".to_owned()),
            },
            "gate" => {
                let rest = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim())
                    .unwrap_or("");
                let (sub, arg) = match rest.split_once(char::is_whitespace) {
                    Some((sub, arg)) => (sub.to_ascii_lowercase(), arg.trim()),
                    None => (rest.to_ascii_lowercase(), ""),
                };
                if sub.is_empty() || sub == "list" {
                    let text = loaded
                        .as_ref()
                        .map(goal_gates_text)
                        .unwrap_or_else(|| "(no active goal)".to_owned());
                    exec(text)
                } else if sub == "add" {
                    if arg.is_empty() {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "Usage: /goal gate [list | add <command> | remove <N> | clear]",
                        ));
                    }
                    let Some(mut state) = loaded.filter(|value| has_goal(&Some(value.clone())))
                    else {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "/goal gate add: no active goal",
                        ));
                    };
                    let gates = state.get_mut("gates").and_then(Value::as_array_mut);
                    let gate = json!({
                        "command": arg,
                        "timeout_seconds": 300,
                        "max_retries": 3,
                        "attempts": 0,
                        "last_exit_code": null,
                        "last_output_tail": "",
                    });
                    if let Some(gates) = gates {
                        gates.push(gate);
                    } else {
                        state["gates"] = json!([gate]);
                    }
                    self.save_goal_state(&key, &state).await?;
                    exec(format!(
                        "⚿ Gate added: $ {arg} (3 retries, 300s timeout). It must pass before the goal can complete."
                    ))
                } else if matches!(sub.as_str(), "remove" | "rm") {
                    let index = arg.parse::<usize>().ok().filter(|index| *index > 0);
                    let Some(mut state) = loaded.filter(|value| has_goal(&Some(value.clone())))
                    else {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "/goal gate remove: no active goal",
                        ));
                    };
                    let mut gates = state
                        .get("gates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let Some(index) = index else {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "Usage: /goal gate [list | add <command> | remove <N> | clear]",
                        ));
                    };
                    if index > gates.len() {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            format!("/goal gate remove: index out of range (1..{})", gates.len()),
                        ));
                    }
                    let removed = gates.remove(index - 1);
                    state["gates"] = Value::Array(gates);
                    self.save_goal_state(&key, &state).await?;
                    exec(format!(
                        "✓ Gate removed: $ {}",
                        removed.get("command").and_then(Value::as_str).unwrap_or("")
                    ))
                } else if sub == "clear" {
                    let Some(mut state) = loaded.filter(|value| has_goal(&Some(value.clone())))
                    else {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "/goal gate clear: no active goal",
                        ));
                    };
                    let count = state
                        .get("gates")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    state["gates"] = json!([]);
                    self.save_goal_state(&key, &state).await?;
                    exec(format!(
                        "✓ Cleared {count} gate{}.",
                        if count == 1 { "" } else { "s" }
                    ))
                } else {
                    Err(RpcError::new(
                        EMPTY_COMMAND,
                        "Usage: /goal gate [list | add <command> | remove <N> | clear]",
                    ))
                }
            }
            other => {
                if other == "--" {
                    let text = trimmed.strip_prefix("--").unwrap_or("").trim();
                    if text.is_empty() {
                        return Err(RpcError::new(EMPTY_COMMAND, "goal text is empty"));
                    }
                    return self.set_goal_state(&key, text, false).await;
                }
                if other == "draft" {
                    let text = trimmed
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim())
                        .unwrap_or("");
                    if text.is_empty() {
                        return Err(RpcError::new(
                            EMPTY_COMMAND,
                            "Usage: /goal draft <objective in plain language>",
                        ));
                    }
                    return self.set_goal_state(&key, text, true).await;
                }
                let text = trimmed;
                if text.is_empty() {
                    return Err(RpcError::new(EMPTY_COMMAND, "goal text is empty"));
                }
                self.set_goal_state(&key, text, false).await
            }
        }
    }

    async fn set_goal_state(
        &self,
        session_key: &str,
        text: &str,
        drafting: bool,
    ) -> Result<Value, RpcError> {
        let max_turns = self.goals_max_turns();
        let previous = self
            .load_goal_state(session_key)
            .await
            .filter(|state| {
                matches!(
                    state.get("status").and_then(Value::as_str),
                    Some("active" | "paused")
                )
            })
            .and_then(|state| state.get("goal").and_then(Value::as_str).map(str::to_owned));
        let (headline, contract) = if drafting {
            let client = self.auxiliary_task_client(session_key, "goal_judge");
            let contract = match client
                .complete(
                    Some(hermes_runtime::goal::DRAFT_CONTRACT_SYSTEM_PROMPT),
                    &hermes_runtime::goal::draft_contract_prompt(text),
                )
                .await
            {
                Ok(raw) => hermes_runtime::goal::parse_drafted_contract(&raw).unwrap_or_default(),
                Err(_) => hermes_runtime::goal::GoalContract::default(),
            };
            (text.to_owned(), contract)
        } else {
            hermes_runtime::goal::parse_contract(text)
        };
        let goal_text = if headline.trim().is_empty() {
            text.to_owned()
        } else {
            headline
        };
        let state = json!({
            "goal": goal_text,
            "status": "active",
            "turns_used": 0,
            "max_turns": max_turns,
            "created_at": now_secs(),
            "last_turn_at": 0.0,
            "subgoals": [],
            "gates": [],
            "contract": if contract.is_empty() { json!({}) } else { contract.to_value() },
        });
        self.save_goal_state(session_key, &state).await?;
        let mut output = format!("⊙ Goal set ({max_turns}-turn budget): {goal_text}");
        if let Some(previous) = previous
            && previous != goal_text
        {
            output.push_str(&format!(
                "\n(replaced the previous goal)\n  was: {previous}"
            ));
        }
        if !contract.is_empty() {
            let label = if drafting {
                "Drafted completion contract:"
            } else {
                "Completion contract:"
            };
            output.push_str(&format!("\n{label}"));
            for line in contract.render_block().lines() {
                output.push_str(&format!("\n  {line}"));
            }
        }
        if drafting {
            if contract.is_empty() {
                output.push_str(
                    "\nCouldn't draft a contract (aux model unavailable) — running as a free-form goal. The per-turn judge still applies.",
                );
            } else {
                output.push_str(
                    "\nTighten any field by re-setting the goal with inline lines (e.g. verify: <command>), then /goal resume. Use /goal show to review.",
                );
            }
        } else {
            let against = if contract.is_empty() {
                ""
            } else {
                " against the contract above"
            };
            output.push_str(&format!(
                "\nAfter each turn, a judge model checks if the goal is done{against}. Hermes keeps working until it is, you pause/clear it, or the budget is exhausted. Use /goal status, /goal show, /goal pause, /goal resume, /goal clear."
            ));
        }
        Ok(json!({"type": "exec", "output": output}))
    }

    async fn session_control_read(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let control = self.control_snapshot_for(&session.id).await;
        Ok(json!({"control": control}))
    }

    async fn session_control(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let action = param_string(params, "action");
        let args = params
            .get("args")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let key = session.id.clone();
        let loaded = self.load_goal_state(&key).await;
        let has_goal = |state: &Option<Value>| {
            state.as_ref().is_some_and(|value| {
                matches!(
                    value.get("status").and_then(Value::as_str),
                    Some("active" | "paused")
                )
            })
        };
        let output: String;
        match action.as_str() {
            "goal.pause" => {
                let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("active" | "paused")
                    )
                }) else {
                    return Err(RpcError::new(EMPTY_COMMAND, "No goal set."));
                };
                state["status"] = json!("paused");
                state["paused_reason"] = json!("user-paused");
                clear_goal_wait(&mut state);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "⏸ Goal paused: {}",
                    state.get("goal").and_then(Value::as_str).unwrap_or("")
                );
            }
            "goal.resume" => {
                let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("active" | "paused")
                    )
                }) else {
                    return Err(RpcError::new(EMPTY_COMMAND, "No goal to resume."));
                };
                state["status"] = json!("active");
                state["paused_reason"] = Value::Null;
                state["turns_used"] = json!(0);
                clear_goal_wait(&mut state);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "▶ Goal resumed: {}",
                    state.get("goal").and_then(Value::as_str).unwrap_or("")
                );
            }
            "goal.clear" => {
                if let Some(mut state) = loaded.filter(|value| {
                    matches!(
                        value.get("status").and_then(Value::as_str),
                        Some("active" | "paused")
                    )
                }) {
                    state["status"] = json!("cleared");
                    self.save_goal_state(&key, &state).await?;
                    output = "✓ Goal cleared.".to_owned();
                } else {
                    output = "No active goal.".to_owned();
                }
            }
            "goal.unwait" => {
                if let Some(mut state) = loaded.filter(goal_has_wait) {
                    clear_goal_wait(&mut state);
                    self.save_goal_state(&key, &state).await?;
                    output = "▶ Wait barrier cleared — goal loop resumes.".to_owned();
                } else {
                    output = "No wait barrier set.".to_owned();
                }
            }
            "goal.wait" => {
                let Some(mut state) = loaded
                    .filter(|value| value.get("status").and_then(Value::as_str) == Some("active"))
                else {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal to park"));
                };
                let pid = args.get("pid").and_then(Value::as_u64).unwrap_or(0);
                if pid == 0 || pid > u32::MAX as u64 {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "pid must be a positive integer",
                    ));
                }
                let pid = pid as u32;
                if !hermes_runtime::goal::GoalProbes::pid_alive(
                    &hermes_runtime::goal::SystemProbes,
                    pid,
                ) {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        "pid is not alive on this host",
                    ));
                }
                let reason = args
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                state["waiting_on_pid"] = json!(pid);
                state["waiting_reason"] = if reason.is_empty() {
                    Value::Null
                } else {
                    json!(reason)
                };
                state["waiting_since"] = json!(now_secs());
                state["waiting_until"] = json!(0.0);
                state["waiting_on_session"] = Value::Null;
                state["waiting_on_delegations"] = json!(0);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "⏳ Goal parked on pid {pid}{}.",
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(" ({reason})")
                    }
                );
            }
            "gate.add" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let Some(command) = args
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                else {
                    return Err(RpcError::new(EMPTY_COMMAND, "gate command is required"));
                };
                let timeout = args
                    .get("timeout_seconds")
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
                    .unwrap_or(300);
                let retries = args
                    .get("max_retries")
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
                    .unwrap_or(3);
                let mut state = loaded.expect("checked");
                let gate = json!({
                    "command": command,
                    "timeout_seconds": timeout,
                    "max_retries": retries,
                    "attempts": 0,
                    "last_exit_code": null,
                    "last_output_tail": "",
                });
                if let Some(gates) = state.get_mut("gates").and_then(Value::as_array_mut) {
                    gates.push(gate);
                } else {
                    state["gates"] = json!([gate]);
                }
                self.save_goal_state(&key, &state).await?;
                output =
                    format!("⚿ Gate added: $ {command} ({retries} retries, {timeout}s timeout).");
            }
            "gate.remove" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let index = args.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut state = loaded.expect("checked");
                let mut gates = state
                    .get("gates")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if index == 0 || index > gates.len() {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        format!("index out of range (1..{})", gates.len()),
                    ));
                }
                let removed = gates.remove(index - 1);
                state["gates"] = Value::Array(gates);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "✓ Gate removed: $ {}",
                    removed.get("command").and_then(Value::as_str).unwrap_or("")
                );
            }
            "gate.clear" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let mut state = loaded.expect("checked");
                let count = state
                    .get("gates")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                state["gates"] = json!([]);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "✓ Cleared {count} gate{}.",
                    if count == 1 { "" } else { "s" }
                );
            }
            "subgoal.add" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let Some(text) = args
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                else {
                    return Err(RpcError::new(EMPTY_COMMAND, "subgoal text is required"));
                };
                let mut state = loaded.unwrap();
                let subgoals = state.get_mut("subgoals").and_then(Value::as_array_mut);
                let length = if let Some(subgoals) = subgoals {
                    subgoals.push(json!(text));
                    subgoals.len()
                } else {
                    state["subgoals"] = json!([text]);
                    1
                };
                self.save_goal_state(&key, &state).await?;
                output = format!("✓ Added subgoal {length}: {text}");
            }
            "subgoal.remove" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let index = args.get("index").and_then(Value::as_i64).ok_or_else(|| {
                    RpcError::new(EMPTY_COMMAND, "subgoal index must be an integer")
                })?;
                if index < 1 {
                    return Err(RpcError::new(EMPTY_COMMAND, "subgoal index must be >= 1"));
                }
                let mut state = loaded.unwrap();
                let mut subgoals = state
                    .get("subgoals")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let index = index as usize;
                if index > subgoals.len() {
                    return Err(RpcError::new(
                        EMPTY_COMMAND,
                        format!("index out of range (1..{})", subgoals.len()),
                    ));
                }
                let removed = subgoals.remove(index - 1);
                state["subgoals"] = Value::Array(subgoals);
                self.save_goal_state(&key, &state).await?;
                output = format!(
                    "✓ Removed subgoal {index}: {}",
                    removed.as_str().unwrap_or("")
                );
            }
            "subgoal.clear" => {
                if !has_goal(&loaded) {
                    return Err(RpcError::new(EMPTY_COMMAND, "no active goal"));
                }
                let mut state = loaded.unwrap();
                let count = state
                    .get("subgoals")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                state["subgoals"] = json!([]);
                self.save_goal_state(&key, &state).await?;
                output = if count == 0 {
                    "No subgoals to clear.".to_owned()
                } else if count == 1 {
                    "✓ Cleared 1 subgoal.".to_owned()
                } else {
                    format!("✓ Cleared {count} subgoals.")
                };
            }
            "loop.pause" | "loop.resume" | "loop.stop" => {
                let verb = match action.as_str() {
                    "loop.pause" => "pause",
                    "loop.resume" => "resume",
                    _ => "stop",
                };
                let mut manager = self.loop_manager_for(&key);
                let mut heartbeat = self.heartbeat_manager_for(&key);
                output =
                    dispatch_loop_command(&mut manager, verb, None, Some(&mut heartbeat)).output;
            }
            "heartbeat.pause" | "heartbeat.resume" | "heartbeat.clear" => {
                let word = match action.as_str() {
                    "heartbeat.pause" => "pause",
                    "heartbeat.resume" => "resume",
                    _ => "stop",
                };
                let mut manager = self.heartbeat_manager_for(&key);
                output = if manager.has_heartbeat() {
                    heartbeat_control_output(&mut manager, word)
                } else {
                    "No active loop.".to_owned()
                };
            }
            other => {
                return Err(RpcError::new(
                    4004,
                    format!("unknown session.control action: {other}"),
                ));
            }
        }
        let control = self.control_snapshot_for(&key).await;
        self.emit(&session.id, "session.control.update", Some(control.clone()));
        Ok(json!({
            "control": control,
            "dispatch": {
                "type": "exec",
                "output": output,
                "notice": null,
                "message": null,
                "display": null,
            }
        }))
    }

    async fn session_interrupt(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        if params
            .get("expected_hosted_task_id")
            .and_then(Value::as_str)
            .is_some_and(|expected| !expected.trim().is_empty())
        {
            return Ok(json!({"status": "not_interrupted", "interrupted": false}));
        }
        let (cancel, platform, was_running, queued_ids, current_admission, current_generation) = {
            let mut state = lock(&session.state);
            state.last_active = now_secs();
            let queued_ids: Vec<String> = state
                .queued
                .iter()
                .map(|queued| queued.admission_id.clone())
                .collect();
            state.queued.clear();
            let was_running = state.running;
            let cancel = if state.running {
                state.cancel.clone()
            } else {
                None
            };
            let current_admission = state.current_admission_id.clone();
            let current_generation = state.current_generation;
            (
                cancel,
                state.source.clone(),
                was_running,
                queued_ids,
                current_admission,
                current_generation,
            )
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if !queued_ids.is_empty() || current_admission.is_some() {
            let root = self.inner.profile_root.clone();
            for id in queued_ids {
                let _ = crate::admissions::cancel_queued(&root, &id);
            }
            if let Some(id) = current_admission {
                let _ = crate::admissions::settle(&root, &id, "interrupted", None, None);
            }
            if let Some(generation) = current_generation {
                let _ = crate::admissions::settle_steers(&root, &session.id, generation, false);
            }
        }
        if was_running {
            let _ = self
                .invoke_plugin_hook(
                    "agent_loop_stopped",
                    json!({
                        "session_key": session.id,
                        "platform": platform,
                        "reason": "user_stop",
                        "invalidation_reason": "session_interrupt",
                    }),
                )
                .await;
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

    async fn session_close(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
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
        let (platform, was_running, queued_ids, current_admission, current_generation) = {
            let mut state = lock(&session.state);
            let was_running = state.running;
            if let Some(cancel) = state.cancel.take() {
                cancel.cancel();
            }
            let queued_ids: Vec<String> = state
                .queued
                .iter()
                .map(|queued| queued.admission_id.clone())
                .collect();
            state.queued.clear();
            state.subscribers.clear();
            state.inflight_user = None;
            state.inflight_assistant.clear();
            let current_admission = state.current_admission_id.take();
            let current_generation = state.current_generation;
            (
                state.source.clone(),
                was_running,
                queued_ids,
                current_admission,
                current_generation,
            )
        };
        if !queued_ids.is_empty() || current_admission.is_some() {
            let root = self.inner.profile_root.clone();
            for id in queued_ids {
                let _ = crate::admissions::cancel_queued(&root, &id);
            }
            if let Some(id) = current_admission {
                let _ = crate::admissions::settle(&root, &id, "interrupted", None, None);
            }
            if let Some(generation) = current_generation {
                let _ = crate::admissions::settle_steers(&root, &session.id, generation, false);
            }
        }
        self.inner.replay.forget_session(&session.id);
        let results = self
            .invoke_plugin_hook(
                "on_session_finalize",
                json!({
                    "session_id": session.id,
                    "platform": platform,
                    "reason": "session_close",
                }),
            )
            .await;
        if was_running {
            let _ = self
                .invoke_plugin_hook(
                    "on_session_end",
                    json!({
                        "session_id": session.id,
                        "completed": false,
                        "failed": true,
                        "interrupted": true,
                        "turn_exit_reason": "session_closed",
                        "platform": platform,
                    }),
                )
                .await;
        }
        let mut messages = Vec::new();
        for result in results {
            let text = match &result {
                Value::String(text) => Some(text.as_str()),
                Value::Object(object) => object.get("message").and_then(Value::as_str),
                _ => None,
            };
            if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
                messages.push(Value::String(text.to_owned()));
            }
        }
        Ok(json!({ "closed": true, "messages": messages }))
    }

    async fn session_compress(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let focus_topic = params
            .get("focus_topic")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let (cwd, source, transcript) = {
            let mut state = lock(&session.state);
            if state.running {
                return Err(RpcError::new(SESSION_BUSY, "session busy"));
            }
            state.running = true;
            state.last_active = now_secs();
            (
                state.cwd.clone(),
                state.source.clone(),
                state.messages.clone(),
            )
        };
        let session_id: SessionId = session
            .id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let request = crate::backend::CompressRunRequest {
            session_id,
            cwd,
            source,
            transcript,
            focus_topic,
        };
        let result = self.inner.runner.compress(request).await;
        let (messages_after, info) = {
            let mut state = lock(&session.state);
            state.running = false;
            state.turn_started_at = None;
            state.cancel = None;
            state.steer = None;
            state.last_active = now_secs();
            if let Ok(outcome) = &result
                && let Some(messages) = &outcome.messages
            {
                state.messages = messages.clone();
            }
            let info = self.session_info(&session.id, &state);
            (state.messages.clone(), info)
        };
        let outcome = result.map_err(|error| {
            let code = if error == hermes_runtime::manual_compress::AGGRESSIVE_UNSUPPORTED {
                4002
            } else {
                5005
            };
            RpcError::new(code, error)
        })?;
        if self.live_session(&session.id).is_some() {
            self.emit(&session.id, "session.info", Some(info.clone()));
        }
        let projected = project_messages(outcome.messages.as_deref().unwrap_or(&messages_after));
        let mut payload = json!({
            "status": outcome.status,
            "removed": outcome.removed,
            "before_messages": outcome.before_messages,
            "after_messages": outcome.after_messages,
            "before_tokens": outcome.before_tokens,
            "after_tokens": outcome.after_tokens,
            "summary": outcome.summary,
            "usage": {},
            "compressed": outcome.compressed,
            "info": info,
            "messages": projected,
        });
        if let Some(message) = outcome.message {
            payload["message"] = json!(message);
        }
        if let Some(lines) = outcome.preview_lines {
            payload["preview_lines"] = json!(lines);
        }
        Ok(payload)
    }

    async fn verification_status(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let mut session_id = param_string(params, "session_id");
        if session_id.is_empty() {
            session_id = param_string(params, "session_key");
        }
        let explicit_cwd = param_string(params, "cwd");
        let cwd = if !explicit_cwd.is_empty() {
            PathBuf::from(explicit_cwd)
        } else if !session_id.is_empty() {
            if let Some(live) = self.live_session(&session_id) {
                PathBuf::from(lock(&live.state).cwd.clone())
            } else {
                let root = self.inner.profile_root.clone();
                let target = session_id.clone();
                let resolved =
                    tokio::task::spawn_blocking(move || lookup_session_target(&root, &target))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .and_then(|lookup| match lookup {
                            SessionTargetLookup::Resolved(id) => Some(id),
                            _ => None,
                        });
                match resolved {
                    Some(id) => match id.parse::<SessionId>() {
                        Ok(parsed) => hermes_sqlite::session_export_metadata(
                            self.inner.profile_root.clone(),
                            parsed,
                        )
                        .await
                        .ok()
                        .flatten()
                        .and_then(|metadata| metadata.cwd)
                        .filter(|cwd| !cwd.trim().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from(default_cwd())),
                        Err(_) => PathBuf::from(default_cwd()),
                    },
                    None => PathBuf::from(default_cwd()),
                }
            }
        } else {
            PathBuf::from(default_cwd())
        };
        crate::workspace::verification_status(
            &self.inner.profile_root,
            if session_id.is_empty() {
                "default"
            } else {
                &session_id
            },
            &cwd,
        )
    }

    fn prompt_side_agent(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
        kind: &str,
    ) -> Result<(Value, Option<BoxFuture<'static, ()>>), RpcError> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::new(4012, "text required"))?;
        let session = self.resolve_live(params)?;
        self.subscribe(peer, &session.id);
        let (task, system_prompt, user_prompt, event, extra) = if kind == "btw" {
            let snapshot = lock(&session.state).messages.clone();
            (
                SIDE_QUESTION_TASK,
                Some(ONESHOT_INSTRUCTIONS.to_owned()),
                side_question_user_prompt(&snapshot, &text),
                "btw.complete",
                json!({ "question": text }),
            )
        } else {
            (
                BACKGROUND_TASK,
                None,
                text,
                "background.complete",
                json!({}),
            )
        };
        let task_id = side_task_id(kind);
        let parent = session.id.clone();
        let event = event.to_owned();
        let task_id_for_action = task_id.clone();
        let server = self.clone();
        let action: BoxFuture<'static, ()> = Box::pin(async move {
            let runner: Arc<dyn SideAgentRunner> =
                lock(&server.inner.side_agent).clone().unwrap_or_else(|| {
                    Arc::new(AuxiliarySideAgent::new(server.inner.profile_root.clone()))
                });
            let answer = match runner
                .run(task, &parent, system_prompt.as_deref(), &user_prompt)
                .await
            {
                Ok(text) => text,
                Err(error) => format!("error: {error}"),
            };
            let mut payload = Map::new();
            payload.insert("task_id".to_owned(), json!(task_id_for_action));
            payload.insert("text".to_owned(), json!(answer));
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    payload.insert(key.clone(), value.clone());
                }
            }
            server.emit(&parent, &event, Some(Value::Object(payload)));
        });
        Ok((json!({ "task_id": task_id }), Some(action)))
    }

    fn preview_restart(
        &self,
        params: &Map<String, Value>,
        peer: Option<&Peer>,
    ) -> Result<(Value, Option<BoxFuture<'static, ()>>), RpcError> {
        let session = self.resolve_live(params)?;
        let url = param_string(params, "url");
        if url.is_empty() {
            return Err(RpcError::new(4012, "url required"));
        }
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let context = params
            .get("context")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let snapshot = lock(&session.state).messages.clone();
        let history = crate::side_agent::render_history_for_side_question(&snapshot);
        let has_history = !snapshot.is_empty();
        let task_id = side_task_id("preview");
        let parent = session.id.clone();
        self.subscribe(peer, &parent);
        let mut lines: Vec<String> = vec![
            "The desktop preview pane cannot load a local server URL.".to_owned(),
            format!("Preview URL: {}", url.trim()),
            format!(
                "Current working directory: {}",
                if cwd.is_empty() { "(unknown)" } else { &cwd }
            ),
        ];
        if !context.is_empty() {
            lines.push(format!("Preview console:\n{context}"));
        }
        if has_history {
            lines.push(
                "The conversation history above is from the user's main session — including the commands you (the assistant) previously ran to start servers, edit files, or check ports. Use it to figure out exactly which server should be running at this Preview URL. The user did not start a brand new task; recover what they had working."
                    .to_owned(),
            );
        }
        for rule in [
            "Restart exactly the app intended for the Preview URL, not Hermes Desktop itself.",
            "The Preview URL and port are the target. Preserve that target unless you conclude it is impossible.",
            "If the prior conversation shows a specific command that bound this URL/port, prefer re-running THAT exact command (in the same cwd) over guessing a new one.",
            "First inspect what process, if any, owns the Preview URL port. If a stale server exists, inspect its cwd and prefer that cwd over the Hermes/Desktop process cwd.",
            "The Current working directory is only a hint. Do not assume it is the preview app root when the port owner or files indicate another root.",
            "If the console shows a module-script MIME error for src/main.tsx or similar, a static server is serving source files. Do not restart python -m http.server or any dumb static server for that app.",
            "For module-script MIME failures, inspect package.json/vite config in the candidate app root and start the real dev server/bundler (for example npm/pnpm/yarn dev) so module transforms happen.",
            "Before declaring success, verify the Preview URL responds with the intended app, not Hermes Desktop. If it serves Hermes/Desktop UI or another unrelated app, stop that process and report failure.",
            "Do not modify files. Do not ask the user unless blocked.",
            "Prefer existing project scripts or commands when they are clear.",
            "If a stale process owns the needed port, handle it safely.",
            "Start long-running servers detached/in the background, then return immediately.",
            "Do not run a foreground dev server command that blocks this background task.",
            "Keep the final response short: what command/server was started, or why it could not be restarted.",
        ] {
            lines.push(rule.to_owned());
        }
        if has_history {
            lines.push(format!(
                "Conversation transcript (snapshot):\n-----\n{history}\n-----"
            ));
        }
        let user_prompt = lines.join("\n");
        let server = self.clone();
        let parent_for_action = parent.clone();
        let task_for_action = task_id.clone();
        let action: BoxFuture<'static, ()> = Box::pin(async move {
            server.emit(
                &parent_for_action,
                "preview.restart.progress",
                Some(json!({
                    "task_id": task_for_action,
                    "level": "info",
                    "text": if has_history {
                        format!(
                            "Starting hidden restart agent (with {} parent-session messages of context)",
                            snapshot.len()
                        )
                    } else {
                        "Starting hidden restart agent".to_owned()
                    },
                })),
            );
            let runner: Arc<dyn SideAgentRunner> =
                lock(&server.inner.side_agent).clone().unwrap_or_else(|| {
                    Arc::new(AuxiliarySideAgent::new(server.inner.profile_root.clone()))
                });
            let answer = match runner
                .run("preview_restart", &parent_for_action, None, &user_prompt)
                .await
            {
                Ok(text) => text,
                Err(error) => format!("error: {error}"),
            };
            server.emit(
                &parent_for_action,
                "preview.restart.complete",
                Some(json!({"task_id": task_for_action, "text": answer})),
            );
        });
        Ok((json!({"task_id": task_id}), Some(action)))
    }

    pub(crate) async fn ensure_live_producer_session(
        &self,
        id: &str,
        source: &str,
        title: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<Arc<LiveSession>, RpcError> {
        if let Some(session) = self.live_session(id) {
            return Ok(session);
        }
        let parsed: SessionId = id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let root = self.inner.profile_root.clone();
        let exists = {
            let root = root.clone();
            let id = parsed.as_str().to_owned();
            tokio::task::spawn_blocking(move || hermes_sqlite::session_metadata_exists(&root, &id))
                .await
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
                .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?
        };
        if !exists {
            hermes_sqlite::seed_session(
                root.clone(),
                hermes_sqlite::SeedSession {
                    id: parsed.clone(),
                    source: source.to_owned(),
                    cwd: cwd.map(str::to_owned),
                    title: title.map(str::to_owned),
                    model: None,
                    provider: None,
                    parent_session_id: None,
                    system_prompt: None,
                    messages: Vec::new(),
                    origin_json: None,
                    profile_name: None,
                },
            )
            .await
            .map_err(|error| RpcError::new(SESSION_OPERATION_FAILED, error.to_string()))?;
        }
        let mut params = Map::new();
        params.insert("session_id".to_owned(), json!(id));
        let _ = self.session_resume(&params, None).await?;
        self.live_session(id).ok_or_else(|| {
            RpcError::new(
                SESSION_OPERATION_FAILED,
                "could not attach producer session",
            )
        })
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
        let deleted = tokio::task::spawn_blocking(move || {
            hermes_tools::setup_beat::delete_chat(&root, &delete_id, || {
                hermes_sqlite::delete_session_records(&root, &delete_id)
                    .map(|()| true)
                    .map_err(|error| error.to_string())
            })
        })
        .await
        .map_err(|error| RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}")))?
        .map_err(|error| RpcError::new(SESSION_DELETE_FAILED, format!("delete failed: {error}")))?;
        if !deleted {
            return Err(RpcError::new(SESSION_NOT_FOUND, "session not found"));
        }
        self.inner.replay.forget_session(&resolved);
        if resolved != target {
            self.inner.replay.forget_session(&target);
        }
        let profile = if self
            .inner
            .profile_root
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some("profiles")
        {
            self.inner
                .profile_root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("default")
                .to_owned()
        } else {
            "default".to_owned()
        };
        let _ = self
            .invoke_plugin_hook(
                "on_session_delete",
                json!({
                    "session_id": resolved,
                    "reason": "delete",
                    "profile": profile,
                }),
            )
            .await;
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
                origin_json: None,
                profile_name: None,
            },
        )
        .await
        .map_err(|error| {
            RpcError::new(SESSION_OPERATION_FAILED, format!("branch failed: {error}"))
        })?;
        let now = now_secs();
        let show_reasoning = self.default_show_reasoning();
        let session = Arc::new(LiveSession {
            id,
            state: Mutex::new(LiveState {
                cwd,
                source,
                title: final_title.or(title),
                created_at: now,
                last_active: now,
                running: false,
                finalizing: false,
                turn_started_at: None,
                cancel: None,
                steer: None,
                model,
                provider,
                reasoning_effort,
                show_reasoning,
                parent_session_id: Some(parent_key),
                close_on_disconnect: false,
                messages: history,
                queued: VecDeque::new(),
                subscribers: HashSet::new(),
                inflight_user: None,
                inflight_assistant: String::new(),
                attached_images: Vec::new(),
                cols: 80,
                subscriptions: HashMap::new(),
                next_subscription: 0,
                current_admission_id: None,
                current_generation: None,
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
                let (value, show) = if !session_id.is_empty() {
                    let session = self.resolve_live(params)?;
                    let state = lock(&session.state);
                    (state.reasoning_effort.clone(), state.show_reasoning)
                } else {
                    (String::new(), self.default_show_reasoning())
                };
                Ok(json!({
                    "key": "reasoning",
                    "value": value,
                    "display": if show { "show" } else { "hide" },
                    "reasoning_full": self.profile_reasoning_display().reasoning_full,
                }))
            }
            "show_reasoning" => {
                let session_id = param_string(params, "session_id");
                let show = if !session_id.is_empty() {
                    let session = self.resolve_live(params)?;
                    lock(&session.state).show_reasoning
                } else {
                    self.default_show_reasoning()
                };
                Ok(json!({"key": "show_reasoning", "value": show}))
            }
            "busy" => Ok(json!({
                "key": "busy",
                "value": self.busy_input_mode().await,
            })),
            "skin" => {
                let raw = self.profile_display_config_value("skin").await;
                let value = raw
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("default")
                    .to_owned();
                Ok(json!({"key": "skin", "value": value}))
            }
            "theme" => {
                let raw = self.profile_display_config_value("tui_theme").await;
                let configured = raw
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_ascii_lowercase())
                    .is_some_and(|value| matches!(value.as_str(), "auto" | "light" | "dark"));
                let value = raw
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_ascii_lowercase())
                    .filter(|value| matches!(value.as_str(), "auto" | "light" | "dark"))
                    .unwrap_or_else(|| "auto".to_owned());
                Ok(json!({
                    "key": "theme",
                    "value": value,
                    "configured": configured,
                }))
            }
            "auto_resume_recent" => {
                let value = self
                    .profile_display_config_value("tui_auto_resume_recent")
                    .await
                    .is_some_and(|value| truthy(&value));
                Ok(json!({
                    "key": "auto_resume_recent",
                    "value": value,
                }))
            }
            "indicator" => {
                let value = self
                    .profile_display_config_value("tui_status_indicator")
                    .await
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .map(|value| value.trim().to_ascii_lowercase())
                    .filter(|value| {
                        matches!(value.as_str(), "ascii" | "emoji" | "kaomoji" | "unicode")
                    })
                    .unwrap_or_else(|| "kaomoji".to_owned());
                Ok(json!({"key": "indicator", "value": value}))
            }
            "battery" => {
                let enabled = self
                    .profile_display_config_value("battery")
                    .await
                    .is_some_and(|value| truthy(&value));
                Ok(json!({
                    "key": "battery",
                    "value": if enabled { "on" } else { "off" },
                }))
            }
            "personality" => {
                let value = self
                    .profile_display_config_value("personality")
                    .await
                    .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
                    .filter(|value| {
                        !value.is_empty()
                            && !matches!(
                                value.to_ascii_lowercase().as_str(),
                                "none" | "neutral" | "default"
                            )
                    })
                    .unwrap_or_else(|| "none".to_owned());
                Ok(json!({"key": "personality", "value": value}))
            }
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
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "reasoning value required"))?;
                let word = raw.to_ascii_lowercase();
                let display_toggle = match word.as_str() {
                    "show" | "on" => Some((true, "show", "show_reasoning", true)),
                    "hide" | "off" => Some((true, "hide", "show_reasoning", false)),
                    "full" | "all" => Some((false, "full", "reasoning_full", true)),
                    "clamp" | "collapse" | "short" => {
                        Some((false, "clamp", "reasoning_full", false))
                    }
                    _ => None,
                };
                if let Some((updates_session, reported, config_key, flag)) = display_toggle {
                    if updates_session && !session_id.is_empty() {
                        let session = self.resolve_live(params)?;
                        {
                            let mut state = lock(&session.state);
                            state.show_reasoning = flag;
                            state.last_active = now_secs();
                        }
                        let info = {
                            let state = lock(&session.state);
                            self.session_info(&session.id, &state)
                        };
                        self.emit(&session.id, "session.info", Some(info));
                    }
                    let root = self.inner.profile_root.clone();
                    let value = if flag { "true" } else { "false" }.to_owned();
                    tokio::task::spawn_blocking(move || {
                        hermes_config::profile_config::set_config_value(
                            &root, "display", config_key, &value,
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
                    let mut result = json!({
                        "key": "reasoning",
                        "value": reported,
                    });
                    if !session_id.is_empty() {
                        result["scope"] = json!("session");
                    }
                    if updates_session && !session_id.is_empty() {
                        result["display"] = json!(reported);
                    }
                    return Ok(result);
                }
                if session_id.is_empty() {
                    return Err(RpcError::new(
                        SESSION_NOT_LIVE,
                        "config.set reasoning requires a live session",
                    ));
                }
                let session = self.resolve_live(params)?;
                let value = self.apply_reasoning_change(&session, raw).await?;
                Ok(json!({
                    "key": "reasoning",
                    "value": value,
                    "scope": "session",
                }))
            }
            "show_reasoning" => {
                let session_id = param_string(params, "session_id");
                if session_id.is_empty() {
                    return Err(RpcError::new(
                        SESSION_NOT_LIVE,
                        "config.set show_reasoning requires a live session",
                    ));
                }
                let session = self.resolve_live(params)?;
                let flag = match &value {
                    Value::Bool(flag) => *flag,
                    Value::String(text) => !matches!(
                        text.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "no" | "off" | ""
                    ),
                    _ => {
                        return Err(RpcError::new(
                            TEXT_REQUIRED,
                            "show_reasoning value required",
                        ));
                    }
                };
                {
                    let mut state = lock(&session.state);
                    state.show_reasoning = flag;
                    state.last_active = now_secs();
                }
                let info = {
                    let state = lock(&session.state);
                    self.session_info(&session.id, &state)
                };
                self.emit(&session.id, "session.info", Some(info));
                let root = self.inner.profile_root.clone();
                let value = if flag { "true" } else { "false" }.to_owned();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root,
                        "display",
                        "show_reasoning",
                        &value,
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
                Ok(json!({
                    "key": "show_reasoning",
                    "value": flag,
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
            "skin" => {
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .filter(|raw| !raw.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "skin value required"))?
                    .to_owned();
                let root = self.inner.profile_root.clone();
                let selected = raw.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root, "display", "skin", &selected,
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
                let skin = crate::skin::resolve_skin(&self.inner.profile_root);
                let _ = self.broadcast_global_event("skin.changed", skin);
                Ok(json!({"key": "skin", "value": raw, "scope": "global"}))
            }
            "theme" => {
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if !matches!(raw.as_str(), "auto" | "light" | "dark") {
                    return Err(RpcError::new(
                        TEXT_REQUIRED,
                        format!(
                            "unknown theme value: {} (use auto|light|dark)",
                            value.as_str().unwrap_or_default()
                        ),
                    ));
                }
                let root = self.inner.profile_root.clone();
                let mode = raw.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root,
                        "display",
                        "tui_theme",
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
                Ok(json!({"key": "theme", "value": raw, "scope": "global"}))
            }
            "indicator" => {
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if !matches!(raw.as_str(), "ascii" | "emoji" | "kaomoji" | "unicode") {
                    return Err(RpcError::new(
                        TEXT_REQUIRED,
                        format!(
                            "unknown indicator: {:?}; pick one of ascii|emoji|kaomoji|unicode",
                            value.as_str().unwrap_or_default()
                        ),
                    ));
                }
                let root = self.inner.profile_root.clone();
                let mode = raw.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root,
                        "display",
                        "tui_status_indicator",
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
                Ok(json!({"key": "indicator", "value": raw, "scope": "global"}))
            }
            "battery" => {
                let raw = value
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let enabled = match raw.as_str() {
                    "on" | "true" | "yes" | "1" => true,
                    "off" | "false" | "no" | "0" => false,
                    _ => {
                        return Err(RpcError::new(
                            TEXT_REQUIRED,
                            format!(
                                "unknown battery value: {}",
                                value.as_str().unwrap_or_default()
                            ),
                        ));
                    }
                };
                let root = self.inner.profile_root.clone();
                let stored = if enabled { "true" } else { "false" }.to_owned();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root, "display", "battery", &stored,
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
                Ok(json!({
                    "key": "battery",
                    "value": if enabled { "on" } else { "off" },
                    "scope": "global",
                }))
            }
            "personality" => {
                let raw = value.as_str().map(str::trim).unwrap_or_default();
                if raw.is_empty() {
                    return Err(RpcError::new(TEXT_REQUIRED, "personality name required"));
                }
                let normalized = if matches!(
                    raw.to_ascii_lowercase().as_str(),
                    "none" | "neutral" | "default"
                ) {
                    String::new()
                } else {
                    raw.to_ascii_lowercase()
                };
                let root = self.inner.profile_root.clone();
                let stored = normalized.clone();
                tokio::task::spawn_blocking(move || {
                    hermes_config::profile_config::set_config_value(
                        &root,
                        "display",
                        "personality",
                        &stored,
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
                let reported = if normalized.is_empty() {
                    "none"
                } else {
                    normalized.as_str()
                };
                Ok(json!({
                    "key": "personality",
                    "value": reported,
                    "scope": "global",
                    "history_reset": false,
                }))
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
            "rename" => {
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "title is required"))?
                    .to_owned();
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                scoped.insert("title".to_owned(), json!(title));
                let result = self.session_title(&scoped).await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "rename",
                    "revision": null,
                    "title": result.get("title").cloned().unwrap_or(Value::Null),
                }))
            }
            "archive" => {
                let archived = payload
                    .get("archived")
                    .map(truthy)
                    .ok_or_else(|| RpcError::new(TEXT_REQUIRED, "archived is required"))?;
                let mut scoped = Map::new();
                scoped.insert("session_id".to_owned(), json!(session.id));
                scoped.insert("archived".to_owned(), json!(archived));
                let result = self.session_archive(&scoped).await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "archive",
                    "revision": null,
                    "archived": result.get("archived").cloned().unwrap_or(json!(archived)),
                }))
            }
            "workspace" => {
                let cwd = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|cwd| !cwd.is_empty())
                    .ok_or_else(|| RpcError::new(CWD_REQUIRED, "cwd is required"))?
                    .to_owned();
                let mut scoped = Map::new();
                scoped.insert("session_key".to_owned(), json!(session.id));
                scoped.insert("cwd".to_owned(), json!(cwd));
                let result = self.session_workspace_move(&scoped).await?;
                Ok(json!({
                    "session_id": session.id,
                    "operation": "workspace",
                    "revision": null,
                    "cwd": result.get("cwd").cloned().unwrap_or(Value::Null),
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

    fn profile_reasoning_display(&self) -> hermes_config::display::ReasoningDisplayConfig {
        hermes_config::profile_config::read_config(&self.inner.profile_root)
            .ok()
            .and_then(|raw| hermes_config::model::ModelConfig::parse(&raw).ok())
            .map(|config| config.display)
            .unwrap_or_default()
    }

    fn default_show_reasoning(&self) -> bool {
        self.profile_reasoning_display()
            .show_for_platform(Some("tui"))
    }

    pub(crate) async fn busy_input_mode(&self) -> String {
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

    async fn profile_display_config_value(&self, key: &str) -> Option<Value> {
        let root = self.inner.profile_root.clone();
        let path = format!("display.{key}");
        tokio::task::spawn_blocking(move || {
            let raw = hermes_config::profile_config::read_config(&root).ok()?;
            let merged = hermes_config::document::merged_config(&raw).ok()?;
            hermes_config::document::get_path(&merged, &path)
                .ok()
                .flatten()
                .cloned()
        })
        .await
        .ok()
        .flatten()
    }

    fn next_queued_turn(
        &self,
        session: &Arc<LiveSession>,
    ) -> Option<(TurnRunRequest, CancellationToken)> {
        let root = self.inner.profile_root.clone();
        let epoch = self.inner.authority_epoch as i64;
        let instance = self.inner.instance_id.clone();
        let (text, peer_id, cwd, source, title, model, provider, reasoning_effort, cancel, steer) = {
            let mut state = lock(&session.state);
            if state.running || state.cancel.is_some() || state.finalizing {
                return None;
            }
            loop {
                let queued = state.queued.pop_front()?;
                let generation =
                    crate::admissions::next_generation(&root, &session.id).unwrap_or(1);
                let started = crate::admissions::start_queued(
                    &root,
                    &queued.admission_id,
                    generation,
                    epoch,
                    &instance,
                );
                if matches!(started, Ok(None)) {
                    continue;
                }
                let cancel = CancellationToken::new();
                let steer = SteerQueue::default();
                state.running = true;
                state.turn_started_at = Some(now_secs());
                state.last_active = now_secs();
                state.cancel = Some(cancel.clone());
                state.steer = Some(steer.clone());
                state.inflight_user = Some(queued.text.clone());
                state.inflight_assistant.clear();
                state.current_admission_id = Some(queued.admission_id.clone());
                state.current_generation = Some(generation);
                break (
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
                );
            }
        };
        let session_id = session.id.parse::<SessionId>().ok()?;
        let prompts = self.prompt_client_for(&session.id, peer_id);
        let onboarding_card_waiting =
            self.inner.requests.pending_kind(&session.id).as_deref() == Some("setup_beat");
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
                service_tier: None,
                attachments: Vec::new(),
                mcp_servers: Vec::new(),
                edit_approval: None,
                onboarding_card_waiting,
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

    fn subagent_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session = self.resolve_live(params)?;
        let registry = self.subagent_registry();
        let mut entries = registry
            .as_ref()
            .map(|registry| registry.list_snapshot(&session.id))
            .unwrap_or_default();
        let live_ids: HashSet<String> = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .get("subagent_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        if let Ok(persisted) = hermes_sqlite::list_subagent_statuses(&self.inner.profile_root) {
            for record in persisted {
                if record.parent_session_id.as_deref() != Some(session.id.as_str())
                    || live_ids.contains(&record.subagent_id)
                {
                    continue;
                }
                entries.push(json!({
                    "subagent_id": record.subagent_id,
                    "parent_id": Value::Null,
                    "goal": record.goal,
                    "delegation_id": record.delegation_id,
                    "model": record.model,
                    "started_at": record.started_at,
                    "completed_at": record.completed_at,
                    "status": record.status,
                    "accepting_steer": false,
                    "live_transcript": record.live_transcript,
                    "child_session_id": record.child_session_id,
                    "finished": record.completed_at.is_some(),
                }));
            }
        }
        Ok(json!({"subagents": entries, "delegations": []}))
    }

    fn subagent_roster(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let sessions: Vec<Value> = self
            .subagent_registry()
            .map(|registry| {
                registry
                    .roster_counts()
                    .into_iter()
                    .map(|(session_id, count)| {
                        json!({
                            "session_id": session_id,
                            "subagents": count,
                            "background": 0,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({"sessions": sessions}))
    }

    fn subagent_tail(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let subagent_id = param_string(params, "subagent_id");
        if subagent_id.is_empty() {
            return Err(RpcError::new(4000, "subagent_id required"));
        }
        let session = self.resolve_live(params)?;
        let max_bytes = params
            .get("max_bytes")
            .and_then(Value::as_u64)
            .map(|value| value.clamp(1, 65_536) as usize)
            .unwrap_or(16_384);
        let mut result = self
            .subagent_registry()
            .map(|registry| registry.tail(Some(&session.id), &subagent_id, max_bytes))
            .unwrap_or_else(|| {
                json!({
                    "subagent_id": subagent_id,
                    "available": false,
                    "text": "",
                    "truncated": false,
                })
            });
        if result.get("available") != Some(&json!(true))
            && let Ok(persisted) = hermes_sqlite::list_subagent_statuses(&self.inner.profile_root)
            && let Some(record) = persisted.into_iter().find(|record| {
                record.subagent_id == subagent_id
                    && record.parent_session_id.as_deref() == Some(session.id.as_str())
            })
        {
            if let Some(path) = record.live_transcript.as_deref()
                && let Some((text, truncated)) =
                    hermes_runtime::subagent::read_tail_path(Path::new(path), max_bytes)
            {
                result = json!({
                    "subagent_id": subagent_id,
                    "available": true,
                    "text": text,
                    "truncated": truncated,
                });
            } else if let Some(text) = record.transcript_tail {
                result = json!({
                    "subagent_id": subagent_id,
                    "available": true,
                    "text": text,
                    "truncated": false,
                });
            }
        }
        Ok(result)
    }

    fn subagent_steer(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let subagent_id = param_string(params, "subagent_id");
        if subagent_id.is_empty() {
            return Err(RpcError::new(4000, "subagent_id required"));
        }
        let text = param_string(params, "text");
        if text.is_empty() {
            return Err(RpcError::new(TEXT_REQUIRED, "text is required"));
        }
        let session = self.resolve_live(params)?;
        let queued = self.subagent_registry().is_some_and(|registry| {
            registry
                .steer(Some(&session.id), &subagent_id, &text)
                .is_ok()
        });
        Ok(json!({
            "status": if queued { "queued" } else { "rejected" },
            "subagent_id": subagent_id,
            "text": text,
        }))
    }

    fn subagent_interrupt(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let subagent_id = param_string(params, "subagent_id");
        if subagent_id.is_empty() {
            return Err(RpcError::new(4000, "subagent_id required"));
        }
        let session = self.resolve_live(params)?;
        let found = self
            .subagent_registry()
            .is_some_and(|registry| registry.stop(Some(&session.id), &subagent_id).is_ok());
        Ok(json!({
            "found": found,
            "subagent_id": subagent_id,
        }))
    }

    fn subagent_continue(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let subagent_id = param_string(params, "subagent_id");
        if subagent_id.is_empty() {
            return Err(RpcError::new(4000, "subagent_id required"));
        }
        let message = param_string(params, "message");
        if message.is_empty() {
            return Err(RpcError::new(TEXT_REQUIRED, "message is required"));
        }
        let session = self.resolve_live(params)?;
        let registry = self.subagent_registry().ok_or_else(|| {
            RpcError::new(4000, "background subagents are not enabled in this session")
        })?;
        registry
            .continue_subagent(
                Some(&session.id),
                &subagent_id,
                &message,
                hermes_runtime::subagent::BackgroundDispatchOptions::default(),
            )
            .map_err(|message| RpcError::new(4000, message))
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

    pub(crate) async fn prompt_submit(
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
        let notices = self.drain_turn_notifications(&session.id);
        let text = if notices.is_empty() {
            text
        } else {
            format!("{}\n\n{text}", notices.join("\n\n"))
        };
        let root = self.inner.profile_root.clone();
        let epoch = self.inner.authority_epoch as i64;
        let instance = self.inner.instance_id.clone();
        let profile = {
            let requested = param_string(params, "profile");
            if requested.is_empty() {
                crate::admissions::profile_name(&root)
            } else {
                requested
            }
        };
        let caller_request_id = {
            let submission_id = param_string(params, "submission_id");
            if !submission_id.is_empty() {
                submission_id
            } else {
                param_string(params, "input_id")
            }
        };
        let caller_supplied = !caller_request_id.is_empty();
        let request_id = if caller_supplied {
            caller_request_id.clone()
        } else {
            uuid::Uuid::new_v4().simple().to_string()
        };
        let admission_id = request_id.clone();
        if caller_supplied
            && let Some(existing) =
                crate::admissions::admission_by_request(&root, &session.id, &request_id)?
        {
            if existing.payload != crate::admissions::payload_for_text(&text) {
                return Err(crate::protocol::refusal("admission_conflict"));
            }
            let status = if existing.status == "queued" {
                "queued"
            } else {
                "streaming"
            };
            return Ok((
                prompt_status_response(status, caller_supplied, &existing.admission_id),
                None,
            ));
        }
        let busy_mode = self.busy_input_mode().await;
        let cancel = CancellationToken::new();
        let generation = crate::admissions::next_generation(&root, &session.id)?;
        let (cwd, source, title, model, provider, reasoning_effort, steer, admission_id) = {
            let mut state = lock(&session.state);
            if state.running {
                if param_flag(params, "queued") || busy_mode == "queue" {
                    if state.queued.len() >= 16 {
                        return Err(RpcError::new(SESSION_BUSY, "session busy"));
                    }
                    let (row, _) = crate::admissions::admit_submission(
                        &root,
                        epoch,
                        &instance,
                        &session.id,
                        &profile,
                        &request_id,
                        &admission_id,
                        &text,
                        "queued",
                        None,
                    )?;
                    let id = row.admission_id.clone();
                    state.queued.push_back(QueuedPrompt {
                        text,
                        peer_id: peer.map(|peer| peer.id),
                        admission_id: id.clone(),
                    });
                    return Ok((prompt_status_response("queued", caller_supplied, &id), None));
                }
                if busy_mode == "steer"
                    && let Some(steer) = &state.steer
                    && steer.push(&text)
                {
                    let current_generation = state.current_generation;
                    let (row, _) = crate::admissions::admit_terminal(
                        &root,
                        epoch,
                        &instance,
                        &session.id,
                        &profile,
                        &request_id,
                        &admission_id,
                        &text,
                        "steered",
                        current_generation,
                    )?;
                    return Ok((
                        prompt_status_response("steered", caller_supplied, &row.admission_id),
                        None,
                    ));
                }
                return Err(RpcError::new(SESSION_BUSY, "session busy"));
            }
            let (row, _) = crate::admissions::admit_submission(
                &root,
                epoch,
                &instance,
                &session.id,
                &profile,
                &request_id,
                &admission_id,
                &text,
                "started",
                Some(generation),
            )?;
            let admission_id = row.admission_id.clone();
            let steer = SteerQueue::default();
            state.running = true;
            state.turn_started_at = Some(now_secs());
            state.last_active = now_secs();
            state.cancel = Some(cancel.clone());
            state.steer = Some(steer.clone());
            state.inflight_user = Some(text.clone());
            state.inflight_assistant.clear();
            state.current_admission_id = Some(admission_id.clone());
            state.current_generation = Some(generation);
            (
                state.cwd.clone(),
                state.source.clone(),
                state.title.clone(),
                state.model.clone(),
                state.provider.clone(),
                state.reasoning_effort.clone(),
                steer,
                admission_id,
            )
        };
        self.subscribe(peer, &session.id);
        let session_id: SessionId = session
            .id
            .parse()
            .map_err(|_| RpcError::new(SESSION_OPERATION_FAILED, "invalid session id"))?;
        let prompts = self.prompt_client_for(&session.id, peer.map(|peer| peer.id));
        let onboarding_card_waiting =
            self.inner.requests.pending_kind(&session.id).as_deref() == Some("setup_beat");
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
            service_tier: None,
            attachments: Vec::new(),
            mcp_servers: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting,
        };
        let server = self.clone();
        let session_for_task = Arc::clone(&session);
        let action: BoxFuture<'static, ()> = Box::pin(async move {
            server
                .run_streaming_turn(session_for_task, request, cancel)
                .await;
        });
        Ok((
            prompt_status_response("streaming", caller_supplied, &admission_id),
            Some(action),
        ))
    }

    /// Drain process and background-subagent completion notices routed to `session_id`.
    fn drain_turn_notifications(&self, session_id: &str) -> Vec<String> {
        let mut texts: Vec<String> = self
            .inner
            .runner
            .drain_turn_notifications(session_id)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        if let Some(registry) = self.subagent_registry() {
            texts.extend(
                registry
                    .drain_session_notices(session_id)
                    .into_iter()
                    .map(|(_, text)| text),
            );
        }
        texts
    }

    pub(crate) fn emit(&self, session_id: &str, event: &str, payload: Option<Value>) {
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

    /// Attach the bounded context gauge fields to `message.complete` so clients
    /// update their footer without a separate poll after every turn.
    async fn attach_context_fields(&self, session_id: &str, payload: &mut Value) {
        let params = Map::from_iter([("session_id".to_owned(), json!(session_id))]);
        let Ok(stats) = self.session_stats(&params).await else {
            return;
        };
        for key in [
            "context_used",
            "context_length",
            "context_percent",
            "context_estimated",
            "total_tokens",
            "api_calls",
        ] {
            if let Some(value) = stats.get(key).filter(|value| !value.is_null()) {
                payload[key] = value.clone();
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
            let end = self
                .clone()
                .run_one_streaming_turn(Arc::clone(&session), request, cancel)
                .await;
            if self.live_session(&session.id).is_none() {
                break;
            }
            let mut goal_continuation = None;
            match &end {
                TurnEnd::Completed(response) => {
                    goal_continuation = self.post_turn_automation(&session.id, response).await;
                }
                TurnEnd::Cancelled => {
                    self.pause_automation_on_interrupt(&session.id).await;
                }
                TurnEnd::Failed => {}
            }
            // A real user message already queued preempts judging follow-ups.
            if let Some(queued) = self.next_queued_turn(&session) {
                next = Some(queued);
                continue;
            }
            if let Some(prompt) = goal_continuation {
                if let Some(turn) = self.claim_automation_turn(&session, prompt) {
                    next = Some(turn);
                    continue;
                }
                break;
            }
            if let Some(notice) = self.next_notification_turn(&session) {
                next = Some(notice);
                continue;
            }
            if let Some(idle) = self.next_idle_turn(&session).await {
                next = Some(idle);
                continue;
            }
            break;
        }
    }

    /// Post-turn goal judge/gates and `/loop` tick completion for an RPC turn.
    async fn post_turn_automation(&self, session_id: &str, response: &str) -> Option<String> {
        let judge = self.auxiliary_task_client(session_id, "goal_judge");
        let active_delegations = self
            .subagent_registry()
            .map(|registry| registry.active_count_for(session_id))
            .unwrap_or(0);
        let mut continuation = None;
        let mut goal = self.goal_manager_for(session_id);
        if goal.is_active() && !response.trim().is_empty() {
            let decision = goal
                .evaluate_after_turn_async(
                    &judge,
                    &SystemGateRunner,
                    response,
                    &[],
                    active_delegations,
                )
                .await;
            if !decision.message.is_empty() {
                self.emit(
                    session_id,
                    "status.update",
                    Some(json!({"kind": "goal", "text": decision.message})),
                );
            }
            if decision.should_continue {
                continuation = decision.continuation_prompt;
            }
        }
        let mut loops = self.loop_manager_for(session_id);
        if loops.state().is_some_and(|state| state.awaiting_response) {
            let decision = loops.complete_tick_async(response, &judge).await;
            if !decision.message.is_empty() {
                self.emit(
                    session_id,
                    "status.update",
                    Some(json!({"kind": "loop", "text": decision.message})),
                );
            }
        }
        self.publish_control_update(session_id).await;
        continuation
    }

    async fn pause_automation_on_interrupt(&self, session_id: &str) {
        let mut goal = self.goal_manager_for(session_id);
        if goal.is_active() {
            goal.pause("user-interrupted (Ctrl+C)");
            self.emit(
                session_id,
                "status.update",
                Some(json!({
                    "kind": "goal",
                    "text": "⏸ Goal paused — turn was interrupted. Use /goal resume to continue, or /goal clear to stop.",
                })),
            );
        }
        let mut loops = self.loop_manager_for(session_id);
        if loops.state().is_some_and(|state| state.awaiting_response) {
            loops.pause("user-interrupted (Ctrl+C)");
            self.emit(
                session_id,
                "status.update",
                Some(json!({
                    "kind": "loop",
                    "text": "⏸ Loop paused — wakeup turn was interrupted. Use /loop resume to continue, or /loop stop to end it.",
                })),
            );
        }
        self.publish_control_update(session_id).await;
    }

    /// Claim the session for a synthetic automation/continuation turn.
    fn claim_automation_turn(
        &self,
        session: &Arc<LiveSession>,
        text: String,
    ) -> Option<(TurnRunRequest, CancellationToken)> {
        let session_id = session.id.parse::<SessionId>().ok()?;
        let onboarding_card_waiting =
            self.inner.requests.pending_kind(&session.id).as_deref() == Some("setup_beat");
        let mut state = lock(&session.state);
        if state.running || state.cancel.is_some() || state.finalizing {
            return None;
        }
        let cancel = CancellationToken::new();
        let steer = SteerQueue::default();
        state.running = true;
        state.turn_started_at = Some(now_secs());
        state.last_active = now_secs();
        state.cancel = Some(cancel.clone());
        state.steer = Some(steer.clone());
        state.inflight_user = Some(text.clone());
        state.inflight_assistant.clear();
        state.current_admission_id = None;
        state.current_generation = None;
        let prompts = self.prompt_client_for(&session.id, None);
        Some((
            TurnRunRequest {
                session_id,
                cwd: state.cwd.clone(),
                source: state.source.clone(),
                title: state.title.clone(),
                text,
                model: state.model.clone(),
                provider: state.provider.clone(),
                reasoning_effort: (!state.reasoning_effort.is_empty())
                    .then_some(state.reasoning_effort.clone()),
                steer,
                prompts,
                service_tier: None,
                attachments: Vec::new(),
                mcp_servers: Vec::new(),
                edit_approval: None,
                onboarding_card_waiting,
            },
            cancel,
        ))
    }

    /// Poll idle wakeups (parked goal barrier, due `/loop`, due heartbeat) for one idle session.
    async fn next_idle_turn(
        &self,
        session: &Arc<LiveSession>,
    ) -> Option<(TurnRunRequest, CancellationToken)> {
        for _ in 0..4 {
            let busy = {
                let state = lock(&session.state);
                state.running || state.cancel.is_some() || state.finalizing
            };
            if busy {
                return None;
            }
            let wake = poll_idle(
                &session.id,
                self.state_store(),
                Arc::new(SystemClock),
                Arc::new(hermes_runtime::goal::SystemProbes),
                self.loops_config(),
            )?;
            match wake.kind {
                IdleWakeKind::GoalBarrierLifted => {
                    self.emit(
                        &session.id,
                        "status.update",
                        Some(json!({"kind": "goal", "text": "▶ Goal barrier lifted — resuming."})),
                    );
                    return self.claim_automation_turn(session, wake.prompt);
                }
                IdleWakeKind::Loop => {
                    let count = wake.count.unwrap_or(0);
                    self.emit(
                        &session.id,
                        "status.update",
                        Some(json!({"kind": "loop", "text": format!("↻ /loop wakeup #{count} firing…")})),
                    );
                    if wake.prompt.trim_start().starts_with('/') {
                        let body = wake.prompt.trim().trim_start_matches('/');
                        let mut parts = body.splitn(2, char::is_whitespace);
                        let name = parts.next().unwrap_or("").to_ascii_lowercase();
                        let arg = parts.next().unwrap_or("").trim().to_owned();
                        let mut params = Map::new();
                        params.insert("session_id".to_owned(), json!(session.id));
                        if let Ok(result) = self
                            .run_slash_command(&name, &arg, &params, None, false)
                            .await
                            && let Some(output) = result
                                .get("output")
                                .and_then(Value::as_str)
                                .filter(|output| !output.trim().is_empty())
                        {
                            self.emit(
                                &session.id,
                                "status.update",
                                Some(json!({"kind": "loop", "text": output})),
                            );
                        }
                        let mut manager = self.loop_manager_for(&session.id);
                        if manager.state().is_some_and(|state| state.awaiting_response) {
                            let decision = manager.complete_tick("", &UnavailableGoalJudge);
                            if !decision.message.is_empty() {
                                self.emit(
                                    &session.id,
                                    "status.update",
                                    Some(json!({"kind": "loop", "text": decision.message})),
                                );
                            }
                        }
                        self.publish_control_update(&session.id).await;
                        continue;
                    }
                    if let Some(turn) = self.claim_automation_turn(session, wake.prompt) {
                        return Some(turn);
                    }
                    let mut manager = self.loop_manager_for(&session.id);
                    manager.abandon_tick();
                    return None;
                }
                IdleWakeKind::Heartbeat => {
                    let count = wake.count.unwrap_or(0);
                    self.emit(
                        &session.id,
                        "status.update",
                        Some(json!({"kind": "heartbeat", "text": format!("♥ heartbeat #{count} firing…")})),
                    );
                    if let Some(turn) = self.claim_automation_turn(session, wake.prompt) {
                        return Some(turn);
                    }
                    let mut manager = self.heartbeat_manager_for(&session.id);
                    manager.abandon_fire();
                    return None;
                }
            }
        }
        None
    }

    /// Background idle poll for live RPC sessions (loop ticks, heartbeats, lifted goal barriers,
    /// stale-runner sweeps, automatic resume and queued completion-notice turns).
    async fn poll_idle_sessions(self) {
        if let Some(registry) = self.subagent_registry() {
            registry.sweep_stalled();
            registry.auto_resume_tick();
        }
        let sessions: Vec<Arc<LiveSession>> = {
            let guard = lock(&self.inner.sessions);
            guard.values().cloned().collect()
        };
        for session in sessions {
            let busy = {
                let state = lock(&session.state);
                state.running || state.cancel.is_some() || state.finalizing
            };
            if busy {
                continue;
            }
            let next_turn = match self.next_idle_turn(&session).await {
                Some(turn) => Some(turn),
                None => self.next_notification_turn(&session),
            };
            if let Some((request, cancel)) = next_turn {
                let server = self.clone();
                let session = Arc::clone(&session);
                tokio::spawn(async move {
                    server.run_streaming_turn(session, request, cancel).await;
                });
            }
        }
    }

    /// After a turn (and any queued prompts), drain pending completion notices into a follow-up
    /// agent turn when the session is idle (upstream CLI/TUI drain loop).
    fn next_notification_turn(
        &self,
        session: &Arc<LiveSession>,
    ) -> Option<(TurnRunRequest, CancellationToken)> {
        let onboarding_card_waiting =
            self.inner.requests.pending_kind(&session.id).as_deref() == Some("setup_beat");
        let mut state = lock(&session.state);
        if state.running || state.cancel.is_some() || state.finalizing {
            return None;
        }
        let notices = self.drain_turn_notifications(&session.id);
        if notices.is_empty() {
            return None;
        }
        let cancel = CancellationToken::new();
        let steer = SteerQueue::default();
        state.running = true;
        state.turn_started_at = Some(now_secs());
        state.last_active = now_secs();
        state.cancel = Some(cancel.clone());
        state.steer = Some(steer.clone());
        let notice_text = notices.join("\n\n");
        state.inflight_user = Some(notice_text.clone());
        state.inflight_assistant.clear();
        state.current_admission_id = None;
        state.current_generation = None;
        let session_id = session.id.parse::<SessionId>().ok()?;
        let prompts = self.prompt_client_for(&session.id, None);
        Some((
            TurnRunRequest {
                session_id,
                cwd: state.cwd.clone(),
                source: state.source.clone(),
                title: state.title.clone(),
                text: notice_text,
                model: state.model.clone(),
                provider: state.provider.clone(),
                reasoning_effort: (!state.reasoning_effort.is_empty())
                    .then_some(state.reasoning_effort.clone()),
                steer,
                prompts,
                service_tier: None,
                attachments: Vec::new(),
                mcp_servers: Vec::new(),
                edit_approval: None,
                onboarding_card_waiting,
            },
            cancel,
        ))
    }

    async fn run_one_streaming_turn(
        self,
        session: Arc<LiveSession>,
        request: TurnRunRequest,
        cancel: CancellationToken,
    ) -> TurnEnd {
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
                            lock(&session.state).inflight_assistant.push_str(&delta);
                            self.emit(&sid, "message.delta", Some(json!({ "text": delta })));
                        }
                    }
                    TurnEvent::Reasoning { delta } => {
                        if !delta.is_empty() && lock(&session.state).show_reasoning {
                            self.emit(&sid, "reasoning.delta", Some(json!({ "text": delta })));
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
                let todo_update;
                let (admission_id, admission_generation) = {
                    let mut state = lock(&session.state);
                    let admission_id = state.current_admission_id.take();
                    let admission_generation = state.current_generation.take();
                    state.running = false;
                    state.finalizing = true;
                    state.cancel = None;
                    state.steer = None;
                    state.turn_started_at = None;
                    state.last_active = now;
                    state.inflight_user = None;
                    state.inflight_assistant.clear();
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
                    todo_update = hermes_tools::todo::snapshot_from_history(&state.messages);
                    (admission_id, admission_generation)
                };
                if let Some(todo) = todo_update {
                    self.emit(&sid, "todo.updated", Some(todo));
                }
                let usage_value = usage_json(&model_label, usage, usage_calls.max(1));
                if let Some(admission_id) = admission_id.as_deref() {
                    let result = json!({
                        "text": response.clone(),
                        "status": "complete",
                    });
                    let _ = crate::admissions::settle(
                        &self.inner.profile_root,
                        admission_id,
                        "completed",
                        Some(&result),
                        Some(&usage_value),
                    );
                }
                if let Some(generation) = admission_generation {
                    let _ = crate::admissions::settle_steers(
                        &self.inner.profile_root,
                        &sid,
                        generation,
                        true,
                    );
                }
                let mut payload = json!({
                    "text": response.clone(),
                    "usage": usage_value,
                    "status": "complete",
                });
                if streamed {
                    payload["response_previewed"] = json!(true);
                }
                if let Some(admission_id) = admission_id {
                    payload["admission_id"] = json!(admission_id);
                }
                self.attach_context_fields(&sid, &mut payload).await;
                self.emit(&sid, "message.complete", Some(payload));
                {
                    let mut state = lock(&session.state);
                    state.finalizing = false;
                }
                TurnEnd::Completed(response)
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
                let todo_update;
                let (admission_id, admission_generation) = {
                    let mut state = lock(&session.state);
                    let admission_id = state.current_admission_id.take();
                    let admission_generation = state.current_generation.take();
                    state.running = false;
                    state.finalizing = true;
                    state.cancel = None;
                    state.steer = None;
                    state.turn_started_at = None;
                    state.last_active = now;
                    state.inflight_user = None;
                    state.inflight_assistant.clear();
                    if let Some(transcript) = transcript {
                        state.messages = transcript;
                    } else {
                        state.messages.push(Message::User {
                            content: prompt_text,
                        });
                    }
                    todo_update = hermes_tools::todo::snapshot_from_history(&state.messages);
                    (admission_id, admission_generation)
                };
                if let Some(todo) = todo_update {
                    self.emit(&sid, "todo.updated", Some(todo));
                }
                let usage_value = usage_json(&route.model, usage, usage_calls.max(1));
                if let Some(admission_id) = admission_id.as_deref() {
                    let outcome = if cancelled { "interrupted" } else { "failed" };
                    let result = (!cancelled).then(|| {
                        json!({
                            "text": payload_text.clone(),
                            "status": status,
                            "error": message.clone(),
                        })
                    });
                    let _ = crate::admissions::settle(
                        &self.inner.profile_root,
                        admission_id,
                        outcome,
                        result.as_ref(),
                        Some(&usage_value),
                    );
                }
                if let Some(generation) = admission_generation {
                    let _ = crate::admissions::settle_steers(
                        &self.inner.profile_root,
                        &sid,
                        generation,
                        false,
                    );
                }
                let mut payload = json!({
                    "text": payload_text,
                    "usage": usage_value,
                    "status": status,
                });
                if !cancelled {
                    payload["error"] = json!(message);
                    payload["recoverable"] = json!(true);
                }
                if let Some(admission_id) = admission_id {
                    payload["admission_id"] = json!(admission_id);
                }
                self.attach_context_fields(&sid, &mut payload).await;
                self.emit(&sid, "message.complete", Some(payload));
                {
                    let mut state = lock(&session.state);
                    state.finalizing = false;
                }
                if cancelled {
                    TurnEnd::Cancelled
                } else {
                    TurnEnd::Failed
                }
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
        let display =
            hermes_tools::redact::redact_approval_display(request.description, true, false);
        let params = json!({
            "command": display.clone(),
            "description": display,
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

    fn mcp_progress(&self, update: &hermes_tools::mcp::ProgressUpdate) {
        let mut payload = json!({
            "progress": update.progress,
            "token": update.token,
        });
        if let Some(total) = update.total {
            payload["total"] = json!(total);
        }
        if let Some(message) = &update.message {
            payload["message"] = json!(message);
        }
        self.server
            .emit(&self.session_id, "mcp.progress", Some(payload));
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

fn clear_goal_wait(state: &mut Value) {
    state["waiting_on_pid"] = Value::Null;
    state["waiting_on_session"] = Value::Null;
    state["waiting_until"] = json!(0.0);
    state["waiting_on_delegations"] = json!(0);
    state["waiting_reason"] = Value::Null;
    state["waiting_since"] = json!(0.0);
}

fn goal_has_wait(state: &Value) -> bool {
    state
        .get("waiting_on_pid")
        .is_some_and(|value| !value.is_null())
        || state
            .get("waiting_on_session")
            .is_some_and(|value| !value.is_null())
        || state
            .get("waiting_until")
            .and_then(Value::as_f64)
            .is_some_and(|until| until > 0.0)
}

fn goal_gates_text(state: &Value) -> String {
    if state.get("status").and_then(Value::as_str) == Some("cleared") {
        return "(no active goal)".to_owned();
    }
    let Some(gates) = state.get("gates").and_then(Value::as_array) else {
        return "(no active goal)".to_owned();
    };
    if gates.is_empty() {
        return "(no quality gates — use /goal gate add <command> to require one)".to_owned();
    }
    gates
        .iter()
        .enumerate()
        .map(|(index, gate)| {
            let command = gate.get("command").and_then(Value::as_str).unwrap_or("");
            let status = match gate.get("last_exit_code").and_then(Value::as_i64) {
                Some(0) => " ✓ passing".to_owned(),
                Some(code) => format!(
                    " ✗ failing (exit {code}, attempt {}/{})",
                    gate.get("attempts").and_then(Value::as_u64).unwrap_or(0),
                    gate.get("max_retries").and_then(Value::as_u64).unwrap_or(3),
                ),
                None => String::new(),
            };
            format!("- {}. $ {command}{status}", index + 1)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_command_key(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .to_ascii_lowercase()
        .replace('_', "-")
}

fn lookup_quick_command(map: &BTreeMap<String, Value>, name: &str) -> Option<(String, Value)> {
    let trimmed = name.trim().trim_start_matches('/');
    if let Some((key, entry)) = map
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(trimmed))
    {
        return Some((key.clone(), entry.clone()));
    }
    let wanted = normalize_command_key(trimmed);
    map.iter()
        .find(|(key, _)| normalize_command_key(key) == wanted)
        .map(|(key, entry)| (key.clone(), entry.clone()))
}

fn quick_command_description(name: &str, entry: &Value) -> String {
    if let Some(description) = entry
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
    {
        return description.to_owned();
    }
    match entry.get("type").and_then(Value::as_str) {
        Some("exec") => format!(
            "exec: {}",
            entry
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
        ),
        Some("alias") => format!(
            "alias → {}",
            entry
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
        ),
        _ => format!("quick command /{name}"),
    }
}

fn parse_branch_args(raw: &str) -> (bool, String) {
    let text = raw.trim();
    let (head, rest) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(head, rest)| (head, rest.trim()));
    if head.eq_ignore_ascii_case("--here") {
        (true, rest.to_owned())
    } else {
        (false, text.to_owned())
    }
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
    *total = total.merge(counts);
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

fn coerce_seed_messages(params: &Map<String, Value>) -> Result<Vec<Message>, RpcError> {
    let Some(value) = params.get("messages").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(RpcError::new(UNKNOWN_PARAMS_KEY, "messages must be a list"));
    };
    let mut messages = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(role, "user" | "assistant" | "system") {
            continue;
        }
        let content = match object.get("content") {
            Some(Value::String(text)) => Some(text.as_str()),
            Some(Value::Null) | None => object.get("text").and_then(Value::as_str),
            Some(_) => None,
        };
        let Some(content) = content.filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        match role {
            "user" => messages.push(Message::User {
                content: content.to_owned(),
            }),
            "assistant" => messages.push(Message::Assistant {
                content: content.to_owned(),
                reasoning: Vec::new(),
            }),
            // The runtime Message enum has no system variant; system seed rows are not persisted.
            _ => {}
        }
    }
    Ok(messages)
}

pub(crate) fn project_messages(messages: &[Message]) -> Vec<Value> {
    let mut projected = Vec::new();
    let mut tool_calls: HashMap<String, (String, Value)> = HashMap::new();
    for message in messages {
        match message {
            Message::User { content } => {
                projected.push(json!({ "role": "user", "text": content }));
            }
            Message::Assistant { content, reasoning } => {
                let mut row = Map::new();
                row.insert("role".to_owned(), json!("assistant"));
                row.insert("text".to_owned(), json!(content));
                let readable = hermes_contracts::reasoning::reasoning_text(reasoning);
                if !readable.trim().is_empty() {
                    row.insert("reasoning".to_owned(), json!(readable));
                }
                projected.push(Value::Object(row));
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } => {
                for call in calls {
                    tool_calls.insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
                }
                let readable = hermes_contracts::reasoning::reasoning_text(reasoning);
                let content = content.as_deref().unwrap_or_default();
                if !content.trim().is_empty() || !readable.trim().is_empty() {
                    let mut row = Map::new();
                    row.insert("role".to_owned(), json!("assistant"));
                    row.insert("text".to_owned(), json!(content));
                    if !readable.trim().is_empty() {
                        row.insert("reasoning".to_owned(), json!(readable));
                    }
                    projected.push(Value::Object(row));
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

pub(crate) fn toolset_label(name: &str) -> &'static str {
    match name {
        "todo" => "Task list",
        "clarify" => "Clarifying questions",
        "file" => "Workspace file reads, writes and patches",
        "terminal" => "Local terminal and background processes",
        "code_execution" => "Python code execution with tool RPC",
        "memory" => "Persistent memory",
        "web" => "Web search and extraction",
        "search" => "Web search only (no content extraction/scraping)",
        "vision" => "Image analysis and vision",
        "video" => "Video analysis",
        "image_gen" => "Image generation",
        "video_gen" => "Video generation",
        "tts" => "Text-to-speech",
        "stt" => "Speech-to-text transcription",
        "skills" => "Skills list, view and manage",
        "session_search" => "Past conversation search",
        "cronjob" => "Cron job management",
        "delegation" => "Task delegation (subagents)",
        "kanban" => "Kanban board workflow tools",
        "messaging" => "Agent messaging and platform reactions",
        _ => "",
    }
}

pub(crate) fn enabled_toolset_names(raw: &str, platform: &str) -> Vec<String> {
    let defaults: Vec<String> = hermes_tools::dispatcher::platform_default_toolsets("", platform)
        .unwrap_or_default()
        .into_iter()
        .map(|toolset| toolset.name().to_owned())
        .collect();
    let selected = hermes_config::toolsets::platform_toolsets(raw, platform)
        .ok()
        .flatten()
        .or_else(|| {
            if platform == "cli" {
                None
            } else {
                hermes_config::toolsets::platform_toolsets(raw, "cli")
                    .ok()
                    .flatten()
            }
        });
    let mut out = Vec::new();
    if let Some(selected) = selected {
        let meta = format!("hermes-{}", platform.replace('_', "-"));
        for item in selected {
            if matches!(item.as_str(), "hermes" | "hermes-cli") || item == meta {
                for default in &defaults {
                    if !out.contains(default) {
                        out.push(default.clone());
                    }
                }
            } else if !out.contains(&item) {
                out.push(item);
            }
        }
    } else {
        out = defaults;
    }
    // An explicit empty list stays empty (fail closed); restricted toolsets are unavailable on
    // other platforms and `agent.disabled_toolsets` is the final suppression list.
    out.retain(|name| hermes_config::toolsets::toolset_allowed_for_platform(name, platform));
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(raw);
    disabled.retain_enabled(&mut out);
    // Client-surface fold-in (desktop/TUI) and platform-gated toolset drops.
    hermes_tools::toolset_scope::apply_session_toolset_folds(out, platform, &disabled, false)
}

fn format_usage_text(usage: &Value) -> String {
    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let model = usage
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or("(unknown)");
    let mut rows: Vec<(&str, String)> = vec![
        ("Input tokens:", number("input").to_string()),
        ("Output tokens:", number("output").to_string()),
    ];
    if number("reasoning") > 0 {
        rows.push(("Reasoning tokens:", number("reasoning").to_string()));
    }
    rows.extend([
        ("Prompt tokens:", number("prompt").to_string()),
        ("Completion tokens:", number("completion").to_string()),
        ("Total tokens:", number("total").to_string()),
        ("API calls:", number("calls").to_string()),
    ]);
    if let Some(cost) = usage.get("cost_usd").and_then(Value::as_f64) {
        rows.push(("Cost (USD):", format!("{cost:.4}")));
    }
    let mut lines = vec![
        "Session Token Usage".to_owned(),
        "────────────────────────────────────────".to_owned(),
        format!("Model: {model}"),
    ];
    lines.extend(
        rows.into_iter()
            .map(|(label, value)| format!("{label:<30}{value}")),
    );
    lines.join("\n")
}

fn format_history_text(history: &Value) -> String {
    let messages = history
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return "No conversation history yet.".to_owned();
    }
    let mut lines = vec![
        "Conversation History".to_owned(),
        "────────────────────────────────────────".to_owned(),
    ];
    for (index, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let label = match role {
            "user" => "You".to_owned(),
            "assistant" => "Hermes".to_owned(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => "Unknown".to_owned(),
                }
            }
        };
        let text = message
            .get("text")
            .or_else(|| message.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let text: String = if text.chars().count() > 400 {
            format!("{}...", text.chars().take(400).collect::<String>())
        } else {
            text.to_owned()
        };
        lines.push(format!(
            "[{label} #{}] {}",
            index + 1,
            if text.is_empty() { "(no text)" } else { &text }
        ));
    }
    lines.join("\n")
}

fn format_toolsets_text(value: &Value) -> String {
    let toolsets = value
        .get("toolsets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if toolsets.is_empty() {
        return "No toolsets available.".to_owned();
    }
    let with_tools = toolsets.first().and_then(|row| row.get("tools")).is_some();
    if with_tools {
        let mut names: Vec<String> = toolsets
            .iter()
            .flat_map(|row| {
                row.get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            return "No tools available.".to_owned();
        }
        let mut lines = vec![format!("Available tools ({}):", names.len())];
        lines.extend(names.into_iter().map(|name| format!("  {name}")));
        return lines.join("\n");
    }
    let mut lines = vec!["Toolsets:".to_owned()];
    for row in toolsets {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let description = row.get("description").and_then(Value::as_str).unwrap_or("");
        let count = row.get("tool_count").and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!(
            "  {} {name} ({count} tools) — {description}",
            if enabled { "✓" } else { "✗" }
        ));
    }
    lines.join("\n")
}

fn format_config_show_text(show: &Value) -> String {
    let mut lines = vec!["Hermes Configuration".to_owned()];
    for section in show
        .get("sections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        lines.push(String::new());
        if let Some(title) = section.get("title").and_then(Value::as_str) {
            lines.push(format!("◆ {title}"));
        }
        for row in section
            .get("rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let label = row.get(0).and_then(Value::as_str).unwrap_or("");
            let value = row.get(1).and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  {label:<16}{value}"));
        }
    }
    lines.join("\n")
}

fn format_skills_list_text(rows: &[(String, String, String)]) -> String {
    if rows.is_empty() {
        return "No skills found in skills/ directory.".to_owned();
    }
    let mut categories: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
    for (name, description, category) in rows {
        if let Some((_, items)) = categories
            .iter_mut()
            .find(|(candidate, _)| *candidate == category)
        {
            items.push((name, description));
        } else {
            categories.push((category, vec![(name, description)]));
        }
    }
    let mut lines = vec!["Available skills:".to_owned()];
    for (category, items) in categories {
        lines.push(String::new());
        lines.push(format!("{category}:"));
        for (name, description) in items {
            if description.trim().is_empty() {
                lines.push(format!("  /{name}"));
            } else {
                lines.push(format!("  /{name} — {description}"));
            }
        }
    }
    lines.join("\n")
}

impl RpcServer {
    fn bot_install_root(&self) -> PathBuf {
        hermes_tools::messaging::roster::install_root(&self.inner.profile_root)
    }

    fn bot_relay_roster_sync(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = self.bot_install_root();
        let agents = params
            .get("agents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = hermes_tools::messaging::relay::write_remote_roster(&root, &agents, now_secs())
            .map_err(|error| RpcError::new(5090, error))?;
        Ok(json!({"count": count}))
    }

    fn bot_relay_outbox_drain(&self, _params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = self.bot_install_root();
        let envelopes: Vec<Value> =
            hermes_tools::messaging::relay::claim_pending_envelopes(&root, now_secs())
                .into_iter()
                .map(|envelope| envelope.to_value())
                .collect();
        Ok(json!({"envelopes": envelopes}))
    }

    fn bot_relay_reply(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let id = param_string(params, "id");
        if id.is_empty() {
            return Err(RpcError::new(4093, "id required"));
        }
        let root = self.bot_install_root();
        let reply = params
            .get("reply")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let error = params
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        hermes_tools::messaging::relay::write_reply(&root, &id, reply, error, reason, now_secs())
            .map_err(|message| {
            if message.contains("invalid envelope id") {
                RpcError::new(4094, message)
            } else {
                RpcError::new(5095, message)
            }
        })?;
        Ok(json!({"ok": true}))
    }

    fn bot_relay_deliver(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let id = param_string(params, "id");
        if !hermes_tools::messaging::dm::valid_delivery_id(&id) {
            return Err(RpcError::new(4090, "invalid_params")
                .with_data(json!({"reason": "invalid_params"})));
        }
        let profile = param_string(params, "profile");
        let valid = !profile.is_empty()
            && profile.len() <= 64
            && profile
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric())
            && profile
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
        let message = params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !valid || message.trim().is_empty() {
            return Err(RpcError::new(4090, "invalid_params")
                .with_data(json!({"reason": "invalid_params"})));
        }
        let root = self.bot_install_root();
        let roster = hermes_tools::messaging::roster::discover_roster(&self.inner.profile_root);
        let resolved = if profile.eq_ignore_ascii_case("hermes") {
            roster.profile_for_handle("hermes")
        } else {
            profile.to_lowercase()
        };
        if !roster
            .profiles
            .iter()
            .any(|profile| profile.name == resolved)
        {
            return Err(
                RpcError::new(4092, format!("no profile '{profile}' on this gateway"))
                    .with_data(json!({"reason": "unknown_profile"})),
            );
        }
        // The Desktop relay forwards to the target profile's canonical Bot Chat authority. This
        // port has no long-lived profile authority process; fail closed with the typed refusal the
        // sender retries on instead of spawning an unsupervised CLI turn.
        let _ = root;
        Err(RpcError::new(5094, "profile authority is not ready")
            .with_data(json!({"reason": "runtime_unavailable"})))
    }

    fn bot_delivery_list(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = self.bot_install_root();
        let roster = hermes_tools::messaging::roster::discover_roster(&self.inner.profile_root);
        let profile = params
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("default");
        let resolved = if profile.eq_ignore_ascii_case("hermes") {
            roster.profile_for_handle("hermes")
        } else {
            profile.to_lowercase()
        };
        if !roster.profiles.iter().any(|entry| entry.name == resolved) {
            return Err(
                RpcError::new(4092, format!("no profile '{profile}' on this gateway"))
                    .with_data(json!({"reason": "unknown_profile"})),
            );
        }
        let rows =
            hermes_tools::messaging::dm::list_sender_deliveries(&root, &resolved, now_secs(), None)
                .map_err(|error| RpcError::new(5096, error))?;
        Ok(json!({"sender": resolved, "deliveries": rows}))
    }
}

fn config_flag(root: &Path, path: &str) -> bool {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let merged = hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
    hermes_config::document::get_path(&merged, path)
        .ok()
        .flatten()
        .is_some_and(truthy)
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
        "session.list" => Some(&[
            "profile",
            "title",
            "limit",
            "include_hidden",
            "include_archived",
        ]),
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
        "session.activate" => Some(&["session_id", "profile", "cols", "omit_messages"]),
        "session.status" => Some(&["session_id", "profile"]),
        "session.title" => Some(&["session_id", "profile", "title"]),
        "session.set_hidden" => Some(&["session_id", "profile", "hidden"]),
        "session.archive" => Some(&["session_id", "session_key", "archived", "profile"]),
        "session.most_recent" => Some(&["profile"]),
        "session.history" => Some(&["session_id", "profile"]),
        "session.usage" => Some(&["session_id", "profile"]),
        "session.stats" => Some(&["session_id"]),
        "session.undo" => Some(&["session_id", "profile", "intent"]),
        "rollback.list" => Some(&["session_id", "profile", "undo_since", "undo_message_id"]),
        "rollback.restore" => Some(&["session_id", "profile", "hash", "file_path", "all"]),
        "rollback.diff" => Some(&["session_id", "profile", "hash"]),
        "session.cwd.set" => Some(&["session_id", "profile", "cwd"]),
        "session.workspace.move" => Some(&["session_key", "cwd", "profile"]),
        "session.control.read" => Some(&["session_id", "profile"]),
        "session.control" => Some(&["session_id", "action", "args", "profile"]),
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
        "config.show" => Some(&["profile"]),
        "profiles.list" => Some(&["profile", "include_sessions"]),
        "model.options" => Some(&[
            "profile",
            "session_id",
            "explicit_only",
            "include_unconfigured",
            "refresh",
        ]),
        "tools.list" | "toolsets.list" => Some(&["session_id", "profile"]),
        "mcp.catalog" | "mcp.servers.list" => Some(&["profile"]),
        "mcp.servers.add" => Some(&["profile", "name", "preset", "config", "bearer_token"]),
        "mcp.servers.set_api_key" => Some(&["profile", "name", "value", "env_var"]),
        "mcp.servers.test" | "mcp.servers.remove" => Some(&["profile", "name"]),
        "mcp.servers.status" => Some(&["profile"]),
        "mcp.servers.oauth.start" => Some(&["profile", "name", "client_redirect_uri"]),
        "mcp.servers.oauth.poll" | "mcp.servers.oauth.cancel" => {
            Some(&["profile", "name", "session_id"])
        }
        "mcp.servers.oauth.callback" => Some(&[
            "profile",
            "name",
            "session_id",
            "code",
            "state",
            "error",
            "iss",
        ]),
        "mcp.interactive.pending" => Some(&["profile", "server"]),
        "mcp.interactive.respond" => Some(&["profile", "id", "result"]),
        "mcp.interactive.cancel" => Some(&["profile", "id"]),
        "skills.manage" => Some(&["profile", "action", "query", "page", "page_size"]),
        "skills.reload" => Some(&["session_id", "profile"]),
        "commands.catalog" => Some(&["session_id", "profile"]),
        "command.resolve" => Some(&["name", "profile"]),
        "complete.slash" => Some(&["text", "session_id", "profile"]),
        "complete.path" => Some(&["word", "cwd", "session_id", "profile"]),
        "command.dispatch" => Some(&["name", "arg", "session_id", "profile"]),
        "slash.exec" => Some(&["session_id", "command", "profile", "ask_owner"]),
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
        "subagent.list" => Some(&["session_id", "profile"]),
        "subagent.roster" => Some(&["profile"]),
        "subagent.tail" => Some(&["session_id", "profile", "subagent_id", "max_bytes"]),
        "subagent.steer" => Some(&["session_id", "profile", "subagent_id", "text"]),
        "subagent.interrupt" => Some(&["session_id", "profile", "subagent_id"]),
        "subagent.continue" => Some(&["session_id", "profile", "subagent_id", "message"]),
        "bot_relay.roster.sync" => Some(&["agents"]),
        "bot_relay.outbox.drain" => Some(&[]),
        "bot_relay.reply" => Some(&["id", "reply", "error", "reason"]),
        "bot_relay.deliver" => Some(&[
            "id",
            "profile",
            "message",
            "from_profile",
            "from_handle",
            "from_connection",
            "author",
        ]),
        "bot_delivery.list" => Some(&["profile"]),
        "session.close" => Some(&["session_id", "profile"]),
        "session.delete" => Some(&["session_id", "profile"]),
        "session.compress" => Some(&["session_id", "profile", "focus_topic"]),
        "session.foreign.list" => Some(&["source", "offset", "limit", "profile"]),
        "session.foreign.preview" | "session.foreign.import" => Some(&["id", "profile"]),
        "spawn_tree.save" => Some(&[
            "session_id",
            "subagents",
            "started_at",
            "finished_at",
            "label",
            "profile",
        ]),
        "spawn_tree.list" => Some(&["session_id", "cross_session", "limit", "profile"]),
        "spawn_tree.load" => Some(&["path", "profile"]),
        "project.facts" => Some(&["cwd", "profile"]),
        "verification.status" => Some(&["session_id", "session_key", "cwd", "profile"]),
        "machine.facts" => Some(&[]),
        "setup.status" => Some(&["profile"]),
        "setup.runtime_check" => Some(&["profile", "provider"]),
        "paste.collapse" => Some(&["text"]),
        "clipboard.paste" => Some(&["session_id", "profile"]),
        "image.attach" => Some(&["session_id", "profile", "path"]),
        "image.attach_bytes" => Some(&[
            "session_id",
            "profile",
            "content_base64",
            "data",
            "filename",
            "ext",
        ]),
        "pdf.attach" => Some(&[
            "session_id",
            "profile",
            "path",
            "content_base64",
            "data",
            "filename",
            "first_page",
            "last_page",
        ]),
        "file.attach" => Some(&[
            "session_id",
            "profile",
            "path",
            "data_url",
            "name",
            "staged_upload",
        ]),
        "image.detach" => Some(&["session_id", "profile", "path"]),
        "input.detect_drop" => Some(&["session_id", "profile", "text"]),
        "voice.toggle" => Some(&["action", "profile"]),
        "voice.record" => Some(&["action", "session_id", "profile"]),
        "voice.tts" => Some(&["text", "profile"]),
        "wake.start" => Some(&[
            "surface",
            "persist",
            "client_capture",
            "session_id",
            "profile",
        ]),
        "wake.stop" => Some(&["persist", "profile"]),
        "wake.pause" | "wake.resume" => Some(&["profile"]),
        "wake.status" => Some(&["surface", "client_capture", "profile"]),
        "wake.feed" => Some(&["pcm", "pcm_b64", "sample_rate", "profile"]),
        "i18n.languages" => Some(&["profile"]),
        "i18n.catalog" => Some(&["lang", "profile", "surface"]),
        "onboarding.state" => Some(&["profile", "assume_fresh", "sessionless"]),
        "onboarding.set_run" => Some(&[
            "profile",
            "run",
            "mark_profile_offered",
            "sessionless",
            "step",
            "restart",
        ]),
        "onboarding.start" => Some(&[
            "rerun",
            "fresh_launch",
            "assume_fresh",
            "facts_source",
            "locale",
        ]),
        "onboarding.skip" => Some(&["session_id", "profile"]),
        "client.activity" => Some(&["sessions", "idle_seconds", "basis", "can_alert", "away"]),
        "browser.manage" => Some(&["action", "url", "session_id", "profile"]),
        "model.save_key" => Some(&["slug", "api_key", "session_id"]),
        "model.disconnect" => Some(&["slug", "session_id"]),
        "projects.list" => Some(&["profile"]),
        "projects.discover_repos" => Some(&["profile", "scan"]),
        "projects.get" | "projects.delete" => Some(&["profile", "id"]),
        "projects.create" => Some(&[
            "profile",
            "name",
            "folders",
            "slug",
            "primary_path",
            "description",
            "icon",
            "color",
            "board_slug",
            "use",
        ]),
        "projects.update" => Some(&[
            "profile",
            "id",
            "name",
            "description",
            "icon",
            "color",
            "board_slug",
        ]),
        "projects.add_folder" => Some(&["profile", "id", "path", "label", "is_primary"]),
        "projects.remove_folder" | "projects.set_primary" => Some(&["profile", "id", "path"]),
        "projects.archive" => Some(&["profile", "id", "restore"]),
        "projects.set_active" => Some(&["profile", "id"]),
        "projects.for_cwd" => Some(&["profile", "cwd"]),
        "projects.record_repos" => Some(&["profile", "repos", "discovery_policy"]),
        "projects.tree" => Some(&["profile", "preview_limit", "session_limit"]),
        "projects.project_sessions" => Some(&["profile", "project_id", "session_limit"]),
        "shell.exec" => Some(&["command", "profile"]),
        "process.list" => Some(&["session_id", "profile"]),
        "process.kill" => Some(&["session_id", "profile", "process_id"]),
        "process.stop" => Some(&["session_id", "profile"]),
        "runtime.describe" => Some(&[]),
        "display.status" | "display.thumbnail" | "display.start" | "display.install" => {
            Some(&["profile"])
        }
        "display.stop" => Some(&["profile", "force"]),
        "display.observe" => Some(&["profile", "viewer_id"]),
        "display.switchSandboxImage" => Some(&["profile", "approve"]),
        "display.lease.acquire" => Some(&["profile", "viewer_id", "reason"]),
        "display.lease.release" => Some(&["profile", "viewer_id", "force"]),
        "connectors.list" => Some(&["profile", "owner"]),
        "connectors.connect" => Some(&[
            "profile",
            "owner",
            "connectors",
            "reconnect",
            "alias",
            "connection_id",
        ]),
        "connectors.catalog" | "connectors.policy.get" => Some(&["profile"]),
        "connectors.accounts" => Some(&["profile", "connector"]),
        "connectors.accounts.remove" => Some(&["profile", "connection_id"]),
        "connectors.accounts.rename" => Some(&["profile", "connection_id", "alias"]),
        "connectors.tools" => Some(&["profile", "slug", "refresh"]),
        "connectors.policy.set" => Some(&["profile", "change", "expected_revision"]),
        "connectors.operation.status" | "connectors.operation.wake" => {
            Some(&["profile", "owner", "op_id"])
        }
        "connection.respond" => Some(&["profile", "owner", "op_id", "result"]),
        "billing.state" | "usage.bars" | "subscription.state" | "subscription.resume" => {
            Some(&["profile"])
        }
        "subscription.preview" => Some(&["profile", "subscription_type_id"]),
        "subscription.change" => Some(&["profile", "subscription_type_id", "cancel"]),
        "subscription.upgrade" => Some(&["profile", "subscription_type_id", "idempotency_key"]),
        "billing.charge" => Some(&["profile", "amount_usd", "idempotency_key"]),
        "billing.charge_status" => Some(&["profile", "charge_id"]),
        "billing.auto_reload" => Some(&["profile", "enabled", "threshold", "top_up_amount"]),
        "billing.keep_going_on_credits" => Some(&["profile", "enabled"]),
        "billing.step_up" => Some(&["profile", "session_id"]),
        "cron.manage" => Some(&[
            "action",
            "name",
            "include_disabled",
            "schedule",
            "prompt",
            "repeat",
            "continuity",
            "deliver",
            "profile",
        ]),
        "cron.submit" | "cron.recover" => Some(&["job_id", "request_id", "extra_prompt"]),
        "cron.status" | "cron.cancel" => Some(&["session_id", "admission_id"]),
        "plugins.list" => Some(&[]),
        "plugins.manage" => Some(&[
            "profile",
            "action",
            "key",
            "name",
            "enable",
            "identifier",
            "repo",
            "catalog_name",
            "force",
            "ref",
            "inspected_sha",
            "accept_capabilities",
            "values",
            "names",
        ]),
        "plugins.catalog.lookup" => Some(&["profile", "name"]),
        "prompt.btw" | "prompt.background" => Some(&["session_id", "text", "profile"]),
        "session.active_list" => Some(&["profile", "current_session_id"]),
        "session.events.since" => Some(&["session_id", "profile", "last_seen", "replay_epoch"]),
        "session.events.stats" => Some(&["profile"]),
        "vault.list" | "vault.sources" => Some(&["profile"]),
        "vault.source.set" => Some(&["profile", "name", "enabled"]),
        "vault.unlock" => Some(&["profile", "name", "password"]),
        "vault.lock" => Some(&["profile", "name"]),
        "vault.add" => Some(&["profile", "kind", "label", "origin", "secret"]),
        "vault.remove" => Some(&["profile", "id"]),
        "vault.preview.fill" => Some(&["profile", "handle", "target"]),
        "session.info" => Some(&["session_id"]),
        "session.transcript" => Some(&[
            "session_id",
            "profile",
            "subagent_id",
            "cursor",
            "limit",
            "order",
            "inline_images",
        ]),
        "session.context_breakdown" => Some(&["session_id", "profile"]),
        "session.account_usage" => Some(&["session_id"]),
        "session.export" => Some(&["session_id", "profile", "format", "redact"]),
        "session.save" => Some(&["session_id", "profile"]),
        "session.prune" => Some(&["filters", "never_active_days"]),
        "session.detach" => Some(&["session_id", "subscription_id", "end_reason"]),
        "session.automation" => Some(&["session_id", "profile", "kind", "call", "args", "kwargs"]),
        "terminal.resize" => Some(&["session_id", "cols"]),
        "rollback.session_diff" => Some(&["session_id", "profile"]),
        "clarify.respond" => Some(&["session_id", "execution_generation", "prompt_id", "answer"]),
        "command.observe" => Some(&["session_id", "name", "arg", "profile"]),
        "message.react" => Some(&[
            "session_id",
            "profile",
            "row_id",
            "newest_role",
            "emoji",
            "author",
        ]),
        "insights.get" => Some(&["days", "profile"]),
        "profiles.create" => Some(&[
            "profile",
            "name",
            "description",
            "clone_from",
            "clone_all",
            "clone_channels",
            "no_skills",
            "no_alias",
            "soul",
            "model",
            "provider",
            "share_auth",
            "mirror_credentials",
            "clone_config",
            "sync_imports",
            "report",
        ]),
        "profiles.describe" => Some(&["profile", "name"]),
        "profiles.configure" => Some(&[
            "profile",
            "name",
            "ui_meta",
            "ui_meta_expected_revisions",
            "soul",
            "description",
            "model",
            "provider",
            "confirm_expensive_model",
            "disabled_skills",
            "enabled_toolsets",
            "enabled_mcp_servers",
        ]),
        "profiles.set_asset" => Some(&["profile", "name", "asset", "data", "clear"]),
        "profiles.get_asset" => Some(&["profile", "name", "asset"]),
        "tools.show" => Some(&["session_id"]),
        "tools.configure" => Some(&["action", "names", "session_id", "profile"]),
        "reload.env" => Some(&["session_id", "profile"]),
        "reload.mcp" => Some(&["session_id", "confirm", "always", "rev"]),
        "llm.oneshot" => Some(&[
            "template",
            "instructions",
            "input",
            "variables",
            "task",
            "temperature",
            "max_tokens",
            "session_id",
            "profile",
        ]),
        "cli.exec" => Some(&["argv", "timeout", "profile"]),
        "agents.list" => Some(&["profile"]),
        "system.battery" => Some(&["profile"]),
        "diagnostics.share_nous" => Some(&["error_context", "extra_files", "log_lines"]),
        "delegation.status" => Some(&["profile"]),
        "delegation.pause" => Some(&["profile", "paused"]),
        "handoff.request" => Some(&["session_id", "profile", "platform"]),
        "handoff.state" => Some(&["session_id", "profile"]),
        "handoff.fail" => Some(&["session_id", "profile", "error"]),
        "image.generate" => Some(&["prompt", "aspect_ratio", "probe", "max_bytes"]),
        "image.render" => Some(&["path", "cols", "rows", "graphics", "terminal"]),
        "free_tier.status" | "free_tier.provision" | "free_tier.ack_notice" => Some(&["profile"]),
        "free_tier.claim_nudge" => Some(&["profile", "kind"]),
        "free_tier.challenge_result" => Some(&["profile", "url", "attempt", "outcome"]),
        "shared_metrics.status" => Some(&["profile"]),
        "shared_metrics.set" => Some(&["profile", "enabled", "send", "first_run"]),
        "shared_metrics.slash_command" => Some(&["profile", "command", "session_id"]),
        "shared_metrics.startup_latency" => {
            Some(&["profile", "elapsed_ms", "surface", "launch_id"])
        }
        "shared_metrics.update_run" => Some(&[
            "profile",
            "outcome",
            "failed_stage",
            "mechanism",
            "duration_ms",
            "from_commit_date",
        ]),
        "shared_metrics.desktop_feature_use" => Some(&["profile", "area"]),
        "shared_metrics.desktop_friction" => Some(&["profile", "kind", "detail"]),
        "shared_metrics.desktop_onboarding" => Some(&["profile", "step", "event"]),
        "shared_metrics.desktop_dislike" => Some(&["profile", "signal", "target", "setting"]),
        "shared_metrics.desktop_daily" => {
            Some(&["profile", "day", "bot_count", "modes", "actions"])
        }
        "shared_metrics.desktop_long_frames" => Some(&["profile", "day", "frames", "visible_ms"]),
        method if method.starts_with("groups.") => crate::groups::allowed_keys(method),
        "learning.frames" => Some(&["cols", "rows", "frames"]),
        "learning.detail" | "learning.delete" => Some(&["id"]),
        "learning.edit" => Some(&["id", "content"]),
        "inbox.list" => Some(&["profile", "limit"]),
        "inbox.read" => Some(&["profile", "session_id", "read"]),
        "kanban.run" => Some(&["board", "task_id", "run_id", "claim_lock", "db"]),
        "a2a.forward" => Some(&["agent", "tenant", "peer", "context_id", "input_id", "text"]),
        "prompt.receipt" => Some(&["session_id", "admission_id", "include_result"]),
        "prompt.cancel" => Some(&["session_id", "admission_id"]),
        "prompt.resolve_unknown" => Some(&["session_id", "admission_id", "execution_generation"]),
        "prompt.steer_queued" => Some(&["session_id", "profile", "admission_id"]),
        "prompt.replace_queued" => Some(&[
            "session_id",
            "profile",
            "admission_id",
            "submission_id",
            "text",
            "attachments",
            "display_kind",
            "title_preview",
        ]),
        "pet.info" => Some(&["profile", "knownRevision"]),
        "pet.info.meta" | "pet.disable" | "pet.generate.status" => Some(&["profile"]),
        "pet.cells" => Some(&["profile", "state", "cols", "graphics", "terminal"]),
        "pet.gallery" => Some(&["profile", "localOnly"]),
        "pet.select" | "pet.remove" | "pet.export" => Some(&["profile", "slug"]),
        "pet.rename" => Some(&["profile", "slug", "name"]),
        "pet.thumb" => Some(&["profile", "slug", "url"]),
        "pet.scale" => Some(&["profile", "scale"]),
        "pet.cancel" => Some(&["profile", "token"]),
        "pet.generate" => Some(&[
            "profile",
            "prompt",
            "referenceImage",
            "count",
            "style",
            "provider",
        ]),
        "pet.hatch" => Some(&[
            "profile",
            "token",
            "name",
            "cancelToken",
            "index",
            "description",
            "prompt",
            "style",
            "provider",
        ]),
        "preview.restart" => Some(&["session_id", "profile", "url", "cwd", "context"]),
        "worker.register" => Some(&[
            "profile_id",
            "session_id",
            "execution_id",
            "generation",
            "pid",
            "birth",
            "secret",
            "kind",
        ]),
        "worker.adopt" => Some(&[
            "profile_id",
            "session_id",
            "execution_id",
            "generation",
            "pid",
            "birth",
            "secret",
        ]),
        "worker.persist" => Some(&[
            "profile_id",
            "session_id",
            "execution_id",
            "generation",
            "pid",
            "birth",
            "secret",
            "epoch",
            "sequence",
            "operation",
            "payload",
        ]),
        "prompt.submit" => Some(&[
            "session_id",
            "profile",
            "text",
            "submission_id",
            "input_id",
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

#[cfg(test)]
mod close_on_disconnect_tests {
    use super::*;

    async fn request(
        server: &RpcServer,
        peer: &Peer,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let frame = server
            .dispatch_for_peer(
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
                peer,
            )
            .await
            .response
            .expect("response frame");
        assert!(frame.get("error").is_none(), "{frame}");
        frame.get("result").cloned().expect("result value")
    }

    #[tokio::test]
    async fn close_peer_reaps_close_on_disconnect_sessions_and_keeps_others() {
        let dir = tempfile::tempdir().unwrap();
        let server = RpcServer::with_profile_backend(dir.path().to_path_buf());
        let (peer, _rx) = server.open_peer(32);
        let created = request(
            &server,
            &peer,
            1,
            "session.create",
            json!({"close_on_disconnect": true}),
        )
        .await;
        let flagged = created["session_id"].as_str().unwrap().to_owned();
        let created = request(&server, &peer, 2, "session.create", json!({})).await;
        let regular = created["session_id"].as_str().unwrap().to_owned();
        assert!(server.live_session(&flagged).is_some());
        assert!(server.live_session(&regular).is_some());
        server.close_peer(peer.id);
        assert!(server.live_session(&flagged).is_none());
        assert!(server.live_session(&regular).is_some());
    }

    #[tokio::test]
    async fn close_peer_keeps_a_session_while_another_client_is_attached() {
        let dir = tempfile::tempdir().unwrap();
        let server = RpcServer::with_profile_backend(dir.path().to_path_buf());
        let (peer_a, _rx_a) = server.open_peer(32);
        let (peer_b, _rx_b) = server.open_peer(32);
        let created = request(
            &server,
            &peer_a,
            1,
            "session.create",
            json!({"close_on_disconnect": true}),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_owned();
        let resumed = request(
            &server,
            &peer_b,
            2,
            "session.resume",
            json!({"session_id": session_id, "close_on_disconnect": true}),
        )
        .await;
        assert_eq!(resumed["session_id"], session_id);
        server.close_peer(peer_a.id);
        assert!(
            server.live_session(&session_id).is_some(),
            "second client keeps the session alive"
        );
        server.close_peer(peer_b.id);
        assert!(
            server.live_session(&session_id).is_none(),
            "last client disconnect reaps close_on_disconnect session"
        );
    }
}

#[cfg(test)]
mod enabled_toolset_tests {
    use super::enabled_toolset_names;

    #[test]
    fn default_cli_toolsets_are_the_ported_defaults() {
        assert_eq!(
            enabled_toolset_names("", "cli"),
            [
                "todo",
                "clarify",
                "memory",
                "skills",
                "cronjob",
                "delegation"
            ]
        );
    }

    #[test]
    fn explicit_empty_list_is_fail_closed_instead_of_all_enabled() {
        let raw = "platform_toolsets:\n  cli: []\n";
        assert!(enabled_toolset_names(raw, "cli").is_empty());
    }

    #[test]
    fn disabled_toolsets_and_restrictions_gate_enabled_names() {
        let raw = "platform_toolsets:\n  telegram: [discord, todo, memory]\nagent:\n  disabled_toolsets: '[\"memory\"]'\n";
        assert_eq!(enabled_toolset_names(raw, "telegram"), ["todo"]);

        let raw = "platform_toolsets:\n  discord: [discord, todo]\n";
        assert_eq!(enabled_toolset_names(raw, "discord"), ["discord", "todo"]);
    }

    #[test]
    fn composite_meta_expands_then_disabled_filter_applies() {
        let raw = "platform_toolsets:\n  cli: [hermes-cli]\nagent:\n  disabled_toolsets: [web]\n";
        let enabled = enabled_toolset_names(raw, "cli");
        assert!(!enabled.contains(&"web".to_owned()));
        assert!(enabled.contains(&"todo".to_owned()));
        assert!(enabled.contains(&"memory".to_owned()));
    }
}

#[cfg(test)]
mod reasoning_projection_tests {
    use super::project_messages;
    use hermes_contracts::Message;
    use serde_json::json;

    #[test]
    fn project_messages_forwards_readable_reasoning_and_skips_opaque_bytes() {
        let messages = vec![
            Message::User {
                content: "question".to_owned(),
            },
            Message::Assistant {
                content: "answer".to_owned(),
                reasoning: vec![
                    json!({"type": "thinking", "thinking": "readable plan", "signature": "sig"}),
                    json!({"type": "redacted_thinking", "data": "opaque"}),
                ],
            },
            Message::AssistantToolCalls {
                calls: Vec::new(),
                content: None,
                reasoning: vec![json!({"type": "thinking", "thinking": "tool plan"})],
            },
            Message::Assistant {
                content: "plain".to_owned(),
                reasoning: Vec::new(),
            },
        ];
        let projected = project_messages(&messages);
        assert_eq!(projected[1]["role"], "assistant");
        assert_eq!(projected[1]["text"], "answer");
        assert_eq!(projected[1]["reasoning"], "readable plan");
        assert_eq!(projected[2]["text"], "");
        assert_eq!(projected[2]["reasoning"], "tool plan");
        assert!(projected[3].get("reasoning").is_none(), "{}", projected[3]);
        assert_eq!(projected.len(), 4);
    }
}
