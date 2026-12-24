//! Remote MCP transports: Streamable HTTP and legacy HTTP+SSE.
//!
//! Bounded port of upstream `tools/mcp/transport.py` and `tools/mcp/errors.py` transport
//! pieces: fail-closed URL/header/TLS/proxy validation, configured headers plus OAuth bearer
//! tokens, `Mcp-Session-Id` handling, `MCP-Protocol-Version`, bounded JSON and SSE response
//! parsing, non-MCP content-type rejection, credential-error redaction, client certificates
//! (`client_cert`/`client_key`), `ssl_verify`, HTTP(S)_PROXY/NO_PROXY bypass and strict
//! cross-origin redirect blocking when `strict_redirect_headers` is set.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};
use tokio::task::JoinHandle;

use super::client::{McpError, PROTOCOL_VERSION, rpc_error_from};
use super::config::OAuthConfig;
use super::config::ServerConfig;
use super::content::sanitize_error;
use super::inbound::{InboundDispatcher, ReplySink};
use super::oauth::{self, TokenStorage};

/// Maximum wire body / SSE event payload accepted from a remote MCP server (10 MiB).
pub const MAX_HTTP_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 300;
const MCP_CONTENT_TYPES: [&str; 2] = ["application/json", "text/event-stream"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpTransport {
    StreamableHttp,
    Sse,
}

/// Validated remote connection inputs shared by both transports.
#[derive(Clone)]
struct RemoteEndpoint {
    server_name: String,
    url: String,
    headers: HeaderMap,
    oauth: Option<OAuthContext>,
    client: reqwest::Client,
    protocol_version: Arc<Mutex<String>>,
    explicit_protocol_version: bool,
}

#[derive(Clone)]
struct OAuthContext {
    storage: TokenStorage,
    config: OAuthConfig,
}

fn config_error(server_name: &str, message: impl AsRef<str>) -> McpError {
    McpError::Config(format!("MCP server '{server_name}': {}", message.as_ref()))
}

fn transport_error(server_name: &str, message: impl AsRef<str>) -> McpError {
    McpError::Transport(format!("MCP server '{server_name}': {}", message.as_ref()))
}

/// Validate a remote MCP URL exactly like upstream `_validate_remote_mcp_url`: trimmed
/// `http(s)://host`. Unresolved `${VAR}` placeholders fail closed naming the variable.
pub fn validate_remote_url(server_name: &str, url: &str) -> Result<String, McpError> {
    let stripped = url.trim();
    if stripped.is_empty() {
        return Err(config_error(server_name, "invalid URL: empty url"));
    }
    if stripped.contains(['\r', '\n', '\0']) {
        return Err(config_error(
            server_name,
            format!(
                "invalid URL '{}': control characters",
                oauth::redact_url(stripped)
            ),
        ));
    }
    if let Some(reference) = unresolved_env_ref(stripped) {
        return Err(config_error(
            server_name,
            format!(
                "{reference} in url/headers is not set in this profile's .env or secret source"
            ),
        ));
    }
    let parsed = reqwest::Url::parse(stripped).map_err(|error| {
        config_error(
            server_name,
            format!("invalid URL '{}': {error}", oauth::redact_url(stripped)),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(config_error(
            server_name,
            format!(
                "invalid URL '{}': scheme must be http or https, got '{}'",
                oauth::redact_url(stripped),
                parsed.scheme()
            ),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(config_error(
            server_name,
            format!(
                "invalid URL '{}': missing hostname",
                oauth::redact_url(stripped)
            ),
        ));
    }
    Ok(stripped.to_owned())
}

fn unresolved_env_ref(text: &str) -> Option<String> {
    let start = text.find("${")?;
    let rest = &text[start + 2..];
    let end = rest.find('}')?;
    let inner = rest[..end].trim();
    if inner.is_empty() {
        return None;
    }
    let name = inner.strip_prefix("env:").map(str::trim).unwrap_or(inner);
    Some(format!("${{{name}}}"))
}

fn secure_headers(
    server_name: &str,
    headers: &BTreeMap<String, String>,
) -> Result<HeaderMap, McpError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if let Some(reference) = unresolved_env_ref(value) {
            return Err(config_error(
                server_name,
                format!(
                    "{reference} in url/headers is not set in this profile's .env or secret source"
                ),
            ));
        }
        if value.contains(['\r', '\n', '\0']) {
            return Err(config_error(
                server_name,
                format!("invalid header '{name}': newline/control characters are not allowed"),
            ));
        }
        let header_name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|error| {
            config_error(
                server_name,
                format!("invalid header name '{name}': {error}"),
            )
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|error| {
            config_error(
                server_name,
                format!("invalid value for header '{name}': {error}"),
            )
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

fn resolve_client_identity(
    server_name: &str,
    config: &ServerConfig,
) -> Result<Option<reqwest::Identity>, McpError> {
    if config.client_cert.is_none() && config.client_key.is_none() {
        return Ok(None);
    }
    if config.client_cert_passphrase.is_some() {
        return Err(config_error(
            server_name,
            "client_cert passphrase/encrypted keys are not supported by the Rust TLS backend; use an unencrypted key",
        ));
    }
    let expand = |raw: &str, label: &str| -> Result<std::path::PathBuf, McpError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(config_error(
                server_name,
                format!("{label} must be a non-empty string path"),
            ));
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_default();
            std::path::PathBuf::from(home).join(rest)
        } else {
            std::path::PathBuf::from(trimmed)
        };
        if !expanded.is_file() {
            return Err(config_error(
                server_name,
                format!("{label} not found at '{}'", expanded.display()),
            ));
        }
        Ok(expanded)
    };
    let cert_path = match config.client_cert.as_deref() {
        Some(path) => expand(path, "client_cert")?,
        None => {
            return Err(config_error(server_name, "client_key requires client_cert"));
        }
    };
    let mut pem = std::fs::read(&cert_path).map_err(|error| {
        config_error(
            server_name,
            format!(
                "could not read client_cert '{}': {error}",
                cert_path.display()
            ),
        )
    })?;
    if let Some(key) = config.client_key.as_deref() {
        let key_path = expand(key, "client_key")?;
        let key = std::fs::read(&key_path).map_err(|error| {
            config_error(
                server_name,
                format!(
                    "could not read client_key '{}': {error}",
                    key_path.display()
                ),
            )
        })?;
        pem.push(b'\n');
        pem.extend_from_slice(&key);
    }
    reqwest::Identity::from_pem(&pem)
        .map(Some)
        .map_err(|error| {
            config_error(
                server_name,
                format!("invalid client certificate/key PEM: {error}"),
            )
        })
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

fn host_matches_no_proxy(url: &reqwest::Url, no_proxy: &str) -> bool {
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let port = url.port_or_known_default();
    for entry in no_proxy.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (pattern, entry_port) = match entry.rsplit_once(':') {
            Some((pattern, port_text))
                if !pattern.contains(':') && port_text.chars().all(|ch| ch.is_ascii_digit()) =>
            {
                (pattern, port_text.parse::<u16>().ok())
            }
            _ => (entry, None),
        };
        if entry_port.is_some() && entry_port != port {
            continue;
        }
        let pattern = pattern.trim_start_matches('.').to_ascii_lowercase();
        if host == pattern || host.ends_with(&format!(".{pattern}")) {
            return true;
        }
    }
    false
}

/// Select the proxy URL for `url` from an explicit map of environment variables. Loopback
/// hosts and `no_proxy` matches bypass the proxy (upstream `_mcp_proxy_mounts`).
pub fn proxy_for_url(url: &reqwest::Url, env: &BTreeMap<String, String>) -> Option<String> {
    let host = url.host_str()?;
    if host.is_empty() || is_loopback_host(host) {
        return None;
    }
    let lookup = |name: &str| -> Option<String> {
        env.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    if let Some(no_proxy) = lookup("no_proxy").or_else(|| lookup("NO_PROXY"))
        && host_matches_no_proxy(url, &no_proxy)
    {
        return None;
    }
    let scheme_key = if url.scheme() == "https" {
        "https_proxy"
    } else {
        "http_proxy"
    };
    lookup(scheme_key)
        .or_else(|| lookup("all_proxy"))
        .or_else(|| lookup("ALL_PROXY"))
}

fn build_reqwest_client(
    server_name: &str,
    url: &str,
    config: &ServerConfig,
) -> Result<reqwest::Client, McpError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(config.connect_timeout)
        .danger_accept_invalid_certs(!config.ssl_verify);
    if let Some(identity) = resolve_client_identity(server_name, config)? {
        builder = builder.identity(identity);
    }
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| config_error(server_name, format!("invalid URL: {error}")))?;
    let proxy = if let Some(proxy) = config
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(reference) = unresolved_env_ref(proxy) {
            return Err(config_error(
                server_name,
                format!("{reference} in proxy is not set in this profile's .env or secret source"),
            ));
        }
        let validated = validate_remote_url(server_name, proxy).map_err(|_| {
            config_error(
                server_name,
                format!("invalid proxy URL '{}'", oauth::redact_url(proxy)),
            )
        })?;
        Some(validated)
    } else {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        proxy_for_url(&parsed, &env)
    };
    if let Some(proxy) = proxy {
        if !proxy.to_ascii_lowercase().starts_with("http://")
            && !proxy.to_ascii_lowercase().starts_with("https://")
        {
            return Err(config_error(
                server_name,
                format!(
                    "unsupported proxy URL '{}': only http(s) proxies are supported",
                    oauth::redact_url(&proxy)
                ),
            ));
        }
        let reqwest_proxy = reqwest::Proxy::all(&proxy).map_err(|error| {
            config_error(
                server_name,
                format!("invalid proxy URL '{}': {error}", oauth::redact_url(&proxy)),
            )
        })?;
        builder = builder.proxy(reqwest_proxy);
    } else {
        builder = builder.no_proxy();
    }
    // Mitigate SSRF redirects: always strip credentials across origins (reqwest does this for
    // Authorization); when strict_redirect_headers is configured refuse cross-origin hops.
    let origin = (
        parsed.scheme().to_owned(),
        parsed.host_str().unwrap_or_default().to_ascii_lowercase(),
        parsed.port_or_known_default(),
    );
    let strict = config.strict_redirect_headers;
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        let next = attempt.url();
        let next_origin = (
            next.scheme().to_owned(),
            next.host_str().unwrap_or_default().to_ascii_lowercase(),
            next.port_or_known_default(),
        );
        if next_origin != origin {
            if strict {
                return attempt.error("cross-origin redirect blocked by strict_redirect_headers");
            }
            return attempt.follow();
        }
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        attempt.follow()
    });
    builder = builder.redirect(policy);
    builder
        .build()
        .map_err(|error| config_error(server_name, format!("could not build HTTP client: {error}")))
}

impl RemoteEndpoint {
    fn new(server_name: &str, config: &ServerConfig, url: &str) -> Result<Self, McpError> {
        let validated_url = validate_remote_url(server_name, url)?;
        config
            .http_transport()
            .map_err(|message| config_error(server_name, message))?;
        if let Some(auth) = config.auth.as_deref() {
            let auth = auth.trim().to_ascii_lowercase();
            if !matches!(auth.as_str(), "" | "oauth" | "header" | "none") {
                return Err(config_error(
                    server_name,
                    format!("unsupported auth method '{auth}' (expected oauth or header)"),
                ));
            }
        }
        if config.is_oauth()
            && config
                .oauth
                .client_secret
                .as_deref()
                .is_some_and(|s| s.contains(['\r', '\n']))
        {
            return Err(config_error(server_name, "invalid oauth secret"));
        }
        let headers = secure_headers(server_name, &config.headers)?;
        let client = build_reqwest_client(server_name, &validated_url, config)?;
        let configured_protocol_version = config
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("mcp-protocol-version"))
            .map(|(_, value)| value.clone());
        let explicit_protocol_version = configured_protocol_version.is_some();
        let protocol_version = Arc::new(Mutex::new(
            configured_protocol_version.unwrap_or_else(|| PROTOCOL_VERSION.to_owned()),
        ));
        let oauth = if config.is_oauth() {
            Some(OAuthContext {
                storage: TokenStorage::new(server_name, config.hermes_home.as_deref()),
                config: config.oauth.clone(),
            })
        } else {
            None
        };
        Ok(Self {
            server_name: server_name.to_owned(),
            url: validated_url,
            headers,
            oauth,
            client,
            protocol_version,
            explicit_protocol_version,
        })
    }

    fn protocol_version(&self) -> String {
        self.protocol_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Update the `MCP-Protocol-Version` header after negotiation; an explicitly configured
    /// header wins (upstream seeds from the handshake only when not user-overridden).
    fn set_protocol_version(&self, version: &str) {
        if !self.explicit_protocol_version && !version.trim().is_empty() {
            *self
                .protocol_version
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = version.trim().to_owned();
        }
    }

    fn oauth_can_refresh(&self) -> bool {
        self.oauth.as_ref().is_some_and(|oauth| {
            oauth
                .storage
                .load_tokens()
                .and_then(|token| token.refresh_token)
                .is_some_and(|token| !token.is_empty())
        })
    }

    fn auth_rejection_refreshable(&self, error: &McpError) -> bool {
        self.oauth_can_refresh() && error.is_auth_error()
    }

    async fn auth_headers_async(
        &self,
        timeout: Duration,
        force_refresh: bool,
    ) -> Result<HeaderMap, McpError> {
        let mut headers = self.headers.clone();
        if let Some(oauth) = &self.oauth {
            let token = oauth::access_token(
                &oauth.storage,
                &self.url,
                &oauth.config,
                &self.client,
                timeout,
                force_refresh,
            )
            .await
            .map_err(|message| config_error(&self.server_name, message))?;
            let value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                config_error(
                    &self.server_name,
                    "OAuth access token is not a valid header value",
                )
            })?;
            headers.insert(AUTHORIZATION, value);
        }
        Ok(headers)
    }

    fn redact(&self, text: &str) -> String {
        let mut redacted = sanitize_error(text);
        for value in self.headers.values() {
            if let Ok(text_value) = value.to_str() {
                let trimmed = text_value.trim();
                if trimmed.len() >= 4 {
                    redacted = redacted.replace(trimmed, "***");
                }
            }
        }
        if let Some(oauth) = &self.oauth
            && let Some(token) = oauth.storage.load_tokens()
        {
            if !token.access_token.is_empty() {
                redacted = redacted.replace(&token.access_token, "***");
            }
            if let Some(refresh) = token
                .refresh_token
                .as_deref()
                .filter(|value| !value.is_empty())
            {
                redacted = redacted.replace(refresh, "***");
            }
        }
        redacted
    }
}

