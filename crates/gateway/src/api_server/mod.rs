use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fmt;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::ServiceExt;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use hermes_config::model::{CacheTtl, ModelConfig};
use hermes_config::toolsets::platform_toolsets;
use hermes_contracts::ToolCall;
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_providers::ChatModel;
use hermes_providers::prompt_cache_lifecycle::ClockStore as _;
use hermes_providers::{ApiMode, auxiliary, custom as providers};
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, ApprovalScope, SessionApprovals};
use hermes_runtime::subagent::{
    AutoResumePolicy, BackgroundSubagentRegistry, BackgroundSubagentRunner, HostBackgroundRunner,
};
use hermes_runtime::{
    AdapterError, ApprovalDecision, CommittedTurn, Session, ToolDispatcher, ToolPreparation,
    TurnError, TurnInput, TurnLimits, run_turn_steered_with_policy, run_turn_with_policy,
};
use hermes_sqlite::{SessionNotFound, SqliteResponseStore, SqliteSession};
use hermes_tools::profile_config as profiles;
use hermes_tools::workspace::Workspace;
use hermes_tools::{Tools, Toolset};
use messages::{ChatRequestError, ChatTurn, coerce_request_bool, parse_chat_messages};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tower::Layer;

mod approval;
mod clarify;
mod cron_api;
mod dashboard;
mod idempotency;
mod memory_sessions;
mod messages;
pub mod platform;
mod prompt_cache_sessions;
mod responses;
mod review;
mod rooms;
mod runs;
mod sessions;
mod tool_progress;

use crate::continuity::{drain_refusal, drain_requested, read_runtime_status};
use approval::{ApprovalRegistry, RunGuard, SsePrompt, StreamApprovals};
use idempotency::IdempotencyCache;
use review::GatewayReviews;

/// The logical route name folded into idempotency cache keys, as upstream's `route`.
const CHAT_ROUTE: &str = "chat_completions";
/// Upstream `_MAX_SESSION_HEADER_LEN`.
const MAX_SESSION_HEADER_CHARS: usize = 256;

/// A finished buffered turn: session ID, reply text and usage.
struct CompletedTurn {
    session_id: String,
    answer: String,
    usage: TokenUsage,
    reasoning: String,
}

const MAX_REQUEST_BYTES: usize = 10_000_000;
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8642;
pub(crate) use crate::VERSION;

#[derive(Debug)]
struct RequestedSessionNotFound;

impl fmt::Display for RequestedSessionNotFound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("requested gateway session was not found")
    }
}

impl std::error::Error for RequestedSessionNotFound {}

/// Which session a chat request addresses.
enum RequestedSession {
    /// `X-Hermes-Session-Id`: the stored session must exist and supplies history.
    Explicit(hermes_contracts::SessionId),
    /// Derived from the conversation fingerprint when the header is absent.
    Implicit(hermes_contracts::SessionId),
    /// A `/v1/runs` body `session_id`: resumed when stored, created otherwise.
    Named(hermes_contracts::SessionId),
}

/// Upstream `implicit_api_session`: a deleted derived ID stays retired, so a new conversation
/// with the same opening moves to the next generation `api-<sha256(id + NUL + generation)>`.
async fn implicit_session_after_deletes(
    profile_root: PathBuf,
    base: hermes_contracts::SessionId,
) -> hermes_contracts::SessionId {
    let mut generation = 0u64;
    loop {
        let candidate = if generation == 0 {
            base.to_string()
        } else {
            let digest = Sha256::digest(format!("{}\0{generation}", base.as_str()).as_bytes());
            let hex: String = digest
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("api-{hex}")
        };
        let root = profile_root.clone();
        let id = candidate.clone();
        let tombstoned = tokio::task::spawn_blocking(move || {
            hermes_sqlite::session_tombstoned(&root, &id).unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if !tombstoned {
            return candidate.parse().expect("generated session IDs are valid");
        }
        generation = generation.saturating_add(1);
    }
}

/// Mirror upstream `_derive_chat_session_id`: `api-` plus the first 16 hex digits of
/// SHA-256 over the system prompt, a newline and the first user message.
fn derive_chat_session_id(
    system_prompt: Option<&str>,
    first_user: &str,
) -> hermes_contracts::SessionId {
    let seed = format!("{}\n{first_user}", system_prompt.unwrap_or(""));
    let digest = Sha256::digest(seed.as_bytes());
    let hex: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("api-{hex}")
        .parse()
        .expect("derived session IDs are valid")
}

/// Bounded in-process API metrics for `/health/detailed` (upstream adapter counters).
#[derive(Default)]
struct ApiMetrics {
    inner: Mutex<ApiMetricsInner>,
}

#[derive(Default)]
struct ApiMetricsInner {
    day: String,
    requests: u64,
    messages: u64,
    tokens: u64,
    last_request_at: Option<f64>,
    latency_ms: VecDeque<f64>,
}

const METRICS_LATENCY_SAMPLES: usize = 256;

impl ApiMetrics {
    fn today() -> String {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    }

    fn record(&self, usage: TokenUsage, latency_seconds: f64) {
        let day = Self::today();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.day != day {
            inner.day = day.clone();
            inner.requests = 0;
            inner.messages = 0;
            inner.tokens = 0;
            inner.last_request_at = None;
            inner.latency_ms.clear();
        }
        inner.day = day;
        inner.requests = inner.requests.saturating_add(1);
        inner.messages = inner.messages.saturating_add(1);
        inner.tokens = inner.tokens.saturating_add(
            usage
                .input_tokens
                .saturating_add(usage.output_tokens)
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens),
        );
        inner.last_request_at = Some(now_secs_f64());
        inner
            .latency_ms
            .push_back((latency_seconds * 1000.0).max(0.0));
        while inner.latency_ms.len() > METRICS_LATENCY_SAMPLES {
            inner.latency_ms.pop_front();
        }
    }

    fn snapshot(&self, active_runs: usize, stored_runs: usize) -> Value {
        let day = Self::today();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.day != day {
            inner.day = day.clone();
            inner.requests = 0;
            inner.messages = 0;
            inner.tokens = 0;
            inner.last_request_at = None;
            inner.latency_ms.clear();
        }
        inner.day = day.clone();
        let latency_p95_ms = if inner.latency_ms.is_empty() {
            Value::Null
        } else {
            let mut sorted: Vec<f64> = inner.latency_ms.iter().copied().collect();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let index = (((sorted.len() as f64) * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(sorted.len() - 1);
            json!(sorted[index])
        };
        let host = env::var("API_SERVER_HOST")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_HOST.to_owned());
        let port = env::var("API_SERVER_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        let heartbeat = iso_now();
        let iso = |stamp: Option<f64>| -> Value {
            stamp
                .and_then(|seconds| {
                    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds as i64, 0)
                        .map(|value| value.to_rfc3339())
                })
                .map_or(Value::Null, Value::String)
        };
        json!({
            "host": host,
            "port": port,
            "active_runs": active_runs,
            "stored_runs": stored_runs,
            "last_request_at": iso(inner.last_request_at),
            "last_heartbeat": heartbeat,
            "metrics_today": {
                "day": day,
                "requests": inner.requests,
                "messages": inner.messages,
                "tokens": inner.tokens,
                "latency_p95_ms": latency_p95_ms,
            },
        })
    }
}

fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Shared background-delegation registry + host runner for one gateway profile.
pub(crate) struct GatewaySubagents {
    registry: Arc<BackgroundSubagentRegistry>,
    runner: Arc<HostBackgroundRunner>,
}

impl GatewaySubagents {
    pub(crate) fn new(profile_root: &Path) -> Self {
        let policy = profiles::read_config(profile_root)
            .ok()
            .and_then(|source| {
                hermes_config::delegation::DelegationConfig::parse_for_profile(
                    profile_root,
                    &source,
                )
                .ok()
            })
            .unwrap_or_default();
        let runner = Arc::new(HostBackgroundRunner::unbound());
        let registry = Arc::new(
            BackgroundSubagentRegistry::new(
                Arc::clone(&runner) as Arc<dyn BackgroundSubagentRunner>,
                Arc::new(hermes_runtime::clock::SystemClock),
                profile_root.to_path_buf(),
            )
            .with_journal(Arc::new(hermes_sqlite::SqliteSubagentJournal::new(
                profile_root.to_path_buf(),
            )))
            .with_auto_resume_policy(AutoResumePolicy {
                enabled: policy.auto_resume,
                deadline_seconds: policy.auto_resume_deadline_minutes * 60.0,
                ..AutoResumePolicy::default()
            }),
        );
        Self { registry, runner }
    }

    pub(crate) fn registry(&self) -> &Arc<BackgroundSubagentRegistry> {
        &self.registry
    }
}

#[derive(Clone)]
struct GatewayState {
    api_key: Arc<str>,
    model_name: Arc<str>,
    profile_root: PathBuf,
    /// The profile this gateway serves, for `/p/<profile>/` route validation.
    profile_name: Option<String>,
    /// Digest of the profile and API key that namespaces idempotency keys.
    idempotency_scope: Arc<str>,
    /// Streamed turns that can be answered at `/v1/runs/{id}/approval`.
    approvals: Arc<ApprovalRegistry>,
    /// Pending clarify requests shared by streaming turns and the clarify answer route.
    clarify: Arc<crate::clarify::ClarifyRegistry>,
    /// Live `/v1/runs` event streams, plus the SQLite-backed keys and statuses.
    runs: Arc<runs::RunRegistry>,
    /// In-memory `Idempotency-Key` cache for buffered chat completions.
    idempotency: Arc<IdempotencyCache<CompletedTurn>>,
    /// In-memory `Idempotency-Key` cache for buffered session-chat turns.
    session_chat_idempotency: Arc<IdempotencyCache<sessions::CompletedSessionChat>>,
    /// In-memory `Idempotency-Key` cache for completed streamed session-chat turns.
    session_stream_idempotency: Arc<IdempotencyCache<sessions::CachedSessionStream>>,
    /// Responses API state in the profile's `response_store.db`.
    responses: Arc<SqliteResponseStore>,
    /// Single-flight locks for durable Responses idempotency keys.
    response_locks: Arc<responses::ResponseLocks>,
    /// Terminal background processes, alive across requests and scoped per session. Killed on
    /// shutdown (and when the last state clone drops).
    processes: Arc<hermes_tools::terminal::background::Registry>,
    /// Shared background-subagent registry (`delegate_task(background=true)` + RPC/HTTP controls).
    subagents: Arc<GatewaySubagents>,
    /// Per-session post-turn background reviewers.
    reviews: Arc<GatewayReviews>,
    /// Per-session external memory-provider managers parked across turns.
    memory_sessions: Arc<memory_sessions::ApiServerMemorySessions>,
    /// Per-session prompt-cache hosts parked across gateway turns.
    prompt_cache_sessions: Arc<prompt_cache_sessions::ApiServerPromptCacheSessions>,
    /// Dashboard authentication state, session cookies, WS tickets and bound-host guard.
    dashboard: Arc<dashboard::DashboardState>,
    /// Lightweight API-server metrics surfaced by `/health/detailed`.
    metrics: Arc<ApiMetrics>,
    /// JSON-RPC chat server shared by authenticated dashboard `/api/ws` connections.
    ws_chat: Arc<hermes_rpc::RpcServer>,
    /// Multi-viewer ACP relay shared by authenticated dashboard `/api/acp` connections.
    acp: Arc<hermes_acp::AcpServer>,
}

impl GatewayState {
    fn from_environment(profile_name: Option<&str>, profile_root: PathBuf) -> Result<Self> {
        // Apply this profile's enabled external secret sources before reading credentials, with
        // per-profile bookkeeping/revocation of any values a source stops supplying. Multiplex
        // gateways serve sibling profiles too, so reconcile every profile in this tree with its
        // own overlay/redaction scope and revoke removed profiles.
        let secret_tree =
            hermes_config::secret_sources::reconcile_profile_tree_builtin(&profile_root);
        for profile_summary in &secret_tree.profiles {
            for line in &profile_summary.status_lines {
                let _ = crate::logging::append(
                    &profile_summary.root,
                    "gateway.log",
                    "INFO",
                    "hermes.secret_sources",
                    "",
                    line.trim_start(),
                );
            }
        }
        if !secret_tree.revoked_names.is_empty() {
            let _ = crate::logging::append(
                &profile_root,
                "gateway.log",
                "INFO",
                "hermes.secret_sources",
                "",
                &format!(
                    "revoked {} external secret name(s) for {} removed profile(s)",
                    secret_tree.revoked_names.len(),
                    secret_tree.revoked_profiles.len()
                ),
            );
        }
        let api_key = hermes_config::credentials::get("API_SERVER_KEY").unwrap_or_default();
        ensure!(
            has_usable_api_key(&api_key),
            "API_SERVER_KEY is required and must be a non-placeholder secret of at least 16 characters"
        );
        let model_name = resolve_model_name(
            profile_name,
            hermes_config::credentials::get("API_SERVER_MODEL_NAME").as_deref(),
        );
        let idempotency_scope = idempotency::scope(profile_name, api_key.trim());
        let served_profile = profile_name
            .map(str::to_owned)
            .or_else(|| selected_profile_name(&profile_root));
        // Unreadable config keeps upstream's default cap, as `_resolve_api_server_int` does.
        let max_concurrent_runs = profiles::read_config(&profile_root)
            .ok()
            .and_then(|source| hermes_config::gateway::max_concurrent_runs(&source).ok())
            .unwrap_or(hermes_config::gateway::DEFAULT_MAX_CONCURRENT_RUNS);
        let processes = Arc::new(hermes_tools::terminal::background::Registry::for_profile(
            &profile_root,
        ));
        processes.set_async_notifications(true);
        let subagents = Arc::new(GatewaySubagents::new(&profile_root));
        if profile_root.join("sessions.sqlite3").exists() {
            let _ = hermes_sqlite::begin_runtime_epoch(
                &profile_root,
                &format!("gateway:{}", uuid::Uuid::new_v4().simple()),
            )
            .context("begin session authority epoch")?;
        }
        let memory_sessions = Arc::new(memory_sessions::ApiServerMemorySessions::from_profile(
            &profile_root,
        ));
        let dashboard = Arc::new(
            dashboard::DashboardState::from_environment(&profile_root)
                .context("initialize dashboard authentication")?,
        );
        dashboard.spawn_background_reapers();
        dashboard.configure_refresh_warmers(&profile_root);
        Ok(Self {
            api_key: Arc::from(api_key.trim()),
            model_name: Arc::from(model_name),
            profile_root: profile_root.clone(),
            idempotency_scope: Arc::from(idempotency_scope),
            profile_name: served_profile,
            approvals: Arc::new(ApprovalRegistry::with_queue(Arc::new(
                hermes_sqlite::SqliteApprovalQueue::open(&profile_root),
            ))),
            clarify: Arc::new(crate::clarify::ClarifyRegistry::new()),
            runs: Arc::new(
                runs::RunRegistry::durable(max_concurrent_runs, profile_root.clone())
                    .map_err(|error| anyhow::anyhow!("open the run store: {error}"))?,
            ),
            idempotency: Arc::new(IdempotencyCache::new()),
            session_chat_idempotency: Arc::new(IdempotencyCache::new()),
            session_stream_idempotency: Arc::new(IdempotencyCache::new()),
            responses: Arc::new(
                SqliteResponseStore::open(profile_root.clone())
                    .map_err(|error| anyhow::anyhow!("open the response store: {error}"))?,
            ),
            response_locks: Arc::default(),
            processes,
            subagents,
            reviews: Arc::default(),
            memory_sessions,
            prompt_cache_sessions: Arc::default(),
            dashboard,
            metrics: Arc::new(ApiMetrics::default()),
            ws_chat: Arc::new(hermes_rpc::RpcServer::with_profile_backend(
                profile_root.clone(),
            )),
            acp: Arc::new(hermes_acp::AcpServer::with_profile_backend(profile_root)),
        })
    }

    fn memory_turn_context(&self) -> MemoryTurnContext {
        MemoryTurnContext {
            sessions: Some(Arc::clone(&self.memory_sessions)),
            registry: Some(self.dashboard.memory_registry()),
            prompt_cache_sessions: Some(Arc::clone(&self.prompt_cache_sessions)),
        }
    }
}

/// Per-turn memory-provider services: the shared session cache plus the active provider
/// registry snapshot (native providers are not loaded by default).
#[derive(Clone, Default)]
struct MemoryTurnContext {
    sessions: Option<Arc<memory_sessions::ApiServerMemorySessions>>,
    registry: Option<hermes_tools::memory_provider::MemoryProviderRegistry>,
    prompt_cache_sessions: Option<Arc<prompt_cache_sessions::ApiServerPromptCacheSessions>>,
}

fn resolve_model_name(profile_name: Option<&str>, explicit: Option<&str>) -> String {
    explicit
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            profile_name
                .filter(|name| !matches!(*name, "default" | "custom"))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "hermes-agent".to_owned())
}

pub async fn run(profile_name: Option<&str>, profile_root: PathBuf) -> Result<()> {
    run_until(profile_name, profile_root, shutdown_signal()).await
}

/// Serve the API until `shutdown` completes.
pub async fn run_until<F>(
    profile_name: Option<&str>,
    profile_root: PathBuf,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    // Opens SQLite and probes the process table: keep both off the executor.
    let profile = profile_name.map(str::to_owned);
    let state = tokio::task::spawn_blocking(move || {
        GatewayState::from_environment(profile.as_deref(), profile_root)
    })
    .await??;
    let watcher_shutdown = CancellationToken::new();
    spawn_catalog_refresh_watcher(state.profile_root.clone(), watcher_shutdown.clone());
    spawn_cimd_config_watcher(state.profile_root.clone(), watcher_shutdown.clone());
    let host = hermes_config::credentials::get("API_SERVER_HOST")
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_HOST.to_owned());
    state.dashboard.configure_binding(&host);
    let port = hermes_config::credentials::get("API_SERVER_PORT")
        .and_then(|port| port.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let listener = match TcpListener::bind((host.as_str(), port)).await {
        Ok(listener) => listener,
        Err(error) => {
            let _ = crate::logging::append(
                &state.profile_root,
                "gateway.log",
                "ERROR",
                "gateway.platforms.api_server",
                "",
                &format!("[api_server] failed to bind {host}:{port}: {error}"),
            );
            return Err(error).with_context(|| format!("bind API gateway to {host}:{port}"));
        }
    };
    let address = listener.local_addr()?;
    println!("Gateway API listening at http://{address}");
    io::stdout().flush()?;
    let log_root = state.profile_root.clone();
    let model = state.model_name.clone();
    // Upstream api_server.py:4008 / :4049.
    let _ = crate::logging::append(
        &log_root,
        "gateway.log",
        "INFO",
        "gateway.platforms.api_server",
        "",
        &format!("[api_server] API server listening on http://{host}:{port} (model: {model})"),
    );
    let result = serve(listener, state, shutdown).await;
    watcher_shutdown.cancel();
    let _ = crate::logging::append(
        &log_root,
        "gateway.log",
        "INFO",
        "gateway.platforms.api_server",
        "",
        "[api_server] API server stopped",
    );
    result
}

/// Upstream `_model_catalog_refresh_watcher`: force-refresh configured remote catalogs on the
/// manifest TTL cadence and run the daily forced pricing prewarm. Default remote URLs stay
/// cache-only (only explicitly configured overrides are dialed); startup settles for 30 s first.
fn spawn_catalog_refresh_watcher(profile_root: PathBuf, shutdown: CancellationToken) {
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
        loop {
            let root = profile_root.clone();
            let interval = tokio::task::spawn_blocking(move || {
                let raw = profiles::read_config(&root).unwrap_or_default();
                let config = hermes_config::document::merged_config_for_profile(&root, &raw)
                    .unwrap_or_else(|_| json!({}));
                let _ =
                    hermes_providers::catalog_manifest::refresh_configured_catalogs(&root, &config);
                let _ = hermes_providers::live_pricing::maybe_daily_prewarm_profile_pricing(&root);
                hermes_providers::catalog_manifest::refresh_interval_seconds(&config)
            })
            .await
            .unwrap_or(1200.0);
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs_f64(interval.max(60.0))) => {}
            }
        }
    });
}

