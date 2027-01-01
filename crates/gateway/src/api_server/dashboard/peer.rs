//! Cloud peer access: `/api/peer/...` carries another Hermes agent's API calls to this agent's
//! gateway API server (upstream `hermes_cli/web_routers/peer.py` +
//! `hermes_cli/dashboard_auth/peer_pass.py`).
//!
//! Only a bearer pass verified by a registered `DashboardTokenProvider` with
//! `supports_peer_pass` opens the prefix; cookies, the deployment session token and native
//! tickets never do. Each forwarded path is listed in [`ROUTES`] with one required permission
//! (`agents:message` or `agents:control`, which includes messaging); messaging passes are limited
//! to the canonical Bot Chat and to plain-text fields `hermes peer` sends, and turns are credited
//! to the verified pass holder. Control actions write `peer_control` audit rows. The agent's own
//! API key is attached only on the loopback hop to the local API server. The forwarder is an
//! injectable seam so tests exercise the full contract without network I/O; the default
//! implementation buffers response bodies (streaming SSE relay is a documented remaining gap).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{ClientAddr, DashboardState, TokenProviderError, audit, extract_bearer, json_error};

pub(super) const PEER_PREFIX: &str = "/api/peer/";
const MESSAGE: &str = "agents:message";
const CONTROL: &str = "agents:control";
const MAX_BODY_BYTES: usize = 10_000_000;
const BOT_CHAT_TITLE: &str = "Bot Chat";

/// `(method, path template with one `*` id segment)` → required permission.
const ROUTES: &[(&str, &str, &str)] = &[
    ("GET", "health", MESSAGE),
    ("GET", "v1/health", MESSAGE),
    ("GET", "v1/capabilities", MESSAGE),
    ("GET", "api/sessions", MESSAGE),
    ("POST", "api/sessions", MESSAGE),
    ("GET", "api/sessions/*", MESSAGE),
    ("POST", "api/sessions/*/chat", MESSAGE),
    ("POST", "api/sessions/*/chat/stream", MESSAGE),
    ("POST", "v1/runs", MESSAGE),
    ("GET", "v1/runs/*", MESSAGE),
    ("GET", "v1/runs/*/events", MESSAGE),
    ("POST", "v1/runs/*/stop", MESSAGE),
    ("POST", "v1/runs/*/steer", CONTROL),
    ("POST", "v1/runs/*/approval", CONTROL),
    ("POST", "v1/runs/*/clarify", CONTROL),
    ("POST", "v1/runs/*/resolve-unknown", CONTROL),
    ("PATCH", "api/sessions/*", CONTROL),
    ("DELETE", "api/sessions/*", CONTROL),
    ("GET", "api/sessions/*/messages", CONTROL),
    ("POST", "api/sessions/*/fork", CONTROL),
    ("POST", "api/sessions/*/model", CONTROL),
    ("GET", "api/jobs", CONTROL),
    ("POST", "api/jobs", CONTROL),
    ("GET", "api/jobs/*", CONTROL),
    ("PATCH", "api/jobs/*", CONTROL),
    ("DELETE", "api/jobs/*", CONTROL),
    ("POST", "api/jobs/*/pause", CONTROL),
    ("POST", "api/jobs/*/resume", CONTROL),
    ("POST", "api/jobs/*/run", CONTROL),
    ("GET", "api/model/options", CONTROL),
    ("GET", "v1/models", CONTROL),
    ("GET", "v1/skills", CONTROL),
    ("GET", "v1/toolsets", CONTROL),
    ("POST", "v1/chat/completions", CONTROL),
    ("POST", "v1/responses", CONTROL),
    ("GET", "v1/responses/*", CONTROL),
    ("DELETE", "v1/responses/*", CONTROL),
];

/// Body fields a messaging pass may send where the route reads a JSON body.
fn messaging_fields(method: &str, template: &str) -> Option<&'static [&'static str]> {
    match (method, template) {
        ("POST", "api/sessions") => Some(&["title", "source"]),
        ("POST", "api/sessions/*/chat") | ("POST", "api/sessions/*/chat/stream") => {
            Some(&["message", "author"])
        }
        ("POST", "v1/runs") => Some(&["input", "session_id", "author"]),
        _ => None,
    }
}