fn content_type_base(headers: &HeaderMap) -> String {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn redact_url_text(url: &str) -> String {
    oauth::redact_url(url)
}

fn http_rejection(endpoint: &RemoteEndpoint, method: &str, status: u16, body: &str) -> McpError {
    let body = body.trim();
    let shown_body: String = endpoint
        .redact(body)
        .chars()
        .take(MAX_ERROR_BODY_CHARS)
        .collect();
    let url = redact_url_text(&endpoint.url);
    let detail = if shown_body.is_empty() {
        format!("HTTP {status} from {method} {url}")
    } else {
        format!("HTTP {status} from {method} {url}: {shown_body}")
    };
    if matches!(status, 401 | 403) {
        if endpoint.oauth.is_some() {
            McpError::Config(format!(
                "MCP server '{}': authentication failed ({}); run `hermes mcp login {}`",
                endpoint.server_name, detail, endpoint.server_name
            ))
        } else {
            McpError::Config(format!(
                "MCP server '{}': credentials rejected ({}); update the Authorization header or token for this server in config.yaml or .env",
                endpoint.server_name, detail
            ))
        }
    } else if status == 404 {
        McpError::Closed(format!(
            "MCP server '{}': session expired or endpoint not found ({}); transport is closed",
            endpoint.server_name, detail
        ))
    } else {
        transport_error(
            &endpoint.server_name,
            format!("{method} connect failed ({detail})"),
        )
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    limit: usize,
    url_for_error: &str,
) -> Result<Vec<u8>, McpError> {
    if let Some(length) = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        && length > limit as u64
    {
        return Err(McpError::Protocol(format!(
            "MCP HTTP response declares Content-Length {length} > {limit} bytes cap (from {})",
            redact_url_text(url_for_error)
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        McpError::Transport(format!(
            "read MCP HTTP body from {} failed: {error}",
            redact_url_text(url_for_error)
        ))
    })? {
        if body.len() + chunk.len() > limit {
            return Err(McpError::Protocol(format!(
                "MCP HTTP response exceeded {limit} bytes cap (from {})",
                redact_url_text(url_for_error)
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Parse `text/event-stream` text into `(event, data)` pairs.
fn parse_sse_text(text: &str) -> Vec<(String, String)> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut events = Vec::new();
    let mut event_type = String::from("message");
    let mut data_lines: Vec<String> = Vec::new();
    for line in normalized.split('\n') {
        if line.is_empty() {
            if !data_lines.is_empty() {
                events.push((std::mem::take(&mut event_type), data_lines.join("\n")));
            }
            event_type = "message".to_owned();
            data_lines.clear();
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => event_type = value.to_owned(),
            "data" => data_lines.push(value.to_owned()),
            _ => {}
        }
    }
    if !data_lines.is_empty() {
        events.push((event_type, data_lines.join("\n")));
    }
    events
}

async fn handle_streamable_response_event(
    data: &str,
    endpoint: &RemoteEndpoint,
    expected_id: u64,
    dispatcher: &Arc<InboundDispatcher>,
    reply_sink: &Arc<dyn ReplySink>,
) -> Result<Option<Value>, McpError> {
    let value: Value = serde_json::from_str(data).map_err(|error| {
        McpError::Protocol(format!(
            "invalid JSON-RPC SSE event from MCP server '{}': {error}",
            endpoint.server_name
        ))
    })?;
    for message in find_response_messages(&value) {
        if message.get("method").is_some() {
            dispatcher
                .dispatch_message(message, Arc::clone(reply_sink))
                .await;
            continue;
        }
        if let Some(result) = result_for_id(std::slice::from_ref(&message), expected_id) {
            return match result {
                Ok(value) => Ok(Some(value)),
                Err(error) => Err(error),
            };
        }
    }
    Ok(None)
}

async fn read_streamable_sse_response(
    mut response: reqwest::Response,
    endpoint: &RemoteEndpoint,
    expected_id: u64,
    limit: usize,
    dispatcher: &Arc<InboundDispatcher>,
    reply_sink: &Arc<dyn ReplySink>,
    last_event_id: &Mutex<Option<String>>,
) -> Result<Value, McpError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut event_type = String::from("message");
    let mut data_lines: Vec<String> = Vec::new();
    let mut event_id: Option<String> = None;
    let mut total = 0usize;
    let process_event = |event_type: &mut String,
                         data_lines: &mut Vec<String>,
                         event_id: &mut Option<String>|
     -> Option<String> {
        *event_type = "message".to_owned();
        if data_lines.is_empty() {
            event_id.take();
            return None;
        }
        let data = data_lines.join("\n");
        data_lines.clear();
        if let Some(id) = event_id.take() {
            *last_event_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        }
        (!data.trim().is_empty()).then_some(data)
    };
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            McpError::Transport(format!(
                "read MCP HTTP SSE response from {} failed: {error}",
                redact_url_text(&endpoint.url)
            ))
        })?;
        let Some(chunk) = chunk else { break };
        total += chunk.len();
        if total > limit {
            return Err(McpError::Protocol(format!(
                "MCP HTTP SSE response exceeded {limit} bytes cap (from {})",
                redact_url_text(&endpoint.url)
            )));
        }
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let mut line_bytes: Vec<u8> = buffer.drain(..=position).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if line.is_empty() {
                if let Some(data) = process_event(&mut event_type, &mut data_lines, &mut event_id) {
                    if let Some(value) = handle_streamable_response_event(
                        &data,
                        endpoint,
                        expected_id,
                        dispatcher,
                        reply_sink,
                    )
                    .await?
                    {
                        return Ok(value);
                    }
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => event_type = value.to_owned(),
                "data" => data_lines.push(value.to_owned()),
                "id" => event_id = Some(value.to_owned()),
                _ => {}
            }
        }
    }
    if let Some(data) = process_event(&mut event_type, &mut data_lines, &mut event_id)
        && let Some(value) =
            handle_streamable_response_event(&data, endpoint, expected_id, dispatcher, reply_sink)
                .await?
    {
        return Ok(value);
    }
    Err(McpError::Protocol(format!(
        "MCP server '{}' SSE stream ended without a response to request {expected_id}",
        endpoint.server_name
    )))
}

fn find_response_messages(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Object(_) => vec![value.clone()],
        _ => Vec::new(),
    }
}

fn result_for_id(messages: &[Value], expected_id: u64) -> Option<Result<Value, McpError>> {
    for message in messages {
        let id = message.get("id");
        if id.and_then(Value::as_u64) != Some(expected_id)
            && id.and_then(Value::as_str) != Some(&expected_id.to_string())
        {
            continue;
        }
        if message.get("method").is_some() {
            continue;
        }
        if let Some(error) = message.get("error") {
            return Some(Err(rpc_error_from(error)));
        }
        return Some(Ok(message.get("result").cloned().unwrap_or(Value::Null)));
    }
    None
}

async fn parse_json_rpc_payload(
    endpoint: &RemoteEndpoint,
    bytes: &[u8],
    content_type: &str,
    expected_id: Option<u64>,
    dispatcher: &Arc<InboundDispatcher>,
    reply_sink: &Arc<dyn ReplySink>,
) -> Result<Option<Value>, McpError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    if content_type == "text/event-stream" {
        let text = String::from_utf8_lossy(bytes);
        let mut last_response = None;
        for (_event, data) in parse_sse_text(&text) {
            if data.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&data).map_err(|error| {
                McpError::Protocol(format!(
                    "invalid JSON-RPC SSE event from MCP server '{}': {error}",
                    endpoint.server_name
                ))
            })?;
            for message in find_response_messages(&value) {
                if message.get("method").is_some() {
                    dispatcher
                        .dispatch_message(message, Arc::clone(reply_sink))
                        .await;
                    continue;
                }
                if message.get("id").is_some() {
                    if let Some(expected) = expected_id {
                        if let Some(result) =
                            result_for_id(std::slice::from_ref(&message), expected)
                        {
                            return match result {
                                Ok(value) => Ok(Some(value)),
                                Err(error) => Err(error),
                            };
                        }
                    } else {
                        last_response = Some(message);
                    }
                }
            }
        }
        if let Some(expected) = expected_id {
            return Err(McpError::Protocol(format!(
                "MCP server '{}' SSE stream ended without a response to request {expected}",
                endpoint.server_name
            )));
        }
        return Ok(last_response.and_then(|message| {
            message
                .get("result")
                .cloned()
                .or_else(|| message.get("error").cloned())
        }));
    }
    if !content_type.is_empty() && !MCP_CONTENT_TYPES.contains(&content_type) {
        return Err(config_error(
            &endpoint.server_name,
            format!(
                "at {} returned Content-Type '{content_type}', not an MCP response (expected one of: {}). The URL most likely points at a web page rather than an MCP endpoint — check it resolves to a Streamable HTTP / SSE endpoint.",
                redact_url_text(&endpoint.url),
                MCP_CONTENT_TYPES.join(", ")
            ),
        ));
    }
    let text = String::from_utf8_lossy(bytes);
    let value: Value = serde_json::from_str(text.trim()).map_err(|error| {
        McpError::Protocol(format!(
            "invalid JSON-RPC response from MCP server '{}': {error}",
            endpoint.server_name
        ))
    })?;
    let messages = find_response_messages(&value);
    for message in &messages {
        if message.get("method").is_some() {
            dispatcher
                .dispatch_message(message.clone(), Arc::clone(reply_sink))
                .await;
        }
    }
    if let Some(expected) = expected_id {
        if let Some(result) = result_for_id(&messages, expected) {
            return result.map(Some);
        }
        return Err(McpError::Protocol(format!(
            "MCP server '{}' response did not match request id {expected}",
            endpoint.server_name
        )));
    }
    Ok(Some(value))
}

fn build_rpc_message(id: Option<u64>, method: &str, params: Option<Value>) -> Value {
    let mut message = serde_json::Map::new();
    message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    if let Some(id) = id {
        message.insert("id".to_owned(), json!(id));
    }
    message.insert("method".to_owned(), Value::String(method.to_owned()));
    if let Some(params) = params {
        message.insert("params".to_owned(), params);
    }
    Value::Object(message)
}

struct HttpReplySink {
    endpoint: RemoteEndpoint,
    session_id: Arc<AsyncMutex<Option<String>>>,
}

async fn streamable_post_response(
    endpoint: &RemoteEndpoint,
    session_id: &Arc<AsyncMutex<Option<String>>>,
    message: &Value,
    force_refresh: bool,
) -> Result<(), McpError> {
    let timeout = Duration::from_secs(30);
    let headers = endpoint.auth_headers_async(timeout, force_refresh).await?;
    let protocol_version = endpoint.protocol_version();
    let mut request = endpoint
        .client
        .post(&endpoint.url)
        .headers(headers)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", protocol_version)
        .timeout(timeout)
        .json(message);
    if let Some(session) = session_id.lock().await.clone() {
        request = request.header("Mcp-Session-Id", session);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            McpError::Timeout {
                method: "MCP response POST".to_owned(),
                timeout,
            }
        } else {
            transport_error(
                &endpoint.server_name,
                format!("POST {} failed: {error}", redact_url_text(&endpoint.url)),
            )
        }
    })?;
    if let Some(session) = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        *session_id.lock().await = Some(session.to_owned());
    }
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        return Err(http_rejection(endpoint, "POST", status, &body));
    }
    let _ = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url).await;
    Ok(())
}