/// Watch the profile's `config.yaml` content and live-rebind the saved self-hosted CIMD
/// document (`<profile>/oauth/client-metadata.json`) after edits made outside the dashboard
/// config routes (CLI `mcp add/configure/remove`, manual edits). An initial reconciliation also
/// picks up edits made while the gateway was down; reconciliation errors keep the last saved
/// document and are retried on the next interval.
fn spawn_cimd_config_watcher(profile_root: PathBuf, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let initial_root = profile_root.clone();
        let initial = tokio::task::spawn_blocking(move || {
            hermes_tools::mcp::reconcile_profile_cimd_document(&initial_root)
        })
        .await;
        if let Ok(Err(error)) = initial {
            let _ = crate::logging::append(
                &profile_root,
                "gateway.log",
                "WARN",
                "gateway.mcp.cimd",
                "",
                &format!("CIMD document reconciliation failed: {error}"),
            );
        }
        let mut watch = hermes_tools::mcp::CimdConfigWatch::new(&profile_root);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            match watch.poll() {
                hermes_tools::mcp::CimdWatchPoll::Failed { error, first_time } if first_time => {
                    let _ = crate::logging::append(
                        &profile_root,
                        "gateway.log",
                        "WARN",
                        "gateway.mcp.cimd",
                        "",
                        &format!("CIMD document reconciliation failed: {error}"),
                    );
                }
                hermes_tools::mcp::CimdWatchPoll::Unchanged
                | hermes_tools::mcp::CimdWatchPoll::Rebound(_)
                | hermes_tools::mcp::CimdWatchPoll::Failed { .. } => {}
            }
        }
    });
}

pub fn selected_profile_name(profile_root: &Path) -> Option<String> {
    let profiles_dir = profile_root.parent()?;
    if profiles_dir.file_name()?.to_str()? != "profiles" {
        return None;
    }
    profile_root.file_name()?.to_str().map(str::to_owned)
}

async fn serve<F>(listener: TcpListener, state: GatewayState, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let runs = Arc::clone(&state.runs);
    let processes = Arc::clone(&state.processes);
    let memory_sessions = Arc::clone(&state.memory_sessions);
    let prompt_cache_sessions = Arc::clone(&state.prompt_cache_sessions);
    // Unfinished runs settle as `interrupted` (and persist so) before connections drain, and
    // background processes die with the gateway.
    let shutdown = async move {
        shutdown.await;
        runs.interrupt_all().await;
        processes.kill_all();
        memory_sessions.close_all();
        prompt_cache_sessions.clear();
    };
    let app = middleware::from_fn_with_state(state.clone(), profile_prefix).layer(router(state));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .context("serve API gateway")
}

fn router(state: GatewayState) -> Router {
    let gateway = Router::new()
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .route("/health/detailed", get(health_detailed))
        .route("/v1/models", get(models))
        .route("/api/model/options", get(dashboard::compat_model_options))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/skills", get(skills))
        .route("/v1/toolsets", get(toolsets))
        .route(
            "/api/sessions",
            get(dashboard::compat_sessions_list)
                .post(dashboard::compat_session_create)
                .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/search",
            get(dashboard::compat_sessions_search),
        )
        .route(
            "/api/sessions/import",
            post(dashboard::compat_import).layer(DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route(
            "/api/sessions/prune",
            post(dashboard::compat_prune).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/bulk-delete",
            post(dashboard::compat_bulk_delete).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/empty/count",
            get(dashboard::compat_empty_count),
        )
        .route(
            "/api/sessions/empty",
            axum::routing::delete(dashboard::compat_empty_delete),
        )
        .route(
            "/api/sessions/owner-backfill",
            post(dashboard::compat_owner_backfill).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/{session_id}",
            get(dashboard::compat_session_get)
                .patch(dashboard::compat_session_patch)
                .delete(dashboard::compat_session_delete)
                .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/{session_id}/messages",
            get(dashboard::compat_session_messages),
        )
        .route(
            "/api/sessions/{session_id}/messages/around",
            get(dashboard::compat_session_messages_around),
        )
        .route(
            "/api/sessions/{session_id}/timeline",
            get(dashboard::compat_session_timeline),
        )
        .route(
            "/api/sessions/{session_id}/mutation-snapshot",
            get(dashboard::compat_mutation_snapshot),
        )
        .route(
            "/api/sessions/{session_id}/latest-descendant",
            get(dashboard::compat_latest_descendant),
        )
        .route(
            "/api/sessions/{session_id}/fork",
            post(dashboard::compat_session_fork).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/{session_id}/chat",
            post(dashboard::compat_session_chat).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/{session_id}/chat/stream",
            post(dashboard::compat_session_chat_stream)
                .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/sessions/{session_id}/model",
            post(dashboard::compat_session_model).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/jobs",
            get(cron_api::list)
                .post(cron_api::create)
                .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/jobs/{job_id}",
            get(cron_api::get)
                .patch(cron_api::update)
                .delete(cron_api::delete)
                .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route("/api/jobs/{job_id}/pause", post(cron_api::pause))
        .route("/api/jobs/{job_id}/resume", post(cron_api::resume))
        .route(
            "/api/jobs/{job_id}/run",
            post(cron_api::run).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/api/cron/fire",
            post(cron_api::fire).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/room-members/invitations",
            post(rooms::issue_invitation).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route("/v1/room-members/capabilities", get(rooms::capabilities))
        .route(
            "/v1/room-members/grants/refresh",
            post(rooms::refresh).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/room-members/grants/revoke",
            post(rooms::revoke).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/room-members/runs/close",
            post(rooms::run_close).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/chat/completions",
            post(chat_completions).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/runs",
            post(runs::create).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route("/v1/runs/{run_id}", get(runs::status))
        .route("/v1/runs/{run_id}/events", get(runs::events))
        .route("/v1/runs/{run_id}/stop", post(runs::stop))
        .route(
            "/v1/runs/{run_id}/steer",
            post(runs::steer).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/runs/{run_id}/clarify",
            post(clarify::answer).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/runs/{run_id}/resolve-unknown",
            post(runs::resolve_unknown).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/runs/{run_id}/approval",
            post(approval::answer).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/responses",
            post(responses::create).layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/responses/{response_id}",
            get(responses::get).delete(responses::delete),
        )
        .with_state(state.clone());
    let dashboard = dashboard::router(state.clone())
        .layer(middleware::from_fn_with_state(state, dashboard::gate));
    gateway.merge(dashboard)
}

/// Resolve the shared-listener `/p/<profile>/` prefix like upstream's profile-prefix
/// middleware. This port serves one profile per listener: a prefix naming that profile
/// (normalized to its lowercase id) is stripped and served; any other prefix fails closed
/// with upstream's 404 instead of answering with the wrong agent's configuration.
async fn profile_prefix(
    State(state): State<GatewayState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let Some(rest) = path.strip_prefix("/p/") else {
        return next.run(request).await;
    };
    let (raw_profile, tail) = match rest.split_once('/') {
        Some((profile, tail)) => (profile.trim(), Some(tail)),
        None => (rest.trim(), None),
    };
    let normalized = if raw_profile.is_empty() {
        String::new()
    } else if raw_profile.eq_ignore_ascii_case("default") {
        "default".to_owned()
    } else {
        raw_profile.to_ascii_lowercase()
    };
    let served = state
        .profile_name
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "default".to_owned());
    let alias_default = normalized == "hermes"
        && served == "default"
        && !profiles_root(&state.profile_root).join("hermes").exists();
    let accepted =
        !normalized.is_empty() && tail.is_some() && (normalized == served || alias_default);
    if !accepted {
        if normalized == "hermes"
            && served != "hermes"
            && profiles_root(&state.profile_root).join("hermes").exists()
        {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": {
                    "message": "Profile 'hermes' exists on this host but this gateway does not serve it",
                    "code": "profile_not_served",
                }})),
            )
                .into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Unknown or unconfigured profile", "code": "profile_unknown"})),
        )
            .into_response();
    }
    let tail = tail.unwrap_or("");
    let new_path = if tail.is_empty() {
        "/".to_owned()
    } else {
        format!("/{tail}")
    };
    let path_and_query = match request.uri().query() {
        Some(query) => format!("{new_path}?{query}"),
        None => new_path,
    };
    let Ok(uri) = path_and_query.parse::<Uri>() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid path"})),
        )
            .into_response();
    };
    *request.uri_mut() = uri;
    next.run(request).await
}

/// The directory holding named profiles for this gateway's profile root.
fn profiles_root(profile_root: &Path) -> PathBuf {
    if let Some(parent) = profile_root.parent()
        && parent.file_name().and_then(|name| name.to_str()) == Some("profiles")
    {
        return parent.to_path_buf();
    }
    if profile_root.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        return profile_root.to_path_buf();
    }
    profile_root.join("profiles")
}

async fn chat_completions(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Some(response) = drain_refusal(&state.profile_root) {
        return response;
    }
    let started_at = Instant::now();
    // Chat Completions turns share `max_concurrent_runs` with `/v1/runs`, as upstream's
    // `active_agent_work_count` counts every live API turn.
    let Some(slot) = state.runs.begin_turn() else {
        return runs::limited(state.runs.limit());
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return chat_request_error(ChatRequestError::openai(
            "Invalid JSON in request body",
            None,
            None,
        ));
    };
    let turn = match parse_chat_messages(&body) {
        Ok(turn) => turn,
        Err(error) => return chat_request_error(error),
    };
    let streaming = coerce_request_bool(body.get("stream"));
    if !streaming && let Some(response) = skills_review_reply(&state, &turn, &body) {
        return response;
    }
    let session_key = match session_key_header(&headers) {
        Ok(key) => key,
        Err(message) => {
            return api_error(StatusCode::BAD_REQUEST, message, "invalid_request_error");
        }
    };
    let session_id = match session_id_header(&headers) {
        Ok(Some(session_id)) => RequestedSession::Explicit(session_id),
        Ok(None) => RequestedSession::Implicit(
            implicit_session_after_deletes(
                state.profile_root.clone(),
                derive_chat_session_id(turn.system_prompt.as_deref(), &turn.first_user),
            )
            .await,
        ),
        Err(message) => {
            return api_error(StatusCode::BAD_REQUEST, message, "invalid_request_error");
        }
    };
    let model_label = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(state.model_name.as_ref())
        .to_owned();
    if streaming {
        let completion_id = format!(
            "chatcmpl-{}",
            hermes_contracts::SessionId::new_interactive()
        );
        let (events, approval_events) = mpsc::unbounded_channel();
        let stream = StreamSetup {
            registry: Arc::clone(&state.approvals),
            clarify: Arc::clone(&state.clarify),
            run_id: completion_id.clone(),
            events,
        };
        return match prepare_gateway_turn_with_surfaces(
            &state.profile_root,
            &state.processes,
            &state.reviews,
            state.memory_turn_context(),
            session_id,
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
                    .register(&completion_id, &state.idempotency_scope);
                let guard = RunGuard {
                    registry: Arc::clone(&state.approvals),
                    run_id: completion_id.clone(),
                };
                let mut response = stream_gateway_turn(
                    prepared,
                    turn.user_message,
                    model_label,
                    completion_id,
                    approval_events,
                    guard,
                    slot,
                );
                echo_session_key(&mut response, session_key);
                response
            }
            Err(error) => gateway_turn_error(&error),
        };
    }
    // Only buffered requests take part in idempotency, as upstream's stream branch returns
    // before `_run_idempotent`. An empty header counts as absent.
    let idempotency_key = idempotency_key_header(&headers);
    let root = state.profile_root.clone();
    let processes = Arc::clone(&state.processes);
    let reviews = Arc::clone(&state.reviews);
    let memory = state.memory_turn_context();
    let subagents = Arc::clone(&state.subagents);
    let owned_turn = turn.clone();
    let compute = async move {
        let _slot = slot;
        let (session_id, answer, usage, _served_model, reasoning) =
            run_gateway_turn_with_route_surfaces(
                &root,
                &processes,
                &reviews,
                memory,
                &owned_turn,
                session_id,
                None,
                TurnSurfaces {
                    subagents: Some(subagents),
                    ..TurnSurfaces::default()
                },
            )
            .await?;
        Ok(CompletedTurn {
            session_id,
            answer,
            usage,
            reasoning,
        })
    };
    let outcome = match idempotency_key {
        Some(key) => {
            let key = idempotency::cache_key(&state.idempotency_scope, CHAT_ROUTE, &key);
            let fingerprint = idempotency::request_fingerprint(&body);
            state
                .idempotency
                .get_or_set(key, fingerprint, compute)
                .await
        }
        None => compute.await.map(Arc::new).map_err(Arc::new),
    };
    match outcome {
        Ok(completed) => {
            state
                .metrics
                .record(completed.usage, started_at.elapsed().as_secs_f64());
            let mut message = json!({"role": "assistant", "content": completed.answer});
            if !completed.reasoning.is_empty() {
                message["reasoning_content"] = json!(completed.reasoning);
            }
            let mut response = Json(json!({
            "id": format!("chatcmpl-{}", completed.session_id),
            "object": "chat.completion",
            "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            "model": model_label,
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": chat_usage_payload(completed.usage),
            }))
            .into_response();
            if let Ok(value) = HeaderValue::from_str(&completed.session_id) {
                response.headers_mut().insert("X-Hermes-Session-Id", value);
            }
            echo_session_key(&mut response, session_key);
            response
        }
        Err(error) => gateway_turn_error(&error),
    }
}

