//! ntfy adapter, ported from upstream `plugins/platforms/ntfy/adapter.py`.
//!
//! Inbound is an HTTP streaming subscription (`GET <server>/<topic>/json?poll=false`, NDJSON
//! events with keepalives) with auth headers, bounded reconnects, echo-tag suppression and
//! message-id deduplication. Outbound is `POST <server>/<publish_topic>` with plain-text or
//! markdown bodies, 4096-character chunking and HTTP error classification. Identity is the topic
//! name (`user_id == topic`); publisher-controlled fields such as `title` never authorize.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::StatusCode;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::codec::base64_encode;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const DEFAULT_SERVER: &str = "https://ntfy.sh";
pub const ECHO_TAG: &str = "hermes-agent";
const DEDUP_MAX_SIZE: usize = 1000;
const DEDUP_WINDOW_MS: u64 = 300_000;
const RECONNECT_BACKOFF_MS: [u64; 5] = [2_000, 5_000, 10_000, 30_000, 60_000];
const STREAM_READ_TIMEOUT_MS: u64 = 90_000;
const PUBLISH_TIMEOUT_SECONDS: u64 = 15;
const CONNECT_TIMEOUT_SECONDS: u64 = 15;

/// Authorization env names declared by upstream `ntfy/adapter.py` registration.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("NTFY_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("NTFY_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

#[derive(Debug, Clone)]
pub struct NtfyConfig {
    pub server: String,
    pub topic: String,
    pub publish_topic: String,
    pub token: String,
    pub markdown: bool,
    pub max_message_length: usize,
    pub stream_read_timeout_ms: u64,
    /// Message-id dedup TTL (upstream `DEDUP_WINDOW_SECONDS` = 300s).
    pub dedup_window_ms: u64,
    /// Reconnect backoff schedule in milliseconds.
    pub reconnect_backoff_ms: Vec<u64>,
    /// Optional proxy URL (`proxy_url` / `NTFY_PROXY_URL`, overridden by `NTFY_PROXY`).
    pub proxy_url: String,
}

impl Default for NtfyConfig {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER.to_owned(),
            topic: String::new(),
            publish_topic: String::new(),
            token: String::new(),
            markdown: false,
            max_message_length: MAX_MESSAGE_LENGTH,
            stream_read_timeout_ms: STREAM_READ_TIMEOUT_MS,
            dedup_window_ms: DEDUP_WINDOW_MS,
            reconnect_backoff_ms: RECONNECT_BACKOFF_MS.to_vec(),
            proxy_url: String::new(),
        }
    }
}

fn extra_text(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match extra.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env(env_name).map_or(default, |text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }),
    }
}

impl NtfyConfig {
    pub fn new(server: impl Into<String>, topic: impl Into<String>) -> Self {
        Self {
            server: server.into().trim().trim_end_matches('/').to_owned(),
            topic: topic.into().trim().to_owned(),
            ..Self::default()
        }
    }