fn is_turn(method: &str, template: &str) -> bool {
    matches!(
        (method, template),
        ("POST", "api/sessions/*/chat")
            | ("POST", "api/sessions/*/chat/stream")
            | ("POST", "v1/runs")
    )
}

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
const DROP_REQUEST: [&str; 14] = [
    "host",
    "cookie",
    "authorization",
    "origin",
    "referer",
    "forwarded",
    "x-real-ip",
    "x-hermes-session-token",
    "x-hermes-gateway-ticket",
    "x-hermes-window-ticket",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
];
const CONTROL_ONLY: [&str; 1] = ["x-hermes-session-key"];
const BODY_HEADERS: [&str; 3] = ["content-length", "content-type", "content-encoding"];
const KEEP_RESPONSE: [&str; 9] = [
    "content-type",
    "cache-control",
    "x-accel-buffering",
    "retry-after",
    "x-hermes-session-id",
    "x-hermes-session-key",
    "idempotency-replayed",
    "x-hermes-completed",
    "x-hermes-partial",
];
const EXTRA_KEEP_RESPONSE: [&str; 1] = ["x-hermes-error"];

/// Verified peer pass holder attached to the request extensions by the auth gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PeerPrincipal {
    pub(super) provider: &'static str,
    pub(super) subject: String,
    pub(super) scopes: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct PeerForwardRequest {
    pub(super) method: String,
    pub(super) target_path: String,
    pub(super) query: Option<String>,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub(super) struct PeerForwardResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PeerForwardError {
    /// The request never reached the API server (safe to retry).
    Unavailable,
    /// The request was sent, then failed before a response (the action may have run).
    Dropped,
}

/// Injectable loopback gateway forwarder (upstream `_gateway_client` + request construction).
#[async_trait]
pub(super) trait PeerGatewayForwarder: Send + Sync {
    async fn forward(
        &self,
        request: PeerForwardRequest,
    ) -> Result<PeerForwardResponse, PeerForwardError>;
}

/// Default forwarder: loopback HTTP to the local API server with the agent's own key.
pub(super) struct LoopbackPeerForwarder {
    base_url: String,
    api_key: String,
}

impl LoopbackPeerForwarder {
    pub(super) fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }

    pub(super) fn from_state(state: &GatewayState) -> Self {
        let base = resolve_listener_base(&state.profile_root, |name| std::env::var(name).ok());
        Self::new(base, state.api_key.to_string())
    }
}

/// Resolve `http://127.0.0.1:<port>` for the local API server: `API_SERVER_PORT` when set,
/// else `platforms.api_server.extra.port`, else the default 8642.
pub(super) fn resolve_listener_base(
    profile_root: &std::path::Path,
    env: impl Fn(&str) -> Option<String>,
) -> String {
    let profile_env = hermes_config::credentials::ProfileEnv::load(profile_root);
    let port_value = |name: &str| {
        profile_env
            .resolve(name, &env)
            .or_else(|| env(name))
            .and_then(|value| value.trim().parse::<u16>().ok())
    };
    let port = port_value("API_SERVER_PORT")
        .or_else(|| {
            let raw = hermes_config::profile_config::read_config(profile_root).ok()?;
            let document = hermes_config::document::parse_document(&raw).ok()?;
            hermes_config::document::get_path(&document, "platforms.api_server.extra.port")
                .ok()
                .flatten()
                .and_then(|value| {
                    value
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .or_else(|| value.as_str()?.trim().parse().ok())
                })
        })
        .unwrap_or(super::super::DEFAULT_PORT);
    format!("http://127.0.0.1:{port}")
}

