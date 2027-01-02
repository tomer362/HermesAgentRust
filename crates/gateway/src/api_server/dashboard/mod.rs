//! Embedded web dashboard surface: authentication gate (session cookie + deployment token),
//! dashboard JSON endpoints, a self-contained static UI, SSE session chat, OAuth/OIDC
//! login, and ticket-authenticated WebSocket chat / PTY / console endpoints.
//!
//! This is a bounded port of upstream `hermes_cli/dashboard_auth/*`,
//! `hermes_cli/web_routers/{status,sessions,models,config_env,tools,skills,dashboard_ui}.py`,
//! and the gateway session routes in `gateway/platforms/api_server.py`, plus the remaining
//! routers slices (`docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE2_PARITY.md`,
//! `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE3_PARITY.md`,
//! `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE4_PARITY.md`,
//! `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE5_PARITY.md`,
//! `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE6_PARITY.md`,
//! `docs/parity/DASHBOARD_REMAINING_ROUTERS_SLICE7_PARITY.md` and
//! `docs/parity/DASHBOARD_RUNTIME_DEPTH2_PARITY.md`). Remaining gaps
//! are recorded in `crates/gateway/DASHBOARD_PARITY.md`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use hermes_config::document;
use hermes_config::profile_config::read_config;
use hermes_sqlite::{
    SessionFilters, SessionTargetLookup, get_session_api, list_sessions, lookup_session_target,
    session_messages_api, session_stats,
};
use hermes_tools::memory_provider::MemoryProviderRegistry;
use hermes_tools::registry::{self, TOOLSETS};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::Digest;
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{GatewayState, validate_session_id};

mod acp;
mod actions;
mod audio_admin;
mod audit;
mod auth_registry;
mod backend_migration_admin;
mod browser_admin;
mod config_admin;
mod console;
mod credentials_pool;
mod cron_admin;
mod cron_blueprints;
mod custom_providers_admin;
mod delegation_admin;
mod desktop_plugins;
mod drain_auth;
mod env;
pub(crate) mod event_relay;
mod file_http;
mod files_admin;
mod fs_safety;
mod gateway_connections_admin;
mod gateway_control_admin;
mod git;
mod health_admin;
mod hooks_admin;
mod import_admin;
mod insights;
mod local_models_admin;
mod logs;
mod managed_files_admin;
mod mcp_admin;
mod mcp_oauth;
mod mcp_snapshots;
mod memory;
mod memory_runtime;
mod messaging_admin;
mod messaging_relay_admin;
mod models_admin;
mod oidc;
mod ops;
mod pairing_admin;
mod peer;
mod plugins_admin;
mod portal_admin;
mod profiles_admin;
mod profiles_extras;
mod profiles_fanout;
mod providers_admin;
mod pty;
mod redact;
mod scope;
mod session_depth;
mod shared_metrics;
mod skills_hub_admin;
mod status_admin;
mod transfer_admin;
mod ui_preferences;
mod uploads_admin;
mod usage_hooks;
mod webapp_access_admin;
pub(super) use session_depth::{
    compat_bulk_delete, compat_empty_count, compat_empty_delete, compat_import,
    compat_latest_descendant, compat_mutation_snapshot, compat_owner_backfill, compat_prune,
    compat_session_messages_around, compat_session_timeline, compat_sessions_search,
};
mod skills_admin;
mod static_admin;
mod themes_admin;
mod tools_admin;
mod update_admin;
mod vault;
mod webapp_admin;
mod webapp_relay_admin;
mod webhooks;
mod workspaces;
mod ws;

static STATE_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Serialize read-modify-write mutations of profile state in this process.
pub(super) fn state_write_lock() -> std::sync::MutexGuard<'static, ()> {
    STATE_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) use super::VERSION;
const SESSION_COOKIE: &str = "hermes_session_at";
const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// Expired OIDC session records stay refreshable for this long before eviction.
const SESSION_REFRESH_GRACE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const PW_RATE_MAX_ATTEMPTS: usize = 10;
const PW_RATE_WINDOW: Duration = Duration::from_secs(60);
const PW_RATE_MAX_BUCKETS: usize = 4096;
const MAX_EVENT_CHANNELS: usize = 256;
const MAX_EVENT_SUBSCRIBERS: usize = 64;
const TICKET_TTL_SECONDS: u64 = 30;
const MAX_SESSIONS: usize = 128;
const MAX_TICKETS: usize = 256;
const MAX_WS_CONNECTIONS: usize = 32;
const MAX_TERMINAL_CONNECTIONS: usize = 4;
const MAX_ACP_CONNECTIONS: usize = 16;
const INDEX_HTML: &str = include_str!("assets/index.html");
const LOGIN_HTML: &str = include_str!("assets/login.html");
const DASHBOARD_CSS: &str = include_str!("assets/dashboard.css");
const DASHBOARD_JS: &str = include_str!("assets/dashboard.js");
const LOGIN_JS: &str = include_str!("assets/login.js");
const FAVICON_SVG: &str = include_str!("assets/favicon.svg");
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'";

/// Public `/api/*` paths shared with upstream `dashboard_auth/public_paths.py`.
const PUBLIC_API_PATHS: [&str; 8] = [
    "/api/health",
    "/api/status",
    "/api/config/defaults",
    "/api/config/schema",
    "/api/model/info",
    "/api/dashboard/themes",
    "/api/dashboard/plugins",
    "/api/cron/fire",
];

#[derive(Clone, Debug, Default)]
pub(super) struct Identity {
    pub(super) user_id: String,
    pub(super) email: String,
    pub(super) display_name: String,
    pub(super) org_id: String,
    pub(super) expires_at: i64,
    #[allow(dead_code)]
    pub(super) issuer: String,
}

impl Identity {
    fn local() -> Self {
        Self {
            user_id: "local".to_owned(),
            email: String::new(),
            display_name: "Local".to_owned(),
            org_id: String::new(),
            expires_at: 0,
            issuer: String::new(),
        }
    }
}

#[derive(Clone)]
struct SessionRecord {
    expires_at: Instant,
    created_at: Instant,
    provider: &'static str,
    identity: Identity,
    refresh_token: Option<String>,
}

/// A browser or native callback that already completed, remembered briefly so a duplicate
/// callback tab does not redeem the provider's single-use code again (`completed_callbacks.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CompletedSignIn {
    pub(super) native: bool,
    pub(super) landing: String,
}

#[derive(Clone)]
struct TicketClaims {
    provider: &'static str,
    identity: Identity,
    socket: Option<String>,
    profile: Option<String>,
    session_id: Option<String>,
}

struct TicketRecord {
    expires_at: Instant,
    claims: TicketClaims,
}

struct WsConnectionRecord {
    session_id: Option<String>,
    cancel: CancellationToken,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ClientAddr(pub(super) String);

/// One in-memory dashboard OAuth device-code login session.
#[derive(Clone, Debug)]
pub(super) struct OAuthSession {
    pub(super) session_id: String,
    pub(super) provider: String,
    pub(super) status: String,
    pub(super) error_message: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) account_email: Option<String>,
    pub(super) model: Option<String>,
    pub(super) created_at_epoch: f64,
    pub(super) expires_at: f64,
    pub(super) fields: Map<String, Value>,
}

pub(super) struct DashboardState {
    token: Arc<str>,
    explicit_token: bool,
    sessions: Mutex<HashMap<String, SessionRecord>>,
    completed_callbacks: Mutex<VecDeque<(Vec<u8>, Instant, CompletedSignIn)>>,
    native_pending: Mutex<HashMap<String, oidc::NativePending>>,
    native_codes: Mutex<HashMap<String, oidc::NativeCode>>,
    tickets: Mutex<HashMap<String, TicketRecord>>,
    bound_host: Mutex<Option<String>>,
    auth_required: AtomicBool,
    oidc: Option<Arc<oidc::OidcClient>>,
    ws_slots: Arc<tokio::sync::Semaphore>,
    pty_slots: Arc<tokio::sync::Semaphore>,
    console_slots: Arc<tokio::sync::Semaphore>,
    acp_slots: Arc<tokio::sync::Semaphore>,
    login_attempts: Mutex<HashMap<String, VecDeque<Instant>>>,
    reveal_attempts: Mutex<VecDeque<Instant>>,
    event_channels: Mutex<HashMap<String, tokio::sync::broadcast::Sender<String>>>,
    event_relay: Mutex<Option<Arc<dyn event_relay::EventRelay>>>,
    pty_markers: pty::MarkerMap,
    pty_registry: pty::PtyRegistry,
    terminal_runner: Arc<dyn pty::TerminalRunner>,
    internal_credential: Mutex<Option<String>>,
    ws_connections: Mutex<HashMap<u64, WsConnectionRecord>>,
    next_ws_connection: AtomicU64,
    actions: actions::ActionStore,
    oauth_sessions: Mutex<HashMap<String, OAuthSession>>,
    mcp_oauth_flows: hermes_tools::mcp::OAuthFlowRegistry,
    mcp_probe: Mutex<Arc<dyn mcp_admin::McpProbe>>,
    /// Snapshot hub bound by `/api/mcp/snapshots*` routes (defaults to the process-wide hub).
    mcp_snapshot_hub: Mutex<Arc<hermes_tools::mcp::SnapshotHub>>,
    oauth_driver: Mutex<Arc<dyn providers_admin::ProviderOAuthFlow>>,
    /// Native/injected memory providers; storage=provider writers and legacy get_config_schema
    /// panels resolve providers through this registry.
    memory_registry: Mutex<MemoryProviderRegistry>,
    /// Injectable runner for provider setup external dependency commands.
    memory_setup_runner: Mutex<Arc<dyn memory_runtime::MemorySetupRunner>>,
    /// Injectable provider OAuth status/start seam.
    memory_oauth_driver: Mutex<Arc<dyn memory_runtime::MemoryProviderOAuthFlow>>,
    model_listing_probe: Mutex<Arc<dyn hermes_providers::live_catalog::ModelListingProbe>>,
    model_listing_probe_injected: AtomicBool,
    pricing_prewarmer: Mutex<Option<Arc<hermes_providers::live_pricing::PricingPrewarmer>>>,
    usage_warmer: Mutex<Option<Arc<hermes_providers::usage_windows::warm::UsageWarmer>>>,
    nous_policy_allowlist: Mutex<Arc<dyn hermes_providers::live_pricing::NousPolicyAllowlist>>,
    gateway_restart: Mutex<Arc<dyn webhooks::GatewayRestartLauncher>>,
    /// Injectable gateway start/stop lifecycle launcher seam.
    gateway_actions: Mutex<Arc<dyn gateway_control_admin::GatewayActionLauncher>>,
    /// Injectable idle-proof/retirement lifecycle controller seam.
    lifecycle: Mutex<Arc<dyn health_admin::LifecycleController>>,
    /// Injectable import runner seam (`/api/ops/import*`).
    import_runner: Mutex<Arc<dyn import_admin::ImportRunner>>,
    /// Injectable open-terminal launcher seam (`/api/profiles/{name}/open-terminal`).
    profile_terminal: Mutex<Arc<dyn profiles_extras::ProfileTerminalLauncher>>,
    /// Injectable automatic profile-description generator seam.
    profile_describer: Mutex<Arc<dyn profiles_extras::ProfileDescriber>>,
    /// Injectable wrapper alias lifecycle seam for dashboard profile create/rename/delete/import.
    profile_aliases: Mutex<Arc<dyn profiles_admin::ProfileAliasManager>>,
    /// Injectable async Skills Hub installer seam for `POST /api/profiles` (`hub_skills`).
    profile_hub_skills: Mutex<Arc<dyn profiles_admin::ProfileHubSkillInstaller>>,
    /// Injectable computer-use permission grant launcher seam.
    computer_use_grant: Mutex<Arc<dyn browser_admin::ComputerUseGrantLauncher>>,
    /// Shared vault runtime (external manager sessions + injectable CLI runner seam).
    vault_runtime: Mutex<Arc<hermes_config::vault::VaultRuntime>>,
    /// Injectable preview-page transport for `vault.preview.fill`.
    vault_preview: Mutex<Arc<dyn hermes_config::vault::PreviewPageBackend>>,
    /// Injectable Skills Hub source router factory (tests inject fake sources).
    skills_hub_override: Mutex<Option<skills_hub_admin::SkillsHubFactory>>,
    /// Injectable Nous Portal cloud-agents discovery client.
    cloud_agents: Mutex<Arc<dyn portal_admin::CloudAgentsClient>>,
    /// Pending gateway-connection OAuth PKCE flights keyed by state token.
    gateway_oauth_flights: Arc<Mutex<HashMap<String, gateway_connections_admin::OAuthFlight>>>,
    /// Injectable Team Gateway relay-link control seam.
    relay_control: Mutex<Arc<dyn messaging_relay_admin::RelayControl>>,
    /// Injectable audio/voice runtime seam.
    audio_runtime: Mutex<Arc<dyn audio_admin::AudioRuntime>>,
    /// In-memory TTS lease registry for `/api/audio/tts-lease`.
    audio_leases: Mutex<audio_admin::LeaseState>,
    /// Injectable transfer restore seam.
    transfer_restore: Mutex<Arc<dyn transfer_admin::TransferRestore>>,
    /// Messaging onboarding records + injectable driver.
    messaging_admin: messaging_admin::MessagingAdminState,
    /// Injectable `gh` CLI seam for git auth/ship-info/PR routes.
    gh_runner: Mutex<Arc<dyn git::GhRunner>>,
    /// Cached `/api/git/gh-auth` probe payload + timestamp.
    gh_auth_cache: Mutex<Option<(Instant, Value)>>,
    /// Injectable agent-plugin install/update/activate seam.
    agent_plugin_driver: Mutex<Arc<dyn plugins_admin::AgentPluginDriver>>,
    /// File-browser download/stream tickets (in-memory, path/query-bound).
    file_tickets: Mutex<HashMap<String, managed_files_admin::FileTicket>>,
    /// Optional test/embedder override for the managed files root.
    managed_files_root: Mutex<Option<std::path::PathBuf>>,
    /// Injectable media proxy fetch seam (`/api/media/proxy`).
    media_fetcher: Mutex<Arc<dyn managed_files_admin::MediaProxyFetcher>>,
    /// Exact paths opted into bearer-token-provider auth (upstream `token_auth.register_token_route`).
    token_routes: Mutex<HashSet<String>>,
    /// Non-interactive machine-credential providers (`supports_token` / `supports_peer_pass`)
    /// plus the general named/scoped dashboard-auth provider registry seam.
    auth_providers: Mutex<auth_registry::DashboardAuthRegistry>,
    /// Injectable loopback API-server forwarder for `/api/peer/...` (upstream `_gateway_client`).
    peer_forwarder: Mutex<Option<Arc<dyn peer::PeerGatewayForwarder>>>,
    /// Managed local llama.cpp runtime view + download/quickstart job registry.
    local_models: Arc<local_models_admin::LocalModelsState>,
    /// Injectable gateway/backend migration host seam.
    migration_host: Mutex<Arc<dyn backend_migration_admin::MigrationHost>>,
    /// Injectable Hermes self-update runtime seam.
    update_runtime: Mutex<Arc<dyn update_admin::UpdateRuntime>>,
    /// One-use Webapp window/launch handoff tickets bound to the browser credential generation.
    window_tickets: Mutex<HashMap<String, webapp_admin::WindowTicketRecord>>,
    /// Monotonic browser credential generation; sign-out rotates it and drops pending handoffs.
    window_ticket_generation: AtomicU64,
    /// Serving surface (`gateway`/`dashboard`/`serve`/`webapp`) policy selector.
    ui_surface: Mutex<String>,
    /// Optional test/embedder override for the dashboard web dist root (`/fonts`, `/ds-assets`).
    web_dist: Mutex<Option<std::path::PathBuf>>,
    /// Injectable owner check for launcher-carried (`launch=true`) window tickets.
    launch_peer_owner: Mutex<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Bounded host-terminal socket slots.
    host_terminal_slots: Arc<tokio::sync::Semaphore>,
    /// Bounded Bot Desktop display viewer slots.
    display_slots: Arc<tokio::sync::Semaphore>,
    /// Injectable host-terminal PTY transport seam.
    host_terminal_transport: Mutex<Arc<dyn webapp_admin::HostTerminalTransport>>,
    /// Injectable Bot Desktop RFB transport seam.
    display_transport: Mutex<Arc<dyn webapp_admin::DisplayTransport>>,
    /// Injectable Webapp relay HTTP/WebSocket transport seam (`/api/relay/*`).
    webapp_relay_transport: Mutex<Arc<dyn webapp_relay_admin::WebappRelayTransport>>,
    /// Live relayed Webapp sockets keyed by connection id for removal/re-point teardown.
    relay_sockets: webapp_relay_admin::RelaySocketRegistry,
}