/// A buffered turn whose message is a `/skills` review command is answered here, as the
/// upstream gateway answers it before any model turn. The API key is the only identity, so
/// no per-sender slash gate applies (upstream's is off without `allow_admin_from`).
fn skills_review_reply(
    state: &GatewayState,
    turn: &messages::ChatTurn,
    body: &Value,
) -> Option<Response> {
    let message = turn.user_message.trim();
    let (memory, args) = match message.strip_prefix("/skills") {
        Some(args) => (false, args),
        None => (true, message.strip_prefix("/memory")?),
    };
    if !args.is_empty() && !args.starts_with(char::is_whitespace) {
        return None;
    }
    let words: Vec<&str> = args.split_whitespace().collect();
    let out = if memory {
        memory_review_reply(&state.profile_root, &words)
    } else {
        hermes_tools::skill_review::handle_gateway(&state.profile_root, &words)
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(state.model_name.as_ref());
    Some(
        Json(json!({
            "id": format!("chatcmpl-{}", hermes_contracts::SessionId::new_interactive()),
            "object": "chat.completion",
            "created": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": out}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
        }))
        .into_response(),
    )
}

/// Gateway `/memory` (upstream `_handle_memory_command`): the shared review, with
/// `memory.write_approval` persisted to the profile config and read back to verify.
fn memory_review_reply(root: &std::path::Path, words: &[&str]) -> String {
    let enabled = |root: &std::path::Path| {
        profiles::read_config(root)
            .ok()
            .and_then(|source| hermes_config::memory::MemoryConfig::parse(&source).ok())
            .is_some_and(|config| config.write_approval)
    };
    let save = |on: bool| {
        profiles::set_config_value(
            root,
            "memory",
            "write_approval",
            if on { "true" } else { "false" },
        )
        .map_err(|error| format!("{error:#}"))?;
        if enabled(root) == on {
            Ok(())
        } else {
            Err("the saved value could not be read back".to_owned())
        }
    };
    hermes_tools::memory_review::handle(root, enabled(root), words, &save)
}

/// The `Idempotency-Key` header as upstream reads it: the first value, unstripped, with
/// an empty value treated as absent. Bytes map to characters one to one, so distinct
/// non-UTF-8 values stay distinct.
fn idempotency_key_header(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("Idempotency-Key")?;
    let key: String = value
        .as_bytes()
        .iter()
        .map(|&byte| char::from(byte))
        .collect();
    (!key.is_empty()).then_some(key)
}

/// Validate `X-Hermes-Session-Key` like `_parse_session_key_header`. The gateway always has
/// an API key, so the upstream 403 for a missing key cannot occur. The key scopes
/// long-term memory upstream; this port has no memory, so it is only validated and echoed.
fn session_key_header(headers: &HeaderMap) -> Result<Option<HeaderValue>, &'static str> {
    let Some(value) = headers.get("X-Hermes-Session-Key") else {
        return Ok(None);
    };
    let text = std::str::from_utf8(value.as_bytes()).map_err(|_| "Invalid session key")?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.contains(['\r', '\n', '\0']) {
        return Err("Invalid session key");
    }
    if text.chars().count() > MAX_SESSION_HEADER_CHARS {
        return Err("Session key too long");
    }
    HeaderValue::from_bytes(text.as_bytes())
        .map(Some)
        .map_err(|_| "Invalid session key")
}

fn echo_session_key(response: &mut Response, key: Option<HeaderValue>) {
    if let Some(key) = key {
        response.headers_mut().insert("X-Hermes-Session-Key", key);
    }
}

fn gateway_turn_error(error: &anyhow::Error) -> Response {
    if error.is::<RequestedSessionNotFound>() {
        api_error(
            StatusCode::NOT_FOUND,
            "Session was not found",
            "invalid_request_error",
        )
    } else {
        api_error(
            StatusCode::BAD_GATEWAY,
            "The configured model request failed",
            "model_error",
        )
    }
}

fn session_id_header(
    headers: &HeaderMap,
) -> Result<Option<hermes_contracts::SessionId>, &'static str> {
    let Some(value) = headers.get("X-Hermes-Session-Id") else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| "Invalid session ID")?.trim();
    if value.is_empty() {
        return Ok(None);
    }
    validate_session_id(value).map(Some)
}

fn validate_session_id(value: &str) -> Result<hermes_contracts::SessionId, &'static str> {
    let bytes = value.as_bytes();
    let drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if value.chars().count() > 256
        || bytes.iter().any(|byte| byte.is_ascii_control())
        || value.contains("..")
        || value.contains(['/', '\\'])
        || drive_prefix
    {
        return Err(if value.chars().count() > 256 {
            "Session ID too long"
        } else {
            "Invalid session ID"
        });
    }
    value
        .to_owned()
        .parse::<hermes_contracts::SessionId>()
        .map_err(|_| "Invalid session ID")
}

/// Serves client supplied history to the turn without writing it to the store.
struct ClientHistory {
    inner: SqliteSession,
    prefix: Vec<Message>,
    /// Stored rows from before this request that the model must not see.
    stored_rows: usize,
    /// Prompt-cache clock/route recorder and warmer timer for this turn.
    prompt_cache: Option<hermes_providers::prompt_cache_lifecycle::PromptCacheHost>,
}

#[async_trait]
impl Session for ClientHistory {
    fn id(&self) -> &hermes_contracts::SessionId {
        self.inner.id()
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        let mut messages = self.prefix.clone();
        messages.extend(self.inner.load().await?.into_iter().skip(self.stored_rows));
        Ok(messages)
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.inner.append(messages).await
    }

    /// Persisted compaction rows count stored rows, so they only line up when the model
    /// sees the whole stored session; client-supplied history compacts for this turn only.
    async fn compaction(
        &self,
    ) -> Result<Option<hermes_runtime::compaction::Compaction>, AdapterError> {
        if self.prefix.is_empty() && self.stored_rows == 0 {
            self.inner.compaction().await
        } else {
            Ok(None)
        }
    }

    async fn save_compaction(
        &mut self,
        compaction: &hermes_runtime::compaction::Compaction,
    ) -> Result<(), AdapterError> {
        if self.prefix.is_empty() && self.stored_rows == 0 {
            self.inner.save_compaction(compaction).await
        } else {
            Ok(())
        }
    }

    /// The stored prompt is rebuilt only where the compaction itself is persisted.
    async fn replace_system_prompt(
        &mut self,
        prompt: &str,
    ) -> Result<Option<String>, AdapterError> {
        if self.prefix.is_empty() && self.stored_rows == 0 {
            self.inner.replace_system_prompt(prompt).await
        } else {
            Ok(None)
        }
    }

    async fn compaction_guard(
        &self,
    ) -> Result<Option<hermes_runtime::compaction::CompactionGuard>, AdapterError> {
        self.inner.compaction_guard().await
    }

    async fn save_compaction_guard(
        &mut self,
        guard: &hermes_runtime::compaction::CompactionGuard,
    ) -> Result<(), AdapterError> {
        self.inner.save_compaction_guard(guard).await
    }

    /// Gateway turns account through the same per-call path as CLI turns, as upstream's
    /// shared `update_token_counts` chokepoint does.
    async fn record_usage(
        &mut self,
        usage: &hermes_runtime::pricing::UsageRecord,
    ) -> Result<(), AdapterError> {
        let cache_event = self.prompt_cache.as_ref().and_then(|host| {
            host.record_response(&usage.usage, None, now_secs_f64())
                .map(|event| hermes_providers::prompt_cache_lifecycle::clock::event_to_json(&event))
        });
        if let Some(raw) = cache_event {
            let _ = self.inner.set_prompt_cache_clock(Some(&raw)).await;
        }
        self.inner.record_usage(usage).await
    }

    async fn record_auxiliary_usage(
        &mut self,
        task: &str,
        usage: &hermes_runtime::pricing::UsageRecord,
    ) -> Result<(), AdapterError> {
        self.inner.record_auxiliary_usage(task, usage).await
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        self.inner.started_tool().await
    }

    async fn start_tool(&mut self, call_id: &str) -> Result<(), AdapterError> {
        self.inner.start_tool(call_id).await
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.inner.finish_tool(result).await
    }
}

fn chat_request_error(error: ChatRequestError) -> Response {
    (StatusCode::BAD_REQUEST, Json(error.0)).into_response()
}

struct PreparedGatewayTurn {
    profile_root: std::path::PathBuf,
    session_id: String,
    session: ClientHistory,
    model: ChatModel,
    tools: GatewayTools,
    /// The model the profile serves the turn with.
    model_name: String,
    max_model_calls: usize,
    compaction: hermes_runtime::compaction::CompactionPolicy,
    /// The session's background reviewer, run after a committed turn.
    review: Option<Arc<Mutex<crate::background_review::Reviewer>>>,
    /// `display.show_reasoning` / per-platform override for reasoning output.
    show_reasoning: bool,
    /// Completion notices drained at turn admission (prepended to the model input).
    pending_notices: Vec<String>,
    /// Parks the session's provider manager back in the gateway cache when the turn drops.
    _memory_lease: Option<memory_sessions::MemorySessionLease>,
    /// Shared or per-turn plugin/shell-hook runtime kept alive for the turn's tools and hooks.
    _plugin_runtime: Arc<hermes_tools::plugins::ProfileHookRuntime>,
    /// Keeps the plugin worker alive while the turn's plugin tools/skills/hooks are in use.
    _plugin_host: Option<Arc<hermes_tools::plugins::PluginHost>>,
}

impl PreparedGatewayTurn {
    /// Model input for this turn with any admitted completion notices prepended.
    fn input_text(&self, content: &str) -> String {
        if self.pending_notices.is_empty() {
            content.to_owned()
        } else {
            format!("{}\n\n{content}", self.pending_notices.join("\n\n"))
        }
    }

    /// Count the committed turn for the background review and start one when it is due.
    async fn review_after_turn(&self) {
        let Some(review) = &self.review else {
            return;
        };
        let Ok(messages) = self.session.inner.load().await else {
            return;
        };
        review
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .after_turn(
                &messages,
                self.model.system_prompt().map(str::to_owned),
                self.session.inner.id(),
            );
    }
}

/// Legacy turn-reliability policy plus the profile's storage-boundary reasoning redactor
/// (`security.redact_secrets`). Other gateway hosts opt into runtime ladders separately.
pub(super) fn gateway_reliability_policy(
    profile_root: &Path,
) -> hermes_runtime::reliability::ReliabilityPolicy {
    hermes_runtime::reliability::ReliabilityPolicy::legacy().with_reasoning_redactor(
        hermes_tools::redact::reasoning_redactor_for_profile(profile_root),
    )
}

/// Wall-clock bound for one gateway turn, including every tool round.
const TURN_TIMEOUT: Duration = Duration::from_secs(600);

/// Call arguments by ID, shared with the SSE writer for tool progress labels.
type CallLog = Arc<Mutex<HashMap<String, ToolCall>>>;

/// Tool results by call ID, shared with the run stream for `tool.completed` previews.
type ResultLog = Arc<Mutex<HashMap<String, String>>>;

const API_SERVER_PLATFORM: &str = "api_server";

/// Prompt/context surfaces prepared by a host that can answer turns beyond plain API text.
#[derive(Clone, Default)]
struct TurnSurfaces {
    clarify: Option<Arc<dyn hermes_tools::clarify::ClarifyPrompt>>,
    /// Messaging turns expose the clarify tool from the default bundle; API streams require an
    /// explicit `platform_toolsets` opt-in so their advertised tool list stays unchanged.
    clarify_default: bool,
    /// Approval prompt surface for turns that are not API streams (messaging turns).
    approval: Option<Arc<dyn ApprovalPrompt>>,
    messenger: Option<Arc<dyn hermes_tools::messaging::PlatformMessenger>>,
    messaging_context: Option<hermes_tools::messaging::MessagingContext>,
    bot_mode: Option<Arc<hermes_tools::messaging::BotModeRuntime>>,
    /// Gateway conversation routing key for spawned background processes.
    process_session_key: Option<String>,
    /// Shared profile plugin/shell-hook runtime for messaging turns (loaded once per runner).
    plugin_runtime: Option<Arc<hermes_tools::plugins::ProfileHookRuntime>>,
    /// Shared background-subagent registry for `background=true` delegation and notice draining.
    subagents: Option<Arc<GatewaySubagents>>,
    /// Session/workspace working directory pinned for project-local skill discovery.
    project_cwd: Option<PathBuf>,
    /// Interactive secret-prompt callback; headless surfaces leave this `None` (fail closed).
    secret_capture: Option<hermes_tools::skills_readiness::SecretCapture>,
    /// Finite one-shot session policy (`source: "oneshot"`): drop `clarify`/the whole one-shot
    /// disabled toolset list and serve the joined `delegate_task` schema.
    oneshot: bool,
}

/// The platform toolsets this port implements for `platform`. Upstream resolves
/// `platform_toolsets.<platform>` and falls back to the platform's `hermes-<platform>` bundle.
fn gateway_tools(
    profile_root: &Path,
    source: &str,
    platform: &str,
    surfaces: &TurnSurfaces,
) -> Result<Tools> {
    let selected = platform_toolsets(source, platform).context("read selected profile toolsets")?;
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(source);
    let allowed =
        |name: &str| hermes_config::toolsets::toolset_allowed_for_platform(name, platform);
    let bundle = format!("hermes-{}", platform.replace('_', "-"));
    let enabled = |name: &str| {
        allowed(name)
            && !disabled.is_disabled(name)
            && selected.as_ref().is_none_or(|names| {
                names.iter().any(|candidate| {
                    candidate == name
                        || *candidate == bundle
                        || matches!(candidate.as_str(), "hermes" | "hermes-cli")
                })
            })
    };
    let mut toolsets = Vec::new();
    if enabled("todo") {
        toolsets.push(Toolset::TODO);
    }
    if enabled("memory") {
        toolsets.push(Toolset::MEMORY);
    }
    if enabled("skills") {
        toolsets.push(Toolset::SKILLS);
    }
    if enabled("cronjob") {
        toolsets.push(Toolset::CRONJOB);
    }
    if enabled("delegation") {
        toolsets.push(Toolset::DELEGATION);
    }
    // Kanban and messaging are explicit opt-ins (never implied by a bundle/default).
    let explicitly = |name: &str| {
        allowed(name)
            && !disabled.is_disabled(name)
            && selected
                .as_ref()
                .is_some_and(|names| names.iter().any(|candidate| candidate == name))
    };
    if explicitly("kanban") {
        toolsets.push(Toolset::KANBAN);
    }
    // Messaging turns with a live platform bridge offer the messaging tools even without an
    // explicit platform_toolsets entry; the tools themselves still fail closed without an
    // allowlist/current message. On a Bot-Mode-managed install the containment gate keeps the
    // tools off every session except the canonical "Bot Chat". API-only turns keep the explicit
    // opt-in.
    let managed_bot_mode = surfaces
        .messaging_context
        .as_ref()
        .and_then(|context| context.profile_home.as_deref())
        .is_some_and(|home| hermes_tools::messaging::discover_roster(home).managed_any());
    let bot_chat_session = surfaces
        .messaging_context
        .as_ref()
        .and_then(|context| context.session_title.as_deref())
        .is_some_and(|title| title.trim() == hermes_tools::messaging::BOT_CHAT_TITLE);
    let auto_messaging = enabled("messaging")
        && ((surfaces.messenger.is_some() && (!managed_bot_mode || bot_chat_session))
            || (surfaces.bot_mode.is_some() && managed_bot_mode && bot_chat_session));
    if (explicitly("messaging") || auto_messaging) && !toolsets.contains(&Toolset::MESSAGING) {
        toolsets.push(Toolset::MESSAGING);
    }
    // Clarity is exposed only when the turn has a prompt surface that can answer it (gateway
    // adapters or the API server's streamed clarify channel); buffered/unattended turns keep
    // upstream's unavailable-context behavior.
    if surfaces.clarify.is_some()
        && (surfaces.clarify_default || explicitly("clarify"))
        && enabled("clarify")
        && !surfaces.oneshot
        && !toolsets.contains(&Toolset::CLARIFY)
    {
        toolsets.push(Toolset::CLARIFY);
    }
    toolsets.extend(
        hermes_tools::OPT_IN_TOOLSETS
            .iter()
            .filter(|toolset| explicitly(toolset.name())),
    );
    // Credential-gated core defaults: x_search lights up when xAI credentials resolve, and
    // connections when connectors are enabled with a Nous gateway bearer.
    if enabled("x_search")
        && !toolsets.contains(&Toolset::X_SEARCH)
        && hermes_tools::x_search::XSearch::credentials_present(profile_root)
    {
        toolsets.push(Toolset::X_SEARCH);
    }
    if enabled("connections")
        && !toolsets.contains(&Toolset::CONNECTIONS)
        && hermes_tools::hosted_connectors::connections_available(profile_root)
    {
        toolsets.push(Toolset::CONNECTIONS);
    }
    if explicitly("search") {
        toolsets.push(Toolset::SEARCH);
    }
    // Saved legacy toolsets/composites reverse-map by tool membership.
    if let Some(names) = &selected {
        for toolset in
            hermes_tools::toolset_scope::expand_saved_composite_toolsets(names, platform, &disabled)
        {
            if !toolsets.contains(&toolset) {
                toolsets.push(toolset);
            }
        }
    }
    // An explicit `web` entry always offers the tools; the default set follows upstream's
    // `check_fn`, which lights up on any available backend including the keyless tier.
    let explicit_web = explicitly("web");
    if explicit_web || (enabled("web") && hermes_tools::web::available()) {
        toolsets.push(Toolset::WEB);
    }
    // File tools resolve against the gateway's working directory, as upstream's do. A
    // directory that overlaps the profile state cannot be a workspace, so only the
    // other toolsets stay available.
    let terminal = explicitly("terminal");
    let code_execution = explicitly("code_execution");
    let workspace_dir = surfaces
        .project_cwd
        .clone()
        .or_else(|| env::current_dir().ok());
    let workspace = if enabled("file") || terminal || code_execution {
        workspace_dir
            .as_deref()
            .and_then(|dir| Workspace::open(dir, profile_root).ok())
    } else {
        None
    };
    if workspace.is_some() {
        if enabled("file") {
            toolsets.push(Toolset::FILE);
        }
        if terminal {
            toolsets.push(Toolset::TERMINAL);
        }
        if code_execution {
            toolsets.push(Toolset::CODE_EXECUTION);
        }
    }
    // Session-source surface folding and platform-gated toolset drops (desktop/TUI client
    // toolsets, onboarding/catalog only on desktop sessions).
    let names: Vec<String> = toolsets
        .iter()
        .map(|toolset| toolset.name().to_owned())
        .collect();
    let mut names =
        hermes_tools::toolset_scope::apply_session_toolset_folds(names, platform, &disabled, false);
    if surfaces.oneshot {
        names.retain(|name| {
            !hermes_tools::toolset_scope::ONESHOT_DISABLED_TOOLSETS.contains(&name.as_str())
        });
    }
    toolsets = names
        .into_iter()
        .filter_map(|name| Toolset::from_name(&name))
        .collect();
    if let Some(names) = &selected {
        let names: Vec<String> = names
            .iter()
            .filter(|name| !disabled.is_disabled(name))
            .cloned()
            .collect();
        warn_ignored_toolsets(platform, &ignored_toolsets(&names, &toolsets, source));
    }
    let mut tools = Tools::new(false, &toolsets, workspace, profile_root)
        .with_project_cwd(surfaces.project_cwd.clone())
        .with_hosted_connectors(Arc::new(
            hermes_tools::hosted_connectors::PortalHostedConnectors::from_profile(profile_root),
        ))
        .on_unattended_platform();
    if surfaces.oneshot {
        tools = tools.with_oneshot_footprint();
    }
    if let Some(capture) = surfaces.secret_capture.clone() {
        tools = tools.with_skill_secret_capture(capture);
    }
    Ok(tools)
}