#[async_trait]
impl ReplySink for HttpReplySink {
    async fn send_reply(&self, message: Value) -> Result<(), McpError> {
        match streamable_post_response(&self.endpoint, &self.session_id, &message, false).await {
            Err(error) if self.endpoint.auth_rejection_refreshable(&error) => {
                streamable_post_response(&self.endpoint, &self.session_id, &message, true).await
            }
            other => other,
        }
    }
}

struct StreamableHttpShared {
    endpoint: RemoteEndpoint,
    session_id: Arc<AsyncMutex<Option<String>>>,
    dispatcher: Arc<InboundDispatcher>,
    reply_sink: Arc<dyn ReplySink>,
    last_event_id: Mutex<Option<String>>,
    get_disabled: AtomicBool,
    closed: AtomicBool,
}

/// Streamable HTTP transport (one POST per JSON-RPC message, optional `Mcp-Session-Id`, plus the
/// optional server→client GET SSE stream with `Last-Event-ID` resume).
pub struct StreamableHttpTransport {
    shared: Arc<StreamableHttpShared>,
    background: AsyncMutex<Option<JoinHandle<()>>>,
}

async fn streamable_post_inner(
    endpoint: &RemoteEndpoint,
    session_id: &Arc<AsyncMutex<Option<String>>>,
    dispatcher: &Arc<InboundDispatcher>,
    reply_sink: &Arc<dyn ReplySink>,
    last_event_id: &Mutex<Option<String>>,
    message: &Value,
    timeout: Duration,
    force_refresh: bool,
) -> Result<Option<Value>, McpError> {
    let headers = endpoint.auth_headers_async(timeout, force_refresh).await?;
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let protocol_version = endpoint.protocol_version();
    let mut request = endpoint
        .client
        .post(&endpoint.url)
        .headers(headers)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", protocol_version)
        .timeout(timeout)
        .json(message);
    if let Some(session) = session_id.lock().await.clone() {
        request = request.header("Mcp-Session-Id", session);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            McpError::Timeout {
                method: method.clone(),
                timeout,
            }
        } else {
            transport_error(
                &endpoint.server_name,
                format!("POST {} failed: {error}", redact_url_text(&endpoint.url)),
            )
        }
    })?;
    if let Some(session) = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        *session_id.lock().await = Some(session.to_owned());
    }
    let status = response.status().as_u16();
    let content_type = content_type_base(response.headers());
    if !(200..300).contains(&status) {
        let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        return Err(http_rejection(endpoint, "POST", status, &body));
    }
    let expected_id = message.get("id").and_then(Value::as_u64);
    if expected_id.is_none() && status == 202 {
        return Ok(None);
    }
    if let Some(expected) = expected_id
        && content_type == "text/event-stream"
    {
        return read_streamable_sse_response(
            response,
            endpoint,
            expected,
            MAX_HTTP_BODY_BYTES,
            dispatcher,
            reply_sink,
            last_event_id,
        )
        .await
        .map(Some);
    }
    let bytes = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url).await?;
    parse_json_rpc_payload(
        endpoint,
        &bytes,
        &content_type,
        expected_id,
        dispatcher,
        reply_sink,
    )
    .await
}

