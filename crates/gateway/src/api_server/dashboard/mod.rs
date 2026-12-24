//! Embedded web dashboard surface: authentication gate (session cookie + deployment token),
//! dashboard JSON endpoints, a self-contained static UI, SSE session chat, OAuth/OIDC
//! login, and ticket-authenticated WebSocket chat / PTY / console endpoints.
//!
//! This is a bounded port of upstream `hermes_cli/dashboard_auth/*`,
//! `hermes_cli/web_routers/{status,sessions,models,config_env,tools,skills,dashboard_ui}.py`,
//! and the gateway session routes in `gateway/platforms/api_server.py`. Remaining gaps are
//! recorded in `crates/gateway/DASHBOARD_PARITY.md`.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::stream;
use hermes_config::document;
use hermes_config::model::ModelConfig;
use hermes_config::profile_config::read_config;
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_providers::catalog;
use hermes_runtime::{TurnError, TurnInput, TurnLimits, run_turn};
use hermes_sqlite::{
    SessionFilters, SessionTargetLookup, get_session_api, list_sessions, lookup_session_target,
    session_export_messages, session_export_metadata, session_messages_api, session_stats,
};
use hermes_tools::registry::{self, TOOLSETS};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::approval::RunGuard;
use super::messages::{ChatRequestError, ChatTurn, parse_chat_messages};
use super::{
    API_SERVER_PLATFORM, GatewayState, GatewayStreamTask, RequestedSession, StreamSetup,
    TURN_TIMEOUT, chat_usage_payload, gateway_turn_error, merge_usage, runs, validate_session_id,
};

mod audit;
mod config_admin;
mod console;
mod env;
mod memory;
mod oidc;
mod profiles_admin;
mod pty;
mod scope;
mod skills_admin;
mod tools_admin;
mod workspaces;
mod ws;

static STATE_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Serialize read-modify-write mutations of profile state in this process.
pub(super) fn state_write_lock() -> std::sync::MutexGuard<'static, ()> {
    STATE_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const VERSION: &str = match option_env!("HERMES_VERSION") {
    Some(version) => version,
    None => "unknown",
};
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
const KEEPALIVE: Duration = Duration::from_secs(10);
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

pub(super) struct DashboardState {
    token: Arc<str>,
    explicit_token: bool,
    sessions: Mutex<HashMap<String, SessionRecord>>,
    tickets: Mutex<HashMap<String, TicketRecord>>,
    bound_host: Mutex<Option<String>>,
    auth_required: AtomicBool,
    oidc: Option<Arc<oidc::OidcClient>>,
    ws_slots: Arc<tokio::sync::Semaphore>,
    pty_slots: Arc<tokio::sync::Semaphore>,
    console_slots: Arc<tokio::sync::Semaphore>,
    login_attempts: Mutex<HashMap<String, VecDeque<Instant>>>,
    reveal_attempts: Mutex<VecDeque<Instant>>,
    event_channels: Mutex<HashMap<String, tokio::sync::broadcast::Sender<String>>>,
    pty_markers: pty::MarkerMap,
    pty_registry: pty::PtyRegistry,
    terminal_runner: Arc<dyn pty::TerminalRunner>,
    internal_credential: Mutex<Option<String>>,
    ws_connections: Mutex<HashMap<u64, WsConnectionRecord>>,
    next_ws_connection: AtomicU64,
}