    /// Parse `platforms.ntfy` extra with `NTFY_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let server = extra_text(extra, "server", "NTFY_SERVER_URL", env)
            .unwrap_or_else(|| defaults.server.clone());
        let max_message_length =
            extra_text(extra, "max_message_length", "NTFY_MAX_MESSAGE_LENGTH", env)
                .and_then(|raw| raw.parse::<usize>().ok())
                .map_or(defaults.max_message_length, |value| {
                    value.clamp(1, MAX_MESSAGE_LENGTH)
                });
        let stream_read_timeout_ms = extra_text(
            extra,
            "stream_read_timeout_ms",
            "NTFY_STREAM_READ_TIMEOUT_MS",
            env,
        )
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(defaults.stream_read_timeout_ms)
        .max(1);
        let dedup_window_ms = extra_text(extra, "dedup_window_ms", "NTFY_DEDUP_WINDOW_MS", env)
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(defaults.dedup_window_ms)
            .max(1);
        let reconnect_backoff_ms = {
            let raw_values: Option<Vec<String>> = match extra.get("reconnect_backoff_ms") {
                Some(Value::Array(items)) => Some(
                    items
                        .iter()
                        .map(|value| match value {
                            Value::Number(number) => number.to_string(),
                            Value::String(text) => text.clone(),
                            _ => String::new(),
                        })
                        .collect(),
                ),
                Some(Value::String(text)) => Some(text.split(',').map(str::to_owned).collect()),
                _ => env("NTFY_RECONNECT_BACKOFF_MS")
                    .map(|text| text.split(',').map(str::to_owned).collect()),
            };
            let parsed: Vec<u64> = raw_values
                .unwrap_or_default()
                .iter()
                .filter_map(|value| value.trim().parse::<u64>().ok())
                .filter(|value| *value > 0)
                .collect();
            if parsed.is_empty() {
                defaults.reconnect_backoff_ms.clone()
            } else {
                parsed
            }
        };
        let proxy_url = extra_text(extra, "proxy_url", "NTFY_PROXY_URL", env).unwrap_or_default();
        Self {
            server: server.trim().trim_end_matches('/').to_owned(),
            topic: extra_text(extra, "topic", "NTFY_TOPIC", env).unwrap_or_default(),
            publish_topic: extra_text(extra, "publish_topic", "NTFY_PUBLISH_TOPIC", env)
                .unwrap_or_default(),
            token: extra_text(extra, "token", "NTFY_TOKEN", env)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            markdown: extra_bool(extra, "markdown", "NTFY_MARKDOWN", defaults.markdown, env),
            max_message_length,
            stream_read_timeout_ms,
            dedup_window_ms,
            reconnect_backoff_ms,
            proxy_url,
        }
    }

    pub fn configured(&self) -> bool {
        !self.topic.trim().is_empty()
    }
}

/// `Authorization` header from an ntfy token (`user:pass` → Basic, anything else → Bearer).
pub fn build_auth_header(token: &str) -> Option<(String, String)> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    if token.contains(':') {
        Some((
            "Authorization".to_owned(),
            format!("Basic {}", base64_encode(token.as_bytes())),
        ))
    } else {
        Some(("Authorization".to_owned(), format!("Bearer {token}")))
    }
}

/// Headers for a publish POST.
pub fn publish_headers(token: &str, markdown: bool) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(auth) = build_auth_header(token) {
        headers.push(auth);
    }
    headers.push((
        "Content-Type".to_owned(),
        "text/plain; charset=utf-8".to_owned(),
    ));
    headers.push(("X-Tags".to_owned(), ECHO_TAG.to_owned()));
    if markdown {
        headers.push(("X-Markdown".to_owned(), "true".to_owned()));
    }
    headers
}

fn valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && !topic.chars().any(|character| {
            character.is_whitespace() || matches!(character, '/' | '?' | '#' | '\r' | '\n' | '\0')
        })
}

struct SeenIds {
    order: VecDeque<(String, u64)>,
    set: HashSet<String>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    /// Returns true when `id` was not seen within `window_ms` of `now_ms` and records it.
    fn insert_at(&mut self, id: &str, now_ms: u64, window_ms: u64) -> bool {
        if id.is_empty() {
            return true;
        }
        while let Some((_, seen_at)) = self.order.front() {
            if now_ms.saturating_sub(*seen_at) < window_ms && self.order.len() < DEDUP_MAX_SIZE {
                break;
            }
            let (oldest, _) = self.order.pop_front().unwrap_or_default();
            self.set.remove(&oldest);
        }
        if self.set.contains(id) {
            return false;
        }
        self.order.push_back((id.to_owned(), now_ms));
        self.set.insert(id.to_owned());
        true
    }
}

struct Inner {
    config: NtfyConfig,
    client: reqwest::Client,
    fatal_error: Mutex<Option<(String, String, bool)>>,
    seen: Mutex<SeenIds>,
    connected: Mutex<bool>,
}