async fn open_streamable_get_once(
    endpoint: &RemoteEndpoint,
    session_id: &Arc<AsyncMutex<Option<String>>>,
    last_event_id: &Mutex<Option<String>>,
    force_refresh: bool,
) -> Result<Option<reqwest::Response>, McpError> {
    let headers = endpoint
        .auth_headers_async(Duration::from_secs(10), force_refresh)
        .await?;
    let protocol_version = endpoint.protocol_version();
    let mut request = endpoint
        .client
        .get(&endpoint.url)
        .headers(headers)
        .header(ACCEPT, "text/event-stream")
        .header("MCP-Protocol-Version", protocol_version);
    if let Some(session) = session_id.lock().await.clone() {
        request = request.header("Mcp-Session-Id", session);
    }
    if let Some(last) = last_event_id
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        request = request.header("Last-Event-ID", last);
    }
    let send = request.send();
    let response = tokio::time::timeout(Duration::from_secs(30), send)
        .await
        .map_err(|_| McpError::Timeout {
            method: "GET SSE stream".to_owned(),
            timeout: Duration::from_secs(30),
        })?
        .map_err(|error| {
            transport_error(
                &endpoint.server_name,
                format!("GET {} failed: {error}", redact_url_text(&endpoint.url)),
            )
        })?;
    let status = response.status().as_u16();
    if status == 405 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        return Err(http_rejection(endpoint, "GET", status, &body));
    }
    let content_type = content_type_base(response.headers());
    if !content_type.is_empty() && content_type != "text/event-stream" {
        return Err(config_error(
            &endpoint.server_name,
            format!(
                "at {} returned Content-Type '{content_type}', not an MCP SSE stream (expected text/event-stream)",
                redact_url_text(&endpoint.url)
            ),
        ));
    }
    Ok(Some(response))
}