impl DashboardState {
    pub(super) fn from_environment(profile_root: &std::path::Path) -> Result<Self> {
        let oidc = oidc::OidcConfig::from_profile(profile_root)
            .context("read dashboard OIDC configuration")?
            .map(|config| Arc::new(oidc::OidcClient::new(config)));
        let dashboard = Self::from_oidc(oidc)?;
        // Upstream dashboard_auth drain plugin: a strong provisioned secret registers the
        // non-interactive provider and opts `/api/gateway/drain` into token auth; absent/weak
        // secrets fail closed and leave the endpoint cookie-gated.
        let _ = drain_auth::register_from_profile(&dashboard, profile_root);
        Ok(dashboard)
    }

    fn from_oidc(oidc: Option<Arc<oidc::OidcClient>>) -> Result<Self> {
        let explicit_token = std::env::var("HERMES_DASHBOARD_SESSION_TOKEN")
            .ok()
            .is_some_and(|value| !value.is_empty());
        let token = resolve_dashboard_token()?;
        Ok(Self::with_token(token, explicit_token, oidc))
    }

    pub(super) fn with_token(
        token: String,
        explicit_token: bool,
        oidc: Option<Arc<oidc::OidcClient>>,
    ) -> Self {
        Self::with_token_and_runner(
            token,
            explicit_token,
            oidc,
            Arc::new(pty::ExecTerminalRunner::local()),
        )
    }

    pub(in crate::api_server::dashboard) fn with_token_and_runner(
        token: String,
        explicit_token: bool,
        oidc: Option<Arc<oidc::OidcClient>>,
        terminal_runner: Arc<dyn pty::TerminalRunner>,
    ) -> Self {
        let pty_registry = pty::PtyRegistry::new(Arc::clone(&terminal_runner));
        let host_terminal_transport =
            webapp_admin::default_host_terminal_transport(Arc::clone(&terminal_runner));
        Self {
            token: Arc::from(token),
            explicit_token,
            sessions: Mutex::default(),
            completed_callbacks: Mutex::default(),
            native_pending: Mutex::default(),
            native_codes: Mutex::default(),
            tickets: Mutex::default(),
            bound_host: Mutex::default(),
            auth_required: AtomicBool::new(false),
            oidc,
            ws_slots: Arc::new(tokio::sync::Semaphore::new(MAX_WS_CONNECTIONS)),
            pty_slots: Arc::new(tokio::sync::Semaphore::new(MAX_TERMINAL_CONNECTIONS)),
            console_slots: Arc::new(tokio::sync::Semaphore::new(MAX_TERMINAL_CONNECTIONS)),
            acp_slots: Arc::new(tokio::sync::Semaphore::new(MAX_ACP_CONNECTIONS)),
            login_attempts: Mutex::default(),
            reveal_attempts: Mutex::default(),
            event_channels: Mutex::default(),
            event_relay: Mutex::default(),
            pty_markers: Arc::new(Mutex::default()),
            pty_registry,
            terminal_runner,
            internal_credential: Mutex::default(),
            ws_connections: Mutex::default(),
            next_ws_connection: AtomicU64::new(1),
            actions: actions::ActionStore::default(),
            oauth_sessions: Mutex::default(),
            mcp_oauth_flows: hermes_tools::mcp::OAuthFlowRegistry::new(),
            mcp_probe: Mutex::new(Arc::new(mcp_admin::LiveMcpProbe)),
            mcp_snapshot_hub: Mutex::new(hermes_tools::mcp::global_snapshot_hub()),
            oauth_driver: Mutex::new(Arc::new(providers_admin::DefaultOAuthFlow)),
            memory_registry: Mutex::default(),
            memory_setup_runner: Mutex::new(Arc::new(memory_runtime::DefaultMemorySetupRunner)),
            memory_oauth_driver: Mutex::new(Arc::new(memory_runtime::DefaultMemoryOAuthFlow)),
            model_listing_probe: Mutex::new(Arc::new(
                hermes_providers::live_catalog::HttpModelListingProbe,
            )),
            model_listing_probe_injected: AtomicBool::new(false),
            pricing_prewarmer: Mutex::new(None),
            usage_warmer: Mutex::new(None),
            nous_policy_allowlist: Mutex::new(Arc::new(
                hermes_providers::live_pricing::CachedNousPolicyAllowlist,
            )),
            gateway_restart: Mutex::new(webhooks::default_gateway_restart_launcher()),
            gateway_actions: Mutex::new(gateway_control_admin::default_gateway_action_launcher()),
            lifecycle: Mutex::new(health_admin::default_lifecycle_controller()),
            import_runner: Mutex::new(import_admin::default_import_runner()),
            profile_terminal: Mutex::new(profiles_extras::default_profile_terminal_launcher()),
            profile_describer: Mutex::new(profiles_extras::default_profile_describer()),
            profile_aliases: Mutex::new(profiles_admin::default_profile_alias_manager()),
            profile_hub_skills: Mutex::new(profiles_admin::default_profile_hub_skill_installer()),
            computer_use_grant: Mutex::new(browser_admin::default_computer_use_grant_launcher()),
            vault_runtime: Mutex::new(Arc::new(hermes_config::vault::VaultRuntime::new())),
            vault_preview: Mutex::new(Arc::new(hermes_config::vault::UnavailablePreviewBackend)),
            skills_hub_override: Mutex::default(),
            cloud_agents: Mutex::new(Arc::new(portal_admin::HttpCloudAgentsClient)),
            gateway_oauth_flights: Arc::new(Mutex::default()),
            relay_control: Mutex::new(Arc::new(messaging_relay_admin::UnavailableRelayControl)),
            audio_runtime: Mutex::new(Arc::new(audio_admin::DefaultAudioRuntime::default())),
            audio_leases: Mutex::default(),
            transfer_restore: Mutex::new(Arc::new(transfer_admin::UnavailableTransferRestore)),
            messaging_admin: messaging_admin::MessagingAdminState::default(),
            gh_runner: Mutex::new(git::default_gh_runner()),
            gh_auth_cache: Mutex::default(),
            agent_plugin_driver: Mutex::new(plugins_admin::default_agent_plugin_driver()),
            file_tickets: Mutex::default(),
            managed_files_root: Mutex::default(),
            media_fetcher: Mutex::new(managed_files_admin::default_media_proxy_fetcher()),
            token_routes: Mutex::default(),
            auth_providers: Mutex::default(),
            peer_forwarder: Mutex::default(),
            local_models: Arc::new(local_models_admin::LocalModelsState::new(
                local_models_admin::default_local_models_runtime(),
            )),
            migration_host: Mutex::new(backend_migration_admin::default_migration_host()),
            update_runtime: Mutex::new(update_admin::default_update_runtime()),
            window_tickets: Mutex::default(),
            window_ticket_generation: AtomicU64::new(1),
            ui_surface: Mutex::new("gateway".to_owned()),
            web_dist: Mutex::default(),
            launch_peer_owner: Mutex::new(webapp_admin::default_launch_peer_owner()),
            host_terminal_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            display_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            host_terminal_transport: Mutex::new(host_terminal_transport),
            display_transport: Mutex::new(webapp_admin::default_display_transport()),
            webapp_relay_transport: Mutex::new(Arc::new(
                webapp_relay_admin::DefaultWebappRelayTransport,
            )),
            relay_sockets: webapp_relay_admin::RelaySocketRegistry::default(),
        }
    }