#[async_trait]
impl PeerGatewayForwarder for LoopbackPeerForwarder {
    async fn forward(
        &self,
        request: PeerForwardRequest,
    ) -> Result<PeerForwardResponse, PeerForwardError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| PeerForwardError::Unavailable)?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|_| PeerForwardError::Unavailable)?;
        let mut url = format!("{}{}", self.base_url, request.target_path);
        if let Some(query) = request.query.filter(|query| !query.is_empty()) {
            url.push('?');
            url.push_str(&query);
        }
        let mut builder = client.request(method, url);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        if !self.api_key.is_empty() {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", self.api_key));
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = match builder.send().await {
            Ok(response) => response,
            Err(error) if error.is_connect() || error.is_timeout() => {
                return Err(PeerForwardError::Unavailable);
            }
            Err(_) => return Err(PeerForwardError::Dropped),
        };
        let status = response.status().as_u16();
        let mut headers = Vec::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                headers.push((name.as_str().to_ascii_lowercase(), value.to_owned()));
            }
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| PeerForwardError::Dropped)?
            .to_vec();
        Ok(PeerForwardResponse {
            status,
            headers,
            body,
        })
    }
}

pub(super) fn is_peer_path(path: &str) -> bool {
    path.starts_with(PEER_PREFIX)
}

pub(super) enum PeerAuthOutcome {
    Authenticated(PeerPrincipal),
    Unauthenticated(&'static str),
    Unreachable(&'static str),
    NoProviders,
}

/// Verify the request's bearer pass against registered `supports_peer_pass` providers. A later
/// accepting provider beats an earlier outage; internal provider errors are skipped.
pub(super) fn authenticate_peer_pass(
    state: &DashboardState,
    headers: &HeaderMap,
) -> PeerAuthOutcome {
    let providers: Vec<Arc<dyn super::DashboardTokenProvider>> = state
        .token_providers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|provider| provider.supports_peer_pass())
        .cloned()
        .collect();
    if providers.is_empty() {
        return PeerAuthOutcome::NoProviders;
    }
    let Some(token) = extract_bearer(headers) else {
        return PeerAuthOutcome::Unauthenticated("no_peer_pass");
    };
    let mut unreachable: Option<&'static str> = None;
    for provider in providers {
        match provider.verify_peer_pass(&token) {
            Ok(Some(principal)) => {
                return PeerAuthOutcome::Authenticated(PeerPrincipal {
                    provider: if principal.provider.is_empty() {
                        provider.name()
                    } else {
                        principal.provider
                    },
                    subject: principal.subject,
                    scopes: principal.scopes,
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
        Some(name) => PeerAuthOutcome::Unreachable(name),
        None => PeerAuthOutcome::Unauthenticated("peer_pass_rejected"),
    }
}

struct ParsedPeerPath {
    profile: Option<String>,
    segments: Vec<String>,
}

fn percent_decode_segment(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push((high << 4) | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode_form_component(raw: &str) -> String {
    let replaced = raw.replace('+', " ");
    percent_decode_segment(&replaced)
}

fn encode_form_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(*byte));
        } else if *byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_query_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|chunk| !chunk.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode_form_component(key), decode_form_component(value)),
            None => (decode_form_component(pair), String::new()),
        })
        .collect()
}

fn encode_query_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                encode_form_component(key),
                encode_form_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_peer_path(path: &str) -> Option<ParsedPeerPath> {
    let raw = path.strip_prefix(PEER_PREFIX)?;
    let mut segments = Vec::new();
    for part in raw.split('/') {
        let decoded = percent_decode_segment(part);
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded
                .chars()
                .any(|ch| (ch as u32) < 0x20 || ch == '\u{7f}')
        {
            return None;
        }
        segments.push(decoded);
    }
    if segments.len() > 2 && segments[0] == "p" {
        let profile = segments[1].clone();
        let rest = segments[2..].to_vec();
        return Some(ParsedPeerPath {
            profile: Some(profile),
            segments: rest,
        });
    }
    Some(ParsedPeerPath {
        profile: None,
        segments,
    })
}

fn route(method: &str, segments: &[String]) -> Option<(&'static str, &'static str)> {
    for (route_method, template, permission) in ROUTES {
        if *route_method != method {
            continue;
        }
        let parts: Vec<&str> = template.split('/').collect();
        if parts.len() == segments.len()
            && parts
                .iter()
                .zip(segments.iter())
                .all(|(part, segment)| *part == "*" || *part == segment.as_str())
        {
            return Some((template, permission));
        }
    }
    None
}

fn served_profile_name(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .or_else(|| super::super::selected_profile_name(&state.profile_root))
        .unwrap_or_else(|| "default".to_owned())
}

fn profile_exists(state: &GatewayState, name: &str) -> bool {
    let root = super::scope::state_root(&state.profile_root);
    let Some(parent) = root.parent() else {
        return false;
    };
    let profiles_dir = if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        parent.to_path_buf()
    } else {
        root.join("profiles")
    };
    profiles_dir.join(name).is_dir()
}