impl DashboardState {
    pub(super) fn from_environment() -> Result<Self> {
        let oidc = oidc::OidcConfig::from_environment()
            .context("read dashboard OIDC configuration")?
            .map(|config| Arc::new(oidc::OidcClient::new(config)));
        Self::from_oidc(oidc)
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
        Self {
            token: Arc::from(token),
            explicit_token,
            sessions: Mutex::default(),
            tickets: Mutex::default(),
            bound_host: Mutex::default(),
            auth_required: AtomicBool::new(false),
            oidc,
            ws_slots: Arc::new(tokio::sync::Semaphore::new(MAX_WS_CONNECTIONS)),
            pty_slots: Arc::new(tokio::sync::Semaphore::new(MAX_TERMINAL_CONNECTIONS)),
            console_slots: Arc::new(tokio::sync::Semaphore::new(MAX_TERMINAL_CONNECTIONS)),
            login_attempts: Mutex::default(),
            reveal_attempts: Mutex::default(),
            event_channels: Mutex::default(),
            pty_markers: Arc::new(Mutex::default()),
            pty_registry,
            terminal_runner,
            internal_credential: Mutex::default(),
            ws_connections: Mutex::default(),
            next_ws_connection: AtomicU64::new(1),
        }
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

    fn login_rate_limited(&self, ip: &str) -> bool {
        let now = Instant::now();
        let cutoff = now.checked_sub(PW_RATE_WINDOW).unwrap_or(now);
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
            && !buckets.contains_key(ip)
            && let Some(oldest) = buckets
                .iter()
                .min_by_key(|(_, bucket)| bucket.front().copied())
                .map(|(key, _)| key.clone())
        {
            buckets.remove(&oldest);
        }
        let bucket = buckets.entry(ip.to_owned()).or_default();
        if bucket.len() >= PW_RATE_MAX_ATTEMPTS {
            return true;
        }
        bucket.push_back(now);
        false
    }

    pub(super) fn broadcast_event(
        &self,
        channel: &str,
        payload: String,
    ) -> Result<usize, &'static str> {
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
                | "/auth/password-login"
                | "/auth/logout"
                | "/api/auth/providers"
        )
        || path.starts_with("/assets/")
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
    if ws::is_ws_path(&path) {
        return security_headers(next.run(request).await, &path);
    }
    if is_public_path(&path) {
        return security_headers(next.run(request).await, &path);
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
                    RefreshOutcome::Rejected | RefreshOutcome::NotAttempted => {}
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

/// Apply the dashboard host/auth/CSRF gate without a `Next` service. Returns a ready
/// error response when the request must be rejected.
fn gate_check(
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

fn openai_gateway_error(status: StatusCode, message: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": "invalid_request_error", "code": code}, "detail": message})),
    )
        .into_response()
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
    let response = sessions_index(State(state), uri.clone()).await;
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
    if let Err(response) = gate_check(&state, &Method::GET, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let response = session_detail(State(state), Path(session_id)).await;
    finish_dashboard_response(response, uri.path())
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
    if let Err(response) = gate_check(&state, &Method::GET, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let response = session_messages(State(state), Path(session_id), uri.clone()).await;
    finish_dashboard_response(response, uri.path())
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
    let response = session_chat(State(state), Path(session_id), body).await;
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
    let response = model_options(State(state), uri).await.into_response();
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
    let response = session_chat_stream(State(state), Path(session_id), body).await;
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
    if let Err(response) = gate_check(&state, &Method::PATCH, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return finish_dashboard_response(response, uri.path()),
    };
    let auth = internal_auth_headers(&state);
    let response = super::sessions::patch(State(state), Path(resolved), auth, body).await;
    finish_dashboard_response(response, uri.path())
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
    if let Err(response) = gate_check(&state, &Method::DELETE, uri.path(), uri.query(), &headers) {
        return finish_dashboard_response(response, uri.path());
    }
    let resolved = match dashboard_target(&state, &session_id).await {
        Ok(id) => id,
        Err(response) => return finish_dashboard_response(response, uri.path()),
    };
    let auth = internal_auth_headers(&state);
    let response = super::sessions::delete(State(state), Path(resolved), auth).await;
    finish_dashboard_response(response, uri.path())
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

async fn model_set(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("main")
        .trim()
        .to_ascii_lowercase();
    if scope != "main" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Only the main model scope is supported",
        );
    }
    if body
        .get("api_key")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "api_key updates are not supported; set credentials in the profile .env",
        );
    }
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if model.is_empty() || model.chars().count() > 256 {
        return json_error(StatusCode::BAD_REQUEST, "model is required");
    }
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let root = state.profile_root.clone();
    let model_for_write = model.clone();
    let provider_for_write = provider.clone();
    let base_url_for_write = base_url.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| format!("{error:#}"))?;
        let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let mut updated = if parsed.get("model").is_some_and(Value::is_string) {
            let existing = parsed
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let value = json!({"default": existing});
            document::set_text(&raw, "model", &value, true).map_err(|error| format!("{error:#}"))?
        } else {
            raw.clone()
        };
        updated = document::set_text(
            &updated,
            "model.default",
            &Value::String(model_for_write),
            false,
        )
        .map_err(|error| format!("{error:#}"))?;
        if provider_for_write.is_empty() {
            if let Some(next) = document::unset_text(&updated, "model.provider")
                .map_err(|error| format!("{error:#}"))?
            {
                updated = next;
            }
        } else {
            updated = document::set_text(
                &updated,
                "model.provider",
                &Value::String(provider_for_write),
                false,
            )
            .map_err(|error| format!("{error:#}"))?;
        }
        if base_url_for_write.is_empty() {
            if let Some(next) = document::unset_text(&updated, "model.base_url")
                .map_err(|error| format!("{error:#}"))?
            {
                updated = next;
            }
        } else {
            updated = document::set_text(
                &updated,
                "model.base_url",
                &Value::String(base_url_for_write),
                false,
            )
            .map_err(|error| format!("{error:#}"))?;
        }
        write_profile_config(&root, &updated)
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({
            "ok": true,
            "scope": "main",
            "provider": provider,
            "model": model,
            "base_url": base_url,
        }))
        .into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save model assignment: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save model assignment",
        ),
    }
}

// ---------------------------------------------------------------------------
// Embedded static UI
// ---------------------------------------------------------------------------

pub(super) fn router(state: GatewayState) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/login", get(login_page))
        .route("/assets/{*path}", get(asset))
        .route("/favicon.ico", get(favicon))
        .route("/favicon.svg", get(favicon))
        .route("/api/health", get(api_health))
        .route("/api/status", get(api_status))
        .route("/api/config", get(get_config).put(config_admin::put_config))
        .route("/api/config/defaults", get(config_defaults))
        .route("/api/config/schema", get(config_schema))
        .route(
            "/api/env",
            get(env::get_env).put(env::put_env).delete(env::delete_env),
        )
        .route("/api/env/reveal", post(env::reveal_env))
        .route("/api/model/info", get(model_info))
        .route("/api/model/recommended-default", get(recommended_default))
        .route("/api/providers", get(model_options))
        .route("/api/models", get(model_options))
        .route("/api/dashboard/themes", get(dashboard_themes))
        .route("/api/dashboard/plugins", get(dashboard_plugins))
        .route("/api/tools/toolsets", get(tools_toolsets))
        .route(
            "/api/tools/toolsets/{name}",
            put(tools_admin::toggle_toolset),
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
        .route(
            "/api/profiles/{name}",
            axum::routing::delete(profiles_admin::delete_profile),
        )
        .route("/api/memory", get(memory::status))
        .route("/api/memory/provider", put(memory::select_provider))
        .route("/api/memory/reset", post(memory::reset_memory))
        .route(
            "/api/memory/providers/{name}/config",
            get(memory::get_provider_config).put(memory::put_provider_config),
        )
        .route("/api/chat/workspaces", get(workspaces::get_chat_workspaces))
        .route("/api/auth/providers", get(auth_providers))
        .route("/api/auth/me", get(auth_me))
        .route("/api/auth/ws-ticket", post(ws_ticket))
        .route("/auth/login", get(oidc::auth_login_start).post(auth_login))
        .route("/auth/callback", get(oidc::auth_callback))
        .route("/auth/password-login", post(auth_password_login))
        .route("/auth/logout", post(auth_logout))
        .route("/api/ws", get(ws::gateway_ws))
        .route("/api/pty", get(ws::pty_ws))
        .route("/api/console", get(ws::console_ws))
        .route("/api/sessions/stats", get(sessions_stats))
        .route("/api/sessions/{session_id}/export", get(session_export))
        .route("/api/sessions/{session_id}/status", get(session_status))
        .route("/api/model/set", post(model_set))
        .route("/api/pub", get(ws::pub_ws))
        .route("/api/events", get(ws::events_ws))
        .with_state(state)
}

