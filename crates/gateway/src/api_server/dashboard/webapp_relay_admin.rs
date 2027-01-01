//! Webapp relay proxy routes (`/api/relay/{connection_id}/{path}` HTTP and WebSocket).
//!
//! Bounded port of `hermes_cli/web_routers/webapp_relay_proxy.py` and the reach half of
//! `hermes_cli/webapp_relay_target.py` + `gateway_connections_reach.py`: a signed-in Webapp page
//! forwards REST calls and sockets to a gateway saved in this machine's connection registry with
//! that connection's saved credential (token mode, OAuth bearer with one forced refresh on 401/at
//! expiry, or an SSH tunnel when available). Browser credentials and forwarding headers never
//! cross; responses keep only body-describing headers under a sandboxing CSP and same-gateway
//! redirects are rewritten under the relay prefix. Tests inject a deterministic HTTP/WS transport
//! seam; the default transport uses `reqwest` and `tokio-tungstenite` and is never exercised by
//! tests. Relayed HTTP bodies are buffered under bounded caps (no streaming), and pre-upgrade WS
//! failures answer HTTP 401/403/502 instead of Starlette's post-accept close codes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::ws::{Message as AxumMessage, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{
    CloseFrame as TungsteniteCloseFrame, WebSocketConfig,
};
use tokio_util::sync::CancellationToken;

use super::super::GatewayState;
use super::gateway_connections_admin::{self, RelayConnectionSnapshot, RelayOAuthTokens};
use super::{DashboardState, Principal, json_error, scope, webapp_admin, ws};

const PREFIX: &str = "/api/relay/";
const SESSION_TOKEN_HEADER: &str = "X-Hermes-Session-Token";
const MAX_RELAY_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RELAY_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_WS_FRAME_BYTES: usize = 384 * 1024 * 1024;
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_HTTP_TIMEOUT: Duration = Duration::from_secs(120);