    pub(in crate::api_server::dashboard) fn gh_runner(&self) -> Arc<dyn git::GhRunner> {
        self.gh_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_gh_runner(&self, runner: Arc<dyn git::GhRunner>) {
        *self
            .gh_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runner;
    }

    pub(in crate::api_server::dashboard) fn gh_auth_cache(
        &self,
    ) -> &Mutex<Option<(Instant, Value)>> {
        &self.gh_auth_cache
    }

    pub(in crate::api_server::dashboard) fn agent_plugin_driver(
        &self,
    ) -> Arc<dyn plugins_admin::AgentPluginDriver> {
        self.agent_plugin_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_agent_plugin_driver(
        &self,
        driver: Arc<dyn plugins_admin::AgentPluginDriver>,
    ) {
        *self
            .agent_plugin_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = driver;
    }

    pub(in crate::api_server::dashboard) fn file_tickets(
        &self,
    ) -> &Mutex<HashMap<String, managed_files_admin::FileTicket>> {
        &self.file_tickets
    }

    pub(in crate::api_server::dashboard) fn managed_files_root_override(
        &self,
    ) -> Option<std::path::PathBuf> {
        self.managed_files_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_managed_files_root(
        &self,
        root: Option<std::path::PathBuf>,
    ) {
        *self
            .managed_files_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = root;
    }

    pub(in crate::api_server::dashboard) fn media_fetcher(
        &self,
    ) -> Arc<dyn managed_files_admin::MediaProxyFetcher> {
        self.media_fetcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_media_fetcher(
        &self,
        fetcher: Arc<dyn managed_files_admin::MediaProxyFetcher>,
    ) {
        *self
            .media_fetcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fetcher;
    }

    pub(super) fn vault_runtime(&self) -> Arc<hermes_config::vault::VaultRuntime> {
        self.vault_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(in crate::api_server::dashboard) fn migration_host(
        &self,
    ) -> Arc<dyn backend_migration_admin::MigrationHost> {
        self.migration_host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_migration_host(
        &self,
        host: Arc<dyn backend_migration_admin::MigrationHost>,
    ) {
        *self
            .migration_host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = host;
    }

    pub(in crate::api_server::dashboard) fn update_runtime(
        &self,
    ) -> Arc<dyn update_admin::UpdateRuntime> {
        self.update_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_update_runtime(
        &self,
        runtime: Arc<dyn update_admin::UpdateRuntime>,
    ) {
        *self
            .update_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime;
    }

    pub(super) fn ui_surface(&self) -> String {
        self.ui_surface
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_ui_surface(&self, surface: &str) {
        *self
            .ui_surface
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = surface.to_ascii_lowercase();
    }

    pub(super) fn web_dist_override(&self) -> Option<std::path::PathBuf> {
        self.web_dist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_web_dist(&self, root: Option<std::path::PathBuf>) {
        *self
            .web_dist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = root;
    }

    pub(in crate::api_server::dashboard) fn launch_peer_owner(
        &self,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        self.launch_peer_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_launch_peer_owner(
        &self,
        owner: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
        *self
            .launch_peer_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = owner;
    }

    pub(in crate::api_server::dashboard) fn host_terminal_transport(
        &self,
    ) -> Arc<dyn webapp_admin::HostTerminalTransport> {
        self.host_terminal_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_host_terminal_transport(
        &self,
        transport: Arc<dyn webapp_admin::HostTerminalTransport>,
    ) {
        *self
            .host_terminal_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = transport;
    }

    pub(in crate::api_server::dashboard) fn display_transport(
        &self,
    ) -> Arc<dyn webapp_admin::DisplayTransport> {
        self.display_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_display_transport(
        &self,
        transport: Arc<dyn webapp_admin::DisplayTransport>,
    ) {
        *self
            .display_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = transport;
    }

    /// Mint a one-use Webapp window/launch handoff ticket bound to the current credential generation.
    pub(in crate::api_server::dashboard) fn mint_window_ticket(
        &self,
        launch: bool,
        ttl: Duration,
    ) -> Result<String, ()> {
        let now = Instant::now();
        let generation = self.window_ticket_generation.load(Ordering::Relaxed);
        let mut tickets = self
            .window_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, record| record.expires_at > now && record.generation == generation);
        if tickets.len() >= webapp_admin::MAX_WINDOW_TICKETS {
            return Err(());
        }
        let ticket = webapp_admin::random_url_token();
        tickets.insert(
            ticket.clone(),
            webapp_admin::WindowTicketRecord {
                expires_at: now + ttl,
                generation,
                launch,
            },
        );
        Ok(ticket)
    }

    /// Redeem a one-use window ticket for the current credential, refusing to burn a launcher
    /// ticket on a connection whose peer is not allowed to spend it.
    pub(in crate::api_server::dashboard) fn redeem_window_ticket(
        &self,
        ticket: &str,
        peer_allowed: impl FnOnce() -> bool,
    ) -> Result<String, ()> {
        let now = Instant::now();
        let generation = self.window_ticket_generation.load(Ordering::Relaxed);
        let mut tickets = self
            .window_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, record| record.expires_at > now && record.generation == generation);
        let Some(record) = tickets.get(ticket) else {
            return Err(());
        };
        if record.launch && !peer_allowed() {
            return Err(());
        }
        let record = tickets.remove(ticket).ok_or(())?;
        if record.expires_at <= now || record.generation != generation {
            return Err(());
        }
        Ok(self.token.to_string())
    }

    /// Rotate the browser credential generation (sign-out): pending window/launch handoffs stop
    /// redeeming. Existing tabs keep the deployment token; session cookies are revoked separately.
    pub(in crate::api_server::dashboard) fn rotate_window_credential(&self) {
        let generation = self
            .window_ticket_generation
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let mut tickets = self
            .window_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, record| record.generation == generation);
        tickets.clear();
    }

    pub(super) fn vault_preview(&self) -> Arc<dyn hermes_config::vault::PreviewPageBackend> {
        self.vault_preview
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Tests inject a deterministic external-manager runner through this seam.
    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn set_vault_runtime(
        &self,
        runtime: Arc<hermes_config::vault::VaultRuntime>,
    ) {
        *self
            .vault_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime;
    }

    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn set_vault_preview(
        &self,
        preview: Arc<dyn hermes_config::vault::PreviewPageBackend>,
    ) {
        *self
            .vault_preview
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = preview;
    }

    pub(super) fn pricing_prewarmer(
        &self,
    ) -> Option<Arc<hermes_providers::live_pricing::PricingPrewarmer>> {
        self.pricing_prewarmer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(in crate::api_server::dashboard) fn gateway_restart_launcher(
        &self,
    ) -> Arc<dyn webhooks::GatewayRestartLauncher> {
        self.gateway_restart
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn usage_warmer(
        &self,
    ) -> Option<Arc<hermes_providers::usage_windows::warm::UsageWarmer>> {
        self.usage_warmer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(in crate::api_server::dashboard) fn set_pricing_prewarmer(
        &self,
        prewarmer: Arc<hermes_providers::live_pricing::PricingPrewarmer>,
    ) {
        *self
            .pricing_prewarmer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prewarmer);
    }

    pub(in crate::api_server::dashboard) fn set_usage_warmer(
        &self,
        warmer: Arc<hermes_providers::usage_windows::warm::UsageWarmer>,
    ) {
        *self
            .usage_warmer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(warmer);
    }

    pub(super) fn nous_policy_allowlist(
        &self,
    ) -> Arc<dyn hermes_providers::live_pricing::NousPolicyAllowlist> {
        self.nous_policy_allowlist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_nous_policy_allowlist(
        &self,
        allowlist: Arc<dyn hermes_providers::live_pricing::NousPolicyAllowlist>,
    ) {
        *self
            .nous_policy_allowlist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = allowlist;
    }

    /// Enable production background cache warmers (pricing prewarm + account-usage refresh).
    /// Tests construct `DashboardState::with_token` and opt in with explicit fakes instead.
    pub(super) fn configure_refresh_warmers(&self, profile_root: &std::path::Path) {
        self.set_pricing_prewarmer(hermes_providers::live_pricing::global_pricing_prewarmer());
        let hook_runner = Arc::new(usage_hooks::ProfilePluginUsageHooks::new(profile_root));
        let hook_fetcher = Arc::new(
            hermes_providers::usage_windows::hooks::HookUsageFetcher::new(
                profile_root,
                hook_runner,
            ),
        );
        let warmer = Arc::new(
            hermes_providers::usage_windows::warm::UsageWarmer::new(
                profile_root,
                Arc::new(
                    hermes_providers::usage_windows::fetch::BuiltinUsageFetcher::with_http(
                        profile_root,
                    ),
                ),
                Arc::new(hermes_runtime::clock::SystemClock),
                Arc::new(hermes_providers::background::ThreadWorker),
            )
            .with_hook_fetcher(hook_fetcher),
        );
        self.set_usage_warmer(warmer);
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_gateway_restart_launcher(
        &self,
        launcher: Arc<dyn webhooks::GatewayRestartLauncher>,
    ) {
        *self
            .gateway_restart
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = launcher;
    }

    pub(in crate::api_server::dashboard) fn gateway_action_launcher(
        &self,
    ) -> Arc<dyn gateway_control_admin::GatewayActionLauncher> {
        self.gateway_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_gateway_action_launcher(
        &self,
        launcher: Arc<dyn gateway_control_admin::GatewayActionLauncher>,
    ) {
        *self
            .gateway_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = launcher;
    }

    pub(in crate::api_server::dashboard) fn lifecycle_controller(
        &self,
    ) -> Arc<dyn health_admin::LifecycleController> {
        self.lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_lifecycle_controller(
        &self,
        controller: Arc<dyn health_admin::LifecycleController>,
    ) {
        *self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = controller;
    }

    pub(in crate::api_server::dashboard) fn import_runner(
        &self,
    ) -> Arc<dyn import_admin::ImportRunner> {
        self.import_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_import_runner(
        &self,
        runner: Arc<dyn import_admin::ImportRunner>,
    ) {
        *self
            .import_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runner;
    }

    pub(in crate::api_server::dashboard) fn profile_terminal_launcher(
        &self,
    ) -> Arc<dyn profiles_extras::ProfileTerminalLauncher> {
        self.profile_terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_profile_terminal_launcher(
        &self,
        launcher: Arc<dyn profiles_extras::ProfileTerminalLauncher>,
    ) {
        *self
            .profile_terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = launcher;
    }

    pub(in crate::api_server::dashboard) fn profile_describer(
        &self,
    ) -> Arc<dyn profiles_extras::ProfileDescriber> {
        self.profile_describer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_profile_describer(
        &self,
        describer: Arc<dyn profiles_extras::ProfileDescriber>,
    ) {
        *self
            .profile_describer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = describer;
    }

    pub(in crate::api_server::dashboard) fn profile_alias_manager(
        &self,
    ) -> Arc<dyn profiles_admin::ProfileAliasManager> {
        self.profile_aliases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_profile_alias_manager(
        &self,
        manager: Arc<dyn profiles_admin::ProfileAliasManager>,
    ) {
        *self
            .profile_aliases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = manager;
    }

    pub(in crate::api_server::dashboard) fn profile_hub_skill_installer(
        &self,
    ) -> Arc<dyn profiles_admin::ProfileHubSkillInstaller> {
        self.profile_hub_skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_profile_hub_skill_installer(
        &self,
        installer: Arc<dyn profiles_admin::ProfileHubSkillInstaller>,
    ) {
        *self
            .profile_hub_skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = installer;
    }

    pub(in crate::api_server::dashboard) fn computer_use_grant_launcher(
        &self,
    ) -> Arc<dyn browser_admin::ComputerUseGrantLauncher> {
        self.computer_use_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_computer_use_grant_launcher(
        &self,
        launcher: Arc<dyn browser_admin::ComputerUseGrantLauncher>,
    ) {
        *self
            .computer_use_grant
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = launcher;
    }

    pub(in crate::api_server::dashboard) fn actions(&self) -> &actions::ActionStore {
        &self.actions
    }

    pub(in crate::api_server::dashboard) fn model_listing_probe(
        &self,
    ) -> Arc<dyn hermes_providers::live_catalog::ModelListingProbe> {
        self.model_listing_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_model_listing_probe(
        &self,
        probe: Arc<dyn hermes_providers::live_catalog::ModelListingProbe>,
    ) {
        *self
            .model_listing_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
        self.model_listing_probe_injected
            .store(true, Ordering::Relaxed);
    }

    pub(in crate::api_server::dashboard) fn model_listing_probe_injected(&self) -> bool {
        self.model_listing_probe_injected.load(Ordering::Relaxed)
    }

    pub(super) fn oauth_sessions(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, OAuthSession>> {
        self.oauth_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(in crate::api_server::dashboard) fn oauth_driver(
        &self,
    ) -> Arc<dyn providers_admin::ProviderOAuthFlow> {
        self.oauth_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn mcp_oauth_flows(&self) -> &hermes_tools::mcp::OAuthFlowRegistry {
        &self.mcp_oauth_flows
    }

    pub(in crate::api_server::dashboard) fn mcp_probe(&self) -> Arc<dyn mcp_admin::McpProbe> {
        self.mcp_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Tests inject a deterministic MCP probe through this seam.
    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn set_mcp_probe(
        &self,
        probe: Arc<dyn mcp_admin::McpProbe>,
    ) {
        *self
            .mcp_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }

    pub(super) fn mcp_snapshot_hub(&self) -> Arc<hermes_tools::mcp::SnapshotHub> {
        self.mcp_snapshot_hub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Tests/embedders inject the snapshot hub backing `/api/mcp/snapshots*`.
    #[allow(dead_code)]
    pub(in crate::api_server::dashboard) fn set_mcp_snapshot_hub(
        &self,
        hub: Arc<hermes_tools::mcp::SnapshotHub>,
    ) {
        *self
            .mcp_snapshot_hub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hub;
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_oauth_driver(
        &self,
        driver: Arc<dyn providers_admin::ProviderOAuthFlow>,
    ) {
        *self
            .oauth_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = driver;
    }

    pub(in crate::api_server) fn memory_registry(&self) -> MemoryProviderRegistry {
        self.memory_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server) fn set_memory_registry(&self, registry: MemoryProviderRegistry) {
        *self
            .memory_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = registry;
    }

    pub(in crate::api_server) fn memory_setup_runner(
        &self,
    ) -> Arc<dyn memory_runtime::MemorySetupRunner> {
        self.memory_setup_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server) fn set_memory_setup_runner(
        &self,
        runner: Arc<dyn memory_runtime::MemorySetupRunner>,
    ) {
        *self
            .memory_setup_runner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runner;
    }

    pub(in crate::api_server) fn memory_oauth_driver(
        &self,
    ) -> Arc<dyn memory_runtime::MemoryProviderOAuthFlow> {
        self.memory_oauth_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server) fn set_memory_oauth_driver(
        &self,
        driver: Arc<dyn memory_runtime::MemoryProviderOAuthFlow>,
    ) {
        *self
            .memory_oauth_driver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = driver;
    }

    pub(in crate::api_server::dashboard) fn pty_registry(&self) -> &pty::PtyRegistry {
        &self.pty_registry
    }

    pub(in crate::api_server::dashboard) fn pty_markers(&self) -> pty::MarkerMap {
        Arc::clone(&self.pty_markers)
    }

    pub(in crate::api_server::dashboard) fn terminal_runner(&self) -> Arc<dyn pty::TerminalRunner> {
        Arc::clone(&self.terminal_runner)
    }

    /// Credential a server-spawned PTY child uses for `/api/ws` and `/api/pub`: the
    /// process-lifetime internal credential when auth is required, otherwise the deployment token.
    pub(in crate::api_server::dashboard) fn sidecar_credential(&self) -> (&'static str, String) {
        if self.auth_required() {
            ("internal", self.internal_credential())
        } else {
            ("token", self.token.to_string())
        }
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn internal_credential_for_test(&self) -> String {
        self.internal_credential()
    }

    fn internal_credential(&self) -> String {
        let mut slot = self
            .internal_credential
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(random_secret());
        }
        slot.clone().unwrap_or_default()
    }

    fn internal_credential_matches(&self, candidate: &str) -> bool {
        let slot = self
            .internal_credential
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_deref().is_some_and(|expected| {
            !candidate.is_empty() && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes()))
        })
    }

    fn register_ws_connection(&self, session_id: Option<String>) -> (u64, CancellationToken) {
        let id = self.next_ws_connection.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let mut connections = self
            .ws_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        connections.insert(
            id,
            WsConnectionRecord {
                session_id,
                cancel: cancel.clone(),
            },
        );
        (id, cancel)
    }

    fn unregister_ws_connection(&self, id: u64) {
        let mut connections = self
            .ws_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        connections.remove(&id);
    }

    fn revoke_session_connections(&self, session_id: &str) -> usize {
        let connections = self
            .ws_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closed = 0;
        for record in connections.values() {
            if record.session_id.as_deref() == Some(session_id) {
                record.cancel.cancel();
                closed += 1;
            }
        }
        closed
    }

    pub(super) fn oidc(&self) -> Option<Arc<oidc::OidcClient>> {
        self.oidc.clone()
    }

    pub(super) fn configure_binding(&self, host: &str) {
        let host = host.trim().to_ascii_lowercase();
        *self
            .bound_host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (!host.is_empty()).then_some(host.clone());
        self.auth_required
            .store(!is_loopback_host(&host), Ordering::Relaxed);
    }

    fn auth_required(&self) -> bool {
        self.auth_required.load(Ordering::Relaxed)
    }

    fn bound_host(&self) -> Option<String> {
        self.bound_host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn token_matches(&self, candidate: &str) -> bool {
        bool::from(candidate.as_bytes().ct_eq(self.token.as_bytes()))
    }

    fn mint_session(&self) -> String {
        self.mint_session_for("session-token", Identity::local(), None, None)
    }

    fn mint_session_for(
        &self,
        provider: &'static str,
        identity: Identity,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
    ) -> String {
        let id = random_secret();
        let now = Instant::now();
        let ttl = expires_in
            .map(|seconds| SESSION_TTL.min(Duration::from_secs(seconds.max(1))))
            .unwrap_or(SESSION_TTL);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, record| record.expires_at + SESSION_REFRESH_GRACE > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, record)| record.created_at)
                .map(|(id, _)| id.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(
            id.clone(),
            SessionRecord {
                expires_at: now + ttl,
                created_at: now,
                provider,
                identity,
                refresh_token,
            },
        );
        id
    }

    fn session_record(&self, id: &str) -> Option<SessionRecord> {
        let now = Instant::now();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, record| record.expires_at + SESSION_REFRESH_GRACE > now);
        sessions
            .get(id)
            .filter(|record| record.expires_at > now)
            .cloned()
    }

    /// An expired cookie session that still carries an OIDC refresh token.
    fn refreshable_session(&self, id: &str) -> Option<SessionRecord> {
        let now = Instant::now();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, record| record.expires_at + SESSION_REFRESH_GRACE > now);
        sessions
            .get(id)
            .filter(|record| record.expires_at <= now && record.refresh_token.is_some())
            .cloned()
    }

    fn update_refreshed_session(
        &self,
        id: &str,
        identity: Identity,
        refresh_token: Option<String>,
        expires_in: u64,
    ) {
        let now = Instant::now();
        let ttl = SESSION_TTL.min(Duration::from_secs(expires_in.max(1)));
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = sessions.get_mut(id) {
            record.identity = identity;
            if let Some(refresh_token) = refresh_token {
                record.refresh_token = Some(refresh_token);
            }
            record.expires_at = now + ttl;
            record.created_at = now;
        }
    }

    fn revoke_session(&self, id: &str) -> Option<SessionRecord> {
        let now = Instant::now();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, record| record.expires_at + SESSION_REFRESH_GRACE > now);
        sessions.remove(id)
    }

    fn find_session_by_refresh_token(&self, token: &str) -> Option<(String, SessionRecord)> {
        if token.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, record| record.expires_at + SESSION_REFRESH_GRACE > now);
        sessions
            .iter()
            .find(|(_, record)| {
                record.refresh_token.as_deref().is_some_and(|candidate| {
                    bool::from(candidate.as_bytes().ct_eq(token.as_bytes()))
                })
            })
            .map(|(id, record)| (id.clone(), record.clone()))
    }

    fn record_completed_callback_at(&self, state: &str, sign_in: CompletedSignIn, now: Instant) {
        if state.is_empty() {
            return;
        }
        let digest = sha2::Sha256::digest(state.as_bytes());
        let key: Vec<u8> = digest.to_vec();
        let mut completed = self
            .completed_callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        completed.retain(|(_, expiry, _)| *expiry > now);
        completed.push_back((key, now + Duration::from_secs(120), sign_in));
        while completed.len() > 1024 {
            completed.pop_front();
        }
    }

    fn completed_callback_at(&self, state: &str, now: Instant) -> Option<CompletedSignIn> {
        if state.is_empty() {
            return None;
        }
        let digest = sha2::Sha256::digest(state.as_bytes());
        let key = digest.as_slice();
        let mut completed = self
            .completed_callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        completed.retain(|(_, expiry, _)| *expiry > now);
        completed
            .iter()
            .find(|(candidate, _, _)| bool::from(candidate.as_slice().ct_eq(key)))
            .map(|(_, _, sign_in)| sign_in.clone())
    }

    #[cfg(test)]
    pub(super) fn record_completed_callback_for_test(
        &self,
        state: &str,
        sign_in: CompletedSignIn,
        now: Instant,
    ) {
        self.record_completed_callback_at(state, sign_in, now);
    }

    #[cfg(test)]
    pub(super) fn completed_callback_for_test(
        &self,
        state: &str,
        now: Instant,
    ) -> Option<CompletedSignIn> {
        self.completed_callback_at(state, now)
    }

    fn login_rate_limited_at(&self, ip: &str, now: Instant) -> bool {
        let cutoff = now.checked_sub(PW_RATE_WINDOW).unwrap_or(now);
        let key = if ip.is_empty() { "_unknown_" } else { ip };
        let mut buckets = self
            .login_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buckets.retain(|_, bucket| {
            while bucket.front().is_some_and(|stamp| *stamp < cutoff) {
                bucket.pop_front();
            }
            !bucket.is_empty()
        });
        if buckets.len() >= PW_RATE_MAX_BUCKETS
            && !buckets.contains_key(key)
            && let Some(oldest) = buckets
                .iter()
                .min_by_key(|(_, bucket)| bucket.back().copied())
                .map(|(key, _)| key.clone())
        {
            buckets.remove(&oldest);
        }
        let bucket = buckets.entry(key.to_owned()).or_default();
        if bucket.len() >= PW_RATE_MAX_ATTEMPTS {
            return true;
        }
        bucket.push_back(now);
        false
    }

    /// Exact-path opt-in for bearer-token-provider auth (upstream `register_token_route`).
    #[allow(dead_code)]
    pub(super) fn register_token_route(&self, path: &str) {
        let path = path.trim();
        if path.starts_with('/') {
            self.token_routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.to_owned());
        }
    }

    #[allow(dead_code)]
    pub(super) fn clear_token_routes(&self) {
        self.token_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(super) fn is_token_route(&self, path: &str) -> bool {
        self.token_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(path)
    }

    /// Named/scoped dashboard-auth provider registration (upstream `register_provider`): rejects
    /// duplicate names in the effective merged layer.
    #[allow(dead_code)]
    pub(super) fn register_auth_provider(
        &self,
        scope: Option<&str>,
        provider: Arc<dyn DashboardTokenProvider>,
    ) -> Result<(), String> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .register_provider(scope, provider)
    }

    /// Host-owned global upsert (upstream `register_global_provider`), replacing a same-name
    /// provider in place so plugin re-discovery rotates credentials without reordering.
    #[allow(dead_code)]
    pub(super) fn register_global_auth_provider(&self, provider: Arc<dyn DashboardTokenProvider>) {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .register_global_provider(provider);
    }

    /// Remove a global provider only while the exact handle is still current.
    #[allow(dead_code)]
    pub(super) fn unregister_global_auth_provider(
        &self,
        name: &str,
        provider: &Arc<dyn DashboardTokenProvider>,
    ) -> bool {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unregister_global_provider(name, provider)
    }

    #[allow(dead_code)]
    pub(super) fn get_auth_provider(
        &self,
        name: &str,
        scope: Option<&str>,
    ) -> Option<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name, scope)
    }

    #[allow(dead_code)]
    pub(super) fn list_auth_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list(scope)
    }

    #[allow(dead_code)]
    pub(super) fn list_token_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_token_providers(scope)
    }

    #[allow(dead_code)]
    pub(super) fn list_peer_pass_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_peer_pass_providers(scope)
    }

    #[allow(dead_code)]
    pub(super) fn list_session_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_session_providers(scope)
    }

    #[allow(dead_code)]
    pub(super) fn list_interactive_providers(
        &self,
        scope: Option<&str>,
    ) -> Vec<Arc<dyn DashboardTokenProvider>> {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_interactive_providers(scope)
    }

    #[allow(dead_code)]
    pub(super) fn register_token_provider(&self, provider: Arc<dyn DashboardTokenProvider>) {
        self.register_global_auth_provider(provider);
    }

    #[allow(dead_code)]
    pub(super) fn clear_token_providers(&self) {
        self.auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(in crate::api_server::dashboard) fn peer_forwarder_override(
        &self,
    ) -> Option<Arc<dyn peer::PeerGatewayForwarder>> {
        self.peer_forwarder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_peer_forwarder(
        &self,
        forwarder: Arc<dyn peer::PeerGatewayForwarder>,
    ) {
        *self
            .peer_forwarder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(forwarder);
    }

    /// `peer_access` contract advertised in `/api/status`: 1 while a provider takes peer passes.
    pub(super) fn peer_access_contract(&self) -> u32 {
        let providers = self
            .auth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if providers.has_peer_pass_provider(None) {
            1
        } else {
            0
        }
    }

    fn login_rate_limited(&self, ip: &str) -> bool {
        self.login_rate_limited_at(ip, Instant::now())
    }

    #[allow(dead_code)]
    pub(super) fn set_event_relay(&self, relay: Arc<dyn event_relay::EventRelay>) {
        *self
            .event_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(relay);
    }

    fn broadcast_local(&self, channel: &str, payload: String) -> Result<usize, &'static str> {
        let mut channels = self
            .event_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !channels.contains_key(channel) && channels.len() >= MAX_EVENT_CHANNELS {
            return Err("too many event channels");
        }
        let sender = channels
            .entry(channel.to_owned())
            .or_insert_with(|| tokio::sync::broadcast::channel(64).0);
        let count = sender.send(payload).unwrap_or(0);
        Ok(count)
    }

    pub(super) fn broadcast_event(
        &self,
        channel: &str,
        payload: String,
    ) -> Result<usize, &'static str> {
        let count = self.broadcast_local(channel, payload.clone())?;
        let relay = self
            .event_relay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(relay) = relay {
            relay.publish(channel, &payload);
        }
        Ok(count)
    }

    /// Deliver an event received from another gateway without re-forwarding it (loop fence).
    #[allow(dead_code)]
    pub(super) fn deliver_relayed_event(
        &self,
        channel: &str,
        payload: String,
    ) -> Result<usize, &'static str> {
        self.broadcast_local(channel, payload)
    }

    pub(super) fn subscribe_channel(
        &self,
        channel: &str,
    ) -> Result<tokio::sync::broadcast::Receiver<String>, &'static str> {
        let mut channels = self
            .event_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !channels.contains_key(channel) && channels.len() >= MAX_EVENT_CHANNELS {
            return Err("too many event channels");
        }
        let sender = channels
            .entry(channel.to_owned())
            .or_insert_with(|| tokio::sync::broadcast::channel(64).0);
        if sender.receiver_count() >= MAX_EVENT_SUBSCRIBERS {
            return Err("too many event subscribers");
        }
        Ok(sender.subscribe())
    }

    pub(super) fn cleanup_channel(&self, channel: &str) {
        let mut channels = self
            .event_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if channels
            .get(channel)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            channels.remove(channel);
        }
    }

    /// Cancel open WebSocket connections whose cookie session has reached expiry.
    fn reap_expired_connections_at(&self, now: Instant) -> usize {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let connections = self
            .ws_connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closed = 0;
        for record in connections.values() {
            let Some(session_id) = record.session_id.as_deref() else {
                continue;
            };
            let expired = sessions
                .get(session_id)
                .is_none_or(|session| session.expires_at <= now);
            if expired {
                record.cancel.cancel();
                closed += 1;
            }
        }
        closed
    }

    #[cfg(test)]
    pub(super) fn reap_expired_connections_for_test(&self) -> usize {
        self.reap_expired_connections_at(Instant::now())
    }

    pub(super) fn spawn_background_reapers(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    let Some(state) = weak.upgrade() else {
                        break;
                    };
                    state.reap_expired_connections_at(Instant::now());
                    state.pty_registry.reap_idle_at(Instant::now());
                }
            });
        }
        // Without a Tokio runtime (unit-level construction), attach/eviction/shutdown and
        // tests drive reaping explicitly.
    }

    #[cfg(test)]
    pub(super) fn expire_session_for_test(&self, id: &str) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = sessions.get_mut(id) {
            record.expires_at = Instant::now() - Duration::from_secs(1);
        }
    }

    #[allow(dead_code)]
    fn mint_ticket(&self, principal: &Principal) -> String {
        self.mint_ticket_with_ttl(principal, Duration::from_secs(TICKET_TTL_SECONDS))
    }

    #[allow(dead_code)]
    fn mint_ticket_with_ttl(&self, principal: &Principal, ttl: Duration) -> String {
        self.mint_ticket_scoped(principal, None, None, ttl)
    }

    fn mint_ticket_scoped(
        &self,
        principal: &Principal,
        socket: Option<String>,
        profile: Option<String>,
        ttl: Duration,
    ) -> String {
        let ticket = random_secret();
        let now = Instant::now();
        let mut tickets = self
            .tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, record| record.expires_at > now);
        if tickets.len() >= MAX_TICKETS
            && let Some(oldest) = tickets.keys().next().cloned()
        {
            tickets.remove(&oldest);
        }
        tickets.insert(
            ticket.clone(),
            TicketRecord {
                expires_at: now + ttl,
                claims: TicketClaims {
                    provider: principal.provider,
                    identity: principal.identity.clone(),
                    socket,
                    profile,
                    session_id: principal.session_id.clone(),
                },
            },
        );
        ticket
    }

    fn consume_ticket(&self, ticket: &str) -> Result<TicketClaims, &'static str> {
        let now = Instant::now();
        let claims = {
            let mut tickets = self
                .tickets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tickets.retain(|_, record| record.expires_at > now);
            let Some(record) = tickets.remove(ticket) else {
                return Err("ticket_invalid");
            };
            if record.expires_at <= now {
                return Err("ticket_invalid");
            }
            record.claims
        };
        if let Some(session_id) = claims.session_id.as_deref()
            && self.session_record(session_id).is_none()
        {
            return Err("invalid_or_expired_session");
        }
        Ok(claims)
    }
}

fn resolve_dashboard_token() -> Result<String> {
    let raw = std::env::var("HERMES_DASHBOARD_SESSION_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let token = match raw {
        Some(value) if value.strip_prefix("file:").is_some() => {
            let path = value["file:".len()..].to_owned();
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read HERMES_DASHBOARD_SESSION_TOKEN file ({path})"))?
                .trim_start_matches('\u{feff}')
                .trim()
                .to_owned();
            ensure!(
                !text.is_empty(),
                "HERMES_DASHBOARD_SESSION_TOKEN names an empty token file ({path})"
            );
            text
        }
        Some(value) => value,
        None => random_secret(),
    };
    ensure!(
        !token.is_empty(),
        "dashboard session token must not be empty"
    );
    Ok(token)
}

fn random_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim()
            .trim_matches(['[', ']'])
            .to_ascii_lowercase()
            .as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

#[derive(Clone, Debug)]
pub(super) struct Principal {
    pub(super) provider: &'static str,
    pub(super) via_cookie: bool,
    pub(super) identity: Identity,
    pub(super) session_id: Option<String>,
}

/// Machine-credential principal returned by a [`DashboardTokenProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TokenPrincipal {
    pub(super) provider: &'static str,
    pub(super) subject: String,
    pub(super) email: String,
    pub(super) scopes: Vec<String>,
}

/// Failure split matching upstream: an unreachable provider surfaces 503 if no other provider
/// accepts the token, while an internal provider bug is ignored and the next provider is tried.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum TokenProviderError {
    Unreachable(String),
    Internal(String),
}

/// Route-agnostic machine credential provider seam (upstream `DashboardAuthProvider` with
/// `supports_token`). Only exact paths registered with [`DashboardState::register_token_route`]
/// consult providers, so the auth surface of existing routes never widens.
#[allow(dead_code)]
pub(super) trait DashboardTokenProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn display_name(&self) -> &'static str {
        self.name()
    }
    fn supports_token(&self) -> bool {
        true
    }
    fn supports_peer_pass(&self) -> bool {
        false
    }
    fn supports_session(&self) -> bool {
        true
    }
    fn interactive_login(&self) -> bool {
        true
    }
    fn verify_token(&self, _token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        Ok(None)
    }
    fn verify_peer_pass(&self, _pass: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        Ok(None)
    }
}

impl Principal {
    pub(super) fn token(via_cookie: bool) -> Self {
        Self {
            provider: "session-token",
            via_cookie,
            identity: Identity::local(),
            session_id: None,
        }
    }
}

enum AuthOutcome {
    Authenticated(Principal),
    Unauthenticated(&'static str),
}

fn is_public_path(path: &str) -> bool {
    PUBLIC_API_PATHS.contains(&path)
        || matches!(
            path,
            "/" | "/login"
                | "/favicon.ico"
                | "/favicon.svg"
                | "/auth/login"
                | "/auth/callback"
                | "/auth/native/authorize"
                | "/auth/native/token"
                | "/auth/native/refresh"
                | "/auth/password-login"
                | "/auth/logout"
                | "/api/auth/providers"
                | "/oauth/client-metadata.json"
        )
        || path.starts_with("/assets/")
        || path.starts_with("/dashboard-plugins/")
        || path.starts_with("/fonts/")
        || path.starts_with("/fonts-terminal/")
        || path.starts_with("/ds-assets/")
        || path.starts_with("/api/mcp/oauth/callback/")
        || path == "/webapp/gateway-connections/oauth/callback"
        || matches!(
            path,
            "/webapp/launch" | "/webapp/window" | "/webapp/window-session"
        )
}

fn is_unsafe(method: &Method) -> bool {
    !matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    )
}

fn read_cookie_values(headers: &HeaderMap, name: &str) -> Vec<String> {
    let mut values = Vec::new();
    for header in headers.get_all(header::COOKIE) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let Some((key, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if key.trim() == name {
                values.push(value.trim().to_owned());
            }
        }
    }
    values
}

fn session_cookie_candidates(headers: &HeaderMap) -> Vec<String> {
    let names: &[&str] = if scheme_is_https(headers) {
        &["__Host-hermes_session_at"]
    } else {
        &[
            "__Host-hermes_session_at",
            "__Secure-hermes_session_at",
            "hermes_session_at",
        ]
    };
    names
        .iter()
        .flat_map(|name| read_cookie_values(headers, name))
        .collect()
}

fn has_session_cookie(headers: &HeaderMap) -> bool {
    for name in [
        "__Host-hermes_session_at",
        "__Secure-hermes_session_at",
        "hermes_session_at",
    ] {
        if !read_cookie_values(headers, name).is_empty() {
            return true;
        }
    }
    false
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim().to_owned())
}

fn authenticate(state: &DashboardState, headers: &HeaderMap) -> AuthOutcome {
    if let Some(bearer) = extract_bearer(headers) {
        if state.token_matches(&bearer) {
            return AuthOutcome::Authenticated(Principal::token(false));
        }
        if let Some(record) = state.session_record(&bearer) {
            return AuthOutcome::Authenticated(Principal {
                provider: record.provider,
                via_cookie: false,
                identity: record.identity,
                session_id: Some(bearer),
            });
        }
        return AuthOutcome::Unauthenticated("invalid_or_expired_session");
    }
    let candidates = session_cookie_candidates(headers);
    if !candidates.is_empty() {
        for candidate in candidates {
            if let Some(record) = state.session_record(&candidate) {
                return AuthOutcome::Authenticated(Principal {
                    provider: record.provider,
                    via_cookie: true,
                    identity: record.identity,
                    session_id: Some(candidate),
                });
            }
        }
        return AuthOutcome::Unauthenticated("invalid_or_expired_session");
    }
    if let Some(header_token) = headers
        .get("x-hermes-session-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if state.token_matches(header_token) {
            return AuthOutcome::Authenticated(Principal::token(false));
        }
        return AuthOutcome::Unauthenticated("no_cookie");
    }
    AuthOutcome::Unauthenticated("no_cookie")
}