fn html_response(body: &'static str) -> Response {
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

async fn index_page() -> Response {
    html_response(INDEX_HTML)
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
    let mut closed_sockets = 0usize;
    for session_id in &revoked_sessions {
        closed_sockets += state.dashboard.revoke_session_connections(session_id);
    }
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
            "pty" | "console" | "pub" | "events" => Some(raw.to_ascii_lowercase()),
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
        Some(raw) => match scope::resolve_requested(&state, Some(&raw), false) {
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
        "peer_access": 0,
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

async fn config_schema() -> Json<Value> {
    let mut fields = Map::new();
    for key in hermes_config::schema::KEYS {
        let default = document::get_path(document::defaults(), key)
            .ok()
            .flatten()
            .cloned()
            .unwrap_or(Value::Null);
        fields.insert(
            (*key).to_owned(),
            json!({
                "key": key,
                "default": default,
                "type": default_type_name(&default),
            }),
        );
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

fn model_section_from_config(raw: &str) -> (String, String, String, u64) {
    let Ok(config) = document::merged_config(raw) else {
        return (String::new(), String::new(), String::new(), 0);
    };
    model_fields(&config)
}

fn model_fields(config: &Value) -> (String, String, String, u64) {
    let model = config.get("model");
    match model {
        Some(Value::String(name)) => (name.clone(), String::new(), String::new(), 0),
        Some(Value::Object(object)) => {
            let name = object
                .get("default")
                .or_else(|| object.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let provider = object
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let base_url = object
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let context_length = object
                .get("context_length")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (name, provider, base_url, context_length)
        }
        _ => (String::new(), String::new(), String::new(), 0),
    }
}

async fn model_info(State(state): State<GatewayState>) -> Json<Value> {
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let (model, provider, _base_url, context_length) = model_section_from_config(&raw);
    let config_context_length = context_length;
    Json(json!({
        "model": model,
        "provider": provider,
        "auto_context_length": 0,
        "config_context_length": config_context_length,
        "effective_context_length": config_context_length,
        "capabilities": {},
    }))
}

fn credential_present(name: &str) -> bool {
    hermes_config::credentials::get(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

async fn model_options(State(state): State<GatewayState>, uri: Uri) -> Json<Value> {
    let query = uri.query();
    let include_unconfigured = query_bool(query, "include_unconfigured", false);
    let explicit_only = query_bool(query, "explicit_only", false);
    Json(model_options_payload(
        &state,
        include_unconfigured,
        explicit_only,
    ))
}

pub(super) fn model_options_payload(
    state: &GatewayState,
    include_unconfigured: bool,
    explicit_only: bool,
) -> Value {
    let profile_env = hermes_config::credentials::ProfileEnv::load(&state.profile_root);
    let credential_is_set = |name: &str| {
        profile_env
            .resolve(name, |variable| std::env::var(variable).ok())
            .is_some_and(|value| !value.trim().is_empty())
            || credential_present(name)
    };
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = document::merged_config_for_profile(&state.profile_root, &raw)
        .unwrap_or_else(|_| json!({}));
    let (current_model, current_provider, current_base_url, _) = model_fields(&config);
    let model_config =
        ModelConfig::parse_for_profile(&state.profile_root, &raw).unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    let effective_provider = if !current_provider.is_empty() {
        current_provider.clone()
    } else if !current_base_url.is_empty() {
        hermes_providers::registry::infer_provider_from_url(&current_base_url)
            .map(|profile| profile.name.to_owned())
            .unwrap_or_else(|| "custom".to_owned())
    } else {
        String::new()
    };
    let current_slug = catalog::normalize_provider(&effective_provider);
    for entry in catalog::canonical_providers() {
        let profile = hermes_providers::registry::profile(entry.slug);
        let env_vars: Vec<&str> = match profile {
            Some(profile) => {
                let mut vars = vec![profile.key_env];
                vars.extend(hermes_providers::registry::credential_envs(profile));
                vars
            }
            None => Vec::new(),
        };
        let authenticated = env_vars.iter().any(|name| credential_is_set(name))
            || profile
                .is_some_and(|profile| !hermes_providers::registry::requires_credential(profile));
        let is_current = !current_slug.is_empty() && current_slug == entry.slug;
        if explicit_only || (!include_unconfigured && !authenticated && !is_current) {
            continue;
        }
        let models: Vec<String> = catalog::static_catalog(entry.slug)
            .iter()
            .map(|model| (*model).to_owned())
            .collect();
        let default_model = catalog::default_model_for_provider(entry.slug);
        rows.push(json!({
            "slug": entry.slug,
            "name": entry.label,
            "label": entry.label,
            "description": entry.description,
            "provider": entry.slug,
            "models": models,
            "default_model": default_model,
            "authenticated": authenticated,
            "is_current": is_current,
            "is_user_defined": false,
            "key_env": env_vars.first().copied().unwrap_or(""),
            "env_vars": env_vars,
        }));
    }
    // Configured custom provider entries (`providers:` / `custom_providers:`).
    for entry in &model_config.custom_providers.entries {
        let inline_key = entry
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty());
        let key_env = entry.key_env.as_deref().unwrap_or("");
        let authenticated = inline_key || (!key_env.is_empty() && credential_is_set(key_env));
        let is_current = current_provider.eq_ignore_ascii_case(&entry.name)
            || entry
                .provider_key
                .as_deref()
                .is_some_and(|key| current_provider.eq_ignore_ascii_case(key))
            || (!current_base_url.is_empty() && current_base_url == entry.base_url);
        if explicit_only || (!include_unconfigured && !authenticated && !is_current) {
            continue;
        }
        let slug = entry
            .provider_key
            .clone()
            .unwrap_or_else(|| entry.name.clone());
        let model = entry.model.clone().unwrap_or_default();
        let mut models = Vec::new();
        if !model.is_empty() {
            models.push(model.clone());
        }
        models.extend(entry.models.keys().cloned());
        rows.push(json!({
            "slug": slug,
            "name": entry.name,
            "label": entry.name,
            "description": entry.base_url,
            "provider": slug,
            "models": models,
            "default_model": model,
            "authenticated": authenticated,
            "is_current": is_current,
            "is_user_defined": true,
            "key_env": key_env,
            "env_vars": if key_env.is_empty() { json!([]) } else { json!([key_env]) },
        }));
    }
    // Preserve the saved current route even when its credential is unset.
    if !current_model.is_empty()
        && !effective_provider.is_empty()
        && !rows.iter().any(|row| row["slug"] == effective_provider)
    {
        rows.push(json!({
            "slug": effective_provider,
            "name": catalog::provider_label(&effective_provider),
            "label": catalog::provider_label(&effective_provider),
            "description": "",
            "provider": effective_provider,
            "models": [current_model],
            "default_model": current_model,
            "authenticated": false,
            "is_current": true,
            "is_user_defined": current_base_url.contains("127.0.0.1") || current_base_url.contains("localhost"),
            "key_env": "",
            "env_vars": [],
        }));
    }
    json!({
        "providers": rows,
        "model": current_model,
        "provider": current_provider,
    })
}

async fn recommended_default(State(state): State<GatewayState>, uri: Uri) -> Json<Value> {
    let provider = query_value(uri.query(), "provider")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let (current_model, _, _, _) = model_fields(&config);
    let slug = if provider.is_empty() {
        catalog::normalize_provider(&model_fields(&config).1)
    } else {
        catalog::normalize_provider(&provider)
    };
    let models: Vec<String> = catalog::static_catalog(&slug)
        .iter()
        .map(|model| (*model).to_owned())
        .collect();
    let model = if !models.is_empty() {
        catalog::pick_silent_default_model(&models, &slug)
    } else if slug == catalog::normalize_provider(&model_fields(&config).1) {
        current_model
    } else {
        String::new()
    };
    Json(json!({
        "provider": slug,
        "model": model,
        "free_tier": null,
    }))
}

const BUILTIN_THEMES: [(&str, &str, &str); 8] = [
    (
        "default",
        "Hermes Teal",
        "Classic dark teal — the canonical Hermes look",
    ),
    (
        "default-large",
        "Hermes Teal (Large)",
        "Hermes Teal with bigger fonts and roomier spacing",
    ),
    (
        "nous-blue",
        "Nous Blue",
        "Light mode — vivid Nous-blue accents on cream canvas",
    ),
    ("midnight", "Midnight", "Deep blue-violet with cool accents"),
    ("ember", "Ember", "Warm crimson and bronze — forge vibes"),
    ("mono", "Mono", "Clean grayscale — minimal and focused"),
    (
        "cyberpunk",
        "Cyberpunk",
        "Neon green on black — matrix terminal",
    ),
    (
        "rose",
        "Rosé",
        "Soft pink and warm ivory — easy on the eyes",
    ),
];

async fn dashboard_themes(State(state): State<GatewayState>) -> Json<Value> {
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let active = config
        .get("dashboard")
        .and_then(|dashboard| dashboard.get("theme"))
        .and_then(Value::as_str)
        .filter(|theme| !theme.trim().is_empty())
        .unwrap_or("default");
    let themes: Vec<Value> = BUILTIN_THEMES
        .iter()
        .map(|(name, label, description)| {
            json!({"name": name, "label": label, "description": description})
        })
        .collect();
    Json(json!({"themes": themes, "active": active}))
}

async fn dashboard_plugins() -> Json<Value> {
    Json(json!([]))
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
            .filter(|entry| entry.toolset == Some(*toolset))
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

fn session_meta_row(
    id: &str,
    entry: Option<&hermes_sqlite::SessionListingEntry>,
    meta: Option<&hermes_sqlite::SessionExportMetadata>,
    profile: &str,
    now: f64,
) -> Value {
    let last_active = meta
        .and_then(|meta| meta.last_active)
        .or_else(|| entry.map(|entry| entry.last_active))
        .unwrap_or(0.0);
    let started_at = meta.and_then(|meta| meta.started_at);
    let ended_at = meta.and_then(|meta| meta.ended_at);
    let message_count = meta
        .map(|meta| meta.message_count)
        .filter(|count| *count > 0)
        .or_else(|| entry.map(|entry| entry.message_count))
        .unwrap_or(0);
    let title = entry
        .and_then(|entry| entry.title.clone())
        .or_else(|| meta.and_then(|meta| meta.title.clone()));
    let source = entry
        .and_then(|entry| entry.source.clone())
        .or_else(|| meta.and_then(|meta| meta.source.clone()));
    json!({
        "id": id,
        "session_id": id,
        "source": source,
        "model": meta.and_then(|meta| meta.model.clone()),
        "title": title,
        "started_at": started_at,
        "ended_at": ended_at,
        "end_reason": meta.and_then(|meta| meta.end_reason.clone()),
        "message_count": message_count,
        "tool_call_count": meta.map(|meta| meta.tool_call_count).unwrap_or(0),
        "input_tokens": meta.map(|meta| meta.input_tokens).unwrap_or(0),
        "output_tokens": meta.map(|meta| meta.output_tokens).unwrap_or(0),
        "cache_read_tokens": meta.map(|meta| meta.cache_read_tokens).unwrap_or(0),
        "cache_write_tokens": meta.map(|meta| meta.cache_write_tokens).unwrap_or(0),
        "reasoning_tokens": meta.map(|meta| meta.reasoning_tokens).unwrap_or(0),
        "estimated_cost_usd": meta.and_then(|meta| meta.estimated_cost_usd),
        "actual_cost_usd": meta.and_then(|meta| meta.actual_cost_usd),
        "api_call_count": meta.map(|meta| meta.api_call_count).unwrap_or(0),
        "parent_session_id": meta.and_then(|meta| meta.parent_session_id.clone()),
        "last_active": last_active,
        "preview": entry.and_then(|entry| entry.preview.clone()).unwrap_or_default(),
        "pinned": entry.map(|entry| entry.pinned).unwrap_or_else(|| meta.is_some_and(|meta| meta.pinned)),
        "archived": entry.map(|entry| entry.archived).unwrap_or_else(|| meta.is_some_and(|meta| meta.archived)),
        "hidden": false,
        "workspace": entry.and_then(|entry| entry.workspace.clone()),
        "cwd": meta.and_then(|meta| meta.cwd.clone()),
        "git_branch": meta.and_then(|meta| meta.git_branch.clone()),
        "git_repo_root": meta.and_then(|meta| meta.git_repo_root.clone()),
        "profile": profile,
        "is_default_profile": profile == "default",
        "is_active": ended_at.is_none() && now - last_active < 300.0,
        "has_system_prompt": meta.is_some_and(|meta| meta.system_prompt.is_some()),
        "has_model_config": meta.is_some_and(|meta| meta.model_config.is_some()),
    })
}

async fn sessions_index(State(state): State<GatewayState>, uri: Uri) -> Response {
    let query = uri.query();
    let archived = query_value(query, "archived").unwrap_or_else(|| "exclude".to_owned());
    if !matches!(archived.as_str(), "exclude" | "only" | "include") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "archived must be one of: exclude, only, include",
        );
    }
    let order = query_value(query, "order").unwrap_or_else(|| "created".to_owned());
    if !matches!(order.as_str(), "created" | "recent") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "order must be one of: created, recent",
        );
    }
    let limit = match parse_nonnegative_i64(query_value(query, "limit").as_deref(), 20, 100) {
        Ok(value) => value as usize,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "limit must be a non-negative integer",
            );
        }
    };
    let offset = match parse_nonnegative_i64(query_value(query, "offset").as_deref(), 0, 1_000_000)
    {
        Ok(value) => value as usize,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "offset must be a non-negative integer",
            );
        }
    };
    let min_messages =
        match parse_nonnegative_i64(query_value(query, "min_messages").as_deref(), 0, 1_000_000) {
            Ok(value) => value,
            Err(()) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "min_messages must be a non-negative integer",
                );
            }
        };
    let full = parse_bool_text(query_value(query, "full").as_deref());
    let source = query_value(query, "source").filter(|value| !value.trim().is_empty());
    let filters = SessionFilters {
        limit: 100_000,
        show_all: true,
        source: source.clone(),
        min_messages: Some(min_messages),
        include_archived: true,
        ..SessionFilters::default()
    };
    let entries = match list_sessions(&state.profile_root, &filters) {
        Ok(entries) => entries,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list sessions");
        }
    };
    let profile = state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    let now = unix_now();
    let mut rows = Vec::new();
    for entry in entries {
        let hidden_source = matches!(
            entry.source.as_deref(),
            Some("kanban" | "subagent" | "tool")
        );
        if source.is_none() && hidden_source {
            continue;
        }
        if archived == "exclude" && entry.archived {
            continue;
        }
        if archived == "only" && !entry.archived {
            continue;
        }
        let Ok(id) = entry.session_id.parse::<hermes_contracts::SessionId>() else {
            continue;
        };
        let meta = session_export_metadata(state.profile_root.clone(), id)
            .await
            .ok()
            .flatten();
        let mut row = session_meta_row(
            &entry.session_id,
            Some(&entry),
            meta.as_ref(),
            &profile,
            now,
        );
        if full && let Some(meta) = &meta {
            if let Some(system_prompt) = &meta.system_prompt {
                row["system_prompt"] = json!(system_prompt);
            }
            if let Some(model_config) = &meta.model_config {
                row["model_config"] =
                    serde_json::from_str(model_config).unwrap_or_else(|_| json!(model_config));
            }
        }
        rows.push(row);
    }
    if order == "recent" {
        rows.sort_by(|left, right| {
            right["last_active"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&left["last_active"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    left["id"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(right["id"].as_str().unwrap_or(""))
                })
        });
    } else {
        rows.sort_by(|left, right| {
            right["started_at"]
                .as_f64()
                .unwrap_or_else(|| right["last_active"].as_f64().unwrap_or(0.0))
                .partial_cmp(
                    &left["started_at"]
                        .as_f64()
                        .unwrap_or_else(|| left["last_active"].as_f64().unwrap_or(0.0)),
                )
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    left["id"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(right["id"].as_str().unwrap_or(""))
                })
        });
    }
    let total = rows.len();
    let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
    let page_for_data = page.clone();
    Json(json!({
        "object": "list",
        "sessions": page,
        "data": page_for_data,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": offset + limit < total,
        "storage": {},
    }))
    .into_response()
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