/// Configured names that add nothing to a gateway turn, each with the reason.
fn ignored_toolsets(names: &[String], active: &[Toolset], source: &str) -> Vec<(String, String)> {
    let config = hermes_config::schema::Config::parse(source).ok();
    let is_mcp = |name: &str| {
        config
            .as_ref()
            .and_then(|config| config.mcp_servers.as_map())
            .is_some_and(|servers| {
                servers.iter().any(|(server, _)| {
                    let server = server.to_string();
                    name == server || name.strip_prefix("mcp-") == Some(server.as_str())
                })
            })
    };
    names
        .iter()
        .filter(|name| {
            let bundle = *name == "hermes" || name.starts_with("hermes-");
            !bundle && *name != "no_mcp" && !is_mcp(name)
        })
        .filter_map(|name| {
            let reason = match Toolset::from_name(name) {
                Some(toolset) if active.contains(&toolset) => return None,
                Some(Toolset::CLARIFY) => "nobody can answer a prompt during a gateway turn",
                Some(Toolset::FILE | Toolset::TERMINAL | Toolset::CODE_EXECUTION) => {
                    "the gateway's working directory cannot be a workspace"
                }
                Some(_) => "it is not available in the gateway",
                None => "no such toolset or MCP server",
            };
            Some((name.clone(), reason.to_owned()))
        })
        .collect()
}

/// Tools are rebuilt every turn, so each ignored name is reported once per process.
fn warn_memory_provider_once(profile: &Path, reason: &str) {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let key = format!("{}:{reason}", profile.display());
    let fresh = warned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key);
    if fresh {
        eprintln!("warning: {reason}");
    }
}

fn warn_ignored_toolsets(platform: &str, ignored: &[(String, String)]) {
    static WARNED: Mutex<std::collections::BTreeSet<(String, String)>> =
        Mutex::new(std::collections::BTreeSet::new());
    let mut warned = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (name, reason) in ignored {
        if warned.insert((platform.to_owned(), name.clone())) {
            eprintln!("warning: platform_toolsets.{platform}: ignoring '{name}': {reason}");
        }
    }
}

/// Records each prepared call so the SSE writer can label progress events.
struct GatewayTools {
    inner: Tools,
    calls: CallLog,
    results: ResultLog,
    /// Present on a streamed turn, whose client can answer an approval prompt.
    approval: Option<StreamApprovals>,
}

/// What a streamed request hands to its turn so a tool call can prompt its client.
#[derive(Clone)]
struct StreamSetup {
    registry: Arc<ApprovalRegistry>,
    clarify: Arc<crate::clarify::ClarifyRegistry>,
    run_id: String,
    events: mpsc::UnboundedSender<Value>,
}

#[async_trait]
impl ToolDispatcher for GatewayTools {
    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.insert(call.id.clone(), call.clone());
        }
        self.inner.prepare(call)
    }

    async fn approve_external(
        &self,
        session: &hermes_contracts::SessionId,
        call: &ToolCall,
    ) -> ApprovalDecision {
        if self.inner.is_terminal(call) {
            let prompt = self.approval.as_ref().map(|stream| {
                (
                    &stream.approvals,
                    stream.prompt.as_ref() as &dyn ApprovalPrompt,
                )
            });
            return self.inner.approve_terminal(session, call, prompt).await;
        }
        let Some(stream) = &self.approval else {
            return self.inner.approve_external(session, call).await;
        };
        if self.inner.uses_native_write_policy(call) {
            return ApprovalDecision::Approved;
        }
        let Some(profile) = self.inner.profile_for_approval(call) else {
            // MCP/plugin/memory tools carry their own approval gate in the inner tool set.
            return self.inner.approve_external(session, call).await;
        };
        // Upstream checks yolo and `approvals.mode: off` before it prompts anyone.
        if hermes_tools::write_file::bypasses_prompt(profile).await {
            return ApprovalDecision::Approved;
        }
        let Some(request) = self.inner.external_request(call) else {
            return ApprovalDecision::Unavailable;
        };
        let question = ApprovalRequest {
            tool_name: &request.tool,
            description: &request.description,
            scope: ApprovalScope::Permanent(&request.rule),
        };
        stream
            .approvals
            .decide(session, &question, Some(stream.prompt.as_ref()))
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

    async fn invoke(&self, call: &ToolCall, history: &[Message]) -> Result<String, AdapterError> {
        let result = self.inner.invoke(call, history).await?;
        if let Ok(mut results) = self.results.lock() {
            results.insert(call.id.clone(), result.clone());
        }
        Ok(result)
    }
}