async fn open_streamable_get(
    endpoint: &RemoteEndpoint,
    session_id: &Arc<AsyncMutex<Option<String>>>,
    last_event_id: &Mutex<Option<String>>,
) -> Result<Option<reqwest::Response>, McpError> {
    match open_streamable_get_once(endpoint, session_id, last_event_id, false).await {
        Err(error) if endpoint.auth_rejection_refreshable(&error) => {
            open_streamable_get_once(endpoint, session_id, last_event_id, true).await
        }
        other => other,
    }
}

async fn read_streamable_get_stream(
    mut response: reqwest::Response,
    shared: Arc<StreamableHttpShared>,
) -> Result<(), McpError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut event_type = String::from("message");
    let mut data_lines: Vec<String> = Vec::new();
    let mut event_id: Option<String> = None;
    let handle_event = |event_type: &mut String,
                        data_lines: &mut Vec<String>,
                        event_id: &mut Option<String>|
     -> Option<String> {
        *event_type = "message".to_owned();
        if data_lines.is_empty() {
            event_id.take();
            return None;
        }
        let data = data_lines.join("\n");
        data_lines.clear();
        if let Some(id) = event_id.take() {
            *shared
                .last_event_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        }
        (!data.trim().is_empty()).then_some(data)
    };
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            McpError::Transport(format!(
                "read MCP HTTP GET stream from {} failed: {error}",
                redact_url_text(&shared.endpoint.url)
            ))
        })?;
        let Some(chunk) = chunk else {
            if let Some(data) = handle_event(&mut event_type, &mut data_lines, &mut event_id) {
                if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    for message in find_response_messages(&value) {
                        if message.get("method").is_some() {
                            shared
                                .dispatcher
                                .dispatch_message(message, Arc::clone(&shared.reply_sink))
                                .await;
                        }
                    }
                }
            }
            return Ok(());
        };
        if shared.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let mut line_bytes: Vec<u8> = buffer.drain(..=position).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            if line_bytes.len() > 1024 * 1024 {
                return Err(McpError::Protocol("MCP SSE line exceeds 1 MiB".to_owned()));
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if line.is_empty() {
                if let Some(data) = handle_event(&mut event_type, &mut data_lines, &mut event_id) {
                    let value: Value = serde_json::from_str(&data).map_err(|error| {
                        McpError::Protocol(format!(
                            "invalid JSON-RPC SSE event from MCP server '{}': {error}",
                            shared.endpoint.server_name
                        ))
                    })?;
                    for message in find_response_messages(&value) {
                        if message.get("method").is_some() {
                            shared
                                .dispatcher
                                .dispatch_message(message, Arc::clone(&shared.reply_sink))
                                .await;
                        }
                    }
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => event_type = value.to_owned(),
                "data" => data_lines.push(value.to_owned()),
                "id" => event_id = Some(value.to_owned()),
                _ => {}
            }
            if data_lines.iter().map(String::len).sum::<usize>() > MAX_HTTP_BODY_BYTES {
                return Err(McpError::Protocol(
                    "MCP SSE event exceeds body cap".to_owned(),
                ));
            }
        }
        if buffer.len() > MAX_HTTP_BODY_BYTES {
            return Err(McpError::Protocol(
                "MCP SSE stream buffer exceeds body cap".to_owned(),
            ));
        }
    }
}

async fn streamable_get_loop(shared: Arc<StreamableHttpShared>) {
    let mut attempts = 0u32;
    loop {
        if shared.closed.load(Ordering::SeqCst) || shared.get_disabled.load(Ordering::SeqCst) {
            break;
        }
        let opened =
            open_streamable_get(&shared.endpoint, &shared.session_id, &shared.last_event_id).await;
        let outcome = match opened {
            Ok(None) => {
                shared.get_disabled.store(true, Ordering::SeqCst);
                break;
            }
            Ok(Some(response)) => {
                attempts = 0;
                read_streamable_get_stream(response, Arc::clone(&shared)).await
            }
            Err(error) => Err(error),
        };
        if shared.closed.load(Ordering::SeqCst) {
            break;
        }
        if let Err(error) = outcome
            && error.is_permanent()
        {
            break;
        }
        attempts += 1;
        if attempts > 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50 * u64::from(attempts))).await;
    }
}