enum TokenAuthOutcome {
    Authenticated(Principal),
    Unauthenticated,
    Unreachable(&'static str),
}

/// Try every registered token provider against the bearer token. First accepting provider wins;
/// a later provider can still accept after an earlier outage; internal errors are skipped.
fn authenticate_token(state: &DashboardState, headers: &HeaderMap) -> TokenAuthOutcome {
    let Some(token) = extract_bearer(headers) else {
        return TokenAuthOutcome::Unauthenticated;
    };
    let providers = state
        .auth_providers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .list_token_providers(None);
    let mut unreachable = None;
    for provider in providers {
        match provider.verify_token(&token) {
            Ok(Some(principal)) => {
                return TokenAuthOutcome::Authenticated(Principal {
                    provider: if principal.provider.is_empty() {
                        provider.name()
                    } else {
                        principal.provider
                    },
                    via_cookie: false,
                    identity: Identity {
                        user_id: principal.subject.clone(),
                        email: principal.email,
                        display_name: principal.subject,
                        org_id: String::new(),
                        expires_at: 0,
                        issuer: String::new(),
                    },
                    session_id: None,
                });
            }
            Ok(None) => {}
            Err(TokenProviderError::Unreachable(_)) => {
                if unreachable.is_none() {
                    unreachable = Some(provider.name());
                }
            }
            Err(TokenProviderError::Internal(_)) => {}
        }
    }
    match unreachable {
        Some(name) => TokenAuthOutcome::Unreachable(name),
        None => TokenAuthOutcome::Unauthenticated,
    }
}

fn scheme_is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

fn parse_host_authority(raw: &str) -> Option<(String, Option<u16>)> {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty()
        || value.contains("://")
        || value.contains([
            ' ', '\t', '\r', '\n', '/', '?', '#', '@', '"', '\'', '<', '>',
        ])
    {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if !host.contains(':') {
            return None;
        }
        if tail.is_empty() {
            return Some((host.to_owned(), None));
        }
        let port = tail.strip_prefix(':')?;
        if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        return Some((host.to_owned(), port.parse().ok()));
    }
    if value.matches(':').count() > 1 {
        return None;
    }
    match value.rsplit_once(':') {
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
                None
            } else {
                Some((host.to_owned(), port.parse().ok()))
            }
        }
        None => Some((value, None)),
    }
}