pub struct NtfyPlatform {
    inner: Arc<Inner>,
    stop: Mutex<Option<CancellationToken>>,
}

impl NtfyPlatform {
    pub fn new(config: NtfyConfig) -> Result<Self> {
        let configured_proxy =
            (!config.proxy_url.trim().is_empty()).then_some(config.proxy_url.as_str());
        let client = crate::proxy::client_builder("NTFY_PROXY", configured_proxy)
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .build()
            .context("build the ntfy HTTP client")?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                client,
                fatal_error: Mutex::default(),
                seen: Mutex::new(SeenIds::new()),
                connected: Mutex::new(false),
            }),
            stop: Mutex::default(),
        })
    }

    pub fn config(&self) -> &NtfyConfig {
        &self.inner.config
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) -> bool {
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), message.into(), retryable));
        false
    }

    fn redact(&self, text: &str) -> String {
        let mut output = text.to_owned();
        let token = self.inner.config.token.trim();
        if !token.is_empty() {
            output = output.replace(token, "<redacted>");
        }
        let proxy_url = self.inner.config.proxy_url.trim();
        if !proxy_url.is_empty() {
            output = output.replace(proxy_url, &crate::proxy::safe_proxy_url_for_log(proxy_url));
            if let Ok(parsed) = reqwest::Url::parse(proxy_url) {
                if let Some(password) = parsed.password().filter(|value| !value.is_empty()) {
                    output = output.replace(password, "<redacted>");
                }
                if !parsed.username().is_empty() {
                    output = output.replace(parsed.username(), "redacted");
                }
            }
        }
        output
    }

    /// Normalize one ntfy `message` event; deduplication and echo-tag suppression run first.
    pub fn normalize_event(&self, event: &Value) -> Option<MessageEvent> {
        self.normalize_event_at(event, now_millis())
    }

    /// Normalize one ntfy `message` event at an explicit clock value (deterministic tests).
    pub fn normalize_event_at(&self, event: &Value, now_ms: u64) -> Option<MessageEvent> {
        let msg_id = event
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        {
            let mut seen = self
                .inner
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert_at(&msg_id, now_ms, self.inner.config.dedup_window_ms) {
                return None;
            }
        }
        if event
            .get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(ECHO_TAG)))
        {
            return None;
        }
        let text = event
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())?
            .to_owned();
        let topic = event
            .get("topic")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.inner.config.topic.trim().to_owned());
        if topic.is_empty() {
            return None;
        }
        // No native user identity on ntfy: topic is the trusted identity. Publisher-controlled
        // fields such as `title` are deliberately ignored.
        let mut source = SessionSource::new(PlatformId::new("ntfy"), topic.clone());
        source.chat_name = Some(topic.clone());
        source.chat_type = ChatType::Dm;
        source.user_id = Some(topic.clone());
        source.user_name = Some(topic);
        source.message_id = Some(msg_id.clone());
        let timestamp = event
            .get("time")
            .and_then(|value| {
                value
                    .as_i64()
                    .map(|seconds| seconds as f64)
                    .or_else(|| value.as_f64())
                    .or_else(|| {
                        value
                            .as_str()
                            .and_then(|text| text.trim().parse::<f64>().ok())
                    })
            })
            .unwrap_or_else(now_seconds);
        Some(MessageEvent {
            text,
            message_type: MessageType::Text,
            source,
            message_id: Some(msg_id),
            media: Vec::new(),
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp: Some(timestamp),
            admission_seq: None,
        })
    }

    async fn handle_line(&self, line: &str, inbound: &InboundSender) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if event.get("event").and_then(Value::as_str) != Some("message") {
            return;
        }
        if let Some(message) = self.normalize_event(&event) {
            let _ = inbound.send(message).await;
        }
    }

    fn stream_request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut request = self.inner.client.get(url).query(&[("poll", "false")]);
        if let Some((name, value)) = build_auth_header(&self.inner.config.token) {
            request = request.header(name, value);
        }
        request
    }

    fn classify_status(status: u16) -> SendErrorKind {
        match status {
            400 | 422 => SendErrorKind::BadFormat,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            413 => SendErrorKind::TooLong,
            429 => SendErrorKind::RateLimited,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }

    async fn publish_chunk(
        &self,
        topic: &str,
        chunk: &str,
        headers: &[(String, String)],
    ) -> std::result::Result<String, (String, SendErrorKind, Option<f64>)> {
        let url = format!(
            "{}/{}",
            self.inner.config.server.trim_end_matches('/'),
            topic
        );
        let mut request = self
            .inner
            .client
            .post(&url)
            .body(chunk.to_owned())
            .timeout(Duration::from_secs(PUBLISH_TIMEOUT_SECONDS));
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Err((
                    "Timeout publishing to ntfy".to_owned(),
                    SendErrorKind::Transient,
                    None,
                ));
            }
            Err(error) => {
                return Err((
                    self.redact(&format!("ntfy publish failed: {error}")),
                    SendErrorKind::Transient,
                    None,
                ));
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let body = response.bytes().await.unwrap_or_default();
        if status.is_success() {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let id = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_owned());
            return Ok(id);
        }
        let text = String::from_utf8_lossy(&body);
        let snippet: String = text.chars().take(200).collect();
        Err((
            format!("HTTP {}: {}", status.as_u16(), self.redact(&snippet)),
            Self::classify_status(status.as_u16()),
            retry_after,
        ))
    }
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