impl StreamableHttpTransport {
    fn new(endpoint: RemoteEndpoint, dispatcher: Arc<InboundDispatcher>) -> Self {
        let session_id = Arc::new(AsyncMutex::new(None));
        let reply_sink: Arc<dyn ReplySink> = Arc::new(HttpReplySink {
            endpoint: endpoint.clone(),
            session_id: Arc::clone(&session_id),
        });
        Self {
            shared: Arc::new(StreamableHttpShared {
                endpoint,
                session_id,
                dispatcher,
                reply_sink,
                last_event_id: Mutex::new(None),
                get_disabled: AtomicBool::new(false),
                closed: AtomicBool::new(false),
            }),
            background: AsyncMutex::new(None),
        }
    }

    async fn post_once(
        &self,
        message: &Value,
        timeout: Duration,
        force_refresh: bool,
    ) -> Result<Option<Value>, McpError> {
        streamable_post_inner(
            &self.shared.endpoint,
            &self.shared.session_id,
            &self.shared.dispatcher,
            &self.shared.reply_sink,
            &self.shared.last_event_id,
            message,
            timeout,
            force_refresh,
        )
        .await
    }

    async fn post(&self, message: &Value, timeout: Duration) -> Result<Option<Value>, McpError> {
        match self.post_once(message, timeout, false).await {
            Err(error) if self.shared.endpoint.auth_rejection_refreshable(&error) => {
                self.post_once(message, timeout, true).await
            }
            other => other,
        }
    }

    pub async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let message = build_rpc_message(Some(id), method, params);
        let future = async {
            match self.post(&message, timeout).await? {
                Some(value) => Ok(value),
                None => Err(McpError::Protocol(format!(
                    "MCP server '{}' returned an empty response to {method}",
                    self.shared.endpoint.server_name
                ))),
            }
        };
        tokio::time::timeout(timeout, future)
            .await
            .map_err(|_| McpError::Timeout {
                method: method.to_owned(),
                timeout,
            })?
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let message = build_rpc_message(None, method, params);
        tokio::time::timeout(timeout, async {
            self.post(&message, timeout).await.map(|_| ())
        })
        .await
        .map_err(|_| McpError::Timeout {
            method: method.to_owned(),
            timeout,
        })?
    }

    pub async fn start_background_stream(&self) {
        let mut guard = self.background.lock().await;
        if guard.is_some() {
            return;
        }
        *guard = Some(tokio::spawn(streamable_get_loop(Arc::clone(&self.shared))));
    }

    pub fn set_protocol_version(&self, version: &str) {
        self.shared.endpoint.set_protocol_version(version);
    }

    pub async fn shutdown(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(task) = self.background.lock().await.take() {
            task.abort();
        }
        let session = self.shared.session_id.lock().await.take();
        if let Some(session) = session {
            // Best-effort MCP Streamable HTTP session termination; never fail shutdown.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let headers = self
                    .shared
                    .endpoint
                    .auth_headers_async(Duration::from_secs(2), false)
                    .await
                    .unwrap_or_else(|_| self.shared.endpoint.headers.clone());
                let protocol_version = self.shared.endpoint.protocol_version();
                let _ = self
                    .shared
                    .endpoint
                    .client
                    .delete(&self.shared.endpoint.url)
                    .headers(headers)
                    .header("Mcp-Session-Id", session)
                    .header("MCP-Protocol-Version", protocol_version)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await;
            })
            .await;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }
}

type SsePendingMap = Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>;

struct SseShared {
    message_endpoint: Arc<Mutex<Option<String>>>,
    endpoint_error: Mutex<Option<McpError>>,
    pending: SsePendingMap,
    closed: Mutex<Option<McpError>>,
    notify: Notify,
    terminated: AtomicBool,
    last_event_id: Mutex<Option<String>>,
    dispatcher: Arc<InboundDispatcher>,
    reply_sink: Arc<dyn ReplySink>,
}

impl SseShared {
    fn fail_all(&self, error: McpError) {
        {
            let mut closed = self
                .closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if closed.is_none() {
                *closed = Some(error.clone());
            }
        }
        {
            let mut endpoint_error = self
                .endpoint_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if endpoint_error.is_none() {
                *endpoint_error = Some(error.clone());
            }
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(error.clone()));
        }
        self.notify.notify_one();
        self.notify.notify_waiters();
    }
}

struct SseReplySink {
    endpoint: RemoteEndpoint,
    message_endpoint: Arc<Mutex<Option<String>>>,
}

async fn sse_http_send(
    endpoint: &RemoteEndpoint,
    url: &str,
    message: &Value,
    timeout: Duration,
    force_refresh: bool,
) -> Result<reqwest::Response, McpError> {
    let headers = endpoint.auth_headers_async(timeout, force_refresh).await?;
    let protocol_version = endpoint.protocol_version();
    let method_name = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let response = endpoint
        .client
        .post(url)
        .headers(headers)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", protocol_version)
        .timeout(timeout)
        .json(message)
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                McpError::Timeout {
                    method: method_name,
                    timeout,
                }
            } else {
                transport_error(
                    &endpoint.server_name,
                    format!("POST {} failed: {error}", redact_url_text(url)),
                )
            }
        })?;
    Ok(response)
}

#[async_trait]
impl ReplySink for SseReplySink {
    async fn send_reply(&self, message: Value) -> Result<(), McpError> {
        let url = self
            .message_endpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::Closed("MCP SSE message endpoint is not established".to_owned())
            })?;
        let timeout = Duration::from_secs(30);
        let response = match sse_http_send(&self.endpoint, &url, &message, timeout, false).await {
            Err(error) if self.endpoint.auth_rejection_refreshable(&error) => {
                sse_http_send(&self.endpoint, &url, &message, timeout, true).await?
            }
            other => other?,
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &url)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            return Err(http_rejection(&self.endpoint, "POST", status, &body));
        }
        let _ = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &url).await;
        Ok(())
    }
}