fn request_authority(headers: &HeaderMap) -> Option<(String, String, u16)> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let (hostname, port) = parse_host_authority(host)?;
    let scheme = if scheme_is_https(headers) {
        "https"
    } else {
        "http"
    };
    let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme.to_owned(), hostname, port))
}

fn parse_origin(value: &str) -> Option<(String, String, u16)> {
    if value.is_empty()
        || value.bytes().any(|byte| byte <= 0x20 || byte >= 0x7f)
        || value.contains(['\\', ',', '?', '#', '%'])
    {
        return None;
    }
    let (scheme, rest) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") || rest.contains('/') {
        return None;
    }
    let (hostname, port) = parse_host_authority(rest)?;
    let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, hostname, port))
}

/// Browser write protection for cookie-authenticated requests: `Origin`, when present, must
/// equal the listener origin, and `Sec-Fetch-Site` must not name another page. Requests without
/// Fetch Metadata (plain HTTP CLI/native clients) are allowed, matching upstream's fallback.
fn cookie_write_allowed(headers: &HeaderMap) -> bool {
    let origins: Vec<&str> = headers
        .get_all(header::ORIGIN)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    let fetch_sites: Vec<String> = headers
        .get_all("sec-fetch-site")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| value.trim().to_ascii_lowercase())
        .collect();
    if origins.is_empty() {
        return fetch_sites.iter().all(|value| value == "none");
    }
    if origins.len() != 1 {
        return false;
    }
    let Some(origin) = parse_origin(origins[0]) else {
        return false;
    };
    let Some(target) = request_authority(headers) else {
        return false;
    };
    if origin != target {
        return false;
    }
    fetch_sites.is_empty() || fetch_sites.iter().all(|value| value == "same-origin")
}

fn host_allowed(state: &DashboardState, headers: &HeaderMap) -> bool {
    let Some(bound) = state.bound_host() else {
        return true;
    };
    if matches!(bound.as_str(), "0.0.0.0" | "::") {
        return true;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((hostname, _)) = parse_host_authority(host) else {
        return false;
    };
    if is_loopback_host(&bound) {
        return is_loopback_host(&hostname);
    }
    hostname == bound.trim_matches(['[', ']'])
}

fn security_headers(mut response: Response, path: &str) -> Response {
    let headers = response.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    if path.starts_with("/api/") || path == "/login" || path == "/" {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static(
                "no-store, no-cache, must-revalidate",
            ));
    }
    response
}

enum RefreshOutcome {
    NotAttempted,
    Refreshed {
        principal: Principal,
        session_id: String,
    },
    Rejected,
    Unreachable,
}

/// Transparently rotate an expired cookie session through the configured OIDC provider.
async fn refresh_cookie_session(state: &GatewayState, headers: &HeaderMap) -> RefreshOutcome {
    if extract_bearer(headers).is_some() {
        return RefreshOutcome::NotAttempted;
    }
    let Some(client) = state.dashboard.oidc() else {
        return RefreshOutcome::NotAttempted;
    };
    let mut candidate = None;
    for id in session_cookie_candidates(headers) {
        if let Some(record) = state.dashboard.refreshable_session(&id) {
            candidate = Some((id, record));
            break;
        }
    }
    let Some((session_id, record)) = candidate else {
        return RefreshOutcome::NotAttempted;
    };
    let Some(refresh_token) = record.refresh_token.clone() else {
        return RefreshOutcome::NotAttempted;
    };
    match client
        .refresh_session(&refresh_token, &record.identity)
        .await
    {
        Ok(session) => {
            let identity = session.identity;
            state.dashboard.update_refreshed_session(
                &session_id,
                identity.clone(),
                session.refresh_token,
                session.expires_in,
            );
            audit::log(
                &state.profile_root,
                "refresh_success",
                &[
                    ("provider", json!(record.provider)),
                    ("user_id", json!(identity.user_id)),
                ],
            );
            RefreshOutcome::Refreshed {
                principal: Principal {
                    provider: record.provider,
                    via_cookie: true,
                    identity,
                    session_id: Some(session_id.clone()),
                },
                session_id,
            }
        }
        Err(oidc::OidcError::Invalid(reason)) => {
            audit::log(
                &state.profile_root,
                "refresh_failure",
                &[
                    ("provider", json!(record.provider)),
                    ("reason", json!("refresh_expired")),
                    ("detail", json!(reason)),
                ],
            );
            state.dashboard.revoke_session(&session_id);
            state.dashboard.revoke_session_connections(&session_id);
            RefreshOutcome::Rejected
        }
        Err(oidc::OidcError::Unreachable(reason)) => {
            audit::log(
                &state.profile_root,
                "refresh_failure",
                &[
                    ("provider", json!(record.provider)),
                    ("reason", json!("provider_unreachable")),
                    ("detail", json!(reason)),
                ],
            );
            RefreshOutcome::Unreachable
        }
    }
}

pub(super) async fn gate(
    State(state): State<GatewayState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let headers_snapshot = request.headers().clone();
    let client_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip().to_string())
        .unwrap_or_default();
    request
        .extensions_mut()
        .insert(ClientAddr(client_ip.clone()));
    if !host_allowed(&state.dashboard, request.headers()) {
        let response = (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid Host header. Dashboard requests must use the bound hostname or the configured public hostname."})),
        )
            .into_response();
        return security_headers(response, &path);
    }
    if peer::is_peer_path(&path) {
        let response = match peer::authenticate_peer_pass(&state.dashboard, request.headers()) {
            peer::PeerAuthOutcome::Authenticated(principal) => {
                request.extensions_mut().insert(principal);
                next.run(request).await
            }
            peer::PeerAuthOutcome::NoProviders => (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": "peer_access_unavailable",
                    "detail": "This agent does not accept peer passes.",
                })),
            )
                .into_response(),
            peer::PeerAuthOutcome::Unreachable(provider) => {
                audit::log(
                    &state.profile_root,
                    "token_auth_failure",
                    &[
                        ("provider", json!(provider)),
                        ("reason", json!("provider_unreachable")),
                        ("path", json!(path)),
                        ("ip", json!(client_ip)),
                    ],
                );
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": format!("Auth provider {provider:?} unreachable")})),
                )
                    .into_response()
            }
            peer::PeerAuthOutcome::Unauthenticated(reason) => {
                audit::log(
                    &state.profile_root,
                    "token_auth_failure",
                    &[
                        ("reason", json!(reason)),
                        ("path", json!(path)),
                        ("ip", json!(client_ip)),
                    ],
                );
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": "unauthenticated",
                        "detail": "A peer pass for this agent is required.",
                    })),
                )
                    .into_response()
            }
        };
        return security_headers(response, &path);
    }
    if ws::is_ws_path(&path) || webapp_relay_admin::is_relay_ws_upgrade(&path, request.headers()) {
        return security_headers(next.run(request).await, &path);
    }
    if is_public_path(&path) {
        return security_headers(next.run(request).await, &path);
    }
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && managed_files_admin::redeem_file_ticket(
            &state.dashboard,
            request.method(),
            request.uri(),
        )
    {
        return security_headers(next.run(request).await, &path);
    }
    if state.dashboard.is_token_route(&path) {
        match authenticate_token(&state.dashboard, request.headers()) {
            TokenAuthOutcome::Authenticated(principal) => {
                audit::log(
                    &state.profile_root,
                    "token_auth_success",
                    &[
                        ("provider", json!(principal.provider)),
                        ("path", json!(path)),
                        ("ip", json!(client_ip)),
                    ],
                );
                request.extensions_mut().insert(principal);
                return security_headers(next.run(request).await, &path);
            }
            TokenAuthOutcome::Unreachable(provider) => {
                audit::log(
                    &state.profile_root,
                    "token_auth_failure",
                    &[
                        ("provider", json!(provider)),
                        ("reason", json!("provider_unreachable")),
                        ("path", json!(path)),
                        ("ip", json!(client_ip)),
                    ],
                );
                let response = (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": format!("Auth provider {provider:?} unreachable")})),
                )
                    .into_response();
                return security_headers(response, &path);
            }
            TokenAuthOutcome::Unauthenticated => {
                audit::log(
                    &state.profile_root,
                    "token_auth_failure",
                    &[
                        ("reason", json!("no_provider_recognises_token")),
                        ("path", json!(path)),
                        ("ip", json!(client_ip)),
                    ],
                );
                let response = (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "unauthenticated", "detail": "Unauthorized"})),
                )
                    .into_response();
                return security_headers(response, &path);
            }
        }
    }
    match authenticate(&state.dashboard, request.headers()) {
        AuthOutcome::Authenticated(principal) => {
            if principal.via_cookie
                && is_unsafe(request.method())
                && !cookie_write_allowed(request.headers())
            {
                let response = (
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": "Cookie-authenticated writes must come from this dashboard's own page.", "error": "cross_origin_write"})),
                )
                    .into_response();
                return security_headers(response, &path);
            }
            request.extensions_mut().insert(principal);
            security_headers(next.run(request).await, &path)
        }
        AuthOutcome::Unauthenticated(reason) => {
            if reason == "invalid_or_expired_session" {
                match refresh_cookie_session(&state, &headers_snapshot).await {
                    RefreshOutcome::Refreshed {
                        principal,
                        session_id,
                    } => {
                        if is_unsafe(request.method()) && !cookie_write_allowed(request.headers()) {
                            let response = (
                                StatusCode::FORBIDDEN,
                                Json(json!({"detail": "Cookie-authenticated writes must come from this dashboard's own page.", "error": "cross_origin_write"})),
                            )
                                .into_response();
                            return security_headers(response, &path);
                        }
                        request.extensions_mut().insert(principal);
                        let mut response = next.run(request).await;
                        attach_cookie(&mut response, &headers_snapshot, &session_id);
                        return security_headers(response, &path);
                    }
                    RefreshOutcome::Unreachable => {
                        let response = json_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Auth provider unreachable; try again shortly.",
                        );
                        return security_headers(response, &path);
                    }
                    RefreshOutcome::Rejected | RefreshOutcome::NotAttempted => {
                        if reason == "invalid_or_expired_session" {
                            audit::log(
                                &state.profile_root,
                                "session_verify_failure",
                                &[
                                    ("reason", json!("no_provider_recognises")),
                                    ("ip", json!(client_ip)),
                                ],
                            );
                        }
                    }
                }
            }
            audit::log(
                &state.profile_root,
                "session_rejected",
                &[
                    ("reason", json!(reason)),
                    ("path", json!(path)),
                    ("ip", json!(client_ip)),
                ],
            );
            security_headers(unauthorized_response(&request, reason), &path)
        }
    }
}

