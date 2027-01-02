//! Profile-backed turn runner: builds the profile's model and tool set and
//! drives the existing runtime turn loop.
//!
//! The RPC layer depends only on [`TurnRunner`]; tests and specialized hosts can
//! substitute another implementation, while the default [`ProfileBackend`]
//! composes `hermes-config`, `hermes-providers`, `hermes-tools`,
//! `hermes-sqlite` and `hermes-runtime` exactly as the CLI/gateway adapters do.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use hermes_config::approval::ApprovalPolicy;
use hermes_config::model::{ModelConfig, parse_reasoning_effort_value};
use hermes_config::profile_config::{read_config, read_soul};
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_providers::{ApiMode, ChatModel, FixtureModel};
use hermes_providers::{auxiliary, custom as providers};
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, PromptChoice, SessionApprovals};
use hermes_runtime::clock::SystemClock;
use hermes_runtime::compaction::{self, CompactionGuard, CompactionPolicy, SummaryFailure};
use hermes_runtime::manual_compress::{self, ManualApply, ManualPlan};
use hermes_runtime::reliability::ReliabilityPolicy;
use hermes_runtime::subagent::{
    AutoResumePolicy, BackgroundSubagentRegistry, HostBackgroundRunner, SubagentHost,
};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model as _, PreludeStep, Session, SteerQueue, SummaryRoute,
    ToolDispatcher, ToolPreparation, TurnError, TurnInjection, TurnInput, TurnLimits,
    run_turn_steered_with_policy_and_injection,
};
use hermes_sqlite::{SqliteApprovalGrants, SqliteSession, SqliteSubagentJournal};
use hermes_tools::clarify::{ClarifyPrompt, ClarifyQuestion, ClarifyReply};
use hermes_tools::edit_approval::{EditApprovalPolicy, EditProposal};
use hermes_tools::terminal::background::Registry as ProcessRegistry;
use hermes_tools::workspace::Workspace;
use hermes_tools::{PromptIdentity, Tools, Toolset};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_PLATFORM: &str = "tui";
const DEFAULT_MAX_MODEL_CALLS: usize = 32;
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteInfo {
    pub model: String,
    pub provider: String,
}

/// Prompt bridge supplied by the host while a turn runs. The RPC server
/// implements this over server→client JSON-RPC requests; CLI/API adapters can
/// supply their own surface or leave it absent (fail-closed approvals and an
/// unavailable clarify tool).
#[async_trait]
pub trait PromptClient: Send + Sync {
    async fn approval(
        &self,
        session: &SessionId,
        request: &ApprovalRequest<'_>,
        timeout: Duration,
    ) -> PromptChoice;

    async fn clarify(
        &self,
        questions: &[ClarifyQuestion],
        timeout: Option<Duration>,
    ) -> ClarifyReply;

    /// One-string prompt (`sudo`, `secret`, `vault.unlock_prompt`, `vault.code`,
    /// `vault.save_login`). `None` means unavailable/declined/timed out/cancelled;
    /// `Some("")` is an explicit skip.
    async fn prompt_value(
        &self,
        _method: &str,
        _params: Value,
        _timeout: Duration,
    ) -> Option<String> {
        None
    }

    /// Best-effort MCP `notifications/progress` relay for tools running inside a turn.
    fn mcp_progress(&self, _update: &hermes_tools::mcp::ProgressUpdate) {}

    /// ACP pre-execution edit approval prompt. Hosts without an editor channel fail closed.
    async fn edit_approval(
        &self,
        _session: &SessionId,
        _proposal: &EditProposal,
        _timeout: Duration,
    ) -> PromptChoice {
        PromptChoice::Unavailable
    }
}

const SECRET_PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Bridge the interactive prompt client's `secret` server→client request into the synchronous
/// [`hermes_tools::skills_readiness::SecretCapture`] callback: prompt with the request metadata,
/// persist a non-empty answer to the profile `.env`, and fail closed on any unavailable/non-
/// interactive surface. Multi-thread runtime workers keep serving the client request while the
/// callback waits on a bounded helper runtime; current-thread runtimes skip (headless behavior).
fn prompt_secret_capture(
    profile: &Path,
    prompt: Arc<dyn PromptClient>,
) -> hermes_tools::skills_readiness::SecretCapture {
    let profile = profile.to_path_buf();
    Arc::new(move |request| {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return hermes_tools::skills_readiness::SecretCaptureResponse::skipped();
        };
        if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return hermes_tools::skills_readiness::SecretCaptureResponse::skipped();
        }
        let prompt = Arc::clone(&prompt);
        let params = json!({
            "env_var": request.name,
            "prompt": request.prompt,
            "metadata": {
                "skill_name": request.skill_name,
                "help": request.help,
                "required_for": request.required_for,
            },
        });
        let answer = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return None;
                    };
                    runtime.block_on(prompt.prompt_value("secret", params, SECRET_PROMPT_TIMEOUT))
                })
                .join()
                .ok()
                .flatten()
        });
        let Some(value) = answer
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        else {
            return hermes_tools::skills_readiness::SecretCaptureResponse::skipped();
        };
        match hermes_config::env_file::set_env_value(&profile, &request.name, &value) {
            Ok(()) => hermes_tools::skills_readiness::SecretCaptureResponse::stored(),
            Err(_) => hermes_tools::skills_readiness::SecretCaptureResponse {
                success: false,
                skipped: false,
            },
        }
    })
}

/// One staged local attachment passed to the native backend for prompt admission metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnAttachment {
    pub path: String,
    pub mime_type: String,
    pub bytes: usize,
}

pub struct TurnRunRequest {
    pub session_id: SessionId,
    pub cwd: String,
    pub source: String,
    pub title: Option<String>,
    pub text: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Explicit service-tier word (`normal`, `fast`, `auto`, `cold`, `ultrafast`); `None`
    /// inherits the profile's `agent.service_tier` default.
    pub service_tier: Option<String>,
    pub steer: SteerQueue,
    pub prompts: Option<Arc<dyn PromptClient>>,
    /// Session-local MCP server specs (for example ACP editor `mcpServers`) merged into this
    /// turn's MCP selection without persisting them to profile config.
    pub mcp_servers: Vec<(String, hermes_tools::mcp::ServerConfig)>,
    /// Staged attachment metadata (ACP editor images) carried for prompt admission/runner hosts.
    pub attachments: Vec<TurnAttachment>,
    /// ACP edit-approval mode for this turn; `None` leaves ordinary host approval behavior.
    pub edit_approval: Option<EditApprovalPolicy>,
    /// Whether a `setup_beat` card is currently open for this session (suppresses the
    /// onboarding turn note while the card waits for its answer).
    pub onboarding_card_waiting: bool,
}

/// Manual `session.compress` request passed to [`TurnRunner::compress`]. The transcript is the
/// caller's current view; backends may replace it with their own stored transcript.
#[derive(Clone, Debug)]
pub struct CompressRunRequest {
    pub session_id: SessionId,
    pub cwd: String,
    pub source: String,
    pub transcript: Vec<Message>,
    pub focus_topic: Option<String>,
}

/// Bounded result of one manual compression (`session.compress` / `/compress`).
#[derive(Clone, Debug)]
pub struct CompressOutcome {
    /// `compressed`, `aborted` or `preview`.
    pub status: String,
    pub removed: usize,
    pub before_messages: usize,
    pub after_messages: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub summary: Value,
    pub compressed: bool,
    pub message: Option<String>,
    pub preview_lines: Option<Vec<String>>,
    pub messages: Option<Vec<Message>>,
}

#[derive(Default)]
pub struct TurnOutcome {
    pub response: String,
    pub usage: TokenUsage,
    pub model: String,
    pub provider: String,
    pub transcript: Option<Vec<Message>>,
}

pub struct TurnFailure {
    pub cancelled: bool,
    pub message: String,
    pub transcript: Option<Vec<Message>>,
}

impl TurnFailure {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            cancelled: false,
            message: message.into(),
            transcript: None,
        }
    }
}

#[async_trait]
pub trait TurnRunner: Send + Sync {
    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<TurnOutcome, TurnFailure>;

    /// Profile-default route used for session snapshots before a turn builds a model.
    fn route_info(&self) -> RouteInfo {
        RouteInfo::default()
    }

    /// Drain process completion notices owned by `session_id` at a turn boundary.
    fn drain_turn_notifications(&self, _session_id: &str) -> Vec<(Value, String)> {
        Vec::new()
    }

    /// Invoke one plugin/shell lifecycle hook for RPC session and command events.
    async fn invoke_hook(&self, _name: &str, _payload: Value) -> Vec<Value> {
        Vec::new()
    }