#[async_trait]
impl Platform for NtfyPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("ntfy")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: false,
            supports_media: false,
            supports_draft_streaming: false,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            return Ok(self.set_fatal("config_missing", "NTFY_TOPIC not configured", false));
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        if !self.inner.config.configured() {
            bail!("NTFY_TOPIC not configured");
        }
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let url = format!(
            "{}/{}/json",
            self.inner.config.server.trim_end_matches('/'),
            self.inner.config.topic.trim()
        );
        let read_timeout = Duration::from_millis(self.inner.config.stream_read_timeout_ms.max(1));
        let mut backoff_index = 0usize;
        loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                break;
            }
            let started = Instant::now();
            let response = tokio::select! {
                () = shutdown.cancelled() => break,
                () = stop.cancelled() => break,
                response = self.stream_request(&url).send() => response,
            };
            let mut response = match response {
                Ok(response) => response,
                Err(error) => {
                    if shutdown.is_cancelled() || stop.is_cancelled() {
                        break;
                    }
                    eprintln!(
                        "[ntfy] stream connection failed: {}",
                        self.redact(&error.to_string())
                    );
                    if !self.wait_backoff(backoff_index, &shutdown, &stop).await {
                        break;
                    }
                    backoff_index += 1;
                    continue;
                }
            };
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED {
                self.set_fatal(
                    "ntfy_unauthorized",
                    "ntfy server rejected auth (401). Check NTFY_TOKEN.",
                    false,
                );
                eprintln!("[ntfy] Authentication failed (401) — stopping reconnect loop");
                break;
            }
            if status == StatusCode::NOT_FOUND {
                self.set_fatal(
                    "ntfy_topic_not_found",
                    format!(
                        "ntfy topic '{}' returned 404. Check NTFY_TOPIC.",
                        self.inner.config.topic
                    ),
                    false,
                );
                eprintln!("[ntfy] Topic not found (404): {}", self.inner.config.topic);
                break;
            }
            if !status.is_success() {
                eprintln!("[ntfy] stream HTTP {}", status.as_u16());
                if !self.wait_backoff(backoff_index, &shutdown, &stop).await {
                    break;
                }
                backoff_index += 1;
                continue;
            }
            let mut pending: Vec<u8> = Vec::new();
            let mut stream_ended = false;
            while !stream_ended {
                let next = tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = stop.cancelled() => return Ok(()),
                    next = tokio::time::timeout(read_timeout, response.chunk()) => next,
                };
                match next {
                    Err(_) => {
                        // Read timeout: reconnect as upstream does on a silent stream.
                        break;
                    }
                    Ok(Err(error)) => {
                        if !shutdown.is_cancelled() && !stop.is_cancelled() {
                            eprintln!(
                                "[ntfy] stream read error: {}",
                                self.redact(&error.to_string())
                            );
                        }
                        break;
                    }
                    Ok(Ok(None)) => break,
                    Ok(Ok(Some(chunk))) => {
                        pending.extend_from_slice(&chunk);
                        while let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
                            let line_bytes: Vec<u8> = pending.drain(..=position).collect();
                            let line = String::from_utf8_lossy(&line_bytes);
                            self.handle_line(&line, &inbound).await;
                        }
                        if pending.len() > 1024 * 1024 {
                            pending.clear();
                            stream_ended = true;
                        }
                    }
                }
            }
            if shutdown.is_cancelled() || stop.is_cancelled() {
                break;
            }
            if started.elapsed() >= Duration::from_secs(60) {
                backoff_index = 0;
            }
            if !self.wait_backoff(backoff_index, &shutdown, &stop).await {
                break;
            }
            backoff_index += 1;
        }
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let metadata_topic = metadata
            .and_then(|value| value.get("publish_topic"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let publish_topic = metadata_topic
            .or_else(|| {
                let configured = self.inner.config.publish_topic.trim();
                (!configured.is_empty()).then_some(configured)
            })
            .or_else(|| {
                let topic = self.inner.config.topic.trim();
                (!topic.is_empty()).then_some(topic)
            })
            .unwrap_or_else(|| chat_id.trim());
        if !valid_topic(publish_topic) {
            return SendResult::failed("invalid ntfy topic", SendErrorKind::BadFormat);
        }
        let headers = publish_headers(&self.inner.config.token, self.inner.config.markdown);
        let chunks =
            crate::platform::split_message(content, self.inner.config.max_message_length.max(1));
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            match self.publish_chunk(publish_topic, chunk, &headers).await {
                Ok(id) => {
                    if index + 1 < chunks.len() {
                        continuation.push(id.clone());
                    }
                    last_id = Some(id);
                }
                Err((error, kind, retry_after)) => {
                    let mut failed = SendResult::failed(error, kind);
                    failed.retry_after_secs = retry_after;
                    failed.continuation_message_ids = continuation;
                    failed.mark_partial_delivery(index, chunks.len());
                    return failed;
                }
            }
        }
        SendResult {
            success: true,
            message_id: last_id,
            continuation_message_ids: continuation,
            ..SendResult::default()
        }
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        serde_json::json!({"name": chat_id, "type": "dm"})
    }
}

impl NtfyPlatform {
    async fn wait_backoff(
        &self,
        index: usize,
        shutdown: &CancellationToken,
        stop: &CancellationToken,
    ) -> bool {
        let schedule = &self.inner.config.reconnect_backoff_ms;
        let delay_ms = schedule
            .get(index.min(schedule.len().saturating_sub(1)))
            .copied()
            .unwrap_or(60_000);
        tokio::select! {
            () = shutdown.cancelled() => false,
            () = stop.cancelled() => false,
            () = tokio::time::sleep(Duration::from_millis(delay_ms)) => true,
        }
    }
}

/// Registry entry: enabled with `NTFY_TOPIC` or a `platforms.ntfy` block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "ntfy",
        "ntfy",
        PlatformSource::Builtin,
        &["NTFY_TOPIC"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = NtfyConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[ntfy] topic is required");
                return None;
            }
            match NtfyPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[ntfy] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_nonempty)
}

#[cfg(test)]
mod tests;