const DROP_REQUEST: [&str; 18] = [
    "host",
    "cookie",
    "authorization",
    "origin",
    "referer",
    "x-hermes-session-token",
    "forwarded",
    "x-real-ip",
    "x-hermes-gateway-ticket",
    "x-hermes-window-ticket",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const KEEP_RESPONSE: [&str; 10] = [
    "content-type",
    "content-length",
    "content-encoding",
    "content-language",
    "content-disposition",
    "content-range",
    "accept-ranges",
    "vary",
    "retry-after",
    "location",
];

// ---------------------------------------------------------------------------
// Injectable transport seams
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct RelayHttpRequest {
    pub(super) method: String,
    pub(super) url: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub(super) struct RelayHttpResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(super) struct RelayWsDialRequest {
    pub(super) url: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) subprotocols: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RelayTransportError {
    Unreachable(String),
    TooLarge,
}

impl RelayTransportError {
    fn message(&self) -> String {
        match self {
            Self::Unreachable(message) => message.clone(),
            Self::TooLarge => "The gateway response was too large to relay.".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RelaySocketEvent {
    Text(String),
    Binary(Vec<u8>),
    Close { code: Option<u16>, reason: String },
}

#[async_trait]
pub(super) trait RelaySocket: Send {
    async fn send_text(&mut self, text: String) -> Result<(), ()>;
    async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ()>;
    async fn next(&mut self) -> Option<RelaySocketEvent>;
    async fn close(&mut self, code: u16, reason: String);
    fn subprotocol(&self) -> Option<String>;
}

#[async_trait]
pub(super) trait WebappRelayTransport: Send + Sync {
    async fn send_http(
        &self,
        request: RelayHttpRequest,
    ) -> Result<RelayHttpResponse, RelayTransportError>;
    async fn dial_ws(
        &self,
        request: RelayWsDialRequest,
    ) -> Result<Box<dyn RelaySocket>, RelayTransportError>;
}

/// Default transport: async `reqwest` with no redirects/proxies/cookies and a buffered response
/// cap, plus `tokio-tungstenite` with the upstream 384 MiB frame cap.
pub(super) struct DefaultWebappRelayTransport;

#[async_trait]
impl WebappRelayTransport for DefaultWebappRelayTransport {
    async fn send_http(
        &self,
        request: RelayHttpRequest,
    ) -> Result<RelayHttpResponse, RelayTransportError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(RELAY_CONNECT_TIMEOUT)
            .timeout(RELAY_HTTP_TIMEOUT)
            .build()
            .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
        let mut builder = client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes =
                chunk.map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
            if body.len().saturating_add(bytes.len()) > MAX_RELAY_RESPONSE_BYTES {
                return Err(RelayTransportError::TooLarge);
            }
            body.extend_from_slice(&bytes);
        }
        Ok(RelayHttpResponse {
            status,
            headers,
            body,
        })
    }

    async fn dial_ws(
        &self,
        request: RelayWsDialRequest,
    ) -> Result<Box<dyn RelaySocket>, RelayTransportError> {
        let mut client_request = request
            .url
            .as_str()
            .into_client_request()
            .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
        {
            let headers = client_request.headers_mut();
            for (name, value) in &request.headers {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
                let value = HeaderValue::from_str(value)
                    .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
                headers.insert(name, value);
            }
            if !request.subprotocols.is_empty()
                && let Ok(value) = HeaderValue::from_str(&request.subprotocols.join(", "))
            {
                headers.insert(header::SEC_WEBSOCKET_PROTOCOL, value);
            }
        }
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_WS_FRAME_BYTES);
        config.max_frame_size = Some(MAX_WS_FRAME_BYTES);
        let (stream, response) = tokio::time::timeout(
            RELAY_CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(client_request, Some(config), false),
        )
        .await
        .map_err(|_| RelayTransportError::Unreachable("Gateway socket dial timed out.".to_owned()))?
        .map_err(|error| RelayTransportError::Unreachable(error.to_string()))?;
        let subprotocol = response
            .headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Ok(Box::new(DefaultRelaySocket {
            stream,
            subprotocol,
        }))
    }
}

struct DefaultRelaySocket {
    stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    subprotocol: Option<String>,
}

#[async_trait]
impl RelaySocket for DefaultRelaySocket {
    async fn send_text(&mut self, text: String) -> Result<(), ()> {
        self.stream
            .send(WsMessage::Text(text.into()))
            .await
            .map_err(|_| ())
    }

    async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ()> {
        self.stream
            .send(WsMessage::Binary(bytes.into()))
            .await
            .map_err(|_| ())
    }

    async fn next(&mut self) -> Option<RelaySocketEvent> {
        loop {
            match self.stream.next().await? {
                Ok(WsMessage::Text(text)) => return Some(RelaySocketEvent::Text(text.to_string())),
                Ok(WsMessage::Binary(bytes)) => {
                    return Some(RelaySocketEvent::Binary(bytes.to_vec()));
                }
                Ok(WsMessage::Close(frame)) => {
                    let (code, reason) = match frame {
                        Some(frame) => (Some(u16::from(frame.code)), frame.reason.to_string()),
                        None => (None, String::new()),
                    };
                    return Some(RelaySocketEvent::Close { code, reason });
                }
                Ok(WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_)) => {}
                Err(_) => return None,
            }
        }
    }

    async fn close(&mut self, code: u16, reason: String) {
        let reason: String = reason.chars().take(120).collect();
        let frame = TungsteniteCloseFrame {
            code: code.into(),
            reason: reason.into(),
        };
        let _ = self.stream.send(WsMessage::Close(Some(frame))).await;
        let _ = self.stream.close(None).await;
    }

    fn subprotocol(&self) -> Option<String> {
        self.subprotocol.clone()
    }
}

// ---------------------------------------------------------------------------
// Live relayed socket registry (closed on connection removal/re-point)
// ---------------------------------------------------------------------------

struct RelaySocketRecord {
    connection_id: String,
    cancel: CancellationToken,
}

#[derive(Default)]
pub(super) struct RelaySocketRegistry {
    entries: Mutex<HashMap<u64, RelaySocketRecord>>,
    next_id: AtomicU64,
}

impl RelaySocketRegistry {
    fn register(&self, connection_id: String) -> (u64, CancellationToken) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                RelaySocketRecord {
                    connection_id,
                    cancel: cancel.clone(),
                },
            );
        (id, cancel)
    }

    fn unregister(&self, id: u64) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    fn close_connection(&self, connection_id: &str) -> usize {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closed = 0;
        for record in entries.values() {
            if record.connection_id == connection_id {
                record.cancel.cancel();
                closed += 1;
            }
        }
        closed
    }
}

struct RelaySocketGuard {
    dashboard: Arc<DashboardState>,
    id: u64,
}

impl Drop for RelaySocketGuard {
    fn drop(&mut self) {
        self.dashboard.relay_sockets.unregister(self.id);
    }
}