    /// Observer for `pre_auxiliary_call` / `post_auxiliary_call` on auxiliary LLM calls, when
    /// the profile's plugin/shell hook runtime is already loaded.
    fn auxiliary_call_observer(
        &self,
    ) -> Option<Arc<dyn hermes_runtime::auxiliary_hooks::AuxiliaryCallObserver>> {
        None
    }

    /// Language-pack layers dynamically registered by the profile's loaded plugin host
    /// (`ctx.register_locale` / `register_locale_dir`); empty when no host has been loaded yet.
    async fn plugin_locale_registrations(
        &self,
    ) -> Vec<hermes_tools::plugins::PluginLocaleRegistration> {
        Vec::new()
    }

    /// Run one bounded manual context compression (`session.compress`).
    async fn compress(
        &self,
        _request: CompressRunRequest,
    ) -> std::result::Result<CompressOutcome, String> {
        Err("session compression is not supported by this backend".to_owned())
    }

    /// Background processes owned by `session_id` (`process.list`), in the registry wire shape.
    fn process_list(&self, _session_id: &str) -> Option<Value> {
        None
    }

    /// Kill one background process owned by `session_id` (`process.kill`), in the registry
    /// snapshot shape (`status: "killed" | "already_exited" | "not_found" | "error"`).
    async fn process_kill(&self, _session_id: &str, _process_id: &str) -> Option<Value> {
        None
    }

    /// Kill every background process owned by `session_id` (`process.stop`), returning the count.
    fn process_stop(&self, _session_id: &str) -> Option<usize> {
        None
    }

    /// Registry-wide background process summary (`agents.list`).
    fn process_summary(&self) -> Option<Vec<Value>> {
        None
    }
}

/// Default runner for one profile's `sessions.sqlite3` and config.
pub struct ProfileBackend {
    profile_root: PathBuf,
    fixture: Option<PathBuf>,
    platform: String,
    timeout: Duration,
    /// Shared across RPC turns for this profile so background processes outlive one turn.
    processes: Arc<ProcessRegistry>,
    /// Shared with [`crate::RpcServer`] so `subagent.*` methods see the registry the turn's
    /// `delegate_task` tool dispatches into.
    subagent_registry_slot: Option<Arc<std::sync::Mutex<Option<Arc<BackgroundSubagentRegistry>>>>>,
    subagent_runner: std::sync::Mutex<Option<Arc<HostBackgroundRunner>>>,
    /// Shared with [`crate::RpcServer`] so `delegation.pause` reaches the registry's spawn gate.
    delegation_pause: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Shared host/UI registry for server-initiated MCP sampling/elicitation requests.
    mcp_host: Option<Arc<hermes_tools::mcp::HostInteractiveRegistry>>,
    /// `--accept-hooks` (ACP) propagated to the runtime shell-hook layer.
    accept_hooks: bool,
    /// Lazily loaded profile plugin/shell-hook runtime (shared by RPC turns and session hooks).
    hook_runtime: tokio::sync::OnceCell<Arc<hermes_tools::plugins::ProfileHookRuntime>>,
}

impl ProfileBackend {
    pub fn new(profile_root: PathBuf) -> Self {
        let processes = Arc::new(ProcessRegistry::for_profile(&profile_root));
        processes.set_async_notifications(true);
        Self {
            profile_root,
            fixture: None,
            platform: DEFAULT_PLATFORM.to_owned(),
            timeout: DEFAULT_TURN_TIMEOUT,
            processes,
            subagent_registry_slot: None,
            subagent_runner: std::sync::Mutex::new(None),
            delegation_pause: None,
            mcp_host: None,
            accept_hooks: false,
            hook_runtime: tokio::sync::OnceCell::new(),
        }
    }

    pub fn with_accept_hooks(mut self, accept_hooks: bool) -> Self {
        self.accept_hooks = accept_hooks;
        self
    }

    /// Update `--accept-hooks` before or after fixture wiring without dropping the fixture.
    pub fn set_accept_hooks(&mut self, accept_hooks: bool) {
        self.accept_hooks = accept_hooks;
    }

    pub async fn hook_runtime(&self) -> Arc<hermes_tools::plugins::ProfileHookRuntime> {
        Arc::clone(
            self.hook_runtime
                .get_or_init(|| async {
                    Arc::new(
                        hermes_tools::plugins::ProfileHookRuntime::load_profile(
                            &self.profile_root,
                            self.accept_hooks,
                        )
                        .await,
                    )
                })
                .await,
        )
    }

    pub fn with_fixture(mut self, fixture: PathBuf) -> Self {
        self.fixture = Some(fixture);
        self
    }

    pub fn with_mcp_host(
        mut self,
        registry: Arc<hermes_tools::mcp::HostInteractiveRegistry>,
    ) -> Self {
        self.mcp_host = Some(registry);
        self
    }

    pub fn with_subagent_registry_slot(
        mut self,
        slot: Arc<std::sync::Mutex<Option<Arc<BackgroundSubagentRegistry>>>>,
    ) -> Self {
        self.subagent_registry_slot = Some(slot);
        self
    }

    /// Share the RPC `delegation.pause` flag with registries this backend creates.
    pub fn with_delegation_pause(mut self, pause: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.delegation_pause = Some(pause);
        self
    }

    fn subagent_registry(
        &self,
        host: Arc<dyn SubagentHost>,
        root: &Path,
    ) -> Arc<BackgroundSubagentRegistry> {
        let policy = hermes_config::profile_config::read_config(root)
            .ok()
            .and_then(|source| {
                hermes_config::delegation::DelegationConfig::parse_for_profile(root, &source).ok()
            })
            .unwrap_or_default();
        let auto_resume = AutoResumePolicy {
            enabled: policy.auto_resume,
            deadline_seconds: policy.auto_resume_deadline_minutes * 60.0,
            ..AutoResumePolicy::default()
        };
        let Some(slot) = &self.subagent_registry_slot else {
            let runner = Arc::new(HostBackgroundRunner::new(host));
            let registry =
                BackgroundSubagentRegistry::new(runner, Arc::new(SystemClock), root.to_path_buf())
                    .with_journal(Arc::new(SqliteSubagentJournal::new(root.to_path_buf())))
                    .with_auto_resume_policy(auto_resume);
            return Arc::new(match &self.delegation_pause {
                Some(flag) => registry.with_spawn_pause_flag(Arc::clone(flag)),
                None => registry,
            });
        };
        let mut slot_guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = slot_guard.as_ref() {
            if let Some(runner) = self
                .subagent_runner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                runner.set_host(host);
            }
            return Arc::clone(existing);
        }
        let runner = Arc::new(HostBackgroundRunner::new(host));
        let registry = BackgroundSubagentRegistry::new(
            Arc::clone(&runner) as Arc<dyn hermes_runtime::subagent::BackgroundSubagentRunner>,
            Arc::new(SystemClock),
            root.to_path_buf(),
        )
        .with_journal(Arc::new(SqliteSubagentJournal::new(root.to_path_buf())))
        .with_auto_resume_policy(auto_resume);
        let registry = Arc::new(match &self.delegation_pause {
            Some(flag) => registry.with_spawn_pause_flag(Arc::clone(flag)),
            None => registry,
        });
        *self
            .subagent_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runner);
        *slot_guard = Some(Arc::clone(&registry));
        registry
    }

    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = platform.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn parse_config(&self) -> Result<ModelConfig, String> {
        let raw = read_config(&self.profile_root).map_err(|error| format!("{error:#}"))?;
        ModelConfig::parse_for_profile(&self.profile_root, &raw)
            .map_err(|error| format!("{error:#}"))
    }

    fn route_info_for_config(&self, config: &ModelConfig) -> RouteInfo {
        if self.fixture.is_some() {
            return RouteInfo {
                model: "(scripted fixture)".to_owned(),
                provider: "fixture".to_owned(),
            };
        }
        let custom =
            providers::main_route_for_profile(Some(&self.profile_root), config, None, None);
        let provider = custom
            .as_ref()
            .map(|route| route.provider.clone())
            .or_else(|| {
                config
                    .provider
                    .clone()
                    .filter(|name| !name.eq_ignore_ascii_case("auto"))
            })
            .unwrap_or_default();
        let model = config
            .model
            .clone()
            .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
            .unwrap_or_default();
        RouteInfo { model, provider }
    }
}

#[async_trait]
impl TurnRunner for ProfileBackend {
    fn route_info(&self) -> RouteInfo {
        self.parse_config()
            .map(|config| self.route_info_for_config(&config))
            .unwrap_or_default()
    }