/// A request-selected model route threaded into [`prepare_gateway_turn`] for the session
/// control surface (`/api/sessions/{id}/chat`, model lock). Absent fields fall back to the
/// profile's configured route.
#[derive(Clone, Debug, Default)]
pub(crate) struct TurnRoute {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// Per-request reasoning override (`model_options.reasoning` / `reasoning_effort`).
    pub reasoning: Option<hermes_config::model::ReasoningConfig>,
    /// Per-request service tier (`model_options.service_tier` / `fast`).
    pub service_tier: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn prepare_gateway_turn_with_surfaces(
    profile_root: &Path,
    processes: &hermes_tools::terminal::background::Registry,
    reviews: &GatewayReviews,
    memory: MemoryTurnContext,
    requested_session: RequestedSession,
    stream: Option<StreamSetup>,
    turn: &ChatTurn,
    platform: &str,
    turn_route: Option<&TurnRoute>,
    surfaces: TurnSurfaces,
) -> Result<PreparedGatewayTurn> {
    let mut surfaces = surfaces;
    if !surfaces.oneshot {
        let requested_id = match &requested_session {
            RequestedSession::Explicit(id)
            | RequestedSession::Implicit(id)
            | RequestedSession::Named(id) => id.as_str(),
        };
        if hermes_sqlite::get_session_api(profile_root, requested_id)
            .ok()
            .flatten()
            .is_some_and(|session| session.source.as_deref() == Some("oneshot"))
        {
            surfaces.oneshot = true;
        }
    }
    if surfaces.project_cwd.is_none() {
        let requested_id = match &requested_session {
            RequestedSession::Explicit(id)
            | RequestedSession::Implicit(id)
            | RequestedSession::Named(id) => id.as_str(),
        };
        if let Ok(Some(cwd)) = hermes_sqlite::session_stored_cwd(profile_root, requested_id)
            && !cwd.trim().is_empty()
        {
            surfaces.project_cwd = Some(PathBuf::from(cwd));
        }
    }
    let streaming = stream.is_some();
    let approval_timeout = if streaming || surfaces.approval.is_some() {
        Some(hermes_tools::write_file::prompt_timeout(profile_root.to_path_buf()).await)
    } else {
        None
    };
    if let Some(stream) = stream.as_ref()
        && surfaces.clarify.is_none()
    {
        surfaces.clarify = Some(Arc::new(clarify::SseClarifyPrompt::new(
            Arc::clone(&stream.clarify),
            stream.run_id.clone(),
            clarify::timeout_for(profile_root),
            stream.events.clone(),
        )));
    }
    let mcp_context = hermes_tools::mcp::SessionInteractiveContext::new();
    if let Some(clarify) = surfaces.clarify.as_ref() {
        mcp_context.set_clarify(Arc::clone(clarify));
    }
    if let Some(approval) = surfaces.approval.as_ref() {
        mcp_context.set_approval(Arc::clone(approval));
    }
    if let Some(stream) = stream.as_ref() {
        let events = stream.events.clone();
        let run_id = stream.run_id.clone();
        mcp_context.set_progress(Arc::new(hermes_tools::mcp::FnProgressHandler(
            move |update: &hermes_tools::mcp::ProgressUpdate| {
                let mut payload = json!({
                    "event": "hermes.mcp.progress",
                    "type": "hermes.mcp.progress",
                    "run_id": run_id,
                    "progress": update.progress,
                });
                if let Some(total) = update.total {
                    payload["total"] = json!(total);
                }
                if let Some(message) = &update.message {
                    payload["message"] = json!(message);
                }
                let _ = events.send(payload);
            },
        )));
    }
    let config_source = profiles::read_config(profile_root)?;
    let config = ModelConfig::parse_for_profile(profile_root, &config_source)
        .context("read selected profile model settings")?;
    let mut compaction = crate::compaction::policy(&config);
    compaction.archive_root = Some(profile_root.to_path_buf());
    let native_local_trigger = Some(compaction.threshold_tokens());
    let mut custom = providers::main_route_for_profile(Some(profile_root), &config, None, None);
    let mut selected_model = config
        .model
        .clone()
        .or_else(|| custom.as_ref().and_then(|route| route.model.clone()));
    let mut selected_base_url = custom
        .as_ref()
        .map(|route| route.base_url.clone())
        .or_else(|| config.base_url.clone());
    if let Some(override_route) = turn_route {
        if let Some(model) = override_route
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            selected_model = Some(model.to_owned());
        }
        let explicit_base_url = override_route
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let explicit_key = override_route
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned);
        let provider = override_route
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty());
        if let Some(provider) = provider {
            if let Some(entry) = providers::find(&config.custom_providers, provider) {
                let route =
                    providers::route(entry, explicit_base_url, explicit_key.clone(), None, None);
                selected_base_url = Some(route.base_url.clone());
                custom = Some(route);
            } else if let Ok(Some(mut route)) =
                providers::builtin_route_pooled(provider, profile_root)
            {
                if let Some(base_url) = explicit_base_url {
                    route.base_url = base_url.trim_end_matches('/').to_owned();
                    route.mode = ApiMode::infer_from_url(&route.base_url);
                }
                if let Some(key) = explicit_key {
                    route.key = key;
                    route.key_source = None;
                }
                if let Some(model) = selected_model.clone() {
                    route.model = Some(model);
                }
                selected_base_url = Some(route.base_url.clone());
                custom = Some(route);
            } else if let Some(base_url) = explicit_base_url {
                let key = explicit_key.unwrap_or_default();
                let mode = ApiMode::infer_from_url(base_url);
                selected_base_url = Some(base_url.trim_end_matches('/').to_owned());
                custom = Some(providers::Route {
                    provider: provider.to_owned(),
                    base_url: base_url.trim_end_matches('/').to_owned(),
                    model: selected_model.clone(),
                    mode,
                    key,
                    key_source: None,
                    headers: Vec::new(),
                    extra_body: None,
                    tls: Default::default(),
                    session_affinity_header: None,
                    affinity_key: None,
                    pool_key: provider.to_owned(),
                });
            } else {
                anyhow::bail!("model provider '{provider}' is not configured");
            }
        } else if explicit_base_url.is_some() || explicit_key.is_some() {
            if let Some(route) = custom.as_mut() {
                if let Some(base_url) = explicit_base_url {
                    route.base_url = base_url.trim_end_matches('/').to_owned();
                    route.mode = ApiMode::infer_from_url(&route.base_url);
                    selected_base_url = Some(route.base_url.clone());
                }
                if let Some(key) = explicit_key {
                    route.key = key;
                    route.key_source = None;
                }
            } else if let Some(base_url) = explicit_base_url {
                let key = explicit_key.unwrap_or_default();
                let mode = ApiMode::infer_from_url(base_url);
                selected_base_url = Some(base_url.trim_end_matches('/').to_owned());
                custom = Some(providers::Route {
                    provider: override_route
                        .provider
                        .clone()
                        .unwrap_or_else(|| "custom".to_owned()),
                    base_url: base_url.trim_end_matches('/').to_owned(),
                    model: selected_model.clone(),
                    mode,
                    key,
                    key_source: None,
                    headers: Vec::new(),
                    extra_body: None,
                    tls: Default::default(),
                    session_affinity_header: None,
                    affinity_key: None,
                    pool_key: "custom".to_owned(),
                });
            }
        }
    }
    let base_url = selected_base_url
        .clone()
        .or_else(|| custom.as_ref().map(|route| route.base_url.clone()))
        .or_else(|| config.base_url.clone())
        .context("model.base_url is required for the gateway")?;
    let model_name = selected_model
        .or_else(|| config.model.clone())
        .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
        .context("model.default is required for the gateway")?;
    let served_model = model_name.clone();
    let tools_source = profiles::read_config(profile_root)?;
    let mcp = hermes_tools::mcp::session_tools_with_context(
        profile_root,
        &hermes_tools::mcp::McpSelection::Configured(
            platform_toolsets(&tools_source, platform).context("read selected profile toolsets")?,
        ),
        Some(Arc::clone(&mcp_context)),
    )
    .await;
    for problem in &mcp.problems {
        eprintln!("warning: {problem}");
    }
    let plugin_runtime = match surfaces.plugin_runtime.clone() {
        Some(runtime) => runtime,
        None => Arc::new(
            hermes_tools::plugins::ProfileHookRuntime::load_profile(profile_root, false).await,
        ),
    };
    let mut tools = plugin_runtime
        .attach_tools(
            platform,
            gateway_tools(profile_root, &tools_source, platform, &surfaces)?
                .with_mcp_tools(mcp.tools),
        )
        .await;
    if let Some(prompt) = surfaces.clarify.as_ref() {
        tools = tools.with_clarify_prompt(Arc::clone(prompt));
    }
    if let Some(messenger) = surfaces.messenger.as_ref() {
        let context = surfaces
            .messaging_context
            .clone()
            .unwrap_or_else(|| hermes_tools::messaging::MessagingContext::from_env(profile_root));
        tools = tools.with_platform_messaging(Arc::clone(messenger), context);
    } else if let Some(context) = surfaces.messaging_context.clone() {
        tools = tools.with_messaging_context(context);
    }
    if let Some(runtime) = surfaces.bot_mode.as_ref() {
        tools = tools.with_bot_mode_runtime(Arc::clone(runtime));
    }
    let max_model_calls = config.max_turns.unwrap_or(usize::MAX);
    let mode = match &custom {
        Some(route) => route.mode,
        None => ApiMode::resolve_for(
            config.provider.as_deref(),
            None,
            config.api_mode.as_deref(),
            &base_url,
            Some(&model_name),
        )?,
    };
    let (session, is_resume, stored_rows) = match requested_session {
        RequestedSession::Explicit(id) => {
            match SqliteSession::open(profile_root.to_path_buf(), id, true).await {
                Ok(session) => (session, true, 0),
                Err(error) if error.as_ref().downcast_ref::<SessionNotFound>().is_some() => {
                    return Err(anyhow::Error::new(RequestedSessionNotFound));
                }
                Err(error) => {
                    return Err(anyhow::Error::from_boxed(error).context("open gateway session"));
                }
            }
        }
        RequestedSession::Named(id) => {
            let (session, existed) = SqliteSession::open_or_create(profile_root.to_path_buf(), id)
                .await
                .map_err(|error| {
                    anyhow::Error::from_boxed(error).context("open gateway session")
                })?;
            (session, existed, 0)
        }
        RequestedSession::Implicit(id) => {
            // A derived ID resumes its stored session. Upstream feeds the model client
            // history only, so rows already stored are skipped when loading.
            let (session, _) = SqliteSession::open_or_create(profile_root.to_path_buf(), id)
                .await
                .map_err(|error| {
                    anyhow::Error::from_boxed(error).context("open gateway session")
                })?;
            let stored = session
                .load()
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read gateway session")?
                .len();
            (session, false, stored)
        }
    };
    let session_id = session.id().to_string();
    mcp_context.set_session_id(&session_id);
    let process_session_key = surfaces
        .process_session_key
        .clone()
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| session_id.clone());
    let process_route = {
        let context = surfaces.messaging_context.as_ref();
        hermes_exec::WatcherRoute {
            platform: context
                .and_then(|context| context.current_platform.clone())
                .unwrap_or_default(),
            chat_id: context
                .and_then(|context| context.current_chat_id.clone())
                .unwrap_or_default(),
            thread_id: context
                .and_then(|context| context.current_thread_id.clone())
                .unwrap_or_default(),
            message_id: context
                .and_then(|context| context.current_message_id.clone())
                .unwrap_or_default(),
            ..hermes_exec::WatcherRoute::default()
        }
    };
    processes.set_async_notifications(true);
    let process_view = processes
        .scoped_with_session(&session_id, &process_session_key)
        .with_route(process_route);
    let custom = custom.map(|route| route.with_session_id(Some(&session_id)));
    // The session keeps the prompt it started with; request system text is added per turn,
    // after the stored prompt, as upstream's ephemeral prompt is.
    let provider_name = custom
        .as_ref()
        .map(|route| route.provider.clone())
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|name| !name.eq_ignore_ascii_case("auto"))
        });
    let host_api_key = custom
        .as_ref()
        .map(|route| route.key.clone())
        .filter(|key| !key.is_empty());
    let gateway_host: std::sync::Arc<dyn hermes_runtime::subagent::SubagentHost> =
        std::sync::Arc::new(hermes_tools::delegation::DelegationHost::new(
            hermes_tools::delegation::DelegationHostOptions {
                profile: profile_root.to_path_buf(),
                workspace_root: tools.workspace_root().map(PathBuf::from),
                workspace_state: profile_root.to_path_buf(),
                toolsets: tools.selected_toolsets(),
                mcp_tools: tools.mcp_tools(),
                depth: 0,
                parent_session_id: Some(session_id.clone()),
                parent_model: model_name.clone(),
                parent_provider: provider_name.clone(),
                parent_base_url: base_url.clone(),
                parent_mode: mode,
                parent_api_key: host_api_key.clone(),
                fixture: None,
                compaction: Some(compaction.clone()),
                approval_context: hermes_tools::write_file::ApprovalContext::UnattendedPlatform,
                process_registry: Some(process_view.clone()),
                hooks: Some(Arc::clone(&plugin_runtime) as Arc<dyn hermes_runtime::TurnHooks>),
            },
        ));
    if let Some(subagents) = surfaces.subagents.as_ref() {
        subagents.runner.set_host(Arc::clone(&gateway_host));
    }
    let mut tools = tools
        .with_process_registry(process_view)
        .with_delegation_host(Arc::clone(&gateway_host));
    if let Some(subagents) = surfaces.subagents.as_ref() {
        tools = tools.with_subagent_registry(Arc::clone(subagents.registry()));
    }
    if let Some(manager) = hermes_tools::checkpoints::CheckpointManager::from_profile_config(
        profile_root,
        &tools_source,
        Some(&session_id),
    ) {
        tools = tools.with_checkpoint_manager(manager);
    }
    tools.begin_turn();
    let registry = memory.registry.unwrap_or_default();
    let cached = memory
        .sessions
        .as_ref()
        .and_then(|sessions| sessions.checkout(profile_root, &session_id));
    let memory_manager = match cached {
        Some(manager) => Some(manager),
        None => registry
            .load_profile_manager(profile_root, &session_id, platform)
            .unwrap_or_else(|reason| {
                warn_memory_provider_once(profile_root, &reason);
                None
            }),
    };
    let memory_lease = memory
        .sessions
        .as_ref()
        .and_then(|sessions| sessions.lease(profile_root, &session_id, memory_manager.clone()));
    let mut hook_layers: Vec<Arc<dyn hermes_runtime::TurnHooks>> =
        plugin_runtime.turn_hook_layers();
    if let Some(manager) = &memory_manager {
        tools = tools.with_memory_manager(Arc::clone(manager));
        hook_layers.push(Arc::new(
            hermes_tools::memory_turn::MemoryTurnHooks::with_profile(
                Arc::clone(manager),
                profile_root.to_path_buf(),
                "api_server",
            ),
        ));
    }
    if let Some(outbound) = crate::webhook::OutboundWebhookHooks::for_profile(profile_root, None) {
        hook_layers.push(Arc::new(outbound));
    }
    match hook_layers.len() {
        0 => {}
        1 => {
            tools = tools.with_turn_hooks(Arc::clone(&hook_layers[0]));
        }
        _ => {
            tools = tools.with_turn_hooks(Arc::new(
                hermes_tools::memory_turn::CompositeTurnHooks::new(hook_layers),
            ));
        }
    }
    let identity =
        hermes_tools::PromptIdentity::new(Some(model_name.clone()), provider_name, platform);
    let soul = profiles::read_soul(profile_root)?;
    let static_system_prefix = tools.static_system_prefix(soul.as_deref());
    let stored = crate::session_prompt::resolve_with_identity(
        profile_root,
        session.id(),
        &mut tools,
        soul,
        &identity,
    )
    .await?;
    let session_system_prompt = stored.clone();
    let definitions = tools.definitions()?;
    let system_prompt = layer_system_prompt(stored, turn.system_prompt.as_deref());
    let mut tools = GatewayTools {
        inner: tools,
        calls: CallLog::default(),
        results: ResultLog::default(),
        approval: None,
    };
    let mut reasoning = config.reasoning_for_model(&model_name);
    if let Some(override_reasoning) = turn_route.and_then(|route| route.reasoning.clone()) {
        reasoning = Some(override_reasoning);
    }
    let review_reasoning = reasoning.clone();
    let main_model_name = model_name.clone();
    let provider_name = custom
        .as_ref()
        .map(|route| route.provider.clone())
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|name| !name.eq_ignore_ascii_case("auto"))
        });
    let cache_generation = session.prompt_cache_generation().await.ok();
    let mut warm_config = hermes_providers::prompt_cache_lifecycle::host_warm_config(
        provider_name.as_deref(),
        &base_url,
        &main_model_name,
        mode.wire_name(),
        &session_id,
        Some(platform),
        cache_generation,
        Some(profile_root.join("cache").join("prompt_cache_routes.json")),
    );
    warm_config.use_prompt_caching = config.cache_ttl != CacheTtl::Disabled;
    warm_config.cache_disabled = config.cache_ttl == CacheTtl::Disabled;
    let replay_key_fp = prompt_cache_sessions::ApiServerPromptCacheSessions::replay_key_fingerprint(
        host_api_key.as_deref(),
    );
    let cached_host = memory
        .prompt_cache_sessions
        .as_ref()
        .and_then(|sessions| sessions.get(profile_root, &warm_config, &replay_key_fp));
    let prompt_cache_host = if let Some(host) = cached_host {
        host
    } else {
        let clock_store =
            Arc::new(hermes_providers::prompt_cache_lifecycle::MemoryClockStore::new());
        if let Ok(Some(stored)) = session.prompt_cache_clock().await {
            clock_store.save(&session_id, &stored);
        }
        let replay = host_api_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(|key| {
                Arc::new(
                    hermes_providers::prompt_cache_lifecycle::HttpWarmReplay::new(
                        hermes_providers::prompt_cache_lifecycle::ReplayTarget::new(
                            mode.wire_name(),
                            &base_url,
                            provider_name.as_deref().unwrap_or(""),
                            &main_model_name,
                        )
                        .with_api_key(key),
                        Arc::new(hermes_providers::prompt_cache_lifecycle::ReqwestReplayHttp),
                    ),
                )
                    as Arc<dyn hermes_providers::prompt_cache_lifecycle::host::WarmReplay>
            });
        let host = hermes_providers::prompt_cache_lifecycle::PromptCacheHost::new(
            warm_config.clone(),
            clock_store,
            Arc::new(hermes_providers::prompt_cache_lifecycle::ThreadScheduler),
            replay,
        );
        if let Some(sessions) = memory.prompt_cache_sessions.as_ref() {
            sessions.insert(profile_root, &warm_config, &replay_key_fp, host.clone());
        }
        host
    };
    let prompt_cache_trace = prompt_cache_host.request_trace();
    let model = providers::build(providers::Build {
        base_url: &base_url,
        model: model_name,
        mode,
        stream: streaming,
        definitions,
        session_system_prompt,
        system_prompt,
        static_system_prefix,
        provider: provider_name.as_deref(),
        session_source: Some(platform),
        custom_providers: Some(&config.custom_providers),
        cache_ttl: config.cache_ttl,
        route_ttl_ceilings: &config.route_ttl_ceilings,
        reasoning,
    })?
    .with_request_trace(prompt_cache_trace)
    .with_native_options(&config.native)
    .with_default_headers(&config.default_headers)?
    .with_session_scope(Some(&session_id))
    .with_profile_rejected_thinking(profile_root);
    let model = match &custom {
        Some(route) => providers::finish(model, route)?,
        None => model,
    };
    let pool_key =
        hermes_providers::pool::route_pool_key(config.provider.as_deref(), custom.as_ref());
    let model = model.with_pool(hermes_providers::pool::lease(
        profile_root,
        pool_key.as_deref(),
    ))?;
    let review_main = crate::background_review::MainRoute {
        base_url: base_url.clone(),
        model: main_model_name.clone(),
        mode,
        provider: provider_name,
        cache_ttl: config.cache_ttl,
        route_ttl_ceilings: config.route_ttl_ceilings.clone(),
        reasoning: review_reasoning,
        custom: custom.map(Arc::new),
        default_headers: config.default_headers.clone(),
        session_scope: Some(session_id.clone()),
        native: config.native.clone(),
    };
    let mut model = auxiliary::apply_for_native_with_headers_and_trigger(
        profile_root,
        Some(&session_id),
        model,
        &main_model_name,
        &config.compression,
        &config.custom_providers,
        &config.native,
        &config.default_headers,
        native_local_trigger,
    );
    if let Some(service_tier) = turn_route.and_then(|route| route.service_tier.clone()) {
        model.set_service_tier(Some(service_tier));
    }
    if let Some(timeout) = approval_timeout {
        let prompt: Arc<dyn ApprovalPrompt> = if let Some(stream) = stream.as_ref() {
            Arc::new(SsePrompt {
                registry: Arc::clone(&stream.registry),
                run_id: stream.run_id.clone(),
                session_id: session.id().to_string(),
                timeout_seconds: timeout.as_secs(),
                events: stream.events.clone(),
            })
        } else {
            surfaces
                .approval
                .clone()
                .expect("an approval surface is present when approval_timeout is set")
        };
        mcp_context.set_approval(Arc::clone(&prompt));
        let grants = hermes_sqlite::SqliteApprovalGrants::open(profile_root.to_path_buf())
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open profile approval store")?;
        tools.approval = Some(StreamApprovals {
            approvals: SessionApprovals::with_shared_grants(
                session.id().clone(),
                timeout,
                Arc::new(grants),
            ),
            prompt,
        });
    }
    // A resumed session supplies its own history; request history only seeds a fresh one.
    let prefix = if is_resume {
        Vec::new()
    } else {
        turn.history.clone()
    };
    let notifier: Option<crate::background_review::ReviewNotifier> =
        surfaces.messenger.clone().and_then(|messenger| {
            let context = surfaces.messaging_context.as_ref()?;
            let platform = context.current_platform.clone()?;
            let chat_id = context.current_chat_id.clone()?;
            let thread_id = context.current_thread_id.clone();
            Some(Arc::new(move |text: &str| {
                let messenger = Arc::clone(&messenger);
                let platform = platform.clone();
                let chat_id = chat_id.clone();
                let thread_id = thread_id.clone();
                let text = text.to_owned();
                let Ok(handle) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                handle.spawn(async move {
                    let _ = messenger
                        .send_notification(
                            &platform,
                            &chat_id,
                            thread_id.as_deref(),
                            &text,
                            Some(&json!({"notify": true})),
                        )
                        .await;
                });
            }) as crate::background_review::ReviewNotifier)
        });
    let review = Some(reviews.reviewer(
        &session.id().to_string(),
        crate::background_review::ReviewSetup {
            root: profile_root.to_path_buf(),
            custom_providers: config.custom_providers.clone(),
            memory_available: tools.inner.has_tool("memory"),
            skills_available: tools.inner.has_tool(hermes_tools::skill_manage::TOOL),
            files: tools.inner.read_only_file_tools(),
            memory_manager: memory_manager.clone(),
        },
        review_main,
        Some(platform),
        notifier,
    ));
    let mut pending_notices: Vec<String> = processes
        .drain_for_turn(&process_session_key, false)
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    if let Some(subagents) = surfaces.subagents.as_ref() {
        pending_notices.extend(
            subagents
                .registry()
                .drain_session_notices(&session_id)
                .into_iter()
                .map(|(_, text)| text),
        );
        if process_session_key != session_id {
            pending_notices.extend(
                subagents
                    .registry()
                    .drain_session_notices(&process_session_key)
                    .into_iter()
                    .map(|(_, text)| text),
            );
        }
    }
    Ok(PreparedGatewayTurn {
        profile_root: profile_root.to_path_buf(),
        session_id: session.id().to_string(),
        session: ClientHistory {
            inner: session,
            prefix,
            stored_rows,
            prompt_cache: Some(prompt_cache_host),
        },
        model,
        tools,
        model_name: served_model,
        max_model_calls,
        compaction,
        review,
        show_reasoning: config.display.show_for_platform(Some(platform)),
        pending_notices,
        _memory_lease: memory_lease,
        _plugin_host: plugin_runtime.plugin_host().cloned(),
        _plugin_runtime: plugin_runtime,
    })
}