fn unknown_profile_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "Unknown or unconfigured profile", "code": "profile_unknown"})),
    )
        .into_response()
}

fn validate_requested_profile(state: &GatewayState, requested: &str) -> Result<(), Response> {
    let served = served_profile_name(state).to_ascii_lowercase();
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err(unknown_profile_response());
    }
    let normalized = if trimmed.eq_ignore_ascii_case("hermes") {
        if profile_exists(state, "hermes") {
            "hermes".to_owned()
        } else {
            "default".to_owned()
        }
    } else {
        trimmed.to_ascii_lowercase()
    };
    if normalized == served {
        return Ok(());
    }
    if normalized == "default" && served == "default" {
        return Ok(());
    }
    Err(unknown_profile_response())
}

fn refusal(
    error: &str,
    detail: impl Into<String>,
    status: StatusCode,
    retry_after: Option<&str>,
) -> Response {
    let mut response = (
        status,
        Json(json!({"error": error, "detail": detail.into()})),
    )
        .into_response();
    if let Some(retry_after) = retry_after
        && let Ok(value) = HeaderValue::from_str(retry_after)
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn unreachable_response() -> Response {
    refusal(
        "peer_gateway_unavailable",
        "This agent's API server is not reachable yet.",
        StatusCode::SERVICE_UNAVAILABLE,
        Some("5"),
    )
}

fn gateway_auth_refused() -> Response {
    refusal(
        "peer_gateway_auth",
        "This agent's API server refused the agent's own key.",
        StatusCode::BAD_GATEWAY,
        None,
    )
}

fn bot_chat_only() -> Response {
    refusal(
        "bot_chat_only",
        "A messaging pass reaches only this agent's Bot Chat.",
        StatusCode::FORBIDDEN,
        None,
    )
}

fn holder_author(claimed: Option<&Value>, principal: &PeerPrincipal) -> Value {
    let mut author = Map::new();
    author.insert(
        "id".to_owned(),
        json!(format!("{}:{}", principal.provider, principal.subject)),
    );
    if let Some(Value::Object(claimed)) = claimed {
        for key in ["name", "is_bot", "hops"] {
            if let Some(value) = claimed.get(key) {
                author.insert(key.to_owned(), value.clone());
            }
        }
    }
    Value::Object(author)
}

fn control_only_parts(method: &str, template: &str, body: &Map<String, Value>) -> Vec<String> {
    let allowed = messaging_fields(method, template).unwrap_or(&[]);
    let mut parts: Vec<String> = body
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    parts.sort();
    let text_key = if template == "v1/runs" {
        Some("input")
    } else {
        Some("message")
    };
    if is_turn(method, template)
        && let Some(key) = text_key
        && let Some(value) = body.get(key)
        && !value.is_string()
    {
        parts.push(format!("a non-text {key}"));
    }
    parts
}

fn forward_headers(
    headers: &HeaderMap,
    control: bool,
    principal: &PeerPrincipal,
    client_ip: &str,
    json_body: bool,
    raw_body: bool,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in headers {
        let name = name.as_str().to_ascii_lowercase();
        if DROP_REQUEST.contains(&name.as_str())
            || HOP_BY_HOP.contains(&name.as_str())
            || name.starts_with("x-forwarded-")
            || name.starts_with("x-hermes-peer-")
        {
            continue;
        }
        if CONTROL_ONLY.contains(&name.as_str()) && !control {
            continue;
        }
        if json_body && BODY_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if raw_body && name == "content-length" {
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        out.push((name, value.to_owned()));
    }
    if json_body {
        out.push(("content-type".to_owned(), "application/json".to_owned()));
    }
    out.push((
        "x-hermes-peer-principal".to_owned(),
        principal.subject.clone(),
    ));
    if !client_ip.is_empty() {
        out.push(("x-forwarded-for".to_owned(), client_ip.to_owned()));
    }
    out
}

fn peer_response(response: PeerForwardResponse, control: bool) -> Response {
    let Ok(status) = StatusCode::from_u16(response.status) else {
        return json_error(StatusCode::BAD_GATEWAY, "Invalid upstream status");
    };
    let mut out = Response::new(Body::from(response.body));
    *out.status_mut() = status;
    for (name, value) in response.headers {
        let lower = name.to_ascii_lowercase();
        if (!KEEP_RESPONSE.contains(&lower.as_str())
            && !EXTRA_KEEP_RESPONSE.contains(&lower.as_str()))
            || (CONTROL_ONLY.contains(&lower.as_str()) && !control)
        {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            out.headers_mut().append(name, value);
        }
    }
    out
}

async fn forwarder_for(state: &GatewayState) -> Arc<dyn PeerGatewayForwarder> {
    if let Some(forwarder) = state.dashboard.peer_forwarder_override() {
        return forwarder;
    }
    Arc::new(LoopbackPeerForwarder::from_state(state))
}

async fn preflight_get(
    forwarder: &dyn PeerGatewayForwarder,
    target_path: String,
) -> Result<PeerForwardResponse, Response> {
    let response = forwarder
        .forward(PeerForwardRequest {
            method: "GET".to_owned(),
            target_path,
            query: None,
            headers: Vec::new(),
            body: None,
        })
        .await
        .map_err(|_| unreachable_response())?;
    match response.status {
        200 => Ok(response),
        401 => Err(gateway_auth_refused()),
        404 => Err(bot_chat_only()),
        _ => Err(unreachable_response()),
    }
}

async fn outside_bot_chat(
    forwarder: &dyn PeerGatewayForwarder,
    template: &str,
    segments: &[String],
    query_pairs: &[(String, String)],
    body: Option<&Map<String, Value>>,
) -> Option<Response> {
    if template == "api/sessions" && body.is_none() {
        let titles: Vec<&str> = query_pairs
            .iter()
            .filter(|(name, _)| name == "title")
            .map(|(_, value)| value.trim())
            .collect();
        if titles.is_empty() || titles.iter().any(|title| *title != BOT_CHAT_TITLE) {
            return Some(bot_chat_only());
        }
        return None;
    }
    if template == "api/sessions" {
        let Some(body) = body else {
            return Some(bot_chat_only());
        };
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return (title != BOT_CHAT_TITLE).then(bot_chat_only);
    }
    let session_id: String;
    if template == "v1/runs" {
        let Some(body) = body else {
            return Some(bot_chat_only());
        };
        match body.get("session_id").and_then(Value::as_str) {
            Some(value) if !value.trim().is_empty() => session_id = value.to_owned(),
            _ => return Some(bot_chat_only()),
        }
    } else if template.starts_with("api/sessions/") {
        let Some(id) = segments.get(2) else {
            return Some(bot_chat_only());
        };
        session_id = id.clone();
    } else if template.starts_with("v1/runs/") {
        let Some(run_id) = segments.get(2) else {
            return Some(bot_chat_only());
        };
        let run_lookup = match preflight_get(
            forwarder,
            format!("/v1/runs/{}", percent_encode_segment(run_id)),
        )
        .await
        {
            Ok(response) => response,
            Err(response) => return Some(response),
        };
        let session = serde_json::from_slice::<Value>(&run_lookup.body)
            .ok()
            .and_then(|value| {
                value
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|value| !value.trim().is_empty());
        let Some(session) = session else {
            return Some(bot_chat_only());
        };
        session_id = session;
    } else {
        return None;
    }
    let lookup = match preflight_get(
        forwarder,
        format!("/api/sessions/{}", percent_encode_segment(&session_id)),
    )
    .await
    {
        Ok(response) => response,
        Err(response) => return Some(response),
    };
    let title = serde_json::from_slice::<Value>(&lookup.body)
        .ok()
        .and_then(|value| {
            value
                .get("session")
                .and_then(|session| session.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
        });
    (title.as_deref() != Some(BOT_CHAT_TITLE)).then(bot_chat_only)
}

fn audit_insufficient_scope(
    state: &GatewayState,
    principal: &PeerPrincipal,
    method: &str,
    path: &str,
    client_ip: &str,
) {
    audit::log(
        &state.profile_root,
        "token_auth_failure",
        &[
            ("reason", json!("insufficient_scope")),
            ("principal", json!(principal.subject)),
            ("method", json!(method)),
            ("path", json!(path)),
            ("ip", json!(client_ip)),
        ],
    );
}

#[allow(clippy::too_many_lines)]
pub(super) async fn forward(
    State(state): State<GatewayState>,
    Extension(principal): Extension<PeerPrincipal>,
    Extension(client): Extension<ClientAddr>,
    request: axum::extract::Request,
) -> Response {
    let uri = request.uri().clone();
    let raw_path = uri.path().to_owned();
    let method = request.method().as_str().to_owned();
    let headers = request.headers().clone();
    let Some(parsed) = parse_peer_path(&raw_path) else {
        return refusal(
            "not_found",
            "This agent's peer route does not carry that path.",
            StatusCode::NOT_FOUND,
            None,
        );
    };
    if let Some(requested) = parsed.profile.as_deref()
        && let Err(response) = validate_requested_profile(&state, requested)
    {
        return response;
    }
    let Some((template, needed)) = route(&method, &parsed.segments) else {
        return refusal(
            "not_found",
            "This agent's peer route does not carry that path.",
            StatusCode::NOT_FOUND,
            None,
        );
    };
    let control = principal.scopes.iter().any(|scope| scope == CONTROL);
    if !principal.scopes.iter().any(|scope| scope == needed) && !control {
        audit_insufficient_scope(&state, &principal, &method, &raw_path, &client.0);
        return refusal(
            "insufficient_scope",
            format!("This pass does not grant {needed}."),
            StatusCode::FORBIDDEN,
            None,
        );
    }
    let query_pairs = parse_query_pairs(uri.query().unwrap_or(""));
    let query = uri
        .query()
        .filter(|query| !query.is_empty())
        .map(|_| encode_query_pairs(&query_pairs));
    let messaging_route = messaging_fields(&method, template);
    let mut parsed_body: Option<Map<String, Value>> = None;
    let mut forwarded_body: Option<Vec<u8>> = None;
    let body_bytes = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return refusal(
                "request_too_large",
                "The request body is too large.",
                StatusCode::PAYLOAD_TOO_LARGE,
                None,
            );
        }
    };
    if !body_bytes.is_empty() || messaging_route.is_some() {
        if messaging_route.is_some() {
            let Ok(Value::Object(mut object)) = serde_json::from_slice::<Value>(&body_bytes) else {
                return refusal(
                    "invalid_json",
                    "The request body must be a JSON object.",
                    StatusCode::BAD_REQUEST,
                    None,
                );
            };
            if !control {
                let parts = control_only_parts(&method, template, &object);
                if !parts.is_empty() {
                    audit_insufficient_scope(&state, &principal, &method, &raw_path, &client.0);
                    let named = parts
                        .iter()
                        .take(5)
                        .map(|part| part.chars().take(64).collect::<String>())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return refusal(
                        "insufficient_scope",
                        format!("Sending {named} here needs {CONTROL}."),
                        StatusCode::FORBIDDEN,
                        None,
                    );
                }
            }
            if is_turn(&method, template) {
                let author = holder_author(object.get("author"), &principal);
                object.insert("author".to_owned(), author);
            }
            parsed_body = Some(object.clone());
            forwarded_body = serde_json::to_vec(&Value::Object(object)).ok();
        } else if !body_bytes.is_empty() {
            forwarded_body = Some(body_bytes.to_vec());
        }
    }
    let forwarder = forwarder_for(&state).await;
    if !control
        && let Some(refusal) = outside_bot_chat(
            forwarder.as_ref(),
            template,
            &parsed.segments,
            &query_pairs,
            parsed_body.as_ref(),
        )
        .await
    {
        return refusal;
    }
    let target_path = format!(
        "/{}",
        parsed
            .segments
            .iter()
            .map(|segment| percent_encode_segment(segment))
            .collect::<Vec<_>>()
            .join("/")
    );
    let json_body = messaging_route.is_some();
    let raw_body = !json_body && forwarded_body.is_some();
    let request_headers = forward_headers(
        &headers, control, &principal, &client.0, json_body, raw_body,
    );
    let response = forwarder
        .forward(PeerForwardRequest {
            method: method.clone(),
            target_path: target_path.clone(),
            query,
            headers: request_headers,
            body: forwarded_body,
        })
        .await;
    let response = match response {
        Err(PeerForwardError::Unavailable) => return unreachable_response(),
        Err(PeerForwardError::Dropped) => {
            if needed == CONTROL {
                audit::log(
                    &state.profile_root,
                    "peer_control",
                    &[
                        ("principal", json!(principal.subject)),
                        ("provider", json!(principal.provider)),
                        ("method", json!(method)),
                        ("path", json!(target_path)),
                        ("profile", json!(parsed.profile.clone().unwrap_or_default())),
                        ("status", json!(502)),
                        ("ip", json!(client.0)),
                    ],
                );
            }
            return refusal(
                "peer_gateway_dropped",
                "This agent's API server dropped the request before answering; it may have run.",
                StatusCode::BAD_GATEWAY,
                None,
            );
        }
        Ok(response) => response,
    };
    if response.status == 401 {
        return gateway_auth_refused();
    }
    if needed == CONTROL {
        audit::log(
            &state.profile_root,
            "peer_control",
            &[
                ("principal", json!(principal.subject)),
                ("provider", json!(principal.provider)),
                ("method", json!(method)),
                ("path", json!(target_path)),
                ("profile", json!(parsed.profile.clone().unwrap_or_default())),
                ("status", json!(response.status)),
                ("ip", json!(client.0)),
            ],
        );
    }
    peer_response(response, control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_parser_preserves_encoded_slashes_and_rejects_traversal() {
        let parsed = parse_peer_path("/api/peer/api/sessions/abc%2Fmessages").unwrap();
        assert!(parsed.profile.is_none());
        assert_eq!(parsed.segments, vec!["api", "sessions", "abc/messages"]);
        assert_eq!(
            percent_encode_segment(&parsed.segments[2]),
            "abc%2Fmessages"
        );
        assert!(parse_peer_path("/api/peer/api/sessions/%2e%2e/stop").is_none());
        assert!(parse_peer_path("/api/peer/api/sessions//chat").is_none());
        assert!(parse_peer_path("/api/peer/api/sessions/%2E/chat").is_none());
        assert!(
            parse_peer_path("/api/peer/p/work/v1/runs")
                .unwrap()
                .profile
                .as_deref()
                == Some("work")
        );
    }

    #[test]
    fn query_reencoding_is_the_checked_query() {
        let pairs = parse_query_pairs("x=#&title=Bot+Chat");
        assert_eq!(pairs[0], ("x".to_owned(), "#".to_owned()));
        assert_eq!(pairs[1], ("title".to_owned(), "Bot Chat".to_owned()));
        assert_eq!(encode_query_pairs(&pairs), "x=%23&title=Bot+Chat");
    }

    #[test]
    fn route_table_permissions_match_upstream_contract() {
        let segments = |path: &str| -> Vec<String> { path.split('/').map(str::to_owned).collect() };
        assert_eq!(
            route("GET", &segments("api/sessions")),
            Some(("api/sessions", MESSAGE))
        );
        assert_eq!(
            route("POST", &segments("api/sessions/bot-1/chat")),
            Some(("api/sessions/*/chat", MESSAGE))
        );
        assert_eq!(
            route("POST", &segments("v1/runs/run_1/approval")),
            Some(("v1/runs/*/approval", CONTROL))
        );
        assert_eq!(route("POST", &segments("api/cron/fire")), None);
        assert_eq!(route("GET", &segments("api/env")), None);
    }

    #[test]
    fn messaging_fields_and_control_only_parts_stay_narrow() {
        let mut body = Map::new();
        body.insert("message".to_owned(), json!("hi"));
        body.insert("model".to_owned(), json!("expensive"));
        assert_eq!(
            control_only_parts("POST", "api/sessions/*/chat", &body),
            vec!["model".to_owned()]
        );
        let mut list_input = Map::new();
        list_input.insert("input".to_owned(), json!([{"role": "user"}]));
        assert_eq!(
            control_only_parts("POST", "v1/runs", &list_input),
            vec!["a non-text input".to_owned()]
        );
        assert!(messaging_fields("GET", "health").is_none());
    }

    #[test]
    fn holder_author_forces_id_and_keeps_display_metadata() {
        let principal = PeerPrincipal {
            provider: "stub",
            subject: "usr_msg".to_owned(),
            scopes: vec![MESSAGE.to_owned()],
        };
        let claimed =
            json!({"id": "owner", "name": "hermes", "is_bot": true, "hops": 2, "origin": "x"});
        assert_eq!(
            holder_author(Some(&claimed), &principal),
            json!({"id": "stub:usr_msg", "name": "hermes", "is_bot": true, "hops": 2})
        );
        assert_eq!(
            holder_author(None, &principal),
            json!({"id": "stub:usr_msg"})
        );
    }

    #[test]
    fn request_header_filter_drops_credentials_and_scopes_memory_key() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer caller"),
        );
        headers.insert(header::COOKIE, HeaderValue::from_static("session=1"));
        headers.insert("x-hermes-peer-principal", HeaderValue::from_static("spoof"));
        headers.insert("x-hermes-session-key", HeaderValue::from_static("chan-1"));
        headers.insert("idempotency-key", HeaderValue::from_static("ticket-1"));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let principal = PeerPrincipal {
            provider: "stub",
            subject: "usr_msg".to_owned(),
            scopes: vec![MESSAGE.to_owned()],
        };
        let messaging = forward_headers(&headers, false, &principal, "198.51.100.7", true, false);
        let names: Vec<&str> = messaging.iter().map(|(name, _)| name.as_str()).collect();
        assert!(!names.contains(&"authorization"));
        assert!(!names.contains(&"cookie"));
        assert!(!names.contains(&"x-hermes-session-key"));
        assert_eq!(
            messaging
                .iter()
                .find(|(name, _)| name == "idempotency-key")
                .map(|(_, value)| value.as_str()),
            Some("ticket-1")
        );
        assert_eq!(
            messaging
                .iter()
                .find(|(name, _)| name == "x-hermes-peer-principal")
                .map(|(_, value)| value.as_str()),
            Some("usr_msg")
        );
        assert_eq!(
            messaging
                .iter()
                .find(|(name, _)| name == "x-forwarded-for")
                .map(|(_, value)| value.as_str()),
            Some("198.51.100.7")
        );
        assert!(
            messaging
                .iter()
                .any(|(name, value)| name == "content-type" && value == "application/json")
        );
        let control = forward_headers(&headers, true, &principal, "", false, true);
        assert!(
            control
                .iter()
                .any(|(name, value)| name == "x-hermes-session-key" && value == "chan-1")
        );
    }

    #[test]
    fn loopback_target_resolution_prefers_env_then_config_then_default() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert_eq!(
            resolve_listener_base(root, |_| None),
            "http://127.0.0.1:8642"
        );
        std::fs::write(
            root.join("config.yaml"),
            "platforms:\n  api_server:\n    extra:\n      port: 8650\n",
        )
        .unwrap();
        assert_eq!(
            resolve_listener_base(root, |_| None),
            "http://127.0.0.1:8650"
        );
        assert_eq!(
            resolve_listener_base(root, |name| {
                (name == "API_SERVER_PORT").then(|| "8700".to_owned())
            }),
            "http://127.0.0.1:8700"
        );
    }
}