fn safe_next_target(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && !path.chars().any(|ch| ch < ' ' || ch == '\x7f')
        && !(path == "/api" || path.starts_with("/api/"))
        && !(path == "/login"
            || path.starts_with("/login?")
            || path == "/auth"
            || path.starts_with("/auth/"))
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn unauthorized_response_for(path: &str, query: Option<&str>, reason: &'static str) -> Response {
    let path_and_query = query.map(|query| format!("{path}?{query}"));
    let next = path_and_query
        .as_deref()
        .filter(|path| safe_next_target(path))
        .map(|path| format!("/login?next={}", percent_encode(path)))
        .unwrap_or_else(|| "/login".to_owned());
    if path.starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": if reason == "invalid_or_expired_session" { "session_expired" } else { "unauthenticated" },
                "detail": "Unauthorized",
                "reason": reason,
                "login_url": next,
            })),
        )
            .into_response();
    }
    (StatusCode::FOUND, [(header::LOCATION, next)]).into_response()
}

fn unauthorized_response(request: &Request, reason: &'static str) -> Response {
    unauthorized_response_for(request.uri().path(), request.uri().query(), reason)
}

/// Whether `headers` carry a valid dashboard token/cookie credential (ignoring CSRF/host).
pub(super) fn is_dashboard_authenticated(state: &GatewayState, headers: &HeaderMap) -> bool {
    matches!(
        authenticate(&state.dashboard, headers),
        AuthOutcome::Authenticated(_)
    )
}

/// Apply the dashboard host/auth/CSRF gate without a `Next` service. Returns a ready
/// error response when the request must be rejected.
pub(super) fn gate_check(
    state: &GatewayState,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Result<(), Response> {
    if !host_allowed(&state.dashboard, headers) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid Host header. Dashboard requests must use the bound hostname or the configured public hostname."})),
        )
            .into_response());
    }
    if is_public_path(path) {
        return Ok(());
    }
    match authenticate(&state.dashboard, headers) {
        AuthOutcome::Authenticated(principal) => {
            if principal.via_cookie && is_unsafe(method) && !cookie_write_allowed(headers) {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": "Cookie-authenticated writes must come from this dashboard's own page.", "error": "cross_origin_write"})),
                )
                    .into_response());
            }
            Ok(())
        }
        AuthOutcome::Unauthenticated(reason) => Err(unauthorized_response_for(path, query, reason)),
    }
}

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

// ---------------------------------------------------------------------------
// Compatibility dispatch for overlapping gateway/dashboard session routes
// ---------------------------------------------------------------------------

fn bearer_matches_api_key(state: &GatewayState, headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, token)) = value.trim().split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer")
        && bool::from(token.trim().as_bytes().ct_eq(state.api_key.as_bytes()))
}

fn use_gateway_session_handler(state: &GatewayState, headers: &HeaderMap) -> bool {
    if bearer_matches_api_key(state, headers) {
        return true;
    }
    let has_dashboard_credential = headers.contains_key(header::COOKIE)
        || headers.contains_key("x-hermes-session-token")
        || headers.contains_key(header::AUTHORIZATION);
    !state.dashboard.explicit_token && !has_dashboard_credential
}

fn finish_dashboard_response(response: Response, path: &str) -> Response {
    security_headers(response, path)
}

pub(super) async fn compat_sessions_list(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::list(State(state), Query(query), headers).await;
    }
    if let Err(response) = gate_check(&state, &Method::GET, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let response = session_depth::sessions_index_depth(state, uri.clone()).await;
    finish_dashboard_response(response, uri.path())
}

pub(super) async fn compat_session_get(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::get(State(state), Path(session_id), headers).await;
    }
    session_depth::compat_session_detail(State(state), Path(session_id), headers, uri).await
}

pub(super) async fn compat_session_messages(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::messages(State(state), Path(session_id), Query(query), headers)
            .await;
    }
    session_depth::compat_session_messages(State(state), Path(session_id), headers, uri).await
}

pub(super) async fn compat_session_chat(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::chat(State(state), Path(session_id), headers, body).await;
    }
    if let Err(response) = gate_check(&state, &Method::POST, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let response =
        super::sessions::chat_dashboard(State(state), Path(session_id), headers, body).await;
    finish_dashboard_response(response, uri.path())
}

pub(super) async fn compat_model_options(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::model_options(State(state), Query(query), headers).await;
    }
    if let Err(response) = gate_check(&state, &Method::GET, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let path = uri.path().to_owned();
    let response = models_admin::model_options(State(state), uri)
        .await
        .into_response();
    finish_dashboard_response(response, &path)
}

pub(super) async fn compat_session_chat_stream(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::chat_stream(State(state), Path(session_id), headers, body).await;
    }
    if let Err(response) = gate_check(&state, &Method::POST, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let response =
        super::sessions::chat_stream_dashboard(State(state), Path(session_id), headers, body).await;
    finish_dashboard_response(response, uri.path())
}

fn internal_auth_headers(state: &GatewayState) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", state.api_key)) {
        headers.insert(header::AUTHORIZATION, value);
    }
    headers
}

async fn dashboard_target(state: &GatewayState, session_id: &str) -> Result<String, Response> {
    let start = validate_session_id(session_id)
        .map_err(|message| json_error(StatusCode::BAD_REQUEST, message))?;
    resolve_profile(&state.profile_root, start.as_str())
}

pub(super) async fn compat_session_create(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::create(State(state), headers, body).await;
    }
    if let Err(response) = gate_check(&state, &Method::POST, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let auth = internal_auth_headers(&state);
    let response = super::sessions::create(State(state), auth, body).await;
    finish_dashboard_response(response, uri.path())
}

pub(super) async fn compat_session_patch(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::patch(State(state), Path(session_id), headers, body).await;
    }
    session_depth::compat_session_patch(State(state), Path(session_id), headers, uri, body).await
}

pub(super) async fn compat_session_delete(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::delete(State(state), Path(session_id), headers).await;
    }
    session_depth::compat_session_delete(State(state), Path(session_id), headers, uri).await
}

pub(super) async fn compat_session_fork(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::fork(State(state), Path(session_id), headers, body).await;
    }
    if let Err(response) = gate_check(&state, &Method::POST, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return finish_dashboard_response(response, uri.path()),
    };
    let auth = internal_auth_headers(&state);
    let response = super::sessions::fork(State(state), Path(resolved), auth, body).await;
    finish_dashboard_response(response, uri.path())
}

pub(super) async fn compat_session_model(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if use_gateway_session_handler(&state, &headers) {
        return super::sessions::model_lock(State(state), Path(session_id), headers, body).await;
    }
    if let Err(response) = gate_check(&state, &Method::POST, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return finish_dashboard_response(response, uri.path()),
    };
    let auth = internal_auth_headers(&state);
    let response = super::sessions::model_lock(State(state), Path(resolved), auth, body).await;
    finish_dashboard_response(response, uri.path())
}

async fn session_export(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
) -> Response {
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Ok(id) = resolved.parse::<hermes_contracts::SessionId>() else {
        return json_error(StatusCode::NOT_FOUND, "Session not found");
    };
    let root = state.profile_root.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<Option<(Value, Vec<Value>)>, String> {
            let Some(session) =
                get_session_api(&root, id.as_str()).map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            let page =
                session_messages_api(&root, id.as_str(), 100_000, 0, Some("oldest"), true, false)
                    .map_err(|error| error.to_string())?;
            Ok(Some((session.to_json(), page.messages)))
        })
        .await;
    let (session, messages) = match result {
        Ok(Ok(Some(value))) => value,
        Ok(Ok(None)) => return json_error(StatusCode::NOT_FOUND, "Session not found"),
        Ok(Err(message)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to export session: {message}"),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to export session",
            );
        }
    };
    let mut object = match session {
        Value::Object(mut object) => {
            object.remove("_lineage_root_id");
            object
        }
        _ => Map::new(),
    };
    let profile = state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    object.insert("profile".to_owned(), json!(profile));
    object.insert("is_default_profile".to_owned(), json!(profile == "default"));
    object.insert("exported_at".to_owned(), json!(unix_now()));
    object.insert("messages".to_owned(), Value::Array(messages));
    Json(Value::Object(object)).into_response()
}

async fn session_status(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
) -> Response {
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Ok(id) = resolved.parse::<hermes_contracts::SessionId>() else {
        return json_error(StatusCode::NOT_FOUND, "Session not found");
    };
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || get_session_api(&root, id.as_str())).await;
    let session = match result {
        Ok(Ok(Some(session))) => session,
        Ok(Ok(None)) => return json_error(StatusCode::NOT_FOUND, "Session not found"),
        _ => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read session"),
    };
    let now = unix_now();
    let active = session.ended_at.is_none() && now - session.last_active < 300.0;
    let status = if session.archived {
        "archived"
    } else if active {
        "running"
    } else if session.ended_at.is_some() {
        "ended"
    } else {
        "idle"
    };
    Json(json!({
        "object": "hermes.session.status",
        "session_id": resolved,
        "id": resolved,
        "exists": true,
        "status": status,
        "is_active": active,
        "archived": session.archived,
        "pinned": session.pinned,
        "hidden": session.hidden,
        "title": session.title,
        "source": session.source,
        "model": session.model,
        "message_count": session.message_count,
        "last_active": session.last_active,
        "started_at": session.started_at,
        "ended_at": session.ended_at,
        "parent_session_id": session.parent_session_id,
        "has_system_prompt": session.has_system_prompt(),
        "has_model_config": session.has_model_config(),
    }))
    .into_response()
}

fn write_profile_config(root: &std::path::Path, text: &str) -> Result<(), String> {
    hermes_tools::profile_store::write_config(root, text).map_err(|error| format!("{error:#}"))
}

// ---------------------------------------------------------------------------
// Embedded static UI
// ---------------------------------------------------------------------------

pub(super) fn router(state: GatewayState) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/login", get(login_page))
        .route("/assets/{*path}", get(asset))
        .fallback(fallback_route)
        .route("/favicon.ico", get(favicon))
        .route("/favicon.svg", get(favicon))
        .route("/api/health", get(api_health))
        .route("/api/status", get(api_status))
        .route("/api/config", get(get_config).put(config_admin::put_config))
        .route(
            "/api/config/raw",
            get(config_admin::get_config_raw).put(config_admin::put_config_raw),
        )
        .route("/api/config/defaults", get(config_defaults))
        .route("/api/config/schema", get(config_schema))
        .route(
            "/api/env",
            get(env::get_env).put(env::put_env).delete(env::delete_env),
        )
        .route("/api/env/reveal", post(env::reveal_env))
        .route(
            "/api/webhooks",
            get(webhooks::list_webhooks).post(webhooks::create_webhook),
        )
        .route("/api/webhooks/enable", post(webhooks::enable_webhooks))
        .route(
            "/api/webhooks/{name}",
            axum::routing::delete(webhooks::delete_webhook),
        )
        .route(
            "/api/webhooks/{name}/enabled",
            put(webhooks::set_webhook_enabled),
        )
        .route("/api/model/info", get(models_admin::model_info))
        .route(
            "/api/model/recommended-default",
            get(models_admin::recommended_default),
        )
        .route(
            "/api/mcp/servers/{name}/auth",
            post(mcp_oauth::start_mcp_auth),
        )
        .route(
            "/api/mcp/oauth/flows/{flow_id}",
            get(mcp_oauth::mcp_auth_status).delete(mcp_oauth::cancel_mcp_auth),
        )
        .route(
            "/api/mcp/oauth/callback/{server_name}",
            get(mcp_oauth::mcp_oauth_callback),
        )
        .route(
            "/oauth/client-metadata.json",
            get(mcp_oauth::client_metadata_document),
        )
        .route("/api/mcp/snapshots", get(mcp_snapshots::snapshot_list))
        .route(
            "/api/mcp/snapshots/stream",
            get(mcp_snapshots::snapshot_sse),
        )
        .route("/api/mcp/snapshots/ws", get(mcp_snapshots::snapshot_ws))
        .route("/api/model/auxiliary", get(models_admin::get_auxiliary))
        .route(
            "/api/model/moa",
            get(models_admin::get_moa).put(models_admin::put_moa),
        )
        .route("/api/providers", get(models_admin::model_options))
        .route("/api/models", get(models_admin::model_options))
        .route(
            "/api/dashboard/plugins",
            get(plugins_admin::dashboard_plugins),
        )
        .route("/api/tools/toolsets", get(tools_toolsets))
        .route(
            "/api/tools/toolsets/{name}",
            put(tools_admin::toggle_toolset),
        )
        .route(
            "/api/tools/browser/status",
            get(browser_admin::browser_status_route),
        )
        .route(
            "/api/tools/browser/connect",
            post(browser_admin::browser_connect),
        )
        .route(
            "/api/tools/browser/disconnect",
            post(browser_admin::browser_disconnect),
        )
        .route(
            "/api/tools/computer-use/status",
            get(browser_admin::computer_use_status_route),
        )
        .route(
            "/api/tools/computer-use/permissions/grant",
            post(browser_admin::grant_computer_use_permissions),
        )
        .route("/api/tools/terminal/backends", get(terminal_backends))
        .route(
            "/api/tools/terminal/backend",
            put(tools_admin::select_terminal_backend),
        )
        .route(
            "/api/skills",
            get(skills_index)
                .post(skills_admin::create_skill)
                .delete(skills_admin::delete_skill_query),
        )
        .route(
            "/api/skills/content",
            get(skills_admin::get_skill_content).put(skills_admin::update_skill_content),
        )
        .route("/api/skills/toggle", put(skills_admin::toggle_skill))
        .route("/api/skills/lock", put(skills_admin::lock_skill))
        .route(
            "/api/skills/trust",
            get(skills_admin::get_trusted_dirs)
                .put(skills_admin::put_trust)
                .delete(skills_admin::delete_trust),
        )
        .route(
            "/api/skills/taps",
            get(skills_admin::list_taps)
                .post(skills_admin::add_tap)
                .delete(skills_admin::remove_tap),
        )
        .route(
            "/api/skills/{name}",
            axum::routing::delete(skills_admin::delete_skill),
        )
        .route(
            "/api/profiles",
            get(profiles_admin::list_profiles).post(profiles_admin::create_profile),
        )
        .route(
            "/api/profiles/active",
            get(profiles_admin::get_active_profile).post(profiles_admin::set_active_profile),
        )
        .route("/api/profiles/import", post(profiles_admin::import_profile))
        .route(
            "/api/profiles/{name}",
            axum::routing::patch(profiles_admin::rename_profile)
                .delete(profiles_admin::delete_profile),
        )
        .route(
            "/api/profiles/{name}/soul",
            get(profiles_admin::get_profile_soul).put(profiles_admin::update_profile_soul),
        )
        .route(
            "/api/profiles/{name}/description",
            put(profiles_admin::update_profile_description),
        )
        .route(
            "/api/profiles/{name}/export",
            post(profiles_admin::export_profile),
        )
        .route(
            "/api/profiles/{name}/desktop-overlay",
            get(profiles_admin::get_desktop_overlay),
        )
        .route("/api/memory", get(memory::status))
        .route("/api/memory/provider", put(memory::select_provider))
        .route("/api/memory/reset", post(memory::reset_memory))
        .route(
            "/api/memory/providers/{name}/setup",
            post(memory::setup_provider),
        )
        .route(
            "/api/memory/providers/{name}/config",
            get(memory::get_provider_config).put(memory::put_provider_config),
        )
        .route(
            "/api/memory/providers/{name}/oauth/status",
            get(memory::provider_oauth_status),
        )
        .route(
            "/api/memory/providers/{name}/oauth/start",
            post(memory::provider_oauth_start),
        )
        .route("/api/chat/workspaces", get(workspaces::get_chat_workspaces))
        .route("/api/auth/providers", get(auth_providers))
        .route("/api/auth/me", get(auth_me))
        .route("/api/auth/ws-ticket", post(ws_ticket))
        .route("/api/peer/{*path}", axum::routing::any(peer::forward))
        .route("/auth/login", get(oidc::auth_login_start).post(auth_login))
        .route("/auth/callback", get(oidc::auth_callback))
        .route("/auth/native/authorize", get(oidc::auth_native_authorize))
        .route("/auth/native/token", post(oidc::auth_native_token))
        .route("/auth/native/refresh", post(oidc::auth_native_refresh))
        .route("/auth/password-login", post(auth_password_login))
        .route("/auth/logout", post(auth_logout))
        .route("/api/ws", get(ws::gateway_ws))
        .route("/api/acp", get(acp::acp_ws))
        .route("/api/acp/sessions", get(acp::acp_sessions))
        .route("/api/acp/sessions/{session_id}", get(acp::acp_session))
        .route("/api/pty", get(ws::pty_ws))
        .route("/api/console", get(ws::console_ws))
        .route("/api/sessions/stats", get(sessions_stats))
        .route("/api/sessions/{session_id}/export", get(session_export))
        .route("/api/sessions/{session_id}/status", get(session_status))
        .route("/api/model/set", post(models_admin::model_set))
        .route("/api/pub", get(ws::pub_ws))
        .route("/api/events", get(ws::events_ws))
        .merge(ops::router())
        .merge(logs::router())
        .merge(insights::router())
        .merge(git::router())
        .merge(themes_admin::router())
        .merge(plugins_admin::router())
        .merge(cron_admin::router())
        .merge(profiles_fanout::router())
        .merge(custom_providers_admin::router())
        .merge(providers_admin::router())
        .merge(vault::router())
        .merge(mcp_admin::router())
        .merge(tools_admin::router())
        .merge(ui_preferences::router())
        .merge(shared_metrics::router())
        .merge(delegation_admin::router())
        .merge(desktop_plugins::router())
        .merge(files_admin::router())
        .merge(managed_files_admin::router())
        .merge(credentials_pool::router())
        .merge(hooks_admin::router())
        .merge(status_admin::router())
        .merge(pairing_admin::router())
        .merge(skills_hub_admin::router())
        .merge(profiles_extras::router())
        .merge(portal_admin::router())
        .merge(gateway_connections_admin::router())
        .merge(messaging_relay_admin::router())
        .merge(messaging_admin::router())
        .merge(uploads_admin::router())
        .merge(audio_admin::router())
        .merge(backend_migration_admin::router())
        .merge(transfer_admin::router())
        .merge(local_models_admin::router())
        .merge(update_admin::router())
        .merge(static_admin::router())
        .merge(webapp_access_admin::router())
        .merge(webapp_admin::router())
        .merge(gateway_control_admin::router())
        .merge(health_admin::router())
        .merge(import_admin::router())
        .merge(webapp_relay_admin::router())
        .with_state(state)
}