impl DashboardState {
    pub(super) fn webapp_relay_transport(&self) -> Arc<dyn WebappRelayTransport> {
        self.webapp_relay_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    pub(in crate::api_server::dashboard) fn set_webapp_relay_transport(
        &self,
        transport: Arc<dyn WebappRelayTransport>,
    ) {
        *self
            .webapp_relay_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = transport;
    }

    fn register_relay_socket(
        self: &Arc<Self>,
        connection_id: String,
    ) -> (RelaySocketGuard, CancellationToken) {
        let (id, cancel) = self.relay_sockets.register(connection_id);
        (
            RelaySocketGuard {
                dashboard: Arc::clone(self),
                id,
            },
            cancel,
        )
    }
}

pub(super) fn close_gateway_sockets(state: &GatewayState, connection_id: &str) -> usize {
    state
        .dashboard
        .relay_sockets
        .close_connection(connection_id)
}

// ---------------------------------------------------------------------------
// Paths / headers / redirect rewriting
// ---------------------------------------------------------------------------

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    let connection = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    upgrade && connection
}

pub(super) fn is_relay_ws_upgrade(path: &str, headers: &HeaderMap) -> bool {
    path.starts_with(PREFIX) && is_websocket_upgrade(headers)
}

fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&raw[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        if plus_as_space && bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_relay_connection(raw_path: &str) -> Option<String> {
    let index = raw_path.find(PREFIX)?;
    let rest = &raw_path[index + PREFIX.len()..];
    let connection_id = rest.split('/').next().unwrap_or("");
    if connection_id.is_empty() {
        None
    } else {
        Some(percent_decode(connection_id, false))
    }
}

fn filter_query(query: &str, drop: &[&str]) -> String {
    if drop.is_empty() || query.is_empty() {
        return query.to_owned();
    }
    query
        .split('&')
        .filter(|part| {
            let key = part.split('=').next().unwrap_or("");
            let decoded = percent_decode(key, true);
            !drop.contains(&decoded.as_str())
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn relay_target_path(
    raw_path: &str,
    query: Option<&str>,
    connection_id: &str,
    drop_query: &[&str],
) -> Option<String> {
    let lead = format!("{PREFIX}{connection_id}");
    let index = raw_path.find(&lead)?;
    let mut rest = &raw_path[index + lead.len()..];
    if rest.is_empty() {
        rest = "/";
    }
    if !rest.starts_with('/') || rest.starts_with("//") || rest.starts_with(PREFIX) {
        return None;
    }
    let query = filter_query(query.unwrap_or(""), drop_query);
    if query.is_empty() {
        Some(rest.to_owned())
    } else {
        Some(format!("{rest}?{query}"))
    }
}

fn query_map(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            map.entry(percent_decode(key, true))
                .or_insert_with(|| percent_decode(value, true));
        }
    }
    map
}

fn forwarded_request_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in headers.keys() {
        let lower = name.as_str().to_ascii_lowercase();
        if DROP_REQUEST.contains(&lower.as_str()) || lower.starts_with("x-forwarded-") {
            continue;
        }
        for value in headers.get_all(name) {
            let Ok(value) = value.to_str() else {
                continue;
            };
            out.push((name.as_str().to_owned(), value.to_owned()));
        }
    }
    out
}

fn without_dot_segments(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let mut kept: Vec<&str> = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        let lowered = segment.to_ascii_lowercase();
        if matches!(lowered.as_str(), ".." | ".%2e" | "%2e." | "%2e%2e") {
            kept.pop();
        } else if !matches!(lowered.as_str(), "." | "%2e") {
            kept.push(segment);
            continue;
        }
        if index + 1 == segments.len() {
            kept.push("");
        }
    }
    format!("/{}", kept.join("/"))
}

fn relayed_location(value: &str, gateway_url: &str, base: &str) -> Option<String> {
    let gateway_url = gateway_url.trim_end_matches('/');
    let mut value = value.to_owned();
    if value == gateway_url {
        value = "/".to_owned();
    } else if let Some(rest) = value.strip_prefix(gateway_url)
        && rest.starts_with('/')
    {
        value = rest.to_owned();
    }
    if !value.starts_with('/')
        || value.starts_with("//")
        || value.contains('\\')
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || (ch as u32) < 0x20 || (ch as u32) == 0x7f)
    {
        return None;
    }
    let end = value.find(['?', '#']).unwrap_or(value.len());
    Some(format!(
        "{base}{}{}",
        without_dot_segments(&value[..end]),
        &value[end..]
    ))
}

fn sendable_code(code: Option<u16>) -> u16 {
    match code {
        Some(code) if (1000..=4999).contains(&code) && !matches!(code, 1005 | 1006 | 1015) => code,
        _ => 1011,
    }
}