async fn session_detail(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
) -> Response {
    let start = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let resolved = match resolve_profile(&state.profile_root, start.as_str()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Ok(id) = resolved.parse::<hermes_contracts::SessionId>() else {
        return json_error(StatusCode::NOT_FOUND, "Session not found");
    };
    let meta = match session_export_metadata(state.profile_root.clone(), id).await {
        Ok(Some(meta)) => meta,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Session not found"),
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read session"),
    };
    let profile = state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    let mut row = session_meta_row(&resolved, None, Some(&meta), &profile, unix_now());
    row["system_prompt"] = meta
        .system_prompt
        .as_ref()
        .map(|value| json!(value))
        .unwrap_or(Value::Null);
    row["model_config"] = meta
        .model_config
        .as_ref()
        .map(|value| serde_json::from_str(value).unwrap_or_else(|_| json!(value)))
        .unwrap_or(Value::Null);
    let mut object = match row {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    object.insert("object".to_owned(), json!("hermes.session"));
    let session = Value::Object(object.clone());
    object.insert("session".to_owned(), session);
    Json(Value::Object(object)).into_response()
}

fn normalize_stored_message(
    session_id: &str,
    sequence: i64,
    timestamp: Option<f64>,
    payload: &str,
) -> Value {
    let parsed =
        serde_json::from_str::<Value>(payload).unwrap_or_else(|_| json!({"content": payload}));
    let role = parsed
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    let mut out = Map::new();
    out.insert("id".to_owned(), json!(sequence));
    out.insert("session_id".to_owned(), json!(session_id));
    out.insert("timestamp".to_owned(), json!(timestamp));
    out.insert("active".to_owned(), json!(1));
    out.insert("compacted".to_owned(), json!(0));
    out.insert("observed".to_owned(), json!(1));
    out.insert("token_count".to_owned(), Value::Null);
    out.insert("finish_reason".to_owned(), Value::Null);
    if role == "assistant_tool_calls" {
        out.insert("role".to_owned(), json!("assistant"));
        out.insert(
            "content".to_owned(),
            parsed.get("content").cloned().unwrap_or_else(|| json!("")),
        );
        let calls: Vec<Value> = parsed
            .get("calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| {
                        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = call
                            .get("name")
                            .or_else(|| {
                                call.get("function")
                                    .and_then(|function| function.get("name"))
                            })
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let arguments = call
                            .get("arguments")
                            .or_else(|| {
                                call.get("function")
                                    .and_then(|function| function.get("arguments"))
                            })
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let arguments_text = match arguments {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments_text},
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.insert("tool_calls".to_owned(), Value::Array(calls));
    } else if role == "assistant" {
        out.insert("role".to_owned(), json!("assistant"));
        out.insert(
            "content".to_owned(),
            parsed.get("content").cloned().unwrap_or_else(|| json!("")),
        );
        if let Some(reasoning) = parsed
            .get("reasoning")
            .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
        {
            out.insert("reasoning".to_owned(), reasoning.clone());
        }
    } else if role == "tool" {
        out.insert("role".to_owned(), json!("tool"));
        out.insert(
            "content".to_owned(),
            parsed.get("content").cloned().unwrap_or_else(|| json!("")),
        );
        if let Some(tool_call_id) = parsed.get("tool_call_id") {
            out.insert("tool_call_id".to_owned(), tool_call_id.clone());
        }
    } else {
        out.insert("role".to_owned(), json!(role));
        out.insert(
            "content".to_owned(),
            parsed.get("content").cloned().unwrap_or_else(|| json!("")),
        );
        for key in ["tool_call_id", "tool_calls", "tool_name", "display_kind"] {
            if let Some(value) = parsed.get(key) {
                out.insert(key.to_owned(), value.clone());
            }
        }
    }
    Value::Object(out)
}

async fn session_messages(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    uri: Uri,
) -> Response {
    let query = uri.query();
    let order = query_value(query, "order");
    if let Some(order) = order.as_deref()
        && !matches!(order, "oldest" | "latest")
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "order must be one of: oldest, latest",
        );
    }
    let raw_limit = query_value(query, "limit");
    let raw_offset = query_value(query, "offset");
    let requested_limit = match raw_limit.as_deref() {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Some(value.min(500) as usize),
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "limit and offset must be non-negative integers",
                );
            }
        },
    };
    let offset = match raw_offset.as_deref() {
        None => 0usize,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => value as usize,
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "limit and offset must be non-negative integers",
                );
            }
        },
    };
    let start = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let resolved = match resolve_profile(&state.profile_root, start.as_str()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Ok(id) = resolved.parse::<hermes_contracts::SessionId>() else {
        return json_error(StatusCode::NOT_FOUND, "Session not found");
    };
    let rows = match session_export_messages(state.profile_root.clone(), id).await {
        Ok(rows) => rows,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read messages"),
    };
    let default_page = requested_limit.is_none();
    let latest_page = order.as_deref() == Some("latest") || (order.is_none() && default_page);
    let limit = requested_limit.unwrap_or(500);
    let total = rows.len();
    let selected: Vec<_> = if latest_page {
        let end = total.saturating_sub(offset);
        let begin = end.saturating_sub(limit);
        rows.into_iter().skip(begin).take(end - begin).collect()
    } else {
        rows.into_iter().skip(offset).take(limit).collect()
    };
    let messages: Vec<Value> = selected
        .iter()
        .map(|row| normalize_stored_message(&resolved, row.sequence, row.timestamp, &row.payload))
        .collect();
    let returned = messages.len();
    let messages_for_data = messages.clone();
    let profile = state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned());
    Json(json!({
        "object": "list",
        "session_id": resolved,
        "profile": profile,
        "messages": messages,
        "data": messages_for_data,
        "pagination": {
            "limit": limit,
            "offset": offset,
            "order": order.unwrap_or_else(|| if latest_page { "latest".to_owned() } else { "oldest".to_owned() }),
            "returned": returned,
        },
    }))
    .into_response()
}