/// Append request system messages to the profile persona like upstream's ephemeral prompt.
fn layer_system_prompt(persona: Option<String>, ephemeral: Option<&str>) -> Option<String> {
    let combined = match (persona, ephemeral.filter(|text| !text.is_empty())) {
        (Some(persona), Some(ephemeral)) => format!("{persona}\n\n{ephemeral}"),
        (Some(text), None) => text,
        (None, Some(text)) => text.to_owned(),
        (None, None) => return None,
    };
    let trimmed = combined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[allow(clippy::too_many_arguments)]
async fn run_gateway_turn_with_route_surfaces(
    profile_root: &Path,
    processes: &hermes_tools::terminal::background::Registry,
    reviews: &GatewayReviews,
    memory: MemoryTurnContext,
    turn: &ChatTurn,
    requested_session: RequestedSession,
    turn_route: Option<&TurnRoute>,
    surfaces: TurnSurfaces,
) -> Result<(String, String, TokenUsage, String, String)> {
    let mut prepared = prepare_gateway_turn_with_surfaces(
        profile_root,
        processes,
        reviews,
        memory,
        requested_session,
        None,
        turn,
        API_SERVER_PLATFORM,
        turn_route,
        surfaces,
    )
    .await?;
    let before_len = prepared
        .session
        .inner
        .load()
        .await
        .map(|messages| messages.len())
        .unwrap_or(0);
    let (sender, mut receiver) = mpsc::channel(16);
    let input = prepared.input_text(&turn.user_message);
    let turn = run_turn_with_policy(
        &mut prepared.session,
        &mut prepared.model,
        &prepared.tools,
        TurnInput::New(input),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: prepared.max_model_calls,
            timeout: TURN_TIMEOUT,
            compaction: Some(prepared.compaction.clone()),
            max_input_tokens: None,
        },
        gateway_reliability_policy(profile_root),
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
    let outcome = outcome.context("run gateway model turn")?;
    prepared.review_after_turn().await;
    let reasoning = if prepared.show_reasoning {
        let messages = prepared.session.inner.load().await.unwrap_or_default();
        let start = before_len.min(messages.len());
        messages[start..]
            .iter()
            .filter_map(|message| match message {
                Message::Assistant { reasoning, .. }
                | Message::AssistantToolCalls { reasoning, .. } => {
                    let text = hermes_contracts::reasoning::reasoning_text(reasoning);
                    (!text.trim().is_empty()).then_some(text)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        String::new()
    };
    Ok((
        prepared.session_id,
        outcome.response,
        usage,
        prepared.model_name,
        reasoning,
    ))
}

/// Result text stored for a tool call a newer message interrupted.
const INTERRUPTED_TOOL_NOTE: &str =
    "Interrupted: the user sent a new message before this tool call finished.";

/// Runs messaging-platform turns on the profile's agent: the platform's toolsets, the routed
/// stored session, and the gateway's background processes and reviewers.
pub struct AgentTurnRunner {
    profile_root: PathBuf,
    processes: Arc<hermes_tools::terminal::background::Registry>,
    /// Shared background-subagent registry for messaging turns (`background=true` delegation).
    subagents: Arc<GatewaySubagents>,
    reviews: Arc<GatewayReviews>,
    memory_sessions: Arc<memory_sessions::ApiServerMemorySessions>,
    prompt_cache_sessions: Arc<prompt_cache_sessions::ApiServerPromptCacheSessions>,
    memory_registry: hermes_tools::memory_provider::MemoryProviderRegistry,
    messenger: Option<Arc<dyn hermes_tools::messaging::PlatformMessenger>>,
    bot_mode: Arc<hermes_tools::messaging::BotModeRuntime>,
    hook_runtime: tokio::sync::OnceCell<Arc<hermes_tools::plugins::ProfileHookRuntime>>,
}

impl AgentTurnRunner {
    pub fn new(profile_root: PathBuf) -> Self {
        let processes = hermes_tools::terminal::background::Registry::for_profile(&profile_root);
        processes.set_async_notifications(true);
        let memory_sessions = Arc::new(memory_sessions::ApiServerMemorySessions::from_profile(
            &profile_root,
        ));
        let subagents = Arc::new(GatewaySubagents::new(&profile_root));
        Self {
            profile_root,
            processes: Arc::new(processes),
            subagents,
            reviews: Arc::default(),
            memory_sessions,
            prompt_cache_sessions: Arc::default(),
            memory_registry: Default::default(),
            messenger: None,
            bot_mode: Arc::new(hermes_tools::messaging::BotModeRuntime::system()),
            hook_runtime: tokio::sync::OnceCell::new(),
        }
    }

    /// Shared plugin/shell-hook runtime for this runner: loaded lazily once per profile.
    async fn hook_runtime(&self) -> Arc<hermes_tools::plugins::ProfileHookRuntime> {
        Arc::clone(
            self.hook_runtime
                .get_or_init(|| async {
                    Arc::new(
                        hermes_tools::plugins::ProfileHookRuntime::load_profile(
                            &self.profile_root,
                            false,
                        )
                        .await,
                    )
                })
                .await,
        )
    }

    /// Inject a provider registry for messaging-platform turn tests/embedders.
    pub fn with_memory_registry(
        mut self,
        registry: hermes_tools::memory_provider::MemoryProviderRegistry,
    ) -> Self {
        self.memory_registry = registry;
        self
    }

    /// Attach the gateway platform bridge used by `message_agent` and `react_to_message`.
    pub fn with_platform_messenger(
        mut self,
        messenger: Arc<dyn hermes_tools::messaging::PlatformMessenger>,
    ) -> Self {
        self.messenger = Some(messenger);
        self
    }

    /// Inject a Bot Mode runtime (tests/hosts): roster source, peer/local transports and clock.
    pub fn with_bot_mode_runtime(
        mut self,
        runtime: Arc<hermes_tools::messaging::BotModeRuntime>,
    ) -> Self {
        self.bot_mode = runtime;
        self
    }

    pub fn bot_mode_runtime(&self) -> Arc<hermes_tools::messaging::BotModeRuntime> {
        Arc::clone(&self.bot_mode)
    }

    async fn run_inner(
        &self,
        request: crate::router::TurnRequest,
        source: Option<crate::platform::SessionSource>,
    ) -> Result<String> {
        let steer = request.steer.clone();
        let turn = ChatTurn {
            system_prompt: request.channel_prompt.clone(),
            history: Vec::new(),
            user_message: request.text.clone(),
            first_user: request.text,
        };
        let profile_env = hermes_config::credentials::ProfileEnv::load(&self.profile_root);
        let lookup = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
        let mut messaging =
            hermes_tools::messaging::MessagingContext::from_lookup(&self.profile_root, &lookup);
        messaging.profile_home = Some(self.profile_root.clone());
        messaging.inbound_text = Some(turn.user_message.clone());
        messaging.session_id = Some(request.session_id.to_string());
        messaging.session_title =
            hermes_sqlite::get_session_api(&self.profile_root, request.session_id.as_str())
                .ok()
                .flatten()
                .and_then(|session| session.title)
                .map(|title| title.trim().to_owned());
        if let Some(source) = source {
            messaging.current_platform = Some(source.platform.to_string());
            messaging.current_chat_id = Some(source.chat_id.clone());
            messaging.current_thread_id = source.thread_id.clone();
            messaging.current_message_id = source.message_id.clone();
            if messaging.turn_author.is_none() && source.is_bot {
                messaging.turn_author = Some(hermes_tools::messaging::author::TurnAuthor {
                    id: source
                        .user_id
                        .clone()
                        .unwrap_or_else(|| format!("bot:{}", source.chat_id)),
                    name: source
                        .user_name
                        .clone()
                        .unwrap_or_else(|| source.chat_id.clone()),
                    is_bot: true,
                    hops: None,
                    origin: None,
                });
            }
        }
        let process_session_key = request
            .session_key
            .clone()
            .unwrap_or_else(|| request.session_id.to_string());
        let surfaces = TurnSurfaces {
            clarify: request.clarify.clone(),
            clarify_default: true,
            approval: request.approval.clone(),
            messenger: self.messenger.clone(),
            messaging_context: Some(messaging),
            bot_mode: Some(Arc::clone(&self.bot_mode)),
            process_session_key: Some(process_session_key),
            plugin_runtime: Some(self.hook_runtime().await),
            subagents: Some(Arc::clone(&self.subagents)),
            ..TurnSurfaces::default()
        };
        let turn_route = request.model_override.as_ref().map(|override_| TurnRoute {
            model: override_.model.clone(),
            provider: override_.provider.clone(),
            base_url: override_.base_url.clone(),
            ..TurnRoute::default()
        });
        let mut prepared = prepare_gateway_turn_with_surfaces(
            &self.profile_root,
            &self.processes,
            &self.reviews,
            MemoryTurnContext {
                sessions: Some(Arc::clone(&self.memory_sessions)),
                registry: Some(self.memory_registry.clone()),
                prompt_cache_sessions: Some(Arc::clone(&self.prompt_cache_sessions)),
            },
            RequestedSession::Named(request.session_id),
            None,
            &turn,
            request.platform.as_str(),
            turn_route.as_ref(),
            surfaces,
        )
        .await?;
        // A turn this session's previous message started may have been interrupted mid-batch.
        hermes_runtime::settle_interrupted_tools(&mut prepared.session, INTERRUPTED_TOOL_NOTE)
            .await
            .context("close interrupted tool calls")?;
        let (sender, mut receiver) = mpsc::channel(16);
        let input = prepared.input_text(&turn.user_message);
        let outcome = run_turn_steered_with_policy(
            &mut prepared.session,
            &mut prepared.model,
            &prepared.tools,
            TurnInput::New(input),
            sender,
            request.cancel,
            TurnLimits {
                max_model_calls: prepared.max_model_calls,
                timeout: TURN_TIMEOUT,
                compaction: Some(prepared.compaction.clone()),
                max_input_tokens: None,
            },
            Some(&steer),
            gateway_reliability_policy(&self.profile_root),
        );
        let drain = async { while receiver.recv().await.is_some() {} };
        let (outcome, ()) = tokio::join!(outcome, drain);
        let outcome = outcome.context("run gateway model turn")?;
        prepared.review_after_turn().await;
        Ok(outcome.response)
    }
}

#[async_trait]
impl crate::router::TurnRunner for AgentTurnRunner {
    async fn run(&self, request: crate::router::TurnRequest) -> Result<String> {
        self.run_inner(request, None).await
    }

    async fn run_with_source(
        &self,
        request: crate::router::TurnRequest,
        source: Option<crate::platform::SessionSource>,
    ) -> Result<String> {
        self.run_inner(request, source).await
    }

    fn drain_turn_notifications(&self, session_key: &str) -> Vec<String> {
        let mut texts: Vec<String> = self
            .processes
            .drain_for_turn(session_key, false)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        texts.extend(
            self.subagents
                .registry()
                .drain_session_notices(session_key)
                .into_iter()
                .map(|(_, text)| text),
        );
        texts
    }

    fn tick_background(&self) {
        self.processes.refresh_detached();
        self.processes.heartbeat_tick();
        self.subagents.registry().sweep_stalled();
        self.subagents.registry().auto_resume_tick();
    }

    async fn invoke_hook(&self, name: &str, payload: serde_json::Value) -> Vec<serde_json::Value> {
        self.hook_runtime().await.invoke_hook(name, payload).await
    }
}

fn merge_usage(current: TokenUsage, next: TokenUsage) -> TokenUsage {
    current.merge(next)
}

fn chat_usage_payload(usage: TokenUsage) -> Value {
    let prompt_tokens = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": prompt_tokens.saturating_add(usage.output_tokens),
    })
}

struct GatewayStreamTask<T: Send + 'static = Result<CommittedTurn, TurnError>> {
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<T>>,
    cleanup_grace: Duration,
}

impl<T: Send + 'static> Drop for GatewayStreamTask<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
        let Some(mut task) = self.task.take() else {
            return;
        };
        let cleanup_grace = self.cleanup_grace;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if tokio::time::timeout(cleanup_grace, &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            });
        } else {
            task.abort();
        }
    }
}

struct ChatCompletionSse {
    receiver: mpsc::Receiver<TurnEvent>,
    task: GatewayStreamTask,
    completion_id: String,
    model: String,
    created: u64,
    role_sent: bool,
    final_sent: bool,
    done_sent: bool,
    usage: TokenUsage,
    calls: CallLog,
    running: HashSet<String>,
    approval_events: mpsc::UnboundedReceiver<Value>,
    _run: RunGuard,
    show_reasoning: bool,
}

impl ChatCompletionSse {
    fn chunk(&self, delta: Value, finish_reason: Option<&str>) -> Value {
        json!({
            "id": self.completion_id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        })
    }

    async fn next_event(&mut self) -> Option<Event> {
        if !self.role_sent {
            self.role_sent = true;
            return Some(
                Event::default().data(self.chunk(json!({"role":"assistant"}), None).to_string()),
            );
        }
        if self.final_sent && !self.done_sent {
            self.done_sent = true;
            return Some(Event::default().data("[DONE]"));
        }
        if self.done_sent {
            return None;
        }

        loop {
            let received = tokio::select! {
                event = self.receiver.recv() => event,
                Some(payload) = self.approval_events.recv() => {
                    let name = payload
                        .get("event")
                        .and_then(Value::as_str)
                        .unwrap_or("approval.request");
                    return Some(
                        Event::default()
                            .event(name)
                            .data(payload.to_string()),
                    );
                }
            };
            match received {
                Some(TurnEvent::Text { delta }) if !delta.is_empty() => {
                    return Some(
                        Event::default()
                            .data(self.chunk(json!({"content":delta}), None).to_string()),
                    );
                }
                Some(TurnEvent::Reasoning { delta })
                    if !delta.is_empty() && self.show_reasoning =>
                {
                    return Some(
                        Event::default().data(
                            self.chunk(json!({"reasoning_content":delta}), None)
                                .to_string(),
                        ),
                    );
                }
                Some(TurnEvent::Usage { counts }) => {
                    self.usage = merge_usage(self.usage, counts);
                }
                Some(TurnEvent::ToolStarted { id, name }) => {
                    let call = self
                        .calls
                        .lock()
                        .ok()
                        .and_then(|calls| calls.get(&id).cloned());
                    // Underscore tools stay off the wire, as upstream's `_on_tool_start` does.
                    if name.starts_with('_') {
                        continue;
                    }
                    let arguments = call.map_or(Value::Null, |call| call.arguments);
                    let payload = tool_progress::running(&id, &name, &arguments);
                    self.running.insert(id);
                    return Some(
                        Event::default()
                            .event("hermes.tool.progress")
                            .data(payload.to_string()),
                    );
                }
                Some(TurnEvent::ToolFinished { id }) => {
                    if !self.running.remove(&id) {
                        continue;
                    }
                    let name = self
                        .calls
                        .lock()
                        .ok()
                        .and_then(|calls| calls.get(&id).map(|call| call.name.clone()))
                        .unwrap_or_default();
                    return Some(
                        Event::default()
                            .event("hermes.tool.progress")
                            .data(tool_progress::completed(&id, &name).to_string()),
                    );
                }
                Some(_) => {}
                None => {
                    let task_result = if let Some(task) = self.task.task.as_mut() {
                        let result = task.await;
                        self.task.task.take();
                        Some(result)
                    } else {
                        None
                    };
                    let succeeded = matches!(task_result, Some(Ok(Ok(_))));
                    let mut finish =
                        self.chunk(json!({}), Some(if succeeded { "stop" } else { "error" }));
                    finish["usage"] = chat_usage_payload(self.usage);
                    if !succeeded {
                        finish["error"] = json!({
                            "message": "The configured model request failed",
                            "type": "model_error",
                        });
                    }
                    self.final_sent = true;
                    return Some(Event::default().data(finish.to_string()));
                }
            }
        }
    }
}

fn stream_gateway_turn(
    mut prepared: PreparedGatewayTurn,
    content: String,
    model: String,
    completion_id: String,
    approval_events: mpsc::UnboundedReceiver<Value>,
    run: RunGuard,
    slot: runs::TurnSlot,
) -> Response {
    let session_id = prepared.session_id.clone();
    let calls = Arc::clone(&prepared.tools.calls);
    let show_reasoning = prepared.show_reasoning;
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let policy = gateway_reliability_policy(&prepared.profile_root);
    let (sender, receiver) = mpsc::channel(16);
    let task = tokio::spawn(async move {
        let _slot = slot;
        let input = prepared.input_text(&content);
        let result = run_turn_with_policy(
            &mut prepared.session,
            &mut prepared.model,
            &prepared.tools,
            TurnInput::New(input),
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
        if result.is_ok() {
            prepared.review_after_turn().await;
        }
        result
    });
    let state = ChatCompletionSse {
        receiver,
        task: GatewayStreamTask {
            cancel,
            task: Some(task),
            cleanup_grace: Duration::from_secs(2),
        },
        completion_id,
        model,
        created,
        role_sent: false,
        final_sent: false,
        done_sent: false,
        usage: TokenUsage::default(),
        calls,
        running: HashSet::new(),
        approval_events,
        _run: run,
        show_reasoning,
    };
    let body = stream::unfold(state, |mut state| async move {
        state
            .next_event()
            .await
            .map(|event| (Ok::<_, Infallible>(event), state))
    });
    let mut response = Sse::new(body)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&session_id) {
        response.headers_mut().insert("X-Hermes-Session-Id", value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn api_error(status: StatusCode, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": kind}})),
    )
        .into_response()
}

fn auth_error() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "Invalid gateway API key (API_SERVER_KEY)", "type": "gateway_auth_error", "code": "gateway_auth_failed"}}))).into_response()
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "platform": "hermes-agent",
        "version": VERSION,
    }))
}