async fn open_sse_get(
    endpoint: &RemoteEndpoint,
    timeout: Duration,
    last_event_id: Option<&str>,
    force_refresh: bool,
) -> Result<reqwest::Response, McpError> {
    let headers = endpoint.auth_headers_async(timeout, force_refresh).await?;
    let protocol_version = endpoint.protocol_version();
    let mut request = endpoint
        .client
        .get(&endpoint.url)
        .headers(headers)
        .header(ACCEPT, "text/event-stream")
        .header("MCP-Protocol-Version", protocol_version);
    if let Some(last) = last_event_id {
        request = request.header("Last-Event-ID", last);
    }
    let send = request.send();
    let response = tokio::time::timeout(timeout, send)
        .await
        .map_err(|_| McpError::Timeout {
            method: "SSE connect".to_owned(),
            timeout,
        })?
        .map_err(|error| {
            transport_error(
                &endpoint.server_name,
                format!("GET {} failed: {error}", redact_url_text(&endpoint.url)),
            )
        })?;
    let status = response.status().as_u16();
    let content_type = content_type_base(response.headers());
    if !(200..300).contains(&status) {
        let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &endpoint.url)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        return Err(http_rejection(endpoint, "GET", status, &body));
    }
    if !content_type.is_empty() && content_type != "text/event-stream" {
        return Err(config_error(
            &endpoint.server_name,
            format!(
                "at {} returned Content-Type '{content_type}', not an MCP SSE response (expected text/event-stream)",
                redact_url_text(&endpoint.url)
            ),
        ));
    }
    Ok(response)
}

async fn open_sse_get_with_refresh(
    endpoint: &RemoteEndpoint,
    timeout: Duration,
    last_event_id: Option<&str>,
) -> Result<reqwest::Response, McpError> {
    match open_sse_get(endpoint, timeout, last_event_id, false).await {
        Err(error) if endpoint.auth_rejection_refreshable(&error) => {
            open_sse_get(endpoint, timeout, last_event_id, true).await
        }
        other => other,
    }
}

/// Legacy HTTP+SSE transport: GET event stream advertises the POST message endpoint, responses
/// arrive as `message` events on that stream.
pub struct SseTransport {
    endpoint: RemoteEndpoint,
    shared: Arc<SseShared>,
    reader: AsyncMutex<Option<JoinHandle<()>>>,
}

impl SseTransport {
    async fn connect(
        endpoint: RemoteEndpoint,
        timeout: Duration,
        dispatcher: Arc<InboundDispatcher>,
    ) -> Result<Self, McpError> {
        let response = open_sse_get_with_refresh(&endpoint, timeout, None).await?;
        let message_endpoint = Arc::new(Mutex::new(None));
        let reply_sink: Arc<dyn ReplySink> = Arc::new(SseReplySink {
            endpoint: endpoint.clone(),
            message_endpoint: Arc::clone(&message_endpoint),
        });
        let shared = Arc::new(SseShared {
            message_endpoint,
            endpoint_error: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            closed: Mutex::new(None),
            notify: Notify::new(),
            terminated: AtomicBool::new(false),
            last_event_id: Mutex::new(None),
            dispatcher,
            reply_sink,
        });
        let reader_shared = Arc::clone(&shared);
        let base_url = endpoint.url.clone();
        let reader_endpoint = endpoint.clone();
        let reader = tokio::spawn(async move {
            sse_stream_runner(response, reader_endpoint, base_url, reader_shared, timeout).await;
        });
        // Wait for the `endpoint` event within the connect timeout.
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let ready_endpoint = shared
                .message_endpoint
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if ready_endpoint.is_some() {
                return Ok(Self {
                    endpoint,
                    shared,
                    reader: AsyncMutex::new(Some(reader)),
                });
            }
            if let Some(error) = shared
                .endpoint_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                reader.abort();
                return Err(error);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                reader.abort();
                return Err(McpError::Timeout {
                    method: "SSE endpoint event".to_owned(),
                    timeout,
                });
            }
            let _ = tokio::time::timeout(remaining, shared.notify.notified()).await;
        }
    }

    async fn post_once(
        &self,
        message: &Value,
        timeout: Duration,
        force_refresh: bool,
    ) -> Result<Option<Value>, McpError> {
        let message_url = self
            .shared
            .message_endpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                McpError::Closed("MCP SSE message endpoint is not established".to_owned())
            })?;
        let response = sse_http_send(
            &self.endpoint,
            &message_url,
            message,
            timeout,
            force_refresh,
        )
        .await?;
        let status = response.status().as_u16();
        let content_type = content_type_base(response.headers());
        if !(200..300).contains(&status) {
            let body = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &message_url)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            return Err(http_rejection(&self.endpoint, "POST", status, &body));
        }
        // Legacy SSE servers normally return 202 with an empty body and answer over the GET
        // stream. Tolerate a direct JSON/SSE answer as well.
        if message.get("id").is_none() || status == 202 {
            return Ok(None);
        }
        let bytes = read_bounded_body(response, MAX_HTTP_BODY_BYTES, &message_url).await?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        parse_json_rpc_payload(
            &self.endpoint,
            &bytes,
            &content_type,
            message.get("id").and_then(Value::as_u64),
            &self.shared.dispatcher,
            &self.shared.reply_sink,
        )
        .await
    }

    async fn post(&self, message: &Value, timeout: Duration) -> Result<Option<Value>, McpError> {
        match self.post_once(message, timeout, false).await {
            Err(error) if self.endpoint.auth_rejection_refreshable(&error) => {
                self.post_once(message, timeout, true).await
            }
            other => other,
        }
    }

    pub async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if let Some(error) = self
            .shared
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(error);
        }
        let message = build_rpc_message(Some(id), method, params);
        let (sender, receiver) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        let future = async {
            if let Some(direct) = self.post(&message, timeout).await? {
                self.shared
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                return Ok(direct);
            }
            receiver.await.unwrap_or_else(|_| {
                Err(McpError::Closed(
                    "MCP SSE stream closed before responding".to_owned(),
                ))
            })
        };
        let outcome = tokio::time::timeout(timeout, future).await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                self.shared
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                Err(error)
            }
            Err(_) => {
                self.shared
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                Err(McpError::Timeout {
                    method: method.to_owned(),
                    timeout,
                })
            }
        }
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), McpError> {
        let message = build_rpc_message(None, method, params);
        tokio::time::timeout(timeout, self.post(&message, timeout))
            .await
            .map_err(|_| McpError::Timeout {
                method: method.to_owned(),
                timeout,
            })?
            .map(|_| ())
    }

    pub fn set_protocol_version(&self, version: &str) {
        self.endpoint.set_protocol_version(version);
    }

    pub async fn shutdown(&self) {
        self.shared.terminated.store(true, Ordering::SeqCst);
        if let Some(task) = self.reader.lock().await.take() {
            task.abort();
        }
        self.shared
            .fail_all(McpError::Closed("client shut down".to_owned()));
    }

    pub fn is_closed(&self) -> bool {
        self.shared.terminated.load(Ordering::SeqCst)
            || self
                .shared
                .closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
    }
}