fn truncate_reason(reason: &str) -> String {
    reason.chars().take(120).collect()
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

// ---------------------------------------------------------------------------
// Saved-connection target resolution (token / oauth refresh / WS credential)
// ---------------------------------------------------------------------------

struct RelayTarget {
    label: String,
    base_url: String,
    headers: HashMap<String, String>,
    bearer: Option<String>,
}

async fn drop_oauth_tokens_async(root: std::path::PathBuf, connection_id: String) {
    let _ = tokio::task::spawn_blocking(move || {
        gateway_connections_admin::relay_drop_oauth_tokens(&root, &connection_id);
    })
    .await;
}

async fn read_relay_snapshot(
    root: std::path::PathBuf,
    connection_id: String,
) -> Result<Option<RelayConnectionSnapshot>, String> {
    tokio::task::spawn_blocking(move || {
        gateway_connections_admin::relay_snapshot(&root, &connection_id)
    })
    .await
    .map_err(|_| "Could not read saved gateways.".to_owned())?
}

async fn write_oauth_tokens_async(
    root: std::path::PathBuf,
    connection_id: String,
    tokens: Value,
    issued_by: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        gateway_connections_admin::relay_write_oauth_tokens(
            &root,
            &connection_id,
            tokens,
            &issued_by,
        )
    })
    .await
    .map_err(|_| "Could not save gateway sign-in.".to_owned())?
}

fn refresh_headers(extra: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = extra
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("content-type"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    headers
}

async fn resolve_relay_target(
    state: &GatewayState,
    transport: &Arc<dyn WebappRelayTransport>,
    connection_id: &str,
    rejected_bearer: Option<&str>,
) -> Result<Option<RelayTarget>, String> {
    if !webapp_admin::surface_policy(&state.dashboard.ui_surface()).gateway_connections {
        return Ok(None);
    }
    let root = gateway_connections_admin::relay_store_root(state);
    let Some(snapshot) = read_relay_snapshot(root.clone(), connection_id.to_owned()).await? else {
        return Ok(None);
    };
    match snapshot.kind.as_str() {
        "ssh" => {
            return Err("SSH tunnels are not available in this build.".to_owned());
        }
        "remote" | "cloud" => {}
        _ => return Ok(None),
    }
    let base_url = snapshot
        .base_url
        .clone()
        .ok_or_else(|| format!("\"{}\" has no gateway address.", snapshot.label))?;
    if snapshot.auth_mode == "oauth" {
        let Some(mut tokens): Option<RelayOAuthTokens> = snapshot.oauth.clone() else {
            return Err("Sign in to this gateway first.".to_owned());
        };
        let forced = rejected_bearer
            .is_some_and(|rejected| !rejected.is_empty() && rejected == tokens.access_token);
        let needs_refresh =
            tokens.expires_at <= 0 || now_secs() >= (tokens.expires_at as f64) - 60.0;
        if forced || needs_refresh {
            if tokens.refresh_token.is_empty() {
                drop_oauth_tokens_async(root.clone(), snapshot.connection_id.clone()).await;
                return Err("The sign-in expired; sign in again.".to_owned());
            }
            let token_base = if tokens.base_url.is_empty() {
                base_url.clone()
            } else {
                tokens.base_url.clone()
            };
            let refresh_url = format!("{}/auth/native/refresh", token_base.trim_end_matches('/'));
            let body = serde_json::to_vec(&json!({
                "refresh_token": tokens.refresh_token,
                "provider": tokens.provider,
            }))
            .map_err(|_| "Could not encode the sign-in refresh request.".to_owned())?;
            let response = transport
                .send_http(RelayHttpRequest {
                    method: "POST".to_owned(),
                    url: refresh_url,
                    headers: refresh_headers(&snapshot.headers),
                    body: Some(body),
                })
                .await
                .map_err(|error| {
                    format!(
                        "Could not reach {token_base} to renew the sign-in: {}",
                        error.message()
                    )
                })?;
            if response.status == 401 {
                drop_oauth_tokens_async(root.clone(), snapshot.connection_id.clone()).await;
                return Err("The gateway ended this sign-in; sign in again.".to_owned());
            }
            if response.status != 200 {
                return Err(format!(
                    "{token_base} could not renew the sign-in ({}).",
                    response.status
                ));
            }
            let parsed: Value = serde_json::from_slice(&response.body)
                .map_err(|_| "The gateway's token response has no access token.".to_owned())?;
            let rotated = gateway_connections_admin::relay_parse_oauth_token_response(&parsed)?;
            let access = rotated
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if access.is_empty() {
                return Err("The gateway's token response has no access token.".to_owned());
            }
            let issued_by = token_base.clone();
            if let Err(message) = write_oauth_tokens_async(
                root.clone(),
                snapshot.connection_id.clone(),
                rotated,
                issued_by,
            )
            .await
            {
                return Err(if message.contains("changed") {
                    "The connection changed while renewing its sign-in; sign in again.".to_owned()
                } else {
                    message
                });
            }
            tokens.access_token = access;
            tokens.base_url = token_base;
        }
        let mut headers = snapshot.headers.clone();
        headers.insert(
            "Authorization".to_owned(),
            format!("Bearer {}", tokens.access_token),
        );
        let base_url = if tokens.base_url.is_empty() {
            base_url
        } else {
            tokens.base_url.clone()
        };
        return Ok(Some(RelayTarget {
            label: snapshot.label,
            base_url,
            headers,
            bearer: Some(tokens.access_token),
        }));
    }
    if snapshot.token.is_empty() {
        return Err(format!(
            "{} has no saved credential. Edit it in Settings → Gateways.",
            snapshot.label
        ));
    }
    let mut headers = snapshot.headers.clone();
    headers.insert(SESSION_TOKEN_HEADER.to_owned(), snapshot.token.clone());
    Ok(Some(RelayTarget {
        label: snapshot.label,
        base_url,
        headers,
        bearer: None,
    }))
}

fn target_header<'a>(target: &'a RelayTarget, name: &str) -> Option<&'a str> {
    target
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