fn readiness_check(status: &str, detail: Option<String>, extra: Value) -> Value {
    let mut object = Map::new();
    object.insert("status".to_owned(), json!(status));
    if let Some(detail) = detail {
        object.insert("detail".to_owned(), json!(detail));
    }
    if let (Some(extra), Some(map)) = (extra.as_object(), Some(&mut object)) {
        for (key, value) in extra {
            map.insert(key.clone(), value.clone());
        }
    }
    Value::Object(object)
}

/// `GET /health/detailed` — authenticated gateway state, platforms, readiness and metrics.
async fn health_detailed(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let (state_db, config_check, memory_probe) = tokio::task::spawn_blocking(move || {
        let db_path = root.join("sessions.sqlite3");
        let state_db = if !db_path.exists() {
            readiness_check("ok", None, json!({}))
        } else {
            match hermes_sqlite::session_store_health(&db_path) {
                Ok(None) => readiness_check("ok", None, json!({})),
                Ok(Some(_)) => {
                    readiness_check("unavailable", Some("corrupt".to_owned()), json!({}))
                }
                Err(_) => readiness_check("unavailable", Some("unreadable".to_owned()), json!({})),
            }
        };
        let config_path = root.join("config.yaml");
        let config_check = match std::fs::read_to_string(&config_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                readiness_check("ok", Some("using defaults".to_owned()), json!({}))
            }
            Err(_) => readiness_check(
                "degraded",
                Some("config backend unavailable".to_owned()),
                json!({}),
            ),
            Ok(source) => match hermes_config::document::merged_config(&source) {
                Ok(Value::Object(_)) => readiness_check("ok", None, json!({})),
                Ok(_) => readiness_check(
                    "degraded",
                    Some("top level is not a mapping".to_owned()),
                    json!({}),
                ),
                Err(_) => readiness_check("degraded", Some("invalid config".to_owned()), json!({})),
            },
        };
        let memory_probe =
            hermes_runtime::monitoring::collect_memory_status(Some(&root), chrono::Utc::now())
                .to_json();
        (state_db, config_check, memory_probe)
    })
    .await
    .unwrap_or_else(|_| {
        (
            readiness_check("unavailable", Some("probe failed".to_owned()), json!({})),
            readiness_check("degraded", Some("probe failed".to_owned()), json!({})),
            json!({"pressure": "unknown"}),
        )
    });
    let draining = drain_requested(&state.profile_root);
    let gateway_state = if draining { "draining" } else { "running" };
    let (active_runs, stored_runs) = state.runs.counts();
    let processes = state
        .processes
        .list()
        .get("processes")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("status").and_then(Value::as_str) == Some("running"))
                .count()
        })
        .unwrap_or(0);
    let readiness_checks = json!({
        "state_db": state_db,
        "session_store": state_db,
        "config": config_check,
        "model": readiness_check(
            if state.model_name.trim().is_empty() { "degraded" } else { "ok" },
            None,
            json!({}),
        ),
        "disk": readiness_check("ok", Some("disk probe not ported".to_owned()), json!({})),
        "gateway": readiness_check(
            "ok",
            None,
            json!({"state": gateway_state, "connected_platforms": 1, "platforms": 1}),
        ),
        "background_queues": readiness_check(
            "ok",
            None,
            json!({
                "active_api_runs": active_runs,
                "process_completions": 0,
                "active_delegations": 0,
                "active_background_processes": processes,
            }),
        ),
    });
    let all_ok = readiness_checks.as_object().is_some_and(|checks| {
        checks
            .values()
            .all(|check| check.get("status").and_then(Value::as_str) == Some("ok"))
    });
    let readiness_status = if all_ok { "ok" } else { "degraded" };
    let readiness = json!({
        "status": readiness_status,
        "checks": readiness_checks,
    });
    let api_status = state.metrics.snapshot(active_runs, stored_runs);
    let metrics_today = api_status
        .get("metrics_today")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let last_heartbeat = api_status
        .get("last_heartbeat")
        .cloned()
        .unwrap_or(Value::Null);
    let gateway_running = true;
    let drainable_state = matches!(gateway_state, "running" | "degraded");
    let gateway_drainable = gateway_running && drainable_state;
    let active_agents = active_runs;
    let gateway_busy = gateway_drainable && active_agents > 0;
    let runtime = read_runtime_status(&state.profile_root);
    let owner_pid = std::process::id();
    let ownership = json!({
        "owner_pid": owner_pid,
        "process_started_at": hermes_config::gateway_pid::process_start_time(owner_pid),
        "runtime": runtime,
        "runs": {
            "durable": state.runs.is_durable(),
            "active": active_runs,
            "stored": stored_runs,
        },
    });
    Json(json!({
        "status": readiness_status,
        "readiness": readiness,
        "platform": "hermes-agent",
        "version": VERSION,
        "gateway_state": gateway_state,
        "platforms": {
            "api_server": {
                "state": "connected",
                "metrics": api_status,
            },
        },
        "api_server": api_status,
        "metrics_today": metrics_today,
        "last_heartbeat": last_heartbeat,
        "active_agents": active_agents,
        "gateway_busy": gateway_busy,
        "gateway_drainable": gateway_drainable,
        "exit_reason": null,
        "updated_at": iso_now(),
        "pid": owner_pid,
        "memory": memory_probe,
        "ownership": ownership,
    }))
    .into_response()
}

fn query_flag(query: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match query
        .get(key)
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

/// `GET /api/model/options` — authenticated API-server model inventory. The dashboard route
/// uses the same path through its own auth gate; compat dispatch in `dashboard` selects this
/// handler for API_SERVER_KEY callers, matching upstream's native route.
async fn model_options(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let include_unconfigured = query_flag(&query, "include_unconfigured", true);
    let explicit_only = query_flag(&query, "explicit_only", false);
    Json(dashboard::model_options_payload(
        &state,
        include_unconfigured,
        explicit_only,
    ))
    .into_response()
}

/// `GET /v1/skills` — deterministic name/description/category listing of profile skills.
async fn skills(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || {
        hermes_tools::skills_list::catalog_for_dashboard(&root)
    })
    .await;
    match result {
        Ok(Ok(rows)) => {
            let data: Vec<Value> = rows
                .into_iter()
                .map(|row| {
                    json!({
                        "name": row.get("name").cloned().unwrap_or(Value::Null),
                        "description": row.get("description").cloned().unwrap_or(Value::Null),
                        "category": row.get("category").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Json(json!({"object": "list", "data": data})).into_response()
        }
        _ => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to enumerate skills",
            "server_error",
        ),
    }
}

/// `GET /v1/toolsets` — api_server toolsets with enabled/configured state and tool names.
async fn toolsets(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let rows = dashboard::toolset_rows(&state);
    Json(json!({
        "object": "list",
        "platform": "api_server",
        "data": rows,
    }))
    .into_response()
}

async fn models(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.api_key) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "message": "Invalid gateway API key (API_SERVER_KEY)",
                    "type": "gateway_auth_error",
                    "code": "gateway_auth_failed",
                }
            })),
        )
            .into_response();
    }
    let model_name = state.model_name.as_ref();
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Json(json!({
        "object": "list",
        "data": [{
            "id": model_name,
            "object": "model",
            "created": created,
            "owned_by": "hermes",
            "permission": [],
            "root": model_name,
            "parent": null,
        }],
    }))
    .into_response()
}

/// `GET /v1/capabilities` — the stable, machine-readable API surface for external UIs.
async fn capabilities(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let features = json!({
        "chat_completions": true,
        "chat_completions_streaming": true,
        "responses_api": true,
        "responses_streaming": true,
        "run_submission": true,
        "runs_idempotency": {
            "supported": true,
            "durable": state.runs.is_durable(),
            "retention_seconds": hermes_sqlite::RETENTION_SECONDS,
        },
        "run_status": true,
        "run_events_sse": true,
        "run_stop": true,
        "run_steer": true,
        "run_approval_response": true,
        "tool_progress_events": true,
        "approval_events": true,
        "session_resources": true,
        "model_options": true,
        "session_chat": true,
        "session_chat_streaming": true,
        "session_fork": true,
        "session_model_lock": true,
        "reasoning_streaming": true,
        "admin_config_rw": false,
        "jobs_admin": false,
        "memory_write_api": false,
        "skills_api": true,
        "audio_api": false,
        "realtime_voice": false,
        "session_continuity_header": "X-Hermes-Session-Id",
        "session_key_header": "X-Hermes-Session-Key",
        "run_unknown_resolution": true,
        "cors": false,
    });
    let endpoints = json!({
        "health": {"method": "GET", "path": "/health"},
        "health_detailed": {"method": "GET", "path": "/health/detailed"},
        "models": {"method": "GET", "path": "/v1/models"},
        "model_options": {"method": "GET", "path": "/api/model/options"},
        "chat_completions": {"method": "POST", "path": "/v1/chat/completions"},
        "responses": {"method": "POST", "path": "/v1/responses"},
        "runs": {"method": "POST", "path": "/v1/runs"},
        "run_status": {"method": "GET", "path": "/v1/runs/{run_id}"},
        "run_events": {"method": "GET", "path": "/v1/runs/{run_id}/events"},
        "run_approval": {"method": "POST", "path": "/v1/runs/{run_id}/approval"},
        "run_steer": {"method": "POST", "path": "/v1/runs/{run_id}/steer"},
        "run_stop": {"method": "POST", "path": "/v1/runs/{run_id}/stop"},
        "run_resolve_unknown": {"method": "POST", "path": "/v1/runs/{run_id}/resolve-unknown"},
        "skills": {"method": "GET", "path": "/v1/skills"},
        "toolsets": {"method": "GET", "path": "/v1/toolsets"},
        "sessions": {"method": "GET", "path": "/api/sessions"},
        "session_create": {"method": "POST", "path": "/api/sessions"},
        "session": {"method": "GET", "path": "/api/sessions/{session_id}"},
        "session_update": {"method": "PATCH", "path": "/api/sessions/{session_id}"},
        "session_delete": {"method": "DELETE", "path": "/api/sessions/{session_id}"},
        "session_messages": {"method": "GET", "path": "/api/sessions/{session_id}/messages"},
        "session_fork": {"method": "POST", "path": "/api/sessions/{session_id}/fork"},
        "session_chat": {"method": "POST", "path": "/api/sessions/{session_id}/chat"},
        "session_chat_stream": {"method": "POST", "path": "/api/sessions/{session_id}/chat/stream"},
        "session_model_lock": {"method": "POST", "path": "/api/sessions/{session_id}/model"},
    });
    Json(json!({
        "object": "hermes.api_server.capabilities",
        "platform": "hermes-agent",
        "model": state.model_name.as_ref(),
        "auth": {"type": "bearer", "required": true},
        "runtime": {
            "mode": "server_agent",
            "tool_execution": "server",
            "split_runtime": false,
            "description": "The API server creates a server-side Hermes AIAgent; tools execute on the API-server host unless a future explicit split-runtime mode is enabled.",
        },
        "features": features,
        "endpoints": endpoints,
    }))
    .into_response()
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(header) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(token) = header.strip_prefix("Bearer ") else {
        return false;
    };
    bool::from(token.trim().as_bytes().ct_eq(expected.as_bytes()))
}

fn has_usable_api_key(value: &str) -> bool {
    let key = value.trim();
    if key.chars().count() < 16
        || matches!(
            key.to_ascii_lowercase().as_str(),
            "*" | "**"
                | "***"
                | "changeme"
                | "your_api_key"
                | "your_api_key_here"
                | "your-api-key"
                | "placeholder"
                | "example"
                | "dummy"
                | "null"
                | "none"
        )
    {
        return false;
    }
    let lowered = key.to_ascii_lowercase();
    if lowered.starts_with("your_") && lowered.ends_with("_here") {
        return false;
    }
    for prefix in ["sk-", "ghp_", "hf_"] {
        if let Some(tail) = lowered.strip_prefix(prefix)
            && !tail.is_empty()
            && tail.chars().all(|ch| ch == 'x')
        {
            return false;
        }
    }
    let compact: String = lowered
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '-' | '_'))
        .collect();
    if compact.is_empty() || compact.chars().all(|ch| ch == 'x') {
        return false;
    }
    let authorization = format!("Bearer {key}");
    HeaderValue::from_str(&authorization)
        .ok()
        .and_then(|value| value.to_str().ok().map(str::to_owned))
        .is_some_and(|value| value == authorization)
}

pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod plugin_hooks_tests;