fn parse_session_chat_body(body: &[u8]) -> Result<(String, Option<String>), Response> {
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ChatRequestError::openai("Invalid JSON in request body", None, None).0),
        )
            .into_response()
    })?;
    let object = value.as_object().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "Request body must be a JSON object", "type": "invalid_request_error"}})),
        )
            .into_response()
    })?;
    let explicit_system = object
        .get("system_message")
        .or_else(|| object.get("instructions"))
        .map(|value| {
            value.as_str().map(str::to_owned).ok_or_else(|| {
                json_error(StatusCode::BAD_REQUEST, "system_message must be a string")
            })
        })
        .transpose()?;
    for key in ["message", "input", "content", "text"] {
        if let Some(text) = object.get(key).and_then(Value::as_str) {
            let text = text.trim();
            if text.is_empty() {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "message must not be empty",
                ));
            }
            return Ok((text.to_owned(), explicit_system));
        }
    }
    if object.contains_key("messages") {
        let turn = parse_chat_messages(&value)
            .map_err(|error| (StatusCode::BAD_REQUEST, Json(error.0)).into_response())?;
        return Ok((turn.user_message, explicit_system.or(turn.system_prompt)));
    }
    Err(json_error(
        StatusCode::BAD_REQUEST,
        "Missing required field 'message'",
    ))
}