    fn drain_turn_notifications(&self, session_id: &str) -> Vec<(Value, String)> {
        self.processes.drain_for_turn(session_id, false)
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hook_runtime().await.invoke_hook(name, payload).await
    }

    async fn plugin_locale_registrations(
        &self,
    ) -> Vec<hermes_tools::plugins::PluginLocaleRegistration> {
        let Some(runtime) = self.hook_runtime.get() else {
            return Vec::new();
        };
        match runtime.plugin_host() {
            Some(host) => host.locale_registrations().await,
            None => Vec::new(),
        }
    }

    fn auxiliary_call_observer(
        &self,
    ) -> Option<Arc<dyn hermes_runtime::auxiliary_hooks::AuxiliaryCallObserver>> {
        let runtime = self.hook_runtime.get()?;
        let hooks: Arc<dyn hermes_runtime::TurnHooks> = runtime.clone();
        Some(Arc::new(
            hermes_runtime::auxiliary_hooks::TurnHooksAuxiliaryObserver::new(hooks),
        ))
    }

    fn process_list(&self, session_id: &str) -> Option<Value> {
        let view = self.processes.scoped_with_session(session_id, session_id);
        let mut value = view.list();
        if let Some(rows) = value.get_mut("processes").and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(object) = row.as_object_mut()
                    && !object.contains_key("output_tail")
                    && let Some(preview) = object.get("output_preview").cloned()
                {
                    object.insert("output_tail".to_owned(), preview);
                }
            }
        }
        Some(value)
    }

    async fn process_kill(&self, session_id: &str, process_id: &str) -> Option<Value> {
        let view = self.processes.scoped_with_session(session_id, session_id);
        Some(view.kill_with_source(process_id, "process.kill").await)
    }

    fn process_stop(&self, session_id: &str) -> Option<usize> {
        Some(self.processes.kill_owned_by(session_id, "process.stop"))
    }

    fn process_summary(&self) -> Option<Vec<Value>> {
        let listed = self.processes.list();
        let rows = listed
            .get("processes")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .map(|process| {
                        let command: String = process
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .chars()
                            .take(80)
                            .collect();
                        json!({
                            "session_id": process.get("session_id").cloned().unwrap_or(Value::Null),
                            "command": command,
                            "status": process.get("status").cloned().unwrap_or_else(|| json!("running")),
                            "uptime": process.get("uptime_seconds").cloned().unwrap_or_else(|| json!(0)),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(rows)
    }

    async fn compress(
        &self,
        request: CompressRunRequest,
    ) -> std::result::Result<CompressOutcome, String> {
        let session_request = TurnRunRequest {
            session_id: request.session_id.clone(),
            cwd: request.cwd.clone(),
            source: request.source.clone(),
            title: None,
            text: String::new(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: None,
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let prepared = self
            .prepare(&session_request, &mcp_context)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let Prepared {
            mut session,
            mut model,
            tools,
            compaction: policy,
            _plugin_host,
            ..
        } = prepared;
        let rows = session
            .load()
            .await
            .map_err(|error| format!("load session: {error}"))?;
        let persisted = session
            .compaction()
            .await
            .map_err(|error| format!("load compaction: {error}"))?;
        let stored_transcript = compaction::apply(rows.clone(), persisted.as_ref());
        let transcript = if stored_transcript.is_empty() {
            request.transcript.clone()
        } else {
            stored_transcript
        };
        let system_prompt = hermes_sqlite::stored_system_prompt(
            self.profile_root.clone(),
            request.session_id.clone(),
        )
        .await
        .map_err(|error| format!("load stored system prompt: {error}"))?
        .unwrap_or_default();
        let tool_definitions = tools.definitions().unwrap_or_default();
        let request_tokens = |messages: &[Message]| {
            compaction::estimate_request_tokens(messages, &system_prompt, &tool_definitions)
        };
        let before_count = transcript.len();
        let before_tokens = request_tokens(&transcript);
        let focus = request.focus_topic.clone().unwrap_or_default();
        let compress_request = manual_compress::parse_compress_args(&focus);
        if compress_request.aggressive {
            return Err(manual_compress::AGGRESSIVE_UNSUPPORTED.to_owned());
        }
        let redact_force = |text: &str| hermes_tools::redact::redact_sensitive_text(text, true);
        let feedback_json = |feedback: &manual_compress::ManualFeedback| {
            serde_json::json!({
                "noop": feedback.noop,
                "aborted": feedback.aborted,
                "refused_would_grow": feedback.refused_would_grow,
                "fallback_used": feedback.fallback_used,
                "headline": feedback.headline,
                "token_line": feedback.token_line,
                "note": feedback.note,
            })
        };
        let noop_feedback = || {
            manual_compress::summarize_manual_compression(
                &transcript,
                &transcript,
                before_tokens,
                before_tokens,
                &manual_compress::CompressionStateFlags::default(),
                &policy.redact,
                &redact_force,
            )
        };
        if before_count < manual_compress::MIN_MESSAGES {
            let feedback = noop_feedback();
            return Ok(CompressOutcome {
                status: "compressed".to_owned(),
                removed: 0,
                before_messages: before_count,
                after_messages: before_count,
                before_tokens,
                after_tokens: before_tokens,
                summary: feedback_json(&feedback),
                compressed: false,
                message: Some(feedback.headline),
                preview_lines: None,
                messages: Some(transcript),
            });
        }
        let prepared_manual = match manual_compress::prepare_manual(
            &transcript,
            &compress_request,
            &policy,
            before_tokens,
            request.session_id.as_str(),
        )? {
            ManualPlan::Preview(report) => {
                let feedback = noop_feedback();
                return Ok(CompressOutcome {
                    status: "preview".to_owned(),
                    removed: 0,
                    before_messages: before_count,
                    after_messages: before_count,
                    before_tokens,
                    after_tokens: before_tokens,
                    summary: feedback_json(&feedback),
                    compressed: false,
                    message: Some(report.lines.join("\n")),
                    preview_lines: Some(report.lines),
                    messages: Some(transcript),
                });
            }
            ManualPlan::NoChanges { before } => {
                let feedback = noop_feedback();
                return Ok(CompressOutcome {
                    status: "compressed".to_owned(),
                    removed: 0,
                    before_messages: before,
                    after_messages: before,
                    before_tokens,
                    after_tokens: before_tokens,
                    summary: feedback_json(&feedback),
                    compressed: false,
                    message: Some(feedback.headline),
                    preview_lines: None,
                    messages: Some(transcript),
                });
            }
            ManualPlan::Ready(prepared) => prepared,
        };
        let mut outcome = model
            .summarize_counted_on(SummaryRoute::Configured, &prepared_manual.request)
            .await;
        let mut access_carried = false;
        if let Err(error) = &outcome
            && model.has_distinct_summary_model()
        {
            let first = SummaryFailure::from_error(&**error);
            if !first.is_no_provider() {
                access_carried = CompactionGuard::is_access_failure(&first);
                outcome = model
                    .summarize_counted_on(SummaryRoute::Main, &prepared_manual.request)
                    .await;
            }
        }
        let summary_result = match outcome {
            Ok((summary, _usage)) => Ok(summary),
            Err(error) => Err(SummaryFailure::from_error(&*error)),
        };
        let mut guard = session
            .compaction_guard()
            .await
            .map_err(|error| format!("load compaction guard: {error}"))?
            .unwrap_or_default();
        let now = policy.now();
        let applied = manual_compress::finalize_manual(
            &prepared_manual,
            &policy,
            request.session_id.as_str(),
            summary_result,
            access_carried,
            &mut guard,
            now,
            |messages: &[Message]| request_tokens(messages),
            &redact_force,
        );
        session
            .save_compaction_guard(&guard)
            .await
            .map_err(|error| format!("save compaction guard: {error}"))?;
        match applied {
            ManualApply::Aborted { feedback } => Ok(CompressOutcome {
                status: "aborted".to_owned(),
                removed: 0,
                before_messages: before_count,
                after_messages: before_count,
                before_tokens,
                after_tokens: before_tokens,
                summary: feedback_json(&feedback),
                compressed: false,
                message: Some(feedback.headline),
                preview_lines: None,
                messages: Some(transcript),
            }),
            ManualApply::Refused { feedback } => Ok(CompressOutcome {
                status: "compressed".to_owned(),
                removed: 0,
                before_messages: before_count,
                after_messages: before_count,
                before_tokens,
                after_tokens: before_tokens,
                summary: feedback_json(&feedback),
                compressed: false,
                message: Some(feedback.headline),
                preview_lines: None,
                messages: Some(transcript),
            }),
            ManualApply::Committed {
                replacement,
                feedback,
            } => {
                let after_tokens = request_tokens(&replacement);
                if !rows.is_empty() {
                    session
                        .save_compaction(&compaction::Compaction {
                            covered: rows.len(),
                            messages: replacement.clone(),
                        })
                        .await
                        .map_err(|error| format!("save compaction: {error}"))?;
                }
                Ok(CompressOutcome {
                    status: "compressed".to_owned(),
                    removed: before_count.saturating_sub(replacement.len()),
                    before_messages: before_count,
                    after_messages: replacement.len(),
                    before_tokens,
                    after_tokens,
                    summary: feedback_json(&feedback),
                    compressed: true,
                    message: Some(feedback.headline.clone()),
                    preview_lines: None,
                    messages: Some(replacement),
                })
            }
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<TurnOutcome, TurnFailure> {
        let mcp_context = hermes_tools::mcp::SessionInteractiveContext::new();
        mcp_context.set_session_id(request.session_id.as_str());
        if let Some(host) = self.mcp_host.as_ref() {
            mcp_context.set_host_registry(Arc::clone(host));
        }
        let prepared = match self.prepare(&request, &mcp_context).await {
            Ok(prepared) => prepared,
            Err(error) => return Err(TurnFailure::failed(format!("{error:#}"))),
        };
        let Prepared {
            mut session,
            mut model,
            mut tools,
            max_model_calls,
            compaction,
            reliability,
            route,
            approval_timeout,
            clarify_timeout,
            _plugin_runtime,
            _plugin_host,
        } = prepared;
        let _keep_alive = (_plugin_runtime, _plugin_host);
        if let Some(prompt) = request.prompts.as_ref() {
            let hooks = tools.turn_hook_handle();
            tools = tools.with_clarify_prompt(
                hermes_tools::prompt_hooks::with_human_input_clarify_hooks(
                    Arc::new(ClientClarifyPrompt {
                        prompt: Arc::clone(prompt),
                        timeout: clarify_timeout,
                    }),
                    hooks,
                    "rpc",
                    request.session_id.as_str(),
                ),
            );
        }
        let onboarding_history = session.load().await.unwrap_or_default();
        let injection = if tools.has_tool("setup_beat") {
            onboarding_turn_injection(
                &self.profile_root,
                request.session_id.as_str(),
                &onboarding_history,
                request.onboarding_card_waiting,
            )
        } else {
            TurnInjection::default()
        };
        tools.begin_turn();
        let approvals = match SqliteApprovalGrants::open(self.profile_root.clone()).await {
            Ok(grants) => SessionApprovals::with_shared_grants(
                request.session_id.clone(),
                approval_timeout,
                Arc::new(grants),
            ),
            Err(_) => SessionApprovals::new(request.session_id.clone(), approval_timeout),
        };
        mcp_context.set_cancel(Some(cancel.clone()));
        let tools = ProfileTools {
            inner: tools,
            approvals,
            prompt: request.prompts.clone(),
            timeout: approval_timeout,
            cwd: request.cwd.clone(),
            edit_approval: request.edit_approval,
        };
        let result = run_turn_steered_with_policy_and_injection(
            &mut session,
            &mut model,
            &tools,
            TurnInput::New(request.text.clone()),
            events,
            cancel.clone(),
            TurnLimits {
                max_model_calls,
                timeout: self.timeout,
                compaction: Some(compaction),
                max_input_tokens: None,
            },
            Some(&request.steer),
            reliability,
            injection,
        )
        .await;
        let transcript = session.load().await.ok();
        let _ = hermes_sqlite::set_session_identity(
            self.profile_root.clone(),
            request.session_id.clone(),
            &request.source,
            Some(&request.cwd),
        )
        .await;
        match result {
            Ok(committed) => Ok(TurnOutcome {
                response: committed.response,
                usage: TokenUsage::default(),
                model: route.model,
                provider: route.provider,
                transcript,
            }),
            Err(error) => {
                let cancelled = matches!(error, TurnError::Cancelled) || cancel.is_cancelled();
                Err(TurnFailure {
                    cancelled,
                    message: if cancelled {
                        "turn cancelled".to_owned()
                    } else {
                        error.to_string()
                    },
                    transcript,
                })
            }
        }
    }
}

/// Onboarding per-turn inputs for an onboarding chat: a turn note while a card is closed
/// and history exists, and the scripted greeting/name-card prelude before the name beat
/// was shown (`agent/onboarding_session.py::onboarding_prelude` / `onboarding_turn_note`).
fn onboarding_turn_injection(
    profile: &Path,
    session_id: &str,
    history: &[Message],
    card_waiting: bool,
) -> TurnInjection {
    let Some(record) = hermes_tools::setup_beat::load_record(profile, session_id) else {
        return TurnInjection::default();
    };
    if !record.is_active() {
        return TurnInjection::default();
    }
    let history_json: Vec<Value> = history
        .iter()
        .map(|message| match message {
            Message::User { content } => json!({"role": "user", "content": content}),
            Message::Assistant { content, .. } => json!({"role": "assistant", "content": content}),
            Message::AssistantToolCalls { content, .. } => {
                json!({"role": "assistant", "content": content.clone().unwrap_or_default()})
            }
            Message::Tool { .. } => json!({"role": "tool", "content": ""}),
        })
        .collect();
    let turn_note = (!history.is_empty() && !card_waiting)
        .then(|| hermes_tools::onboarding_guidance::turn_note(&record))
        .filter(|note| !note.trim().is_empty());
    let prelude = hermes_tools::onboarding_guidance::onboarding_prelude(&record, &history_json)
        .map(|step| PreludeStep {
            content: step.content,
            name: step.tool.to_owned(),
            arguments: step.arguments,
        });
    TurnInjection { turn_note, prelude }
}

struct Prepared {
    session: SqliteSession,
    model: ChatModel,
    tools: Tools,
    max_model_calls: usize,
    compaction: CompactionPolicy,
    reliability: ReliabilityPolicy,
    route: RouteInfo,
    approval_timeout: Duration,
    clarify_timeout: Option<Duration>,
    /// Keeps the plugin/shell-hook runtime alive while the turn's plugin tools/hooks are in use.
    _plugin_runtime: Arc<hermes_tools::plugins::ProfileHookRuntime>,
    /// Keeps the plugin worker alive while the turn's plugin tools/skills are in use.
    _plugin_host: Option<Arc<hermes_tools::plugins::PluginHost>>,
}

struct ClientApprovalPrompt {
    prompt: Arc<dyn PromptClient>,
    timeout: Duration,
}

#[async_trait]
impl ApprovalPrompt for ClientApprovalPrompt {
    fn manages_timeout(&self) -> bool {
        // The RPC request deadline emits the request.cancel timeout event before returning
        // TimedOut; a competing outer timeout drops the future and would report "interrupted".
        true
    }

    async fn ask(&self, session: &SessionId, request: &ApprovalRequest<'_>) -> PromptChoice {
        self.prompt.approval(session, request, self.timeout).await
    }
}

struct ClientProgress {
    prompt: Arc<dyn PromptClient>,
}

impl hermes_tools::mcp::ProgressHandler for ClientProgress {
    fn on_progress(&self, update: &hermes_tools::mcp::ProgressUpdate) {
        self.prompt.mcp_progress(update);
    }
}

struct ClientClarifyPrompt {
    prompt: Arc<dyn PromptClient>,
    timeout: Option<Duration>,
}

#[async_trait]
impl ClarifyPrompt for ClientClarifyPrompt {
    async fn ask(&self, questions: &[ClarifyQuestion]) -> ClarifyReply {
        self.prompt.clarify(questions, self.timeout).await
    }
}

/// The profile tool set plus approval/clarify prompt routing, mirroring the
/// interactive CLI/gateway wrappers.
struct ProfileTools {
    inner: Tools,
    approvals: SessionApprovals<'static>,
    prompt: Option<Arc<dyn PromptClient>>,
    timeout: Duration,
    cwd: String,
    edit_approval: Option<EditApprovalPolicy>,
}

#[async_trait]
impl ToolDispatcher for ProfileTools {
    fn prepare(&self, call: &hermes_contracts::ToolCall) -> Result<ToolPreparation, AdapterError> {
        self.inner.prepare(call)
    }

    async fn approve_external(
        &self,
        session: &SessionId,
        call: &hermes_contracts::ToolCall,
    ) -> ApprovalDecision {
        if let Some(policy) = self.edit_approval {
            match hermes_tools::edit_approval::build_edit_proposal(
                &call.name,
                &call.arguments,
                Path::new(&self.cwd),
            ) {
                Ok(Some(proposal)) => {
                    if hermes_tools::edit_approval::should_auto_approve(
                        &proposal,
                        policy.into(),
                        Path::new(&self.cwd),
                    ) {
                        return ApprovalDecision::Approved;
                    }
                    let Some(prompt) = self.prompt.as_ref() else {
                        return ApprovalDecision::EditDenied;
                    };
                    let choice = tokio::time::timeout(
                        self.timeout,
                        prompt.edit_approval(session, &proposal, self.timeout),
                    )
                    .await;
                    return match choice {
                        Ok(PromptChoice::Once | PromptChoice::Session | PromptChoice::Always) => {
                            ApprovalDecision::Approved
                        }
                        _ => ApprovalDecision::EditDenied,
                    };
                }
                Ok(None) => {}
                Err(_) => return ApprovalDecision::EditDenied,
            }
        }
        let Some(prompt) = self.prompt.as_ref() else {
            return self.inner.approve_external(session, call).await;
        };
        if self.inner.is_terminal(call) {
            let adapter = hermes_tools::prompt_hooks::with_human_input_approval_hooks(
                Arc::new(ClientApprovalPrompt {
                    prompt: Arc::clone(prompt),
                    timeout: self.timeout,
                }),
                self.inner.turn_hook_handle(),
                "rpc",
                session.as_str(),
            );
            return self
                .inner
                .approve_terminal(session, call, Some((&self.approvals, adapter.as_ref())))
                .await;
        }
        if self.inner.uses_native_write_policy(call) {
            return ApprovalDecision::Approved;
        }
        let Some(profile) = self.inner.profile_for_approval(call) else {
            return self.inner.approve_external(session, call).await;
        };
        if hermes_tools::write_file::bypasses_prompt(profile).await {
            return ApprovalDecision::Approved;
        }
        let Some(request) = self.inner.external_request(call) else {
            return self.inner.approve_external(session, call).await;
        };
        let adapter = hermes_tools::prompt_hooks::with_human_input_approval_hooks(
            Arc::new(ClientApprovalPrompt {
                prompt: Arc::clone(prompt),
                timeout: self.timeout,
            }),
            self.inner.turn_hook_handle(),
            "rpc",
            session.as_str(),
        );
        let question = ApprovalRequest {
            tool_name: &request.tool,
            description: &request.description,
            scope: hermes_runtime::approval::ApprovalScope::Permanent(&request.rule),
        };
        self.approvals
            .decide(session, &question, Some(adapter.as_ref()))
            .await
    }

    fn rebuild_system_prompt(&self) -> Option<String> {
        self.inner.rebuild_system_prompt()
    }

    fn set_cancel(&self, cancel: CancellationToken) {
        self.inner.set_cancel(cancel);
    }

    fn verification_stop_nudge(&self, session_id: &str, attempts: usize) -> Option<String> {
        self.inner.verification_stop_nudge(session_id, attempts)
    }

    fn turn_hooks(&self) -> Option<&dyn hermes_runtime::TurnHooks> {
        self.inner.turn_hooks()
    }

    async fn invoke(
        &self,
        call: &hermes_contracts::ToolCall,
        history: &[Message],
    ) -> Result<String, AdapterError> {
        self.inner.invoke(call, history).await
    }
}

impl ProfileBackend {
    async fn prepare(
        &self,
        request: &TurnRunRequest,
        mcp_context: &Arc<hermes_tools::mcp::SessionInteractiveContext>,
    ) -> Result<Prepared> {
        let root = self.profile_root.clone();
        let (session, _) = SqliteSession::open_or_create(root.clone(), request.session_id.clone())
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open session")?;

        let raw_config = read_config(&root).context("read selected profile config")?;
        let mut config = ModelConfig::parse_for_profile(&root, &raw_config)
            .context("parse profile model settings")?;
        let explicit_provider = request
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_owned);
        if let Some(provider) = &explicit_provider {
            config.provider = Some(provider.clone());
        }
        let custom = providers::main_route_for_profile(Some(&root), &config, None, None);
        let builtin = if custom.is_none() {
            match explicit_provider.as_deref() {
                Some(provider) => providers::builtin_route(provider)
                    .map_err(anyhow::Error::msg)
                    .context("resolve provider override")?,
                None => None,
            }
        } else {
            None
        };
        let route = custom.or(builtin);
        let route = route.map(|route| route.with_session_id(Some(request.session_id.as_str())));

        let model_name = if self.fixture.is_some() {
            "(scripted fixture)".to_owned()
        } else {
            request
                .model
                .clone()
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty())
                .or_else(|| config.model.clone())
                .or_else(|| route.as_ref().and_then(|route| route.model.clone()))
                .context("set model.default in the selected profile")?
        };
        let provider_name = if self.fixture.is_some() {
            Some("fixture".to_owned())
        } else {
            route
                .as_ref()
                .map(|route| route.provider.clone())
                .or_else(|| {
                    config
                        .provider
                        .clone()
                        .filter(|name| !name.eq_ignore_ascii_case("auto"))
                })
        };

        if let Some(title) = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            && session.title().await.ok().flatten().is_none()
        {
            // A duplicate title is refused by the store; the create path keeps the
            // pending title rather than failing the first turn.
            let _ = session.set_title(title.to_owned()).await;
        }

        let mut toolsets = hermes_tools::dispatcher::platform_default_toolsets_for_profile(
            Some(&root),
            &raw_config,
            &self.platform,
        )
        .context("resolve platform toolsets")?;
        let selected = hermes_config::toolsets::platform_toolsets(&raw_config, &self.platform)
            .context("read platform toolsets")?;
        let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(&raw_config);
        let enabled = |name: &str| {
            hermes_config::toolsets::toolset_allowed_for_platform(name, &self.platform)
                && !disabled.is_disabled(name)
                && selected.as_ref().is_none_or(|names| {
                    names.iter().any(|candidate| {
                        candidate == name
                            || hermes_config::toolsets::is_platform_meta_toolset(
                                &self.platform,
                                candidate,
                            )
                    })
                })
        };
        // Session-source folding: desktop/TUI client surface toolsets, onboarding-chat fold-in
        // when the session has a run record, and platform-gated drops for non-desktop sessions.
        let session_source = if request.source.trim().is_empty() {
            self.platform.as_str()
        } else {
            request.source.trim()
        };
        let has_onboarding_record =
            hermes_tools::setup_beat::load_record(&root, request.session_id.as_str()).is_some();
        let folded = hermes_tools::toolset_scope::apply_session_toolset_folds(
            toolsets
                .iter()
                .map(|toolset| toolset.name().to_owned())
                .collect(),
            session_source,
            &disabled,
            has_onboarding_record,
        );
        toolsets = folded
            .into_iter()
            .filter_map(|name| Toolset::from_name(&name))
            .collect();
        let wants_workspace = enabled("file") || enabled("terminal") || enabled("code_execution");
        let workspace = wants_workspace
            .then(|| Workspace::open(Path::new(&request.cwd), &root).ok())
            .flatten();
        if workspace.is_some() {
            if enabled("file") && !toolsets.contains(&Toolset::FILE) {
                toolsets.push(Toolset::FILE);
            }
            if enabled("terminal") && !toolsets.contains(&Toolset::TERMINAL) {
                toolsets.push(Toolset::TERMINAL);
            }
            if enabled("code_execution") && !toolsets.contains(&Toolset::CODE_EXECUTION) {
                toolsets.push(Toolset::CODE_EXECUTION);
            }
        }
        let local_mcp: std::collections::BTreeMap<_, _> =
            request.mcp_servers.iter().cloned().collect();
        let mcp = hermes_tools::mcp::session_tools_with_context_and_servers(
            &root,
            &hermes_tools::mcp::McpSelection::Configured(selected.clone()),
            local_mcp,
            Some(Arc::clone(mcp_context)),
        )
        .await;
        for problem in &mcp.problems {
            // stdout carries protocol frames on the stdio transport.
            eprintln!("warning: {problem}");
        }
        let process_view = self
            .processes
            .scoped_with_session(request.session_id.as_str(), request.session_id.as_str());
        let plugin_runtime = self.hook_runtime().await;
        let project_cwd = (!request.cwd.trim().is_empty()).then(|| PathBuf::from(&request.cwd));
        let mut tools = Tools::new(self.fixture.is_some(), &toolsets, workspace, &root)
            .with_project_cwd(project_cwd)
            .with_mcp_tools(mcp.tools)
            .with_hosted_connectors(Arc::new(
                hermes_tools::hosted_connectors::PortalHostedConnectors::from_profile(&root),
            ));
        tools.scope_process_registry(&request.session_id);
        if session_source == "oneshot" {
            tools = tools.with_oneshot_footprint();
        }
        if let Some(prompt) = request.prompts.as_ref() {
            tools =
                tools.with_skill_secret_capture(prompt_secret_capture(&root, Arc::clone(prompt)));
        }
        let mut tools = plugin_runtime.attach_tools(&self.platform, tools).await;
        if let Some(manager) = hermes_tools::checkpoints::CheckpointManager::from_profile_config(
            &root,
            &raw_config,
            Some(request.session_id.as_str()),
        ) {
            tools = tools.with_checkpoint_manager(manager);
        }
        if let Some(search_config) = hermes_tools::deferral::config_from_yaml(&raw_config) {
            tools = tools.with_tool_search(search_config);
        }
        let host_workspace_root = tools.workspace_root().map(PathBuf::from);
        let host_toolsets = tools.selected_toolsets();
        let host_mcp_tools = tools.mcp_tools();
        let host_approval_context = tools.approval_context();
        let fixture_schedule = self
            .fixture
            .as_ref()
            .and_then(|path| FixtureModel::open(path).ok())
            .and_then(|model| model.delegation_schedule());
        let (host_base_url, host_mode, host_api_key) = if self.fixture.is_some() {
            let base = config.base_url.clone().unwrap_or_default();
            let mode = ApiMode::resolve_for(
                provider_name.as_deref(),
                None,
                config.api_mode.as_deref(),
                &base,
                Some(&model_name),
            )
            .unwrap_or(ApiMode::ChatCompletions);
            (base, mode, None)
        } else {
            let base = route
                .as_ref()
                .map(|route| route.base_url.clone())
                .or_else(|| config.base_url.clone())
                .unwrap_or_default();
            let mode = match &route {
                Some(route) => route.mode,
                None => ApiMode::resolve_for(
                    provider_name.as_deref(),
                    None,
                    config.api_mode.as_deref(),
                    &base,
                    Some(&model_name),
                )
                .unwrap_or(ApiMode::ChatCompletions),
            };
            let key = route
                .as_ref()
                .map(|route| route.key.clone())
                .filter(|key| !key.is_empty());
            (base, mode, key)
        };
        let host: Arc<dyn SubagentHost> = Arc::new(hermes_tools::delegation::DelegationHost::new(
            hermes_tools::delegation::DelegationHostOptions {
                profile: root.clone(),
                workspace_root: host_workspace_root,
                workspace_state: root.clone(),
                toolsets: host_toolsets,
                mcp_tools: host_mcp_tools,
                depth: 0,
                parent_session_id: Some(request.session_id.to_string()),
                parent_model: model_name.clone(),
                parent_provider: provider_name.clone(),
                parent_base_url: host_base_url,
                parent_mode: host_mode,
                parent_api_key: host_api_key,
                fixture: fixture_schedule,
                compaction: None,
                approval_context: host_approval_context,
                process_registry: Some(process_view.clone()),
                hooks: Some(Arc::clone(&plugin_runtime) as Arc<dyn hermes_runtime::TurnHooks>),
            },
        ));
        let registry = self.subagent_registry(Arc::clone(&host), &root);
        tools = tools
            .with_process_registry(process_view)
            .with_delegation_host(host)
            .with_subagent_registry(registry);

        let soul = read_soul(&root).context("read profile SOUL.md")?;
        let static_system_prefix = tools.static_system_prefix(soul.as_deref());
        let identity = PromptIdentity::new(
            Some(model_name.clone()),
            provider_name.clone(),
            &self.platform,
        );
        tools.set_prompt_identity(identity);
        if let Some(pin) =
            hermes_sqlite::stored_session_tool_pin(root.clone(), request.session_id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read session tools pin")?
        {
            let outcome = tools
                .apply_tool_pin(Some(&pin))
                .map_err(anyhow::Error::new)
                .context("restore session tools pin")?;
            if let Some(persist) = outcome.persist {
                hermes_sqlite::pin_session_tool_pin(
                    root.clone(),
                    request.session_id.clone(),
                    persist,
                )
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("persist session tools pin")?;
            }
        }
        let system_prompt =
            match hermes_sqlite::stored_system_prompt(root.clone(), request.session_id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read stored session system prompt")?
            {
                Some(stored) => Some(stored),
                None => {
                    let fresh = tools
                        .rebuilt_system_prompt_with_soul(soul)
                        .or_else(|| tools.system_prompt(None))
                        .filter(|prompt| !prompt.is_empty());
                    match fresh {
                        Some(fresh) => Some(
                            hermes_sqlite::pin_system_prompt(
                                root.clone(),
                                request.session_id.clone(),
                                fresh,
                            )
                            .await
                            .map_err(anyhow::Error::from_boxed)
                            .context("persist session system prompt")?,
                        ),
                        None => None,
                    }
                }
            };
        let definitions = tools.definitions().context("build tool definitions")?;
        let local_trigger_tokens = Some(compaction_policy_from_config(&config).threshold_tokens());
        let has_history = session.has_messages().await.unwrap_or(false);
        let tier_base_url = route
            .as_ref()
            .map(|route| route.base_url.clone())
            .or_else(|| config.base_url.clone());
        let model = if let Some(fixture) = &self.fixture {
            ChatModel::Fixture(FixtureModel::open(fixture)?)
        } else {
            let base_url = route
                .as_ref()
                .map(|route| route.base_url.clone())
                .or_else(|| config.base_url.clone())
                .context("set model.base_url in the selected profile")?;
            let mode = match route.as_ref() {
                Some(route) => route.mode,
                None => ApiMode::resolve_for(
                    config.provider.as_deref(),
                    None,
                    config.api_mode.as_deref(),
                    &base_url,
                    Some(&model_name),
                )?,
            };
            let main_reasoning = match request.reasoning_effort.as_deref() {
                Some(effort) => Some(
                    parse_reasoning_effort_value(effort)
                        .with_context(|| format!("invalid reasoning_effort: {effort}"))?,
                ),
                None => config.reasoning_for_model(&model_name),
            };
            let built = providers::build(providers::Build {
                base_url: &base_url,
                model: model_name.clone(),
                mode,
                stream: true,
                definitions,
                session_system_prompt: system_prompt.clone(),
                system_prompt,
                static_system_prefix,
                provider: provider_name.as_deref(),
                session_source: Some(&request.source),
                custom_providers: Some(&config.custom_providers),
                cache_ttl: config.cache_ttl,
                route_ttl_ceilings: &config.route_ttl_ceilings,
                reasoning: main_reasoning,
            })?
            .with_native_options(&config.native);
            let built = match &route {
                Some(route) => providers::finish(built, route)?,
                None => built,
            };
            let built = built
                .with_session_scope(Some(request.session_id.as_str()))
                .with_profile_rejected_thinking(&root);
            let pool_key =
                hermes_providers::pool::route_pool_key(config.provider.as_deref(), route.as_ref());
            let built =
                built.with_pool(hermes_providers::pool::lease(&root, pool_key.as_deref()))?;
            let built = built.with_error_classification_hook(
                plugin_runtime
                    .plugin_host()
                    .cloned()
                    .map(|host| host as Arc<dyn hermes_providers::pool::ErrorClassificationHook>),
            );
            let mut built = auxiliary::apply_for_native_with_headers_and_trigger(
                &root,
                Some(request.session_id.as_str()),
                built,
                &model_name,
                &config.compression,
                &config.custom_providers,
                &config.native,
                &config.default_headers,
                local_trigger_tokens,
            );
            let tier_word = match request.service_tier.as_deref() {
                Some(word) => hermes_config::model::parse_service_tier(word).map(str::to_owned),
                None => config.service_tier.clone(),
            };
            let tier_wire = tier_word
                .filter(|word| word != "cold" || !has_history)
                .and_then(|word| {
                    hermes_providers::fast_mode::resolve_request_service_tier(
                        &word,
                        &model_name,
                        provider_name.as_deref().unwrap_or(""),
                        tier_base_url.as_deref(),
                    )
                    .map(str::to_owned)
                });
            built.set_service_tier(tier_wire);
            built
        };
        let max_model_calls = config.max_turns.unwrap_or(DEFAULT_MAX_MODEL_CALLS);
        let mut compaction = compaction_policy_from_config(&config);
        compaction.archive_root = Some(self.profile_root.clone());
        let approval_timeout = Duration::from_secs(
            ApprovalPolicy::parse(&raw_config)
                .map(|policy| policy.timeout)
                .unwrap_or(300),
        );
        let clarify_timeout = hermes_config::document::merged_config(&raw_config)
            .ok()
            .and_then(|config| {
                hermes_config::document::get_path(&config, "agent.clarify_timeout")
                    .ok()
                    .flatten()
                    .cloned()
            })
            .and_then(|value| value.as_i64())
            .map(|seconds| (seconds > 0).then(|| Duration::from_secs(seconds as u64)))
            .unwrap_or(Some(Duration::from_secs(300)));
        let reliability = ReliabilityPolicy {
            empty: hermes_runtime::reliability::EmptyResponsePolicy {
                guard_enabled: config.empty_response_guard.enabled,
                cost_threshold_usd: config.empty_response_guard.cost_threshold_usd,
                ..hermes_runtime::reliability::EmptyResponsePolicy::upstream()
            },
            ..ReliabilityPolicy::default()
        }
        .with_reasoning_redactor(hermes_tools::redact::reasoning_redactor_for_profile(
            &self.profile_root,
        ));
        let mut hook_layers = plugin_runtime.turn_hook_layers();
        let turn_hooks: Option<Arc<dyn hermes_runtime::TurnHooks>> = if hook_layers.is_empty() {
            None
        } else if hook_layers.len() == 1 {
            Some(hook_layers.remove(0))
        } else {
            Some(Arc::new(
                hermes_tools::memory_turn::CompositeTurnHooks::new(hook_layers),
            ))
        };
        if let Some(prompt) = request.prompts.as_ref() {
            mcp_context.set_clarify(hermes_tools::prompt_hooks::with_human_input_clarify_hooks(
                Arc::new(ClientClarifyPrompt {
                    prompt: Arc::clone(prompt),
                    timeout: clarify_timeout,
                }),
                turn_hooks.clone(),
                "rpc",
                request.session_id.as_str(),
            ));
            mcp_context.set_approval(hermes_tools::prompt_hooks::with_human_input_approval_hooks(
                Arc::new(ClientApprovalPrompt {
                    prompt: Arc::clone(prompt),
                    timeout: approval_timeout,
                }),
                turn_hooks.clone(),
                "rpc",
                request.session_id.as_str(),
            ));
            mcp_context.set_progress(Arc::new(ClientProgress {
                prompt: Arc::clone(prompt),
            }));
        }
        if let Some(hooks) = turn_hooks {
            tools = tools.with_turn_hooks(hooks);
        }
        Ok(Prepared {
            session,
            model,
            tools,
            max_model_calls,
            compaction,
            reliability,
            route: RouteInfo {
                model: model_name,
                provider: provider_name.unwrap_or_default(),
            },
            approval_timeout,
            clarify_timeout,
            _plugin_host: plugin_runtime.plugin_host().cloned(),
            _plugin_runtime: plugin_runtime,
        })
    }
}

/// Build the runtime compaction policy from the profile model/compression config. Shared by
/// `prepare` (native compaction local trigger) and the turn limits.
fn compaction_policy_from_config(config: &hermes_config::model::ModelConfig) -> CompactionPolicy {
    let compression = &config.compression;
    let defaults = CompactionPolicy::default();
    CompactionPolicy {
        enabled: compression.enabled.unwrap_or(true),
        threshold_percent: compression.threshold.unwrap_or(defaults.threshold_percent),
        threshold_tokens_cap: compression.threshold_tokens,
        protect_first_n: compression
            .protect_first_n
            .unwrap_or(defaults.protect_first_n),
        protect_last_n: compression
            .protect_last_n
            .unwrap_or(defaults.protect_last_n),
        abort_on_summary_failure: compression.abort_on_summary_failure.unwrap_or(false),
        context_length: config.context_length.unwrap_or(defaults.context_length),
        max_tokens: config.max_tokens,
        tail_mode: hermes_runtime::compaction::TailMode::parse(
            compression.tail_mode.as_deref().unwrap_or("lean"),
        ),
        summary_target_ratio: compression
            .target_ratio
            .unwrap_or(defaults.summary_target_ratio),
        min_tail_user_messages: compression
            .min_tail_user_messages
            .unwrap_or(defaults.min_tail_user_messages),
        model_thresholds: compression.model_thresholds.clone(),
        model: config.model.clone(),
        provider: config.provider.clone(),
        micro_compact: compression.micro_compact.unwrap_or(false),
        micro_compact_every_n_turns: compression.micro_compact_every_n_turns.unwrap_or(1),
        micro_compact_defrag_threshold_tokens: compression
            .micro_compact_defrag_threshold_tokens
            .unwrap_or(defaults.micro_compact_defrag_threshold_tokens),
        codex_responses_native: compression.codex_responses_native.unwrap_or(false),
        codex_responses_compact_threshold: compression.codex_responses_compact_threshold,
        checkpoint_required: compression.checkpoint_required.unwrap_or(false),
        hygiene_hard_message_limit: compression
            .hygiene_hard_message_limit
            .unwrap_or(defaults.hygiene_hard_message_limit),
        hygiene_timeout_seconds: compression
            .hygiene_timeout_seconds
            .unwrap_or(defaults.hygiene_timeout_seconds),
        hygiene_total_ceiling_seconds: compression
            .hygiene_total_ceiling_seconds
            .unwrap_or(defaults.hygiene_total_ceiling_seconds),
        hygiene_failure_cooldown_seconds: compression
            .hygiene_failure_cooldown_seconds
            .unwrap_or(defaults.hygiene_failure_cooldown_seconds),
        hygiene_max_turn_hold_seconds: compression
            .hygiene_max_turn_hold_seconds
            .unwrap_or(defaults.hygiene_max_turn_hold_seconds),
        context_timeout_seconds: compression
            .context_timeout_seconds
            .unwrap_or(defaults.context_timeout_seconds),
        context_total_ceiling_seconds: compression
            .context_total_ceiling_seconds
            .unwrap_or(defaults.context_total_ceiling_seconds),
        today: chrono::Local::now().format("%Y-%m-%d").to_string(),
        ..defaults
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prepare_loads_plugin_skills_and_platform_scoped_tools() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:1/v1\n  default: test-model\nplatform_toolsets:\n  api_server: [skills]\nplugins:\n  isolation: host\n  enabled: [rpc-plugin]\n",
        )
        .unwrap();
        let plugin = root.join("plugins/rpc-plugin");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.yaml"),
            "name: rpc-plugin\nversion: 1.0.0\ndescription: rpc plugin fixture\n",
        )
        .unwrap();
        std::fs::write(
            plugin.join("SKILL.md"),
            "---\nname: guide\ndescription: RPC guide\n---\n# Guide\nBody.\n",
        )
        .unwrap();
        std::fs::write(
            plugin.join("__init__.py"),
            r#"
from pathlib import Path

def register(ctx):
    def echo(args):
        return "ok"
    ctx.register_tool(
        name="rpc_platform_tool",
        toolset="rpc_demo",
        schema={
            "name": "rpc_platform_tool",
            "description": "RPC platform tool",
            "parameters": {"type": "object", "properties": {}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["api_server"],
    )
    ctx.register_tool(
        name="rpc_other_tool",
        toolset="rpc_other",
        schema={
            "name": "rpc_other_tool",
            "description": "RPC other tool",
            "parameters": {"type": "object", "properties": {}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["telegram"],
    )
    ctx.register_skill(
        "guide",
        Path(__file__).parent / "SKILL.md",
        description="RPC guide",
        frontmatter={"name": "guide", "description": "RPC guide"},
    )
"#,
        )
        .unwrap();
        let backend = ProfileBackend::new(root.clone()).with_platform("api_server");
        let request = TurnRunRequest {
            session_id: SessionId::new_interactive(),
            cwd: root.display().to_string(),
            source: "tui".to_owned(),
            title: None,
            text: "hello".to_owned(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: None,
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert!(prepared.tools.has_tool("rpc_platform_tool"));
        assert!(!prepared.tools.has_tool("rpc_other_tool"));
        let listed = prepared
            .tools
            .invoke(
                &hermes_contracts::ToolCall {
                    id: "list-1".to_owned(),
                    name: "skills_list".to_owned(),
                    arguments: serde_json::json!({}),
                },
                &[],
            )
            .await
            .unwrap();
        assert!(listed.contains("rpc-plugin:guide"), "{listed}");
        if let Some(host) = prepared._plugin_host {
            host.shutdown().await;
        }
    }

    #[tokio::test]
    async fn prepare_applies_profile_and_request_service_tier_overrides() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  provider: openai\n  default: gpt-6.1-sol\n  base_url: https://api.openai.com/v1\nagent:\n  service_tier: fast\n",
        )
        .unwrap();
        let backend = ProfileBackend::new(root.clone()).with_platform("acp");
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let mut request = TurnRunRequest {
            session_id: SessionId::new_interactive(),
            cwd: root.display().to_string(),
            source: "acp".to_owned(),
            title: None,
            text: "hello".to_owned(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: None,
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), Some("priority"));
        drop(prepared);

        request.service_tier = Some("normal".to_owned());
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), None);
        drop(prepared);

        request.service_tier = Some("ultrafast".to_owned());
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), Some("ultrafast"));
        drop(prepared);

        request.service_tier = Some("cold".to_owned());
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), Some("priority"));
        drop(prepared);
        // A cold window only applies to a session with no prior history.
        {
            use hermes_runtime::Session as _;
            let (mut session, _) = hermes_sqlite::SqliteSession::open_or_create(
                root.clone(),
                request.session_id.clone(),
            )
            .await
            .unwrap();
            session
                .append(&[Message::User {
                    content: "prior".to_owned(),
                }])
                .await
                .unwrap();
        }
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), None);
    }

    #[tokio::test]
    async fn fixture_prepare_with_service_tier_keeps_fixture_model() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "agent:\n  service_tier: ultrafast\n",
        )
        .unwrap();
        let fixture = root.join("fixture.json");
        std::fs::write(&fixture, "[]").unwrap();
        let backend = ProfileBackend::new(root.clone()).with_fixture(fixture);
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let request = TurnRunRequest {
            session_id: SessionId::new_interactive(),
            cwd: root.display().to_string(),
            source: "acp".to_owned(),
            title: None,
            text: "hello".to_owned(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: Some("fast".to_owned()),
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.model.service_tier(), None);
    }

    #[tokio::test]
    async fn oneshot_source_swaps_delegate_schema_and_drops_clarify() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  default: fixture-model\nplatform_toolsets:\n  tui: [delegation, clarify]\n",
        )
        .unwrap();
        let fixture = root.join("fixture.json");
        std::fs::write(&fixture, "[]").unwrap();
        let backend = ProfileBackend::new(root.clone()).with_fixture(fixture);
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let mut request = TurnRunRequest {
            session_id: SessionId::new_interactive(),
            cwd: root.display().to_string(),
            source: "oneshot".to_owned(),
            title: None,
            text: "hello".to_owned(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: None,
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert!(!prepared.tools.has_tool("clarify"));
        let definitions = prepared.tools.definitions().unwrap();
        let delegate = definitions
            .iter()
            .find(|definition| definition["function"]["name"] == "delegate_task")
            .expect("delegate_task definition");
        let properties = delegate["function"]["parameters"]["properties"]
            .as_object()
            .unwrap();
        assert!(!properties.contains_key("action"));
        assert!(!properties.contains_key("background"));
        assert!(!properties.contains_key("subagent_id"));
        assert!(
            !delegate["function"]["description"]
                .as_str()
                .unwrap()
                .contains("live background children")
        );
        drop(prepared);
        // Interactive sources keep the full schema and clarify toolset.
        request.source = "tui".to_owned();
        let interactive = backend.prepare(&request, &mcp_context).await.unwrap();
        assert!(interactive.tools.has_tool("clarify"));
        let definitions = interactive.tools.definitions().unwrap();
        let delegate = definitions
            .iter()
            .find(|definition| definition["function"]["name"] == "delegate_task")
            .expect("delegate_task definition");
        assert!(
            delegate["function"]["parameters"]["properties"]
                .as_object()
                .unwrap()
                .contains_key("action")
        );
    }

    struct SecretPrompt {
        answer: Option<String>,
        calls: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    #[async_trait]
    impl PromptClient for SecretPrompt {
        async fn approval(
            &self,
            _session: &SessionId,
            _request: &ApprovalRequest<'_>,
            _timeout: Duration,
        ) -> PromptChoice {
            PromptChoice::Unavailable
        }

        async fn clarify(
            &self,
            _questions: &[ClarifyQuestion],
            _timeout: Option<Duration>,
        ) -> ClarifyReply {
            ClarifyReply {
                answers: std::collections::HashMap::new(),
                outcome: "undelivered".to_owned(),
                notice: None,
            }
        }

        async fn prompt_value(
            &self,
            method: &str,
            params: serde_json::Value,
            _timeout: Duration,
        ) -> Option<String> {
            assert_eq!(method, "secret");
            self.calls.lock().unwrap().push(params);
            self.answer.clone()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_secret_capture_requests_secret_persists_and_skips_empty() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let prompt: Arc<dyn PromptClient> = Arc::new(SecretPrompt {
            answer: Some("  sk-secret  ".to_owned()),
            calls: Arc::clone(&calls),
        });
        let capture = super::prompt_secret_capture(profile, prompt);
        let request = hermes_tools::skills_readiness::SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "RPC_SECRET_KEY".to_owned(),
            prompt: "Paste key".to_owned(),
            help: Some("Get one".to_owned()),
            required_for: None,
        };
        assert_eq!(
            capture(&request),
            hermes_tools::skills_readiness::SecretCaptureResponse::stored()
        );
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(env_text.contains("RPC_SECRET_KEY=sk-secret"), "{env_text}");
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["env_var"], "RPC_SECRET_KEY");
        assert_eq!(recorded[0]["prompt"], "Paste key");
        assert_eq!(recorded[0]["metadata"]["skill_name"], "demo");
        assert_eq!(recorded[0]["metadata"]["help"], "Get one");

        let empty_prompt: Arc<dyn PromptClient> = Arc::new(SecretPrompt {
            answer: None,
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let empty_capture = super::prompt_secret_capture(profile, empty_prompt);
        assert_eq!(
            empty_capture(&request),
            hermes_tools::skills_readiness::SecretCaptureResponse::skipped()
        );
    }

    #[test]
    fn prompt_secret_capture_fails_closed_without_a_multi_thread_runtime() {
        let temporary = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let prompt: Arc<dyn PromptClient> = Arc::new(SecretPrompt {
            answer: Some("never".to_owned()),
            calls: Arc::clone(&calls),
        });
        let capture = super::prompt_secret_capture(temporary.path(), prompt);
        let request = hermes_tools::skills_readiness::SecretCaptureRequest {
            skill_name: "demo".to_owned(),
            name: "RPC_HEADLESS_KEY".to_owned(),
            prompt: "Paste key".to_owned(),
            help: None,
            required_for: None,
        };
        assert_eq!(
            capture(&request),
            hermes_tools::skills_readiness::SecretCaptureResponse::skipped()
        );
        assert!(calls.lock().unwrap().is_empty());
        assert!(!temporary.path().join(".env").exists());
    }

    #[tokio::test]
    async fn prepare_pins_project_skill_discovery_to_request_cwd() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        let repo = temporary.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("skills/demo")).unwrap();
        std::fs::write(
            root.join("skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: profile\n---\nProfile body.\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/demo")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: project\n---\nProject body.\n",
        )
        .unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "model:\n  provider: openai\n  default: gpt-6.1-sol\n  base_url: https://api.openai.com/v1\nplatform_toolsets:\n  tui: [skills]\nskills:\n  trusted_project_dirs:\n    - {}\n",
                repo.display()
            ),
        )
        .unwrap();
        let backend = ProfileBackend::new(root.clone()).with_platform("tui");
        let request = TurnRunRequest {
            session_id: SessionId::new_interactive(),
            cwd: repo.display().to_string(),
            source: "tui".to_owned(),
            title: None,
            text: "hello".to_owned(),
            model: None,
            provider: None,
            reasoning_effort: None,
            service_tier: None,
            steer: SteerQueue::default(),
            prompts: None,
            mcp_servers: Vec::new(),
            attachments: Vec::new(),
            edit_approval: None,
            onboarding_card_waiting: false,
        };
        let mcp_context = Arc::new(hermes_tools::mcp::SessionInteractiveContext::new());
        let prepared = backend.prepare(&request, &mcp_context).await.unwrap();
        assert_eq!(prepared.tools.project_cwd(), Some(repo.as_path()));
        let rendered = prepared
            .tools
            .invoke(
                &hermes_contracts::ToolCall {
                    id: "view".to_owned(),
                    name: "skill_view".to_owned(),
                    arguments: serde_json::json!({"name": "demo"}),
                },
                &[],
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["description"], "project", "{rendered}");
        assert!(
            parsed["content"]
                .as_str()
                .unwrap()
                .contains("Project body."),
            "{rendered}"
        );
        if let Some(host) = prepared._plugin_host {
            host.shutdown().await;
        }
    }
}