#[cfg(test)]
mod surface_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use hermes_runtime::{CommittedTurn, TurnError};
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::{
        CallLog, ChatCompletionSse, GatewayStreamTask, HashSet, TokenUsage, TurnSurfaces,
        has_usable_api_key, resolve_model_name,
    };

    struct DropSignal(Option<oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    #[test]
    fn derived_session_id_hashes_system_newline_first_user() {
        assert_eq!(
            super::derive_chat_session_id(None, "Hello").as_str(),
            "api-7c129c8425088ece"
        );
        assert_eq!(
            super::derive_chat_session_id(Some("Rule A"), "Hello").as_str(),
            "api-c1e45868761d500e"
        );
    }

    #[test]
    fn gateway_key_must_be_present_strong_and_non_placeholder() {
        assert!(has_usable_api_key("synthetic-gateway-key-32-characters"));
        assert!(!has_usable_api_key(""));
        assert!(!has_usable_api_key("too-short"));
        assert!(!has_usable_api_key("placeholder"));
        assert!(!has_usable_api_key("your_api_server_secret_here"));
        assert!(!has_usable_api_key("xxxxxxxxxxxxxxxx"));
        assert!(!has_usable_api_key("sk-xxxxxxxxxxxxxxxx"));
        assert!(!has_usable_api_key("synthetic-gateway-key-é"));
        assert!(!has_usable_api_key("synthetic-gateway-key\nwith-newline"));
    }

    #[test]
    fn advertised_model_uses_override_then_selected_profile_then_default() {
        assert_eq!(
            resolve_model_name(Some("coder"), Some(" operator-model ")),
            "operator-model"
        );
        assert_eq!(resolve_model_name(Some("coder"), None), "coder");
        assert_eq!(resolve_model_name(Some("default"), None), "hermes-agent");
    }

    #[test]
    fn gateway_tools_oneshot_footprint_drops_clarify_and_joins_delegate_schema() {
        struct FakeClarify;
        #[async_trait]
        impl hermes_tools::clarify::ClarifyPrompt for FakeClarify {
            async fn ask(
                &self,
                _questions: &[hermes_tools::clarify::ClarifyQuestion],
            ) -> hermes_tools::clarify::ClarifyReply {
                hermes_tools::clarify::ClarifyReply::default()
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let surfaces = TurnSurfaces {
            clarify: Some(Arc::new(FakeClarify)),
            clarify_default: true,
            oneshot: true,
            ..TurnSurfaces::default()
        };
        let tools = super::gateway_tools(
            temporary.path(),
            "platform_toolsets:\n  api_server: [delegation, clarify]\n",
            "api_server",
            &surfaces,
        )
        .unwrap();
        assert!(!tools.has_tool("clarify"));
        assert!(
            !tools
                .selected_toolsets()
                .contains(&hermes_tools::Toolset::CLARIFY)
        );
        let definitions = tools.definitions().unwrap();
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
    }

    #[tokio::test]
    async fn gateway_prepare_detects_oneshot_session_source() {
        struct FakeClarify;
        #[async_trait]
        impl hermes_tools::clarify::ClarifyPrompt for FakeClarify {
            async fn ask(
                &self,
                _questions: &[hermes_tools::clarify::ClarifyQuestion],
            ) -> hermes_tools::clarify::ClarifyReply {
                hermes_tools::clarify::ClarifyReply::default()
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:1/v1\n  default: test-model\nplatform_toolsets:\n  api_server: [delegation, clarify]\n",
        )
        .unwrap();
        hermes_sqlite::create_session_api(
            &root,
            hermes_sqlite::NewSession {
                id: Some("oneshot-session".to_owned()),
                source: "oneshot".to_owned(),
                title: None,
                system_prompt: None,
                model: None,
                model_config: None,
                hidden: false,
                parent_session_id: None,
            },
        )
        .unwrap();
        let processes = hermes_tools::terminal::background::Registry::for_profile(&root);
        let reviews = super::GatewayReviews::default();
        let memory = super::MemoryTurnContext {
            sessions: None,
            registry: None,
            prompt_cache_sessions: None,
        };
        let turn = super::messages::ChatTurn {
            system_prompt: None,
            history: Vec::new(),
            user_message: "hello".to_owned(),
            first_user: "hello".to_owned(),
        };
        let prepared = super::prepare_gateway_turn_with_surfaces(
            &root,
            &processes,
            &reviews,
            memory,
            super::RequestedSession::Explicit("oneshot-session".parse().unwrap()),
            None,
            &turn,
            "api_server",
            None,
            super::TurnSurfaces {
                clarify: Some(Arc::new(FakeClarify)),
                clarify_default: true,
                ..super::TurnSurfaces::default()
            },
        )
        .await
        .expect("prepare gateway turn");
        assert!(!prepared.tools.inner.has_tool("clarify"));
        let definitions = prepared.tools.inner.definitions().unwrap();
        let delegate = definitions
            .iter()
            .find(|definition| definition["function"]["name"] == "delegate_task")
            .expect("delegate_task definition");
        let properties = delegate["function"]["parameters"]["properties"]
            .as_object()
            .unwrap();
        assert!(!properties.contains_key("action"));
        assert!(!properties.contains_key("background"));
    }

    #[test]
    fn messaging_turn_surfaces_expose_bridge_and_clarify_tools() {
        struct FakeClarify;
        #[async_trait]
        impl hermes_tools::clarify::ClarifyPrompt for FakeClarify {
            async fn ask(
                &self,
                _questions: &[hermes_tools::clarify::ClarifyQuestion],
            ) -> hermes_tools::clarify::ClarifyReply {
                hermes_tools::clarify::ClarifyReply::default()
            }
        }
        struct FakeMessenger;
        #[async_trait]
        impl hermes_tools::messaging::PlatformMessenger for FakeMessenger {
            async fn send_agent_message(
                &self,
                _target: &str,
                _body: &str,
                _expects_reply: bool,
            ) -> Result<hermes_tools::messaging::AgentDelivery, String> {
                Err("unused".to_owned())
            }
            async fn react(
                &self,
                _platform: &str,
                _chat_id: &str,
                _message_id: &str,
                _emoji: &str,
            ) -> Result<hermes_tools::messaging::ReactionReceipt, String> {
                Err("unused".to_owned())
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let surfaces = TurnSurfaces {
            clarify: Some(Arc::new(FakeClarify)),
            clarify_default: true,
            approval: None,
            messenger: Some(Arc::new(FakeMessenger)),
            messaging_context: Some(hermes_tools::messaging::MessagingContext {
                allowed_targets: vec!["telegram:2".to_owned()],
                current_platform: Some("telegram".to_owned()),
                current_chat_id: Some("1".to_owned()),
                current_message_id: Some("m-1".to_owned()),
                ..Default::default()
            }),
            bot_mode: None,
            process_session_key: None,
            plugin_runtime: None,
            subagents: None,
            ..TurnSurfaces::default()
        };
        let tools = super::gateway_tools(temporary.path(), "", "telegram", &surfaces).unwrap();
        assert!(tools.has_tool("clarify"));
        assert!(tools.has_tool("message_agent"));
        assert!(tools.has_tool("react_to_message"));

        // API-only and explicitly restricted turns keep the tools off.
        let plain =
            super::gateway_tools(temporary.path(), "", "api_server", &TurnSurfaces::default())
                .unwrap();
        assert!(!plain.has_tool("clarify"));
        assert!(!plain.has_tool("message_agent"));
        assert!(!plain.has_tool("react_to_message"));
        let restricted = super::gateway_tools(
            temporary.path(),
            "platform_toolsets:\n  telegram: [todo]\n",
            "telegram",
            &surfaces,
        )
        .unwrap();
        assert!(!restricted.has_tool("clarify"));
        assert!(!restricted.has_tool("message_agent"));
        assert!(!restricted.has_tool("react_to_message"));
        let opted = TurnSurfaces {
            clarify: surfaces.clarify.clone(),
            ..TurnSurfaces::default()
        };
        let opted = super::gateway_tools(
            temporary.path(),
            "platform_toolsets:\n  api_server: [clarify]\n",
            "api_server",
            &opted,
        )
        .unwrap();
        assert!(opted.has_tool("clarify"));
        assert!(!opted.has_tool("message_agent"));
    }

    #[test]
    fn bot_mode_bot_chat_gate_controls_messaging_tool_surface() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        std::fs::write(
            root.join("profile.yaml"),
            "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
        )
        .unwrap();
        let runtime = Arc::new(hermes_tools::messaging::BotModeRuntime::system());
        let bot_chat_context = hermes_tools::messaging::MessagingContext {
            profile_home: Some(root.to_path_buf()),
            session_title: Some(hermes_tools::messaging::BOT_CHAT_TITLE.to_owned()),
            ..Default::default()
        };
        let bot_chat_surfaces = TurnSurfaces {
            messaging_context: Some(bot_chat_context.clone()),
            bot_mode: Some(Arc::clone(&runtime)),
            ..Default::default()
        };
        let bot_chat_tools =
            super::gateway_tools(root, "", "api_server", &bot_chat_surfaces).unwrap();
        assert!(bot_chat_tools.has_tool("message_agent"));
        assert!(bot_chat_tools.has_tool("react_to_message"));

        let other_surfaces = TurnSurfaces {
            messaging_context: Some(hermes_tools::messaging::MessagingContext {
                session_title: Some("Ordinary chat".to_owned()),
                ..bot_chat_context.clone()
            }),
            bot_mode: Some(Arc::clone(&runtime)),
            ..Default::default()
        };
        let other_tools = super::gateway_tools(root, "", "api_server", &other_surfaces).unwrap();
        assert!(!other_tools.has_tool("message_agent"));
        assert!(!other_tools.has_tool("react_to_message"));

        // Unmanaged installs keep the pre-existing platform-messenger auto surface.
        let plain = tempfile::tempdir().unwrap();
        let unmanaged_surfaces = TurnSurfaces {
            messaging_context: Some(hermes_tools::messaging::MessagingContext {
                profile_home: Some(plain.path().to_path_buf()),
                session_title: Some("Ordinary chat".to_owned()),
                ..Default::default()
            }),
            bot_mode: Some(runtime),
            ..Default::default()
        };
        let unmanaged_tools =
            super::gateway_tools(plain.path(), "", "api_server", &unmanaged_surfaces).unwrap();
        assert!(!unmanaged_tools.has_tool("message_agent"));
        // Explicit platform_toolsets opt-in still offers the tools (dispatch gate still applies).
        let opted = super::gateway_tools(
            plain.path(),
            "platform_toolsets:\n  api_server: [messaging]\n",
            "api_server",
            &unmanaged_surfaces,
        )
        .unwrap();
        assert!(opted.has_tool("message_agent"));
        assert!(opted.has_tool("react_to_message"));
    }

    #[test]
    fn explicitly_configured_toolsets_are_offered() {
        let temporary = tempfile::tempdir().unwrap();
        let source = "platform_toolsets:\n  telegram: [session_search, vision, video, image_gen, video_gen, tts, stt, browser, browser-cdp, browser-use, computer_use]\n";
        let tools = super::gateway_tools(
            temporary.path(),
            source,
            "telegram",
            &TurnSurfaces::default(),
        )
        .unwrap();
        assert_eq!(
            tools
                .selected_toolsets()
                .iter()
                .map(|toolset| toolset.name())
                .collect::<Vec<_>>(),
            [
                "session_search",
                "vision",
                "video",
                "image_gen",
                "video_gen",
                "tts",
                "stt",
                "browser",
                "browser-cdp",
                "browser-use",
                "computer_use"
            ]
        );
        assert!(tools.has_tool("session_search"));

        // Defaults and bundles do not turn them on.
        for source in ["", "platform_toolsets:\n  telegram: [hermes-telegram]\n"] {
            let tools = super::gateway_tools(
                temporary.path(),
                source,
                "telegram",
                &TurnSurfaces::default(),
            )
            .unwrap();
            assert!(!tools.has_tool("session_search"));
        }
    }

    #[test]
    fn platform_restrictions_and_disabled_toolsets_gate_gateway_tools() {
        let temporary = tempfile::tempdir().unwrap();
        let source = "platform_toolsets:\n  telegram: [discord, todo, memory, web]\nagent:\n  disabled_toolsets: [memory, web]\n";
        let tools = super::gateway_tools(
            temporary.path(),
            source,
            "telegram",
            &TurnSurfaces::default(),
        )
        .unwrap();
        let selected: Vec<&str> = tools
            .selected_toolsets()
            .iter()
            .map(|toolset| toolset.name())
            .collect();
        assert!(selected.contains(&"todo"), "{selected:?}");
        assert!(!selected.contains(&"memory"), "{selected:?}");
        assert!(!selected.contains(&"web"), "{selected:?}");
        assert!(!selected.contains(&"discord"), "{selected:?}");
    }

    #[test]
    fn ignored_toolsets_are_named_with_a_reason() {
        let source = "mcp_servers:\n  docs:\n    command: docs\n";
        let names = [
            "todo",
            "clarify",
            "file",
            "spotify",
            "docs",
            "mcp-docs",
            "no_mcp",
            "hermes-cli",
        ]
        .map(str::to_owned);
        let ignored = super::ignored_toolsets(&names, &[hermes_tools::Toolset::TODO], source);
        assert_eq!(
            ignored
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["clarify", "file", "spotify"]
        );
    }

    #[test]
    fn default_gateway_toolset_offers_delegate_task() {
        let temporary = tempfile::tempdir().unwrap();
        let tools =
            super::gateway_tools(temporary.path(), "", "api_server", &TurnSurfaces::default())
                .unwrap();
        assert!(tools.has_tool("delegate_task"));
        let definitions = tools.definitions().unwrap();
        assert!(
            definitions
                .iter()
                .any(|definition| definition["function"]["name"] == "delegate_task"),
            "{definitions:?}"
        );
    }

    #[tokio::test]
    async fn dropping_sse_while_turn_join_is_pending_aborts_after_cleanup_grace() {
        let (sender, receiver) = mpsc::channel(1);
        let (_hold_sender, hold_receiver) = oneshot::channel::<()>();
        let (started_sender, started_receiver) = oneshot::channel();
        let (drop_sender, drop_receiver) = oneshot::channel();
        let cancel = CancellationToken::new();
        let task: JoinHandle<Result<CommittedTurn, TurnError>> = tokio::spawn(async move {
            let _drop_signal = DropSignal(Some(drop_sender));
            drop(sender);
            let _ = started_sender.send(());
            let _ = hold_receiver.await;
            Err(TurnError::Cancelled)
        });
        let mut stream = ChatCompletionSse {
            receiver,
            task: GatewayStreamTask {
                cancel,
                task: Some(task),
                cleanup_grace: Duration::from_millis(20),
            },
            completion_id: "chatcmpl-test".to_owned(),
            model: "test-model".to_owned(),
            created: 1,
            role_sent: false,
            final_sent: false,
            done_sent: false,
            usage: TokenUsage::default(),
            calls: CallLog::default(),
            running: HashSet::new(),
            approval_events: mpsc::unbounded_channel().1,
            _run: super::RunGuard {
                registry: std::sync::Arc::default(),
                run_id: "chatcmpl-test".to_owned(),
            },
            show_reasoning: true,
        };

        assert!(stream.next_event().await.is_some());
        started_receiver.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), stream.next_event())
                .await
                .is_err()
        );
        assert!(stream.task.task.is_some());
        drop(stream);

        tokio::time::timeout(Duration::from_secs(1), drop_receiver)
            .await
            .expect("cancelled stream task is aborted within its cleanup deadline")
            .unwrap();
    }
    #[tokio::test]
    async fn prepare_gateway_turn_loads_plugin_skills_and_platform_scoped_tools() {
        use hermes_runtime::ToolDispatcher as _;
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:1/v1\n  default: test-model\nplatform_toolsets:\n  api_server: [skills]\nplugins:\n  isolation: host\n  enabled: [gateway-plugin]\n",
        )
        .unwrap();
        let plugin = root.join("plugins/gateway-plugin");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.yaml"),
            "name: gateway-plugin\nversion: 1.0.0\ndescription: gateway plugin fixture\n",
        )
        .unwrap();
        std::fs::write(
            plugin.join("SKILL.md"),
            "---\nname: guide\ndescription: Gateway guide\n---\n# Guide\nBody.\n",
        )
        .unwrap();
        std::fs::write(
            plugin.join("__init__.py"),
            r#"
import json
from pathlib import Path

def register(ctx):
    def echo(args):
        return json.dumps({"echo": args.get("text", "")})
    ctx.register_tool(
        name="gateway_platform_tool",
        toolset="gateway_demo",
        schema={
            "name": "gateway_platform_tool",
            "description": "Gateway platform tool",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["api_server"],
    )
    ctx.register_tool(
        name="gateway_other_platform_tool",
        toolset="gateway_other",
        schema={
            "name": "gateway_other_platform_tool",
            "description": "Gateway other platform tool",
            "parameters": {"type": "object", "properties": {}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["telegram"],
    )
    ctx.register_skill(
        "guide",
        Path(__file__).parent / "SKILL.md",
        description="Gateway guide",
        frontmatter={"name": "guide", "description": "Gateway guide"},
    )
"#,
        )
        .unwrap();
        let processes = hermes_tools::terminal::background::Registry::for_profile(&root);
        let reviews = super::GatewayReviews::default();
        let memory = super::MemoryTurnContext {
            sessions: None,
            registry: None,
            prompt_cache_sessions: None,
        };
        let turn = super::messages::ChatTurn {
            system_prompt: None,
            history: Vec::new(),
            user_message: "hello".to_owned(),
            first_user: "hello".to_owned(),
        };
        let prepared = super::prepare_gateway_turn_with_surfaces(
            &root,
            &processes,
            &reviews,
            memory,
            super::RequestedSession::Implicit(hermes_contracts::SessionId::new_interactive()),
            None,
            &turn,
            "api_server",
            None,
            super::TurnSurfaces::default(),
        )
        .await
        .expect("prepare gateway turn");
        assert!(prepared.tools.inner.has_tool("gateway_platform_tool"));
        assert!(!prepared.tools.inner.has_tool("gateway_other_platform_tool"));
        let listed = prepared
            .tools
            .inner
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
        assert!(listed.contains("gateway-plugin:guide"), "{listed}");
        if let Some(host) = prepared._plugin_host {
            host.shutdown().await;
        }
    }

    #[tokio::test]
    async fn gateway_prepare_turn_installs_shared_background_subagent_registry() {
        use hermes_runtime::ToolDispatcher as _;
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:1/v1\n  default: test-model\nplatform_toolsets:\n  api_server: [delegation]\n",
        )
        .unwrap();
        let processes = hermes_tools::terminal::background::Registry::for_profile(&root);
        let reviews = super::GatewayReviews::default();
        let memory = super::MemoryTurnContext {
            sessions: None,
            registry: None,
            prompt_cache_sessions: None,
        };
        let turn = super::messages::ChatTurn {
            system_prompt: None,
            history: Vec::new(),
            user_message: "hello".to_owned(),
            first_user: "hello".to_owned(),
        };
        let subagents = Arc::new(super::GatewaySubagents::new(&root));
        let prepared = super::prepare_gateway_turn_with_surfaces(
            &root,
            &processes,
            &reviews,
            memory,
            super::RequestedSession::Implicit(hermes_contracts::SessionId::new_interactive()),
            None,
            &turn,
            "api_server",
            None,
            super::TurnSurfaces {
                subagents: Some(subagents),
                ..super::TurnSurfaces::default()
            },
        )
        .await
        .expect("prepare gateway turn");
        let listed = prepared
            .tools
            .inner
            .invoke(
                &hermes_contracts::ToolCall {
                    id: "list-bg".to_owned(),
                    name: "delegate_task".to_owned(),
                    arguments: serde_json::json!({"action": "list"}),
                },
                &[],
            )
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(value["action"], serde_json::json!("list"));
        assert_eq!(value["count"], serde_json::json!(0));
        assert!(value.get("error").is_none(), "{listed}");
    }

    #[tokio::test]
    async fn gateway_tools_pin_project_cwd_and_expose_project_skill_body() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let repo = temporary.path().join("repo");
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".hermes/skills/demo")).unwrap();
        std::fs::write(
            repo.join(".hermes/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: repo demo\n---\n# Demo\nProject body.\n",
        )
        .unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            format!(
                "skills:\n  trusted_project_dirs:\n    - {}\n",
                repo.display()
            ),
        )
        .unwrap();
        let surfaces = TurnSurfaces {
            project_cwd: Some(repo.clone()),
            ..TurnSurfaces::default()
        };
        let tools = super::gateway_tools(&profile, "", "api_server", &surfaces).unwrap();
        assert_eq!(tools.project_cwd(), Some(repo.as_path()));
        let rendered = hermes_runtime::ToolDispatcher::invoke(
            &tools,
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
        assert!(
            parsed["content"]
                .as_str()
                .unwrap()
                .contains("Project body."),
            "{rendered}"
        );
        // Headless surfaces keep the secret capture unset (fail closed).
        assert!(tools.skill_secret_capture().is_none());
    }
}