async fn post_json_with_headers(
    transport: &Arc<dyn WebappRelayTransport>,
    url: &str,
    headers: &HashMap<String, String>,
) -> Result<RelayHttpResponse, String> {
    let request = RelayHttpRequest {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        body: None,
    };
    transport
        .send_http(request)
        .await
        .map_err(|error| error.message())
}

async fn socket_credential(
    state: &GatewayState,
    transport: &Arc<dyn WebappRelayTransport>,
    connection_id: &str,
    target: &RelayTarget,
    target_path: &str,
) -> Result<(String, String), String> {
    let path_only = target_path.split('?').next().unwrap_or(target_path);
    if path_only == "/api/host-terminal" {
        let url = format!(
            "{}/api/webapp/socket-ticket?socket=host-terminal",
            target.base_url.trim_end_matches('/')
        );
        let response = post_json_with_headers(transport, &url, &target.headers).await?;
        if response.status != 200 {
            return Err(format!(
                "{} did not issue a host-terminal ticket ({}).",
                target.label, response.status
            ));
        }
        let parsed: Value = serde_json::from_slice(&response.body).unwrap_or_else(|_| json!({}));
        let ticket = parsed.get("ticket").and_then(Value::as_str).unwrap_or("");
        if ticket.is_empty() {
            return Err(format!(
                "{} did not issue a host-terminal ticket ({}).",
                target.label, response.status
            ));
        }
        return Ok(("ticket".to_owned(), ticket.to_owned()));
    }
    if let Some(bearer) = target.bearer.clone() {
        let url = format!(
            "{}/api/auth/ws-ticket",
            target.base_url.trim_end_matches('/')
        );
        let mut response = post_json_with_headers(transport, &url, &target.headers).await?;
        if response.status == 401 {
            let rotated = resolve_relay_target(state, transport, connection_id, Some(&bearer))
                .await?
                .ok_or_else(|| "The gateway ended this sign-in; sign in again.".to_owned())?;
            if rotated.base_url != target.base_url {
                return Err(
                    "The connection changed address while connecting; try again.".to_owned(),
                );
            }
            response = post_json_with_headers(transport, &url, &rotated.headers).await?;
        }
        if response.status != 200 {
            return Err(format!(
                "{} refused a socket ticket ({}).",
                target.base_url, response.status
            ));
        }
        let parsed: Value = serde_json::from_slice(&response.body).unwrap_or_else(|_| json!({}));
        let ticket = parsed.get("ticket").and_then(Value::as_str).unwrap_or("");
        if ticket.is_empty() {
            return Err(format!(
                "{} did not return a socket ticket.",
                target.base_url
            ));
        }
        return Ok(("ticket".to_owned(), ticket.to_owned()));
    }
    let token = target_header(target, SESSION_TOKEN_HEADER).unwrap_or("");
    if token.is_empty() {
        return Err(format!("{} has no saved credential.", target.label));
    }
    Ok(("token".to_owned(), token.to_owned()))
}