fn html_response(body: impl Into<String>) -> Response {
    let body = body.into();
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    response
}

async fn index_page(State(state): State<GatewayState>) -> Response {
    index_response(&state)
}

/// Embedded index HTML with the active user-theme critical-CSS bootstrap injected.
fn index_response(state: &GatewayState) -> Response {
    let bootstrap = themes_admin::active_theme_bootstrap_css(&state.profile_root);
    let html = if bootstrap.is_empty() {
        INDEX_HTML.to_owned()
    } else if let Some(index) = INDEX_HTML.find("</head>") {
        format!(
            "{}{}{}",
            &INDEX_HTML[..index],
            bootstrap,
            &INDEX_HTML[index..]
        )
    } else {
        INDEX_HTML.to_owned()
    };
    html_response(html)
}

/// Catch-all for unmatched dashboard paths: unknown `/api/*` routes answer a JSON 404 rather
/// than the HTML shell, missing static asset paths answer a JSON 404, and other GET/HEAD paths
/// get the embedded dashboard shell for client-side routing (upstream SPA fallback).
async fn fallback_route(State(state): State<GatewayState>, request: Request) -> Response {
    let path = request.uri().path();
    if path == "/api" || path.starts_with("/api/") {
        let trimmed = path.trim_start_matches('/');
        return json_error(
            StatusCode::NOT_FOUND,
            format!("No such API endpoint: /{trimmed}"),
        );
    }
    if static_admin::is_static_asset_path(path.trim_start_matches('/')) {
        return static_admin::not_found();
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    }
    index_response(&state)
}

async fn login_page() -> Response {
    html_response(LOGIN_HTML)
}

async fn favicon() -> Response {
    let mut response = (StatusCode::OK, FAVICON_SVG).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    response
}

async fn asset(Path(path): Path<String>) -> Response {
    let (content, content_type): (Option<&'static str>, &'static str) = match path.as_str() {
        "dashboard.css" => (Some(DASHBOARD_CSS), "text/css; charset=utf-8"),
        "dashboard.js" => (Some(DASHBOARD_JS), "application/javascript; charset=utf-8"),
        "login.js" => (Some(LOGIN_JS), "application/javascript; charset=utf-8"),
        "favicon.svg" => (Some(FAVICON_SVG), "image/svg+xml"),
        _ => (None, "text/plain"),
    };
    let Some(content) = content else {
        return json_error(StatusCode::NOT_FOUND, "Asset not found");
    };
    let mut response = (StatusCode::OK, content).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    response
}

// ---------------------------------------------------------------------------
// Auth routes
// ---------------------------------------------------------------------------

fn attach_cookie(response: &mut Response, headers: &HeaderMap, session_id: &str) {
    let cookie = if scheme_is_https(headers) {
        format!(
            "__Host-{SESSION_COOKIE}={session_id}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax; Secure",
            SESSION_TTL.as_secs()
        )
    } else {
        format!(
            "{SESSION_COOKIE}={session_id}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax",
            SESSION_TTL.as_secs()
        )
    };
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

fn clear_cookies(response: &mut Response) {
    for cookie in [
        format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"),
        format!("__Host-{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"),
        format!("__Secure-{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"),
    ] {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
}

#[derive(Deserialize, Default)]
struct PasswordLoginBody {
    provider: Option<String>,
    #[allow(dead_code)]
    username: Option<String>,
    password: Option<String>,
    token: Option<String>,
    next: Option<String>,
}

fn issue_login(
    state: &GatewayState,
    headers: &HeaderMap,
    body: &PasswordLoginBody,
    client_ip: &str,
) -> Response {
    if !cookie_write_allowed(headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "Login writes must come from this dashboard's own page.",
        );
    }
    let provider = body.provider.as_deref().unwrap_or("session-token").trim();
    let provider_label = if provider.is_empty() {
        "session-token"
    } else {
        provider
    };
    if state.dashboard.login_rate_limited(client_ip) {
        audit::log(
            &state.profile_root,
            "login_failure",
            &[
                ("provider", json!(provider_label)),
                ("reason", json!("rate_limited")),
                ("ip", json!(client_ip)),
            ],
        );
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many login attempts. Try again shortly.",
        );
    }
    if !matches!(provider, "" | "session-token" | "token" | "loopback") {
        audit::log(
            &state.profile_root,
            "login_failure",
            &[
                ("provider", json!(provider_label)),
                ("reason", json!("unknown_password_provider")),
                ("ip", json!(client_ip)),
            ],
        );
        return json_error(StatusCode::NOT_FOUND, "Unknown provider");
    }
    let candidate = body
        .token
        .as_deref()
        .or(body.password.as_deref())
        .unwrap_or_default()
        .trim();
    if candidate.is_empty() || !state.dashboard.token_matches(candidate) {
        audit::log(
            &state.profile_root,
            "login_failure",
            &[
                ("provider", json!(provider_label)),
                ("reason", json!("invalid_credentials")),
                ("ip", json!(client_ip)),
            ],
        );
        return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }
    let next = body
        .next
        .as_deref()
        .map(str::trim)
        .filter(|target| safe_next_target(target))
        .unwrap_or("/");
    let session_id = state.dashboard.mint_session();
    audit::log(
        &state.profile_root,
        "login_success",
        &[
            ("provider", json!(provider_label)),
            ("user_id", json!("local")),
            ("ip", json!(client_ip)),
        ],
    );
    let mut response = Json(json!({"ok": true, "next": next})).into_response();
    attach_cookie(&mut response, headers, &session_id);
    response
}

async fn auth_password_login(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = match serde_json::from_slice::<PasswordLoginBody>(&body) {
        Ok(body) => body,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    issue_login(&state, &headers, &body, &client.0)
}

async fn auth_login(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = match serde_json::from_slice::<PasswordLoginBody>(&body) {
        Ok(body) => body,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    issue_login(&state, &headers, &body, &client.0)
}

async fn auth_logout(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    headers: HeaderMap,
) -> Response {
    if has_session_cookie(&headers) && !cookie_write_allowed(&headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "Cookie-authenticated writes must come from this dashboard's own page.",
        );
    }
    let mut revoked = Vec::new();
    let mut revoked_sessions = Vec::new();
    for candidate in session_cookie_candidates(&headers) {
        if let Some(record) = state.dashboard.revoke_session(&candidate) {
            revoked_sessions.push(candidate);
            revoked.push(record);
        }
    }
    if let Some(bearer) = extract_bearer(&headers)
        && !state.dashboard.token_matches(&bearer)
        && let Some(record) = state.dashboard.revoke_session(&bearer)
    {
        revoked_sessions.push(bearer);
        revoked.push(record);
    }
    let mut closed_sockets = 0usize;
    for session_id in &revoked_sessions {
        closed_sockets += state.dashboard.revoke_session_connections(session_id);
    }
    state.dashboard.rotate_window_credential();
    let provider = revoked
        .first()
        .map(|record| record.provider)
        .unwrap_or("unknown");
    let user_id = revoked
        .first()
        .map(|record| record.identity.user_id.clone())
        .unwrap_or_default();
    audit::log(
        &state.profile_root,
        "logout",
        &[
            ("provider", json!(provider)),
            ("user_id", json!(user_id)),
            ("ip", json!(client.0)),
            ("sockets", json!(closed_sockets)),
        ],
    );
    if let Some(client) = state.dashboard.oidc() {
        for record in revoked {
            if let Some(refresh_token) = record.refresh_token.as_deref() {
                client.revoke_session(refresh_token).await;
            }
        }
    }
    let mut response = (StatusCode::FOUND, [(header::LOCATION, "/login")]).into_response();
    clear_cookies(&mut response);
    oidc::clear_pkce_cookie(&mut response);
    response
}

async fn auth_providers(State(state): State<GatewayState>) -> Json<Value> {
    let mut providers = vec![json!({
        "name": "session-token",
        "display_name": "Session token",
        "supports_password": true,
    })];
    if state.dashboard.oidc().is_some() {
        providers.push(json!({
            "name": oidc::OIDC_PROVIDER,
            "display_name": "Self-Hosted OIDC",
            "supports_password": false,
        }));
    }
    Json(json!({"providers": providers}))
}

async fn auth_me(Extension(principal): Extension<Principal>) -> Json<Value> {
    Json(json!({
        "user_id": principal.identity.user_id,
        "email": principal.identity.email,
        "display_name": principal.identity.display_name,
        "org_id": principal.identity.org_id,
        "provider": principal.provider,
        "expires_at": principal.identity.expires_at,
    }))
}

async fn ws_ticket(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body_object = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(object)) => object,
            Ok(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let field = |name: &str| -> Option<String> {
        query
            .get(name)
            .map(|value| value.trim().to_owned())
            .or_else(|| {
                body_object
                    .get(name)
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_owned())
            })
            .filter(|value| !value.is_empty())
    };
    let socket = match field("socket") {
        None => None,
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "gateway" | "ws" => Some("gateway".to_owned()),
            "pty" | "console" | "pub" | "events" | "acp" | "mcp-snapshots" | "snapshots" => {
                if raw.eq_ignore_ascii_case("snapshots") {
                    Some("mcp-snapshots".to_owned())
                } else {
                    Some(raw.to_ascii_lowercase())
                }
            }
            other => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown WebSocket socket: {other}"),
                );
            }
        },
    };
    let profile = match field("profile") {
        None => None,
        Some(raw) if raw.eq_ignore_ascii_case("current") => None,
        Some(raw) => match scope::resolve_requested_gated(&state, Some(&raw), false) {
            Ok(resolved) => Some(resolved.name),
            Err(error) => return json_error(error.status(), error.detail()),
        },
    };
    audit::log(
        &state.profile_root,
        "ws_ticket_minted",
        &[
            ("provider", json!(principal.provider)),
            ("user_id", json!(principal.identity.user_id)),
            ("ip", json!(client.0)),
            ("socket", json!(socket)),
            ("profile", json!(profile)),
        ],
    );
    Json(json!({
        "ticket": state.dashboard.mint_ticket_scoped(
            &principal,
            socket,
            profile,
            Duration::from_secs(TICKET_TTL_SECONDS),
        ),
        "ttl_seconds": TICKET_TTL_SECONDS,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Status / health / model metadata
// ---------------------------------------------------------------------------

async fn api_health(State(state): State<GatewayState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "version": VERSION,
        "displayVersion": VERSION,
        "commit": "unknown",
        "auth_required": state.dashboard.auth_required(),
    }))
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

async fn api_status(State(state): State<GatewayState>) -> Json<Value> {
    let root = state.profile_root.clone();
    let raw = read_config(&root).unwrap_or_default();
    let user = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let config_version =
        json_u64(document::get_path(&user, "_config_version").ok().flatten()).unwrap_or(0);
    let latest_config_version = json_u64(
        document::get_path(document::defaults(), "_config_version")
            .ok()
            .flatten(),
    )
    .unwrap_or(0);
    let active_sessions = list_sessions(
        &root,
        &SessionFilters {
            limit: 1000,
            show_all: true,
            include_archived: false,
            ..SessionFilters::default()
        },
    )
    .map(|rows| {
        let now = unix_now();
        rows.iter()
            .filter(|row| !row.archived && now - row.last_active < 300.0)
            .count()
    })
    .unwrap_or(0);
    let auth_required = state.dashboard.auth_required();
    let oidc_enabled = state.dashboard.oidc().is_some();
    let auth_providers = if oidc_enabled {
        json!(["session-token", "self-hosted"])
    } else {
        json!(["session-token"])
    };
    let auth_flows = if auth_required {
        if oidc_enabled {
            json!(["cookie", "oidc"])
        } else {
            json!(["cookie"])
        }
    } else {
        json!([])
    };
    let profile = state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    let memory_probe =
        hermes_runtime::monitoring::collect_memory_status(Some(&root), chrono::Utc::now())
            .to_json();
    let mut body = json!({
        "version": VERSION,
        "release_date": "unknown",
        "import_keep_host": 1,
        "config_version": config_version,
        "latest_config_version": latest_config_version,
        "can_update_hermes": false,
        "gateway_running": true,
        "gateway_state": "running",
        "gateway_platforms": {},
        "gateway_exit_reason": null,
        "gateway_updated_at": chrono::Local::now().to_rfc3339(),
        "gateway_heartbeat_stale_s": null,
        "gateway_shared_with": null,
        "active_agents": 0,
        "gateway_busy": false,
        "gateway_drainable": false,
        "restart_drain_timeout": 30,
        "active_sessions": active_sessions,
        "auth_required": auth_required,
        "auth_providers": auth_providers,
        "auth_flows": auth_flows,
        "peer_access": state.dashboard.peer_access_contract(),
        "nous_session_valid": "unknown",
        "shared_profile_warning": false,
        "components": {
            "gateway": {"status": "ok"},
            "sessions": {"status": "ok"},
            "dashboard": {"status": "ok"},
        },
        "overall": "ok",
        "profiles": [profile.clone()],
        "parked_profiles": [],
        "isolated_profile": null,
        "gateway_mode": "standalone",
        "multiplex_standalone_reason": null,
        "profile": profile,
        "memory": memory_probe,
    });
    if !auth_required && let Some(object) = body.as_object_mut() {
        object.insert("hermes_home".to_owned(), json!(root.display().to_string()));
        object.insert(
            "config_path".to_owned(),
            json!(root.join("config.yaml").display().to_string()),
        );
        object.insert(
            "env_path".to_owned(),
            json!(root.join(".env").display().to_string()),
        );
        object.insert(
            "gateway_pid".to_owned(),
            json!(
                hermes_config::gateway_pid::read(&root)
                    .map(|record| record.pid)
                    .unwrap_or_else(std::process::id)
            ),
        );
        object.insert("gateway_health_url".to_owned(), json!(""));
        object.insert("gateways".to_owned(), json!([]));
    }
    Json(body)
}

async fn config_defaults() -> Json<Value> {
    Json(document::defaults().clone())
}

async fn config_schema(State(state): State<GatewayState>) -> Json<Value> {
    let root = state.profile_root.clone();
    let memory_options =
        tokio::task::spawn_blocking(move || memory::memory_provider_schema_options(&root))
            .await
            .unwrap_or_else(|_| vec![String::new()]);
    let mut fields = Map::new();
    for key in hermes_config::schema::KEYS {
        let default = document::get_path(document::defaults(), key)
            .ok()
            .flatten()
            .cloned()
            .unwrap_or(Value::Null);
        let mut field = json!({
            "key": key,
            "default": default,
            "type": default_type_name(&default),
        });
        if *key == "memory.provider" {
            field["type"] = json!("select");
            field["description"] = json!("Memory provider plugin");
            field["options"] = json!(memory_options);
        }
        fields.insert((*key).to_owned(), field);
    }
    Json(json!({
        "fields": fields,
        "category_order": [
            "general", "agent", "terminal", "display", "delegation", "memory",
            "compression", "security", "browser", "voice", "tts", "stt", "logging",
            "discord", "auxiliary", "dashboard", "providers", "model",
        ],
    }))
}

fn default_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
    }
}