async fn sse_stream_runner(
    mut response: reqwest::Response,
    endpoint: RemoteEndpoint,
    base_url: String,
    shared: Arc<SseShared>,
    timeout: Duration,
) {
    loop {
        let result = read_sse_stream(response, base_url.clone(), Arc::clone(&shared)).await;
        if shared.terminated.load(Ordering::SeqCst) {
            return;
        }
        let mut last_error = result.err();
        let mut attempts = 0u32;
        let next = loop {
            if shared.terminated.load(Ordering::SeqCst) {
                return;
            }
            attempts += 1;
            if attempts > 3 {
                shared.fail_all(
                    last_error
                        .unwrap_or_else(|| McpError::Closed("MCP SSE stream ended".to_owned())),
                );
                return;
            }
            let last_event_id = shared
                .last_event_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match open_sse_get_with_refresh(&endpoint, timeout, last_event_id.as_deref()).await {
                Ok(response) => break response,
                Err(error) => {
                    let fatal = error.is_permanent();
                    last_error = Some(error);
                    if fatal {
                        if let Some(error) = last_error {
                            shared.fail_all(error);
                        }
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50 * u64::from(attempts))).await;
                }
            }
        };
        response = next;
    }
}

async fn read_sse_stream(
    mut response: reqwest::Response,
    base_url: String,
    shared: Arc<SseShared>,
) -> Result<(), McpError> {
    let base = reqwest::Url::parse(&base_url).ok();
    let mut buffer: Vec<u8> = Vec::new();
    let mut event_type = String::from("message");
    let mut data_lines: Vec<String> = Vec::new();
    let mut event_id: Option<String> = None;
    let process_event = |event_type: &mut String,
                         data_lines: &mut Vec<String>,
                         event_id: &mut Option<String>|
     -> Option<(String, String)> {
        if data_lines.is_empty() {
            *event_type = "message".to_owned();
            event_id.take();
            return None;
        }
        let event = std::mem::take(event_type);
        let data = data_lines.join("\n");
        data_lines.clear();
        *event_type = "message".to_owned();
        if let Some(id) = event_id.take() {
            *shared
                .last_event_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        }
        Some((event, data))
    };
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                if let Some((event, data)) =
                    process_event(&mut event_type, &mut data_lines, &mut event_id)
                {
                    dispatch_sse_event(&shared, base.as_ref(), &event, &data).await;
                }
                return Ok(());
            }
            Err(error) => {
                return Err(McpError::Transport(format!(
                    "MCP SSE stream read failed: {error}"
                )));
            }
        };
        if shared.terminated.load(Ordering::SeqCst) {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let mut line_bytes: Vec<u8> = buffer.drain(..=position).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            if line_bytes.len() > 1024 * 1024 {
                return Err(McpError::Protocol("MCP SSE line exceeds 1 MiB".to_owned()));
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if line.is_empty() {
                if let Some((event, data)) =
                    process_event(&mut event_type, &mut data_lines, &mut event_id)
                {
                    dispatch_sse_event(&shared, base.as_ref(), &event, &data).await;
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => event_type = value.to_owned(),
                "data" => data_lines.push(value.to_owned()),
                "id" => event_id = Some(value.to_owned()),
                _ => {}
            }
            if data_lines.iter().map(String::len).sum::<usize>() > MAX_HTTP_BODY_BYTES {
                return Err(McpError::Protocol(
                    "MCP SSE event exceeds body cap".to_owned(),
                ));
            }
        }
        if buffer.len() > MAX_HTTP_BODY_BYTES {
            return Err(McpError::Protocol(
                "MCP SSE stream buffer exceeds body cap".to_owned(),
            ));
        }
    }
}

async fn dispatch_sse_event(
    shared: &Arc<SseShared>,
    base: Option<&reqwest::Url>,
    event: &str,
    data: &str,
) {
    if event == "endpoint" {
        let raw = data.trim();
        let resolved = match base {
            Some(base) => base
                .join(raw)
                .map(|url| url.to_string())
                .unwrap_or_else(|_| raw.to_owned()),
            None => raw.to_owned(),
        };
        *shared
            .message_endpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(resolved);
        shared.notify.notify_one();
        return;
    }
    if data.trim().is_empty() {
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };
    for message in find_response_messages(&value) {
        if message.get("method").is_some() {
            shared
                .dispatcher
                .dispatch_message(message, Arc::clone(&shared.reply_sink))
                .await;
            continue;
        }
        let Some(id) = message.get("id") else {
            continue;
        };
        let key = id
            .as_u64()
            .or_else(|| id.as_str().and_then(|text| text.parse().ok()));
        let Some(key) = key else { continue };
        let outcome = match message.get("error") {
            Some(error) => Err(rpc_error_from(error)),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let sender = shared
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
    }
}

pub enum RemoteTransport {
    StreamableHttp(StreamableHttpTransport),
    Sse(SseTransport),
}

impl RemoteTransport {
    pub async fn connect_streamable_http(
        server_name: &str,
        config: &ServerConfig,
        dispatcher: Arc<InboundDispatcher>,
    ) -> Result<Self, McpError> {
        let url = config
            .url
            .as_deref()
            .ok_or_else(|| config_error(server_name, "missing 'url' for an HTTP/SSE server"))?;
        let endpoint = RemoteEndpoint::new(server_name, config, url)?;
        Ok(Self::StreamableHttp(StreamableHttpTransport::new(
            endpoint, dispatcher,
        )))
    }

    pub async fn connect_sse(
        server_name: &str,
        config: &ServerConfig,
        timeout: Duration,
        dispatcher: Arc<InboundDispatcher>,
    ) -> Result<Self, McpError> {
        let url = config
            .url
            .as_deref()
            .ok_or_else(|| config_error(server_name, "missing 'url' for an HTTP/SSE server"))?;
        let endpoint = RemoteEndpoint::new(server_name, config, url)?;
        Ok(Self::Sse(
            SseTransport::connect(endpoint, timeout, dispatcher).await?,
        ))
    }

    pub fn set_protocol_version(&self, version: &str) {
        match self {
            Self::StreamableHttp(http) => http.set_protocol_version(version),
            Self::Sse(sse) => sse.set_protocol_version(version),
        }
    }

    pub async fn start_background_streams(&self) {
        if let Self::StreamableHttp(http) = self {
            http.start_background_stream().await;
        }
    }

    pub async fn request(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match self {
            Self::StreamableHttp(http) => http.request(id, method, params, timeout).await,
            Self::Sse(sse) => sse.request(id, method, params, timeout).await,
        }
    }

    pub async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), McpError> {
        match self {
            Self::StreamableHttp(http) => http.notify(method, params, timeout).await,
            Self::Sse(sse) => sse.notify(method, params, timeout).await,
        }
    }

    pub async fn shutdown(&self) {
        match self {
            Self::StreamableHttp(http) => http.shutdown().await,
            Self::Sse(sse) => sse.shutdown().await,
        }
    }

    pub fn is_closed(&self) -> bool {
        match self {
            Self::StreamableHttp(http) => http.is_closed(),
            Self::Sse(sse) => sse.is_closed(),
        }
    }
}

/// Whether an error looks like a Streamable HTTP rejection of an SSE-only server
/// (upstream `_is_streamable_http_rejection`: 400/405/406/411 family).
pub fn is_streamable_http_rejection(error: &McpError) -> bool {
    let message = error.to_string();
    message.contains("HTTP 400 from")
        || message.contains("HTTP 405 from")
        || message.contains("HTTP 406 from")
        || message.contains("HTTP 411 from")
}