fn build_ws_dial_request(
    target: &RelayTarget,
    target_path: &str,
    credential: &(String, String),
    headers: &HeaderMap,
) -> Result<RelayWsDialRequest, String> {
    let parsed = reqwest::Url::parse(&target.base_url)
        .map_err(|_| format!("\"{}\" has an invalid gateway address.", target.label))?;
    let scheme = if parsed.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("\"{}\" has an invalid gateway address.", target.label))?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let netloc = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    let base_path = parsed.path().trim_end_matches('/');
    let joiner = if target_path.contains('?') { "&" } else { "?" };
    let url = format!(
        "{scheme}://{netloc}{base_path}{target_path}{joiner}{}={}",
        credential.0,
        super::percent_encode(&credential.1)
    );
    let origin = format!("{}://{netloc}", parsed.scheme());
    let mut dial_headers: Vec<(String, String)> = target
        .headers
        .iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization")
                && !name.eq_ignore_ascii_case(SESSION_TOKEN_HEADER)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    dial_headers.push(("Origin".to_owned(), origin));
    let mut subprotocols = Vec::new();
    for value in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(',') {
            let part = part.trim();
            if !part.is_empty() && !subprotocols.iter().any(|existing| existing == part) {
                subprotocols.push(part.to_owned());
            }
        }
    }
    Ok(RelayWsDialRequest {
        url,
        headers: dial_headers,
        subprotocols,
    })
}

// ---------------------------------------------------------------------------
// HTTP relay
// ---------------------------------------------------------------------------

fn relay_refusal(
    error: &str,
    connection_id: &str,
    detail: impl Into<String>,
    status: StatusCode,
) -> Response {
    (
        status,
        Json(json!({
            "error": error,
            "connection_id": connection_id,
            "detail": detail.into(),
        })),
    )
        .into_response()
}

fn fetch_site_refusal(headers: &HeaderMap) -> Option<Response> {
    let disallowed = headers
        .get_all("sec-fetch-site")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| !value.trim().eq_ignore_ascii_case("same-origin"));
    disallowed.then(|| {
        json_error(
            StatusCode::FORBIDDEN,
            "Relayed requests must come from this Webapp's own page.",
        )
    })
}

async fn send_upstream_http(
    transport: &Arc<dyn WebappRelayTransport>,
    target: &RelayTarget,
    method: &str,
    target_path: &str,
    browser_headers: &[(String, String)],
    body: Option<Vec<u8>>,
) -> Result<RelayHttpResponse, RelayTransportError> {
    let url = format!("{}{}", target.base_url.trim_end_matches('/'), target_path);
    let mut merged = browser_headers.to_vec();
    for (name, value) in &target.headers {
        if let Some(slot) = merged
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            slot.1 = value.clone();
        } else {
            merged.push((name.clone(), value.clone()));
        }
    }
    transport
        .send_http(RelayHttpRequest {
            method: method.to_owned(),
            url,
            headers: merged,
            body,
        })
        .await
}

async fn relay_http(state: GatewayState, request: Request) -> Response {
    if let Some(response) = fetch_site_refusal(request.headers()) {
        return response;
    }
    let uri = request.uri().clone();
    let method = request.method().clone();
    if !matches!(
        method,
        axum::http::Method::GET
            | axum::http::Method::HEAD
            | axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
            | axum::http::Method::OPTIONS
    ) {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let Some(connection_id) = parse_relay_connection(uri.path()) else {
        return json_error(StatusCode::BAD_REQUEST, "Not a route this relay carries");
    };
    let Some(target_path) = relay_target_path(uri.path(), uri.query(), &connection_id, &[]) else {
        return json_error(StatusCode::BAD_REQUEST, "Not a route this relay carries");
    };
    let prefix = webapp_admin::normalise_prefix(
        request
            .headers()
            .get("x-forwarded-prefix")
            .and_then(|value| value.to_str().ok()),
    );
    let browser_headers = forwarded_request_headers(request.headers());
    let body_bytes = match to_bytes(request.into_body(), MAX_RELAY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The relayed request body is too large.",
            );
        }
    };
    let has_body = !matches!(
        method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) || !body_bytes.is_empty();
    let body = has_body.then(|| body_bytes.to_vec());
    let transport = state.dashboard.webapp_relay_transport();
    let mut target = match resolve_relay_target(&state, &transport, &connection_id, None).await {
        Ok(Some(target)) => target,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "No such connection"),
        Err(detail) => {
            return relay_refusal(
                "relay_reconnect",
                &connection_id,
                detail,
                StatusCode::CONFLICT,
            );
        }
    };
    let method_text = method.as_str();
    let mut response = match send_upstream_http(
        &transport,
        &target,
        method_text,
        &target_path,
        &browser_headers,
        body.clone(),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => {
            return relay_refusal(
                "relay_unreachable",
                &connection_id,
                format!("{} is not reachable from this gateway.", target.label),
                StatusCode::BAD_GATEWAY,
            );
        }
    };
    if response.status == 401
        && let Some(bearer) = target.bearer.clone()
        && !has_body
    {
        let retry_target =
            match resolve_relay_target(&state, &transport, &connection_id, Some(&bearer)).await {
                Ok(Some(rotated)) if rotated.bearer.as_deref() != Some(bearer.as_str()) => rotated,
                _ => target.clone_for_retry(),
            };
        target = retry_target;
        response = match send_upstream_http(
            &transport,
            &target,
            method_text,
            &target_path,
            &browser_headers,
            None,
        )
        .await
        {
            Ok(response) => response,
            Err(_) => {
                return relay_refusal(
                    "relay_unreachable",
                    &connection_id,
                    format!("{} is not reachable from this gateway.", target.label),
                    StatusCode::BAD_GATEWAY,
                );
            }
        };
    }
    if response.status == 401 {
        return relay_refusal(
            "relay_reconnect",
            &connection_id,
            format!(
                "{} no longer accepts the saved credential. Update it in Settings → Gateways.",
                target.label
            ),
            StatusCode::CONFLICT,
        );
    }
    let base = format!("{prefix}{PREFIX}{connection_id}");
    let mut location = None;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("location") {
            location = Some(value.clone());
            break;
        }
    }
    if let Some(location) = location {
        let Some(rewritten) = relayed_location(&location, &target.base_url, &base) else {
            return relay_refusal(
                "relay_redirect",
                &connection_id,
                format!("{} redirected outside itself.", target.label),
                StatusCode::BAD_GATEWAY,
            );
        };
        response
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("location"));
        response.headers.push(("Location".to_owned(), rewritten));
    }
    let mut out = Response::new(Body::from(response.body));
    *out.status_mut() = StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let out_headers = out.headers_mut();
    let mut seen_location = false;
    for (name, value) in response.headers {
        let lower = name.to_ascii_lowercase();
        if lower == "location" {
            if seen_location {
                continue;
            }
            seen_location = true;
        } else if !KEEP_RESPONSE.contains(&lower.as_str()) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(&value) else {
            continue;
        };
        out_headers.append(name, value);
    }
    out_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    out_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out
}