async fn session_chat(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> Response {
    let session = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => {
            return openai_gateway_error(StatusCode::BAD_REQUEST, message, "invalid_session_id");
        }
    };
    let (user_message, system_prompt) = match parse_session_chat_body(&body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let Some(slot) = state.runs.begin_turn() else {
        return runs::limited(state.runs.limit());
    };
    let turn = ChatTurn {
        system_prompt,
        history: Vec::new(),
        user_message: user_message.clone(),
        first_user: user_message,
    };
    let mut prepared = match super::prepare_gateway_turn(
        &state.profile_root,
        &state.processes,
        &state.reviews,
        RequestedSession::Named(session),
        None,
        &turn,
        API_SERVER_PLATFORM,
        None,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => return gateway_turn_error(&error),
    };
    let (sender, mut receiver) = mpsc::channel(16);
    let task = run_turn(
        &mut prepared.session,
        &mut prepared.model,
        &prepared.tools,
        TurnInput::New(turn.user_message.clone()),
        sender,
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: prepared.max_model_calls,
            timeout: TURN_TIMEOUT,
            compaction: Some(prepared.compaction.clone()),
        },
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
    let (outcome, usage) = tokio::join!(task, drain);
    drop(slot);
    match outcome {
        Ok(committed) => {
            let session_id = prepared.session_id.clone();
            if let Ok(id) = session_id.parse::<hermes_contracts::SessionId>() {
                let _ = hermes_sqlite::set_session_identity(
                    state.profile_root.clone(),
                    id,
                    "api_server",
                    None,
                )
                .await;
            }
            prepared.review_after_turn().await;
            let body = json!({
                "object": "hermes.session.chat.completion",
                "status": "completed",
                "session_id": session_id,
                "message": {"role": "assistant", "content": committed.response},
                "usage": chat_usage_payload(usage),
                "runtime": {},
            });
            let mut response = Json(body).into_response();
            if let Ok(value) = HeaderValue::from_str(&session_id) {
                response.headers_mut().insert("X-Hermes-Session-Id", value);
            }
            response
        }
        Err(TurnError::Cancelled) => openai_gateway_error(
            StatusCode::BAD_GATEWAY,
            "The configured model request failed",
            "model_error",
        ),
        Err(_) => openai_gateway_error(
            StatusCode::BAD_GATEWAY,
            "The configured model request failed",
            "model_error",
        ),
    }
}

struct SessionSseState {
    receiver: mpsc::Receiver<TurnEvent>,
    task: GatewayStreamTask,
    approval_events: mpsc::UnboundedReceiver<Value>,
    session_id: String,
    run_id: String,
    message_id: String,
    user_message: String,
    seq: u64,
    usage: TokenUsage,
    started: bool,
    started_message: bool,
    finished: bool,
    pending: VecDeque<(&'static str, Map<String, Value>)>,
    calls: super::CallLog,
    _run: RunGuard,
}

impl SessionSseState {
    fn payload(&mut self, mut fields: Map<String, Value>) -> Value {
        self.seq += 1;
        let mut payload = Map::new();
        payload.insert("session_id".to_owned(), json!(self.session_id));
        payload.insert("run_id".to_owned(), json!(self.run_id));
        payload.insert("seq".to_owned(), json!(self.seq));
        payload.insert("ts".to_owned(), json!(unix_now()));
        for (key, value) in std::mem::take(&mut fields) {
            payload.insert(key, value);
        }
        Value::Object(payload)
    }

    fn event(&mut self, name: &str, fields: Map<String, Value>) -> Event {
        let payload = self.payload(fields);
        Event::default().event(name).data(payload.to_string())
    }

    async fn next_event(&mut self) -> Option<Event> {
        if !self.started {
            self.started = true;
            let mut fields = Map::new();
            fields.insert(
                "user_message".to_owned(),
                json!({"role": "user", "content": self.user_message}),
            );
            fields.insert("runtime".to_owned(), json!({}));
            return Some(self.event("run.started", fields));
        }
        if !self.started_message {
            self.started_message = true;
            let mut fields = Map::new();
            fields.insert(
                "message".to_owned(),
                json!({"id": self.message_id, "role": "assistant"}),
            );
            return Some(self.event("message.started", fields));
        }
        loop {
            if let Some((name, fields)) = self.pending.pop_front() {
                return Some(self.event(name, fields));
            }
            if self.finished {
                return None;
            }
            let received = tokio::select! {
                event = self.receiver.recv() => event,
                Some(payload) = self.approval_events.recv() => {
                    let name = payload
                        .get("event")
                        .and_then(Value::as_str)
                        .unwrap_or("approval.request")
                        .to_owned();
                    let mut fields = Map::new();
                    fields.insert("message_id".to_owned(), json!(self.message_id));
                    fields.insert(
                        if name == "clarify.request" {
                            "clarify".to_owned()
                        } else {
                            "approval".to_owned()
                        },
                        payload,
                    );
                    return Some(self.event(&name, fields));
                }
            };
            match received {
                Some(TurnEvent::Text { delta }) if !delta.is_empty() => {
                    let mut fields = Map::new();
                    fields.insert("message_id".to_owned(), json!(self.message_id));
                    fields.insert("delta".to_owned(), json!(delta));
                    return Some(self.event("assistant.delta", fields));
                }
                Some(TurnEvent::Usage { counts }) => {
                    self.usage = merge_usage(self.usage, counts);
                }
                Some(TurnEvent::ToolStarted { id, name }) => {
                    if name.starts_with('_') {
                        continue;
                    }
                    let mut fields = Map::new();
                    fields.insert("message_id".to_owned(), json!(self.message_id));
                    fields.insert("tool_name".to_owned(), json!(name));
                    fields.insert("tool_id".to_owned(), json!(id));
                    return Some(self.event("tool.started", fields));
                }
                Some(TurnEvent::ToolFinished { id }) => {
                    let name = self
                        .calls
                        .lock()
                        .ok()
                        .and_then(|calls| calls.get(&id).map(|call| call.name.clone()))
                        .unwrap_or_default();
                    let mut fields = Map::new();
                    fields.insert("message_id".to_owned(), json!(self.message_id));
                    fields.insert("tool_name".to_owned(), json!(name));
                    fields.insert("tool_id".to_owned(), json!(id));
                    return Some(self.event("tool.completed", fields));
                }
                Some(_) => {}
                None => {
                    self.finished = true;
                    let task_result = if let Some(task) = self.task.task.as_mut() {
                        let result = task.await;
                        self.task.task.take();
                        Some(result)
                    } else {
                        None
                    };
                    match task_result {
                        Some(Ok(Ok(committed))) => {
                            let mut completed = Map::new();
                            completed.insert("session_id".to_owned(), json!(self.session_id));
                            completed.insert("message_id".to_owned(), json!(self.message_id));
                            completed.insert("content".to_owned(), json!(committed.response));
                            completed.insert("usage".to_owned(), chat_usage_payload(self.usage));
                            completed.insert("runtime".to_owned(), json!({}));
                            self.pending.push_back(("assistant.completed", completed));
                            let mut run_completed = Map::new();
                            run_completed.insert("session_id".to_owned(), json!(self.session_id));
                            run_completed.insert("message_id".to_owned(), json!(self.message_id));
                            run_completed
                                .insert("usage".to_owned(), chat_usage_payload(self.usage));
                            run_completed.insert("runtime".to_owned(), json!({}));
                            self.pending.push_back(("run.completed", run_completed));
                            self.pending.push_back(("done", Map::new()));
                        }
                        Some(Ok(Err(TurnError::Cancelled))) => {
                            let mut fields = Map::new();
                            fields.insert("message".to_owned(), json!("The turn was cancelled"));
                            self.pending.push_back(("error", fields));
                            self.pending.push_back(("done", Map::new()));
                        }
                        _ => {
                            let mut fields = Map::new();
                            fields.insert(
                                "message".to_owned(),
                                json!("The configured model request failed"),
                            );
                            self.pending.push_back(("error", fields));
                            self.pending.push_back(("done", Map::new()));
                        }
                    }
                }
            }
        }
    }
}

async fn session_chat_stream(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> Response {
    let session = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => {
            return openai_gateway_error(StatusCode::BAD_REQUEST, message, "invalid_session_id");
        }
    };
    let (user_message, system_prompt) = match parse_session_chat_body(&body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let Some(slot) = state.runs.begin_turn() else {
        return runs::limited(state.runs.limit());
    };
    let run_id = format!("run_{}", Uuid::new_v4().simple());
    let message_id = format!("msg_{}", Uuid::new_v4().simple());
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let resolved_session_id = session.to_string();
    let turn = ChatTurn {
        system_prompt,
        history: Vec::new(),
        user_message: user_message.clone(),
        first_user: user_message,
    };
    let (approval_events, approval_receiver) = mpsc::unbounded_channel();
    let stream_setup = StreamSetup {
        registry: Arc::clone(&state.approvals),
        clarify: Arc::clone(&state.clarify),
        run_id: completion_id.clone(),
        events: approval_events,
    };
    let mut prepared = match super::prepare_gateway_turn(
        &state.profile_root,
        &state.processes,
        &state.reviews,
        RequestedSession::Named(session),
        Some(stream_setup),
        &turn,
        API_SERVER_PLATFORM,
        None,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => return gateway_turn_error(&error),
    };
    state
        .approvals
        .register(&completion_id, &state.idempotency_scope);
    let guard = RunGuard {
        registry: Arc::clone(&state.approvals),
        run_id: completion_id,
    };
    let calls = Arc::clone(&prepared.tools.calls);
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let (sender, receiver) = mpsc::channel(16);
    let content = turn.user_message.clone();
    let profile_root = state.profile_root.clone();
    let identity_session = resolved_session_id.clone();
    let task = tokio::spawn(async move {
        let _slot = slot;
        let result = run_turn(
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
            },
        )
        .await;
        if result.is_ok() {
            if let Ok(id) = identity_session.parse::<hermes_contracts::SessionId>() {
                let _ =
                    hermes_sqlite::set_session_identity(profile_root, id, "api_server", None).await;
            }
            prepared.review_after_turn().await;
        }
        result
    });
    let sse_state = SessionSseState {
        receiver,
        task: GatewayStreamTask {
            cancel,
            task: Some(task),
            cleanup_grace: Duration::from_secs(2),
        },
        approval_events: approval_receiver,
        session_id: resolved_session_id.clone(),
        run_id,
        message_id,
        seq: 0,
        usage: TokenUsage::default(),
        started: false,
        started_message: false,
        finished: false,
        user_message: turn.user_message.clone(),
        pending: VecDeque::new(),
        calls,
        _run: guard,
    };
    let stream = stream::unfold(sse_state, |mut state| async move {
        state
            .next_event()
            .await
            .map(|event| (Ok::<_, Infallible>(event), state))
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(KEEPALIVE))
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&resolved_session_id) {
        response.headers_mut().insert("X-Hermes-Session-Id", value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
mod admin_tests;

#[cfg(test)]
mod tests;