fn is_secret_config_key(key: &str) -> bool {
    let leaf = key
        .rsplit('.')
        .next()
        .unwrap_or(key)
        .to_ascii_lowercase()
        .replace('-', "_");
    const EXACT: [&str; 17] = [
        "api_key",
        "apikey",
        "key",
        "token",
        "access_token",
        "refresh_token",
        "id_token",
        "secret",
        "client_secret",
        "password",
        "passwd",
        "authorization",
        "private_key",
        "bearer",
        "jwt",
        "auth_token",
        "session_token",
    ];
    EXACT.contains(&leaf.as_str())
        || [
            "_api_key",
            "_token",
            "_secret",
            "_password",
            "_key",
            "_access_key",
            "_credential",
            "_credentials",
        ]
        .iter()
        .any(|suffix| leaf.ends_with(suffix))
}

fn is_env_placeholder(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        let trimmed = text.trim();
        trimmed.starts_with("${")
            && trimmed.ends_with('}')
            && !trimmed[2..trimmed.len() - 1].contains('}')
    })
}

/// Display-only credential previews (current sentinel, `***`, or the legacy `xxxx...xxxx`
/// mask shape) can never be written back as real credentials.
fn is_redacted_credential_preview(value: &str) -> bool {
    let text = value.trim();
    if text == "***" || text.starts_with("«redacted") {
        return true;
    }
    let chars: Vec<char> = text.chars().collect();
    chars.len() == 11 && chars[4] == '.' && chars[5] == '.' && chars[6] == '.'
}

fn redact_config_value(value: &mut Value, key: Option<&str>) {
    if let Some(key) = key
        && is_secret_config_key(key)
        && matches!(value, Value::String(_) | Value::Number(_))
        && !is_env_placeholder(value)
    {
        *value = Value::String("***".to_owned());
        return;
    }
    match value {
        Value::Object(map) => {
            for (child_key, child) in map.iter_mut() {
                redact_config_value(child, Some(child_key));
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_config_value(item, key);
            }
        }
        Value::String(text) => {
            let redacted = hermes_tools::redact::redact_sensitive_text(text, true);
            if redacted != *text {
                *text = redacted;
            }
        }
        _ => {}
    }
}

async fn get_config(State(state): State<GatewayState>, uri: Uri) -> Response {
    let include_defaults = query_bool(uri.query(), "include_defaults", true);
    let raw = match read_config(&state.profile_root) {
        Ok(raw) => raw,
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            );
        }
    };
    let mut config = if include_defaults {
        match document::merged_config(&raw) {
            Ok(value) => value,
            Err(_) => match document::parse_document(&raw) {
                Ok(value) => value,
                Err(error) => {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to parse config: {error:#}"),
                    );
                }
            },
        }
    } else {
        match document::parse_document(&raw) {
            Ok(value) => value,
            Err(error) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to parse config: {error:#}"),
                );
            }
        }
    };
    if let Some(model) = config.get("model") {
        if let Some(model_object) = model.as_object() {
            let name = model_object
                .get("default")
                .or_else(|| model_object.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let context_length = model_object
                .get("context_length")
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .unwrap_or(0);
            config["model"] = Value::String(name);
            config["model_context_length"] = json!(context_length);
        } else if let Some(object) = config.as_object_mut() {
            object.insert("model_context_length".to_owned(), json!(0));
        }
    }
    if let Some(object) = config.as_object_mut() {
        object.retain(|key, _| !key.starts_with('_'));
    }
    redact_config_value(&mut config, None);
    Json(config).into_response()
}

fn query_bool(query: Option<&str>, key: &str, default: bool) -> bool {
    let Some(query) = query else {
        return default;
    };
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            if pair == key {
                return true;
            }
            continue;
        };
        if name == key {
            let value = value.to_ascii_lowercase();
            return matches!(value.as_str(), "1" | "true" | "yes" | "on");
        }
    }
    default
}

fn query_value(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name == key {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn model_options_payload(
    state: &GatewayState,
    include_unconfigured: bool,
    explicit_only: bool,
) -> Value {
    models_admin::model_options_payload(state, include_unconfigured, explicit_only)
}

// ---------------------------------------------------------------------------
// Tools / skills
// ---------------------------------------------------------------------------

fn toolset_label(name: &str) -> &'static str {
    match name {
        "todo" => "Task list",
        "clarify" => "Clarifying questions",
        "file" => "Workspace file reads, writes and patches",
        "terminal" => "Local terminal and background processes",
        "memory" => "Persistent memory",
        "web" => "Web search and extraction",
        "search" => "Web search only (no content extraction/scraping)",
        "skills" => "Skills list, view and manage",
        "session_search" => "Past conversation search",
        "cronjob" => "Cron job management",
        "delegation" => "Task delegation (subagents)",
        "x_search" => "X (Twitter) Search via xAI",
        "desktop_ui" => "Desktop GUI affordances",
        "project" => "Desktop Projects (named workspaces)",
        "catalog" => "Catalog plugin and skill installs",
        "connections" => "Hosted connectors and local MCP servers",
        "onboarding" => "First-run onboarding cards",
        _ => "",
    }
}

fn toolset_description(name: &str) -> &'static str {
    toolset_label(name)
}

fn toolset_enabled(raw: &str, name: &str) -> bool {
    if !hermes_config::toolsets::toolset_allowed_for_platform(name, "api_server")
        || hermes_tools::toolset_scope::DisabledToolsets::load(raw).is_disabled(name)
    {
        return false;
    }
    let selected = hermes_config::toolsets::platform_toolsets(raw, "api_server")
        .ok()
        .flatten();
    match selected {
        Some(names) => names.iter().any(|candidate| {
            candidate == name
                || matches!(
                    candidate.as_str(),
                    "hermes" | "hermes-cli" | "hermes-api-server"
                )
        }),
        None => matches!(
            name,
            "todo" | "clarify" | "memory" | "skills" | "cronjob" | "delegation"
        ),
    }
}

pub(super) fn toolset_rows(state: &GatewayState) -> Vec<Value> {
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let mut rows = Vec::new();
    for toolset in TOOLSETS {
        let name = toolset.name();
        let tools: Vec<String> = registry::ALL
            .iter()
            .filter(|entry| entry.offers(*toolset))
            .map(|entry| entry.name.to_owned())
            .collect();
        let enabled = toolset_enabled(&raw, name);
        rows.push(json!({
            "name": name,
            "label": toolset_label(name),
            "description": toolset_description(name),
            "platform": "api_server",
            "platform_label": "API Server",
            "enabled": enabled,
            "available": enabled,
            "configured": true,
            "tools": tools,
        }));
    }
    rows
}

async fn tools_toolsets(State(state): State<GatewayState>) -> Json<Value> {
    Json(Value::Array(toolset_rows(&state)))
}

async fn terminal_backends(State(state): State<GatewayState>) -> Json<Value> {
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let active = config
        .get("terminal")
        .and_then(|terminal| terminal.get("backend"))
        .and_then(Value::as_str)
        .unwrap_or("local")
        .trim()
        .to_ascii_lowercase();
    let active = if matches!(
        active.as_str(),
        "local" | "docker" | "ssh" | "modal" | "daytona"
    ) {
        active
    } else {
        "local".to_owned()
    };
    let rows = [
        (
            "local",
            "Local",
            "Run commands on this machine",
            "ready",
            "",
        ),
        (
            "docker",
            "Docker",
            "Run commands in a container",
            "needs_setup",
            "Docker probe not ported",
        ),
        (
            "ssh",
            "SSH",
            "Run commands on a remote host",
            "needs_setup",
            "Configure terminal.ssh_host and terminal.ssh_user",
        ),
        (
            "modal",
            "Modal",
            "Run commands on Modal",
            "needs_setup",
            "Set MODAL_TOKEN_ID and MODAL_TOKEN_SECRET",
        ),
        (
            "daytona",
            "Daytona",
            "Run commands on Daytona",
            "needs_setup",
            "Set DAYTONA_API_KEY",
        ),
    ]
    .iter()
    .map(|(name, label, description, status, detail)| {
        json!({
            "name": name,
            "label": label,
            "description": description,
            "active": *name == active,
            "status": if *name == "local" { "ready" } else { *status },
            "detail": detail,
        })
    })
    .collect::<Vec<_>>();
    Json(json!({"active": active, "backends": rows}))
}

async fn skills_index(State(state): State<GatewayState>) -> Response {
    match hermes_tools::skills_list::catalog_for_dashboard(&state.profile_root) {
        Ok(rows) => Json(Value::Array(rows)).into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to list skills: {error:#}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn parse_nonnegative_i64(raw: Option<&str>, default: i64, max: i64) -> Result<i64, ()> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let value: i64 = raw.trim().parse().map_err(|_| ())?;
    if value < 0 {
        return Err(());
    }
    Ok(value.min(max))
}

fn parse_bool_text(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn resolve_profile(root: &std::path::Path, target: &str) -> Result<String, Response> {
    match lookup_session_target(root, target) {
        Ok(SessionTargetLookup::Resolved(id)) => Ok(id),
        Ok(SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix) => {
            Err(json_error(StatusCode::NOT_FOUND, "Session not found"))
        }
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read session store",
        )),
    }
}

async fn sessions_stats(State(state): State<GatewayState>) -> Response {
    match session_stats(&state.profile_root) {
        Ok(stats) => {
            let by_source: Map<String, Value> = stats
                .sources
                .into_iter()
                .map(|(source, count)| (source, json!(count)))
                .collect();
            Json(json!({
                "total": stats.sessions,
                "active_store": stats.sessions,
                "archived": 0,
                "messages": stats.messages,
                "by_source": by_source,
                "database_bytes": stats.database_bytes,
            }))
            .into_response()
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read session stats",
        ),
    }
}

#[cfg(test)]
mod admin_tests;
#[cfg(test)]
mod profile_depth_tests;

#[cfg(test)]
mod admin_routers_tests;

#[cfg(test)]
mod chat_runtime_tests;

#[cfg(test)]
mod mcp_tests;

#[cfg(test)]
mod memory_tests;

#[cfg(test)]
mod models_admin_tests;

#[cfg(test)]
mod ops_tests;

#[cfg(test)]
mod auth_depth_tests;
#[cfg(test)]
mod peer_tests;
#[cfg(test)]
mod routes_tests;
#[cfg(test)]
mod runtime_depth2_tests;
#[cfg(test)]
mod session_onboarding_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod slice2_tests;
#[cfg(test)]
mod slice3_tests;
#[cfg(test)]
mod slice4_tests;

#[cfg(test)]
mod slice5_tests;

#[cfg(test)]
mod slice6_tests;
#[cfg(test)]
mod slice7_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vault_tests;