impl RelayTarget {
    fn clone_for_retry(&self) -> Self {
        Self {
            label: self.label.clone(),
            base_url: self.base_url.clone(),
            headers: self.headers.clone(),
            bearer: self.bearer.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// WebSocket relay
// ---------------------------------------------------------------------------

async fn relay_ws(
    state: GatewayState,
    headers: HeaderMap,
    uri: Uri,
    mut upgrade: WebSocketUpgrade,
) -> Response {
    if !headers.contains_key(header::ORIGIN) {
        return ws::reject_auth("origin_required");
    }
    if !ws::websocket_origin_allowed(&headers) {
        return ws::reject_auth("origin_invalid");
    }
    let query = query_map(uri.query());
    let Some(ticket) = query
        .get("relay_ticket")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
    else {
        return ws::reject_auth("no_credential");
    };
    let claims = match state.dashboard.consume_ticket(ticket) {
        Ok(claims) => claims,
        Err(reason) => return ws::reject_auth(reason),
    };
    if claims.socket.as_deref() != Some("relay") {
        return ws::reject_auth("ticket_invalid");
    }
    if let Some(profile) = claims.profile.as_deref()
        && scope::resolve_requested(&state, Some(profile), false).is_err()
    {
        return ws::reject_auth("ticket_invalid");
    }
    let principal = Principal {
        provider: claims.provider,
        via_cookie: false,
        identity: claims.identity,
        session_id: claims.session_id,
    };
    let Some(connection_id) = parse_relay_connection(uri.path()) else {
        return ws::reject_auth("not_found");
    };
    let transport = state.dashboard.webapp_relay_transport();
    let target = match resolve_relay_target(&state, &transport, &connection_id, None).await {
        Ok(Some(target)) => target,
        Ok(None) => return ws::reject_auth("connection_unavailable"),
        Err(detail) => {
            return relay_refusal(
                "relay_reconnect",
                &connection_id,
                detail,
                StatusCode::CONFLICT,
            );
        }
    };
    let Some(target_path) = relay_target_path(
        uri.path(),
        uri.query(),
        &connection_id,
        &["relay_ticket", "ticket", "token"],
    ) else {
        return json_error(StatusCode::BAD_REQUEST, "Not a route this relay carries");
    };
    let credential =
        match socket_credential(&state, &transport, &connection_id, &target, &target_path).await {
            Ok(credential) => credential,
            Err(detail) => return json_error(StatusCode::BAD_GATEWAY, detail),
        };
    let dial_request = match build_ws_dial_request(&target, &target_path, &credential, &headers) {
        Ok(request) => request,
        Err(detail) => return json_error(StatusCode::BAD_REQUEST, detail),
    };
    let root = gateway_connections_admin::relay_store_root(&state);
    let named = gateway_connections_admin::relay_entry_identity(&root, &connection_id);
    let mut upstream = match transport.dial_ws(dial_request).await {
        Ok(socket) => socket,
        Err(_) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("{} could not open the relayed socket.", target.label),
            );
        }
    };
    let removed_mid_dial =
        gateway_connections_admin::relay_entry_identity(&root, &connection_id) != named;
    let dashboard = Arc::clone(&state.dashboard);
    let (guard, logout_cancel, remove_cancel) = if removed_mid_dial {
        (None, CancellationToken::new(), CancellationToken::new())
    } else {
        let (guard, remove_cancel) = dashboard.register_relay_socket(connection_id.clone());
        let (ws_guard, logout_cancel) = ws::register_connection(&state, &principal);
        (Some((ws_guard, guard)), logout_cancel, remove_cancel)
    };
    if let Some(subprotocol) = upstream.subprotocol() {
        upgrade = upgrade.protocols([subprotocol]);
    }
    upgrade
        .max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _guards = guard;
            let (mut sink, mut incoming) = socket.split();
            if removed_mid_dial {
                ws::send_close(&mut sink, 4404, "Gateway removed").await;
                upstream.close(4404, "Gateway removed".to_owned()).await;
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = logout_cancel.cancelled() => {
                        ws::send_close(&mut sink, 4401, "Signed out").await;
                        upstream.close(4401, "Signed out".to_owned()).await;
                        break;
                    }
                    _ = remove_cancel.cancelled() => {
                        ws::send_close(&mut sink, 4404, "Gateway removed").await;
                        upstream.close(4404, "Gateway removed".to_owned()).await;
                        break;
                    }
                    message = incoming.next() => {
                        match message {
                            Some(Ok(AxumMessage::Text(text))) => {
                                if upstream.send_text(text.as_str().to_owned()).await.is_err() {
                                    break;
                                }
                            }
                            Some(Ok(AxumMessage::Binary(bytes))) => {
                                if upstream.send_binary(bytes.to_vec()).await.is_err() {
                                    break;
                                }
                            }
                            Some(Ok(AxumMessage::Close(frame))) => {
                                let code = frame.as_ref().map(|frame| frame.code).unwrap_or(1000);
                                let mapped = if matches!(code, 1005 | 1006) { 1000 } else { sendable_code(Some(code)) };
                                let reason = frame.map(|frame| frame.reason.to_string()).unwrap_or_default();
                                upstream.close(mapped, truncate_reason(&reason)).await;
                                ws::send_close(&mut sink, mapped, &truncate_reason(&reason)).await;
                                break;
                            }
                            Some(Ok(AxumMessage::Ping(_) | AxumMessage::Pong(_))) => {}
                            Some(Err(_)) | None => break,
                        }
                    }
                    event = upstream.next() => {
                        match event {
                            Some(RelaySocketEvent::Text(text)) => {
                                if sink.send(AxumMessage::Text(text.into())).await.is_err() {
                                    break;
                                }
                            }
                            Some(RelaySocketEvent::Binary(bytes)) => {
                                if sink.send(AxumMessage::Binary(bytes.into())).await.is_err() {
                                    break;
                                }
                            }
                            Some(RelaySocketEvent::Close { code, reason }) => {
                                let mapped = sendable_code(code);
                                let reason = truncate_reason(&reason);
                                ws::send_close(&mut sink, mapped, &reason).await;
                                break;
                            }
                            None => {
                                ws::send_close(&mut sink, 1011, "Gateway socket closed").await;
                                break;
                            }
                        }
                    }
                }
            }
            upstream.close(1000, String::new()).await;
        })
}

// ---------------------------------------------------------------------------
// Dispatch and routes
// ---------------------------------------------------------------------------

async fn relay_dispatch(State(state): State<GatewayState>, request: Request) -> Response {
    if is_websocket_upgrade(request.headers()) {
        let (mut parts, _body) = request.into_parts();
        let headers = parts.headers.clone();
        let uri = parts.uri.clone();
        let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(upgrade) => upgrade,
            Err(_) => {
                return json_error(StatusCode::BAD_REQUEST, "Invalid WebSocket upgrade");
            }
        };
        return relay_ws(state, headers, uri, upgrade).await;
    }
    relay_http(state, request).await
}

pub(super) fn router() -> axum::Router<GatewayState> {
    axum::Router::new()
        .route(
            "/api/relay/{connection_id}",
            axum::routing::any(relay_dispatch),
        )
        .route(
            "/api/relay/{connection_id}/{*path}",
            axum::routing::any(relay_dispatch),
        )
}
