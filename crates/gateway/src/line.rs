//! LINE Messaging API adapter, ported from upstream `plugins/platforms/line/adapter.py`.
//!
//! Inbound is an HMAC-SHA256-signature-verified HTTP webhook (`X-Line-Signature`) with a 1 MiB
//! body cap, a health endpoint and a short-lived authenticated media endpoint. Outbound prefers
//! the single-use reply token stashed by the last inbound event and falls back to the metered
//! Push API, batching at five bubbles. Text is markdown-stripped and chunked to 4500 characters;
//! inbound images/audio/video/files are fetched through the data API and cached in the profile
//! media cache. The slow-LLM Template Buttons postback state machine (PENDING → READY → DELIVERED
//! / ERROR), three-list authorization gate (users / groups / rooms) and webhook redelivery dedup
//! are ported. Automatic slow-response timers, multiplex profile prefixes and live binding of the
//! postback button to gateway approval waiters remain documented gaps.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State as AxumState};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::codec::{base64_encode, constant_time_eq, hmac_sha256};
use crate::media::{self, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::platform_support::{
    classify_http_error, extra_bool, extra_list, extra_text, extra_usize,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const LINE_REPLY_URL: &str = "https://api.line.me/v2/bot/message/reply";
pub const LINE_PUSH_URL: &str = "https://api.line.me/v2/bot/message/push";
pub const LINE_LOADING_URL: &str = "https://api.line.me/v2/bot/chat/loading/start";
pub const LINE_BOT_INFO_URL: &str = "https://api.line.me/v2/bot/info";
pub const LINE_PER_BUBBLE_CHARS: usize = 5000;
pub const LINE_SAFE_BUBBLE_CHARS: usize = 4500;
pub const LINE_MAX_MESSAGES_PER_CALL: usize = 5;
pub const LINE_REPLY_TOKEN_TTL_SECONDS: u64 = 50;
pub const WEBHOOK_BODY_MAX_BYTES: usize = 1_048_576;
pub const DEFAULT_WEBHOOK_PORT: u16 = 8646;
pub const DEFAULT_WEBHOOK_PATH: &str = "/line/webhook";
pub const DEFAULT_MEDIA_PATH_PREFIX: &str = "/line/media";
pub const DEFAULT_SLOW_RESPONSE_THRESHOLD: f64 = 45.0;
pub const MEDIA_TOKEN_TTL_SECONDS: u64 = 1800;
pub const LINE_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const LINE_AV_MAX_BYTES: usize = 200 * 1024 * 1024;
pub const DEFAULT_PENDING_TEXT: &str = "Still thinking… tap below to fetch the answer.";
pub const DEFAULT_BUTTON_LABEL: &str = "Get answer";
pub const DEFAULT_DELIVERED_TEXT: &str = "Already delivered.";
pub const DEFAULT_INTERRUPTED_TEXT: &str = "The response was interrupted.";
pub const DEFAULT_EXPIRED_TEXT: &str = "This answer is no longer available.";

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("LINE_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("LINE_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

#[derive(Debug, Clone)]
pub struct LineConfig {
    pub channel_access_token: String,
    pub channel_secret: String,
    pub host: Option<String>,
    pub port: u16,
    pub webhook_path: String,
    pub public_url: String,
    pub allow_all_users: bool,
    pub allowed_users: Vec<String>,
    pub allowed_groups: Vec<String>,
    pub allowed_rooms: Vec<String>,
    pub slow_response_threshold: f64,
    pub pending_text: String,
    pub button_label: String,
    pub delivered_text: String,
    pub interrupted_text: String,
    pub expired_text: String,
    pub api_base: String,
    pub data_base: String,
    pub max_body_bytes: usize,
    pub profile_root: Option<PathBuf>,
}

impl Default for LineConfig {
    fn default() -> Self {
        Self {
            channel_access_token: String::new(),
            channel_secret: String::new(),
            host: None,
            port: DEFAULT_WEBHOOK_PORT,
            webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
            public_url: String::new(),
            allow_all_users: false,
            allowed_users: Vec::new(),
            allowed_groups: Vec::new(),
            allowed_rooms: Vec::new(),
            slow_response_threshold: DEFAULT_SLOW_RESPONSE_THRESHOLD,
            pending_text: DEFAULT_PENDING_TEXT.to_owned(),
            button_label: DEFAULT_BUTTON_LABEL.to_owned(),
            delivered_text: DEFAULT_DELIVERED_TEXT.to_owned(),
            interrupted_text: DEFAULT_INTERRUPTED_TEXT.to_owned(),
            expired_text: DEFAULT_EXPIRED_TEXT.to_owned(),
            api_base: "https://api.line.me".to_owned(),
            data_base: "https://api-data.line.me".to_owned(),
            max_body_bytes: WEBHOOK_BODY_MAX_BYTES,
            profile_root: None,
        }
    }
}

impl LineConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let token = extra_text(extra, "channel_access_token", "LINE_CHANNEL_ACCESS_TOKEN", env)
            .or_else(|| env("LINE_CHANNEL_ACCESS_TOKEN").map(|v| v.trim().to_owned()))
            .unwrap_or_default();
        let secret = extra_text(extra, "channel_secret", "LINE_CHANNEL_SECRET", env)
            .or_else(|| env("LINE_CHANNEL_SECRET").map(|v| v.trim().to_owned()))
            .unwrap_or_default();
        let host = extra
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env("LINE_HOST")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            });
        let port = extra_text(extra, "port", "LINE_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let path = extra
            .get("webhook_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| defaults.webhook_path.clone());
        let webhook_path = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        let public_url = extra_text(extra, "public_url", "LINE_PUBLIC_URL", env)
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned();
        let threshold = extra_text(
            extra,
            "slow_response_threshold",
            "LINE_SLOW_RESPONSE_THRESHOLD",
            env,
        )
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(defaults.slow_response_threshold);
        Self {
            channel_access_token: token,
            channel_secret: secret,
            host,
            port,
            webhook_path,
            public_url,
            allow_all_users: extra_bool(
                extra,
                "allow_all_users",
                "LINE_ALLOW_ALL_USERS",
                defaults.allow_all_users,
                env,
            ),
            allowed_users: extra_list(extra, "allowed_users", "LINE_ALLOWED_USERS", env),
            allowed_groups: extra_list(extra, "allowed_groups", "LINE_ALLOWED_GROUPS", env),
            allowed_rooms: extra_list(extra, "allowed_rooms", "LINE_ALLOWED_ROOMS", env),
            slow_response_threshold: threshold,
            pending_text: extra_text(extra, "pending_text", "LINE_PENDING_TEXT", env)
                .unwrap_or(defaults.pending_text),
            button_label: extra_text(extra, "button_label", "LINE_BUTTON_LABEL", env)
                .unwrap_or(defaults.button_label),
            delivered_text: extra_text(extra, "delivered_text", "LINE_DELIVERED_TEXT", env)
                .unwrap_or(defaults.delivered_text),
            interrupted_text: extra_text(
                extra,
                "interrupted_text",
                "LINE_INTERRUPTED_TEXT",
                env,
            )
            .unwrap_or(defaults.interrupted_text),
            expired_text: extra_text(extra, "expired_text", "LINE_EXPIRED_TEXT", env)
                .unwrap_or(defaults.expired_text),
            api_base: extra_text(extra, "api_base", "LINE_API_BASE", env)
                .unwrap_or(defaults.api_base),
            data_base: extra_text(extra, "data_base", "LINE_DATA_BASE", env)
                .unwrap_or(defaults.data_base),
            max_body_bytes: extra_usize(
                extra,
                "max_body_bytes",
                "LINE_MAX_BODY_BYTES",
                defaults.max_body_bytes,
                env,
            ),
            profile_root: extra
                .get("profile_root")
                .and_then(Value::as_str)
                .map(PathBuf::from),
        }
    }

    pub fn configured(&self) -> bool {
        !self.channel_access_token.trim().is_empty() && !self.channel_secret.trim().is_empty()
    }
}

pub fn strip_markdown_preserving_urls(text: &str) -> String {
    crate::platform_support::strip_markdown(text, true)
}

pub fn split_for_line(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    if text.is_empty() {
        return Vec::new();
    }
    if text.chars().count() <= max_chars {
        return vec![text.to_owned()];
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut remaining = text.to_owned();
    while !remaining.is_empty()
        && chunks.len() < LINE_MAX_MESSAGES_PER_CALL
        && remaining.chars().count() > max_chars
    {
        let chars: Vec<(usize, char)> = remaining.char_indices().collect();
        let limit_byte = chars
            .get(max_chars)
            .map_or(remaining.len(), |(index, _)| *index);
        let window = &remaining[..limit_byte];
        let half = max_chars / 2;
        let cut = ["\n\n", "\n", " "]
            .iter()
            .filter_map(|separator| window.rfind(separator))
            .find(|cut| window[..*cut].chars().count() >= half)
            .or_else(|| window.rfind(' '))
            .filter(|cut| *cut > 0)
            .unwrap_or(limit_byte);
        let head = remaining[..cut].trim_end().to_owned();
        if !head.is_empty() {
            chunks.push(head);
        }
        remaining = remaining[cut..].trim_start().to_owned();
    }
    if !remaining.is_empty() && chunks.len() < LINE_MAX_MESSAGES_PER_CALL {
        chunks.push(remaining);
    } else if !remaining.is_empty()
        && let Some(last) = chunks.last_mut()
    {
        let mut truncated: String = last.chars().take(max_chars.saturating_sub(1)).collect();
        truncated = truncated.trim_end().to_owned();
        truncated.push('…');
        *last = truncated;
    }
    chunks
}

pub fn verify_line_signature(body: &[u8], signature: &str, channel_secret: &str) -> bool {
    if signature.is_empty() || channel_secret.is_empty() {
        return false;
    }
    let expected = base64_encode(&hmac_sha256(channel_secret.as_bytes(), body));
    constant_time_eq(signature.trim().as_bytes(), expected.as_bytes())
}

pub fn resolve_chat(source: &Value) -> (String, ChatType) {
    let kind = source.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "user" => (
            source
                .get("userId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ChatType::Dm,
        ),
        "group" => (
            source
                .get("groupId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ChatType::Group,
        ),
        "room" => (
            source
                .get("roomId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            ChatType::Channel,
        ),
        _ => (String::new(), ChatType::Dm),
    }
}

/// Three-list authorization gate: users, groups and rooms (`allow_all` short-circuits).
pub fn allowed_for_source(
    source: &Value,
    allow_all: bool,
    user_ids: &[String],
    group_ids: &[String],
    room_ids: &[String],
) -> bool {
    if allow_all {
        return true;
    }
    let kind = source.get("type").and_then(Value::as_str).unwrap_or("");
    let (id, list) = match kind {
        "user" => (
            source.get("userId").and_then(Value::as_str).unwrap_or(""),
            user_ids,
        ),
        "group" => (
            source.get("groupId").and_then(Value::as_str).unwrap_or(""),
            group_ids,
        ),
        "room" => (
            source.get("roomId").and_then(Value::as_str).unwrap_or(""),
            room_ids,
        ),
        _ => ("", user_ids),
    };
    !id.is_empty() && list.iter().any(|entry| entry == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Pending,
    Ready,
    Delivered,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CacheEntry {
    state: State,
    chat_id: String,
    payload: String,
}

#[derive(Debug, Default)]
pub struct RequestCache {
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
    next_id: u64,
}

impl RequestCache {
    pub fn register_pending(&mut self, chat_id: &str) -> String {
        self.next_id += 1;
        let id = format!("line-req-{}", self.next_id);
        self.entries.insert(
            id.clone(),
            CacheEntry {
                state: State::Pending,
                chat_id: chat_id.to_owned(),
                payload: String::new(),
            },
        );
        self.order.push_back(id.clone());
        while self.order.len() > 256 {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        id
    }

    pub fn get(&self, request_id: &str) -> Option<&CacheEntry> {
        self.entries.get(request_id)
    }

    fn transition(&mut self, request_id: &str, allowed: &[State], state: State, payload: String) {
        if let Some(entry) = self.entries.get_mut(request_id)
            && allowed.contains(&entry.state)
        {
            entry.state = state;
            if state != State::Delivered {
                entry.payload = payload;
            }
        }
    }

    pub fn set_ready(&mut self, request_id: &str, payload: &str) {
        self.transition(
            request_id,
            &[State::Pending],
            State::Ready,
            payload.to_owned(),
        );
    }

    pub fn set_error(&mut self, request_id: &str, message: &str) {
        self.transition(
            request_id,
            &[State::Pending],
            State::Error,
            message.to_owned(),
        );
    }

    pub fn mark_delivered(&mut self, request_id: &str) {
        self.transition(
            request_id,
            &[State::Ready, State::Error],
            State::Delivered,
            String::new(),
        );
    }
}

pub fn build_postback_button_message(text: &str, button_label: &str, request_id: &str) -> Value {
    let truncated: String = if text.chars().count() <= 160 {
        text.to_owned()
    } else {
        let mut value: String = text.chars().take(157).collect();
        value.push_str("...");
        value
    };
    let alt: String = if text.chars().count() <= 400 {
        text.to_owned()
    } else {
        let mut value: String = text.chars().take(397).collect();
        value.push_str("...");
        value
    };
    let label: String = button_label.chars().take(20).collect();
    let display_text: String = button_label.chars().take(300).collect();
    json!({
        "type": "template",
        "altText": alt,
        "template": {
            "type": "buttons",
            "text": truncated,
            "actions": [{
                "type": "postback",
                "label": if label.is_empty() { DEFAULT_BUTTON_LABEL } else { &label },
                "data": json!({"action": "show_response", "request_id": request_id}).to_string(),
                "displayText": if display_text.is_empty() { DEFAULT_BUTTON_LABEL } else { &display_text },
            }]
        }
    })
}

fn text_message(text: &str) -> Value {
    let capped: String = if text.chars().count() <= LINE_PER_BUBBLE_CHARS {
        text.to_owned()
    } else {
        let mut value: String = text.chars().take(LINE_PER_BUBBLE_CHARS - 1).collect();
        value.push('…');
        value
    };
    json!({"type": "text", "text": capped})
}

pub fn text_messages(content: &str) -> Vec<Value> {
    split_for_line(
        &strip_markdown_preserving_urls(content),
        LINE_SAFE_BUBBLE_CHARS,
    )
    .into_iter()
    .take(LINE_MAX_MESSAGES_PER_CALL)
    .map(|chunk| text_message(&chunk))
    .collect()
}

struct SeenEvents {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenEvents {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        if self.set.contains(id) {
            return false;
        }
        self.order.push_back(id.to_owned());
        self.set.insert(id.to_owned());
        while self.order.len() > 1000 {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }
}

struct LineInner {
    config: LineConfig,
    client: reqwest::Client,
    profile_root: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    connected: AtomicBool,
    fatal: Mutex<Option<(String, String, bool)>>,
    bot_user_id: Mutex<Option<String>>,
    reply_tokens: Mutex<HashMap<String, (String, Instant)>>,
    cache: Mutex<RequestCache>,
    pending_buttons: Mutex<HashMap<String, String>>,
    dedup: Mutex<SeenEvents>,
    media_tokens: Mutex<HashMap<String, (PathBuf, Instant)>>,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    bound_addr: Mutex<Option<std::net::SocketAddr>>,
}

pub struct LinePlatform {
    inner: Arc<LineInner>,
}

impl LinePlatform {
    pub fn new(config: LineConfig) -> Result<Self> {
        let client = crate::proxy::client_builder("LINE_PROXY", None)
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the LINE HTTP client")?;
        let profile_root = config.profile_root.clone();
        let media_policy = profile_root.as_ref().map(|root| MediaPolicy::from_profile(root));
        Ok(Self {
            inner: Arc::new(LineInner {
                config,
                client,
                profile_root,
                media_policy,
                connected: AtomicBool::new(false),
                fatal: Mutex::default(),
                bot_user_id: Mutex::default(),
                reply_tokens: Mutex::default(),
                cache: Mutex::default(),
                pending_buttons: Mutex::default(),
                dedup: Mutex::new(SeenEvents::new()),
                media_tokens: Mutex::default(),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                bound_addr: Mutex::default(),
            }),
        })
    }

    pub fn config(&self) -> &LineConfig {
        &self.inner.config
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    /// Actual bound port (useful when configured with port 0 in tests).
    pub fn bound_port(&self) -> Option<u16> {
        self.inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|addr| addr.port())
    }

    pub fn format_message(&self, content: &str) -> String {
        strip_markdown_preserving_urls(content)
    }

    fn set_fatal(&self, code: &str, message: impl Into<String>, retryable: bool) -> bool {
        *self
            .inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), message.into(), retryable));
        false
    }

    fn reply_headers(&self) -> reqwest::RequestBuilder {
        self.inner
            .client
            .post(format!(
                "{}/v2/bot/message/reply",
                self.inner.config.api_base.trim_end_matches('/')
            ))
            .bearer_auth(&self.inner.config.channel_access_token)
    }

    fn push_headers(&self) -> reqwest::RequestBuilder {
        self.inner
            .client
            .post(format!(
                "{}/v2/bot/message/push",
                self.inner.config.api_base.trim_end_matches('/')
            ))
            .bearer_auth(&self.inner.config.channel_access_token)
    }

    async fn post_messages(
        &self,
        reply: bool,
        chat_id: &str,
        reply_token: &str,
        messages: &[Value],
    ) -> std::result::Result<(), (String, SendErrorKind, Option<f64>)> {
        let body = if reply {
            json!({"replyToken": reply_token, "messages": messages})
        } else {
            json!({"to": chat_id, "messages": messages})
        };
        let request = if reply {
            self.reply_headers()
        } else {
            self.push_headers()
        };
        let response = request
            .json(&body)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|error| {
                (
                    crate::platform_support::redact_secret(
                        &error.to_string(),
                        &self.inner.config.channel_access_token,
                    ),
                    classify_http_error(&error),
                    None,
                )
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let text = response.text().await.unwrap_or_default();
        let snippet: String = text.chars().take(200).collect();
        Err((
            format!(
                "LINE {} {}: {}",
                if reply { "reply" } else { "push" },
                status.as_u16(),
                snippet
            ),
            crate::platform_support::classify_status(status.as_u16()),
            retry_after,
        ))
    }

    fn consume_reply_token(&self, chat_id: &str) -> Option<String> {
        let mut tokens = self
            .inner
            .reply_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (token, expires) = tokens.remove(chat_id)?;
        (Instant::now() < expires && !token.is_empty()).then_some(token)
    }

    async fn send_messages(
        &self,
        chat_id: &str,
        messages: Vec<Value>,
        force_push: bool,
        text: bool,
    ) -> SendResult {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return SendResult::failed("LINE adapter not connected", SendErrorKind::Transient);
        }
        if messages.is_empty() {
            return SendResult::ok(None);
        }
        let batches: Vec<Vec<Value>> = messages
            .chunks(LINE_MAX_MESSAGES_PER_CALL)
            .map(|chunk| chunk.to_vec())
            .collect();
        let reply_token = if force_push {
            None
        } else {
            self.consume_reply_token(chat_id)
        };
        let mut start = 0usize;
        if let Some(token) = reply_token
            && !force_push
        {
            match self
                .post_messages(true, chat_id, &token, &batches[0])
                .await
            {
                Ok(()) => {
                    if text {
                        return SendResult::ok(Some(token));
                    }
                    start = 1;
                }
                Err(_) => {}
            }
        }
        for (index, batch) in batches.iter().enumerate().skip(start) {
            if let Err((error, kind, retry_after)) = self
                .post_messages(false, chat_id, "", batch)
                .await
            {
                let mut result = SendResult::failed(error, kind);
                result.retry_after_secs = retry_after;
                let _ = index;
                return result;
            }
        }
        SendResult::ok(None)
    }

    fn is_interim_send(content: &str, metadata: Option<&Value>) -> bool {
        if metadata
            .and_then(|value| value.get("_interim_send"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        ["⚡", "⏳", "⏩", "💾"]
            .iter()
            .any(|prefix| content.starts_with(prefix))
    }

    /// Fire the slow-LLM postback button when a reply token is still stashed for `chat_id`.
    /// Returns the request id when a button was sent.
    pub async fn fire_slow_postback(&self, chat_id: &str) -> Result<Option<String>> {
        if self.inner.pending_buttons.lock().unwrap().contains_key(chat_id) {
            return Ok(None);
        }
        let Some(token) = self.consume_reply_token(chat_id) else {
            return Ok(None);
        };
        let request_id = self
            .inner
            .cache
            .lock()
            .unwrap()
            .register_pending(chat_id);
        self.inner
            .pending_buttons
            .lock()
            .unwrap()
            .insert(chat_id.to_owned(), request_id.clone());
        let message = build_postback_button_message(
            &self.inner.config.pending_text,
            &self.inner.config.button_label,
            &request_id,
        );
        if self
            .post_messages(true, chat_id, &token, &[message])
            .await
            .is_err()
        {
            self.inner.pending_buttons.lock().unwrap().remove(chat_id);
            return Ok(None);
        }
        Ok(Some(request_id))
    }

    fn media_url(&self, token: &str, filename: &str) -> String {
        let base = if !self.inner.config.public_url.is_empty() {
            self.inner.config.public_url.clone()
        } else {
            let host = self.inner.config.host.as_deref().unwrap_or("127.0.0.1");
            if self.inner.config.port == 443 {
                format!("https://{host}")
            } else {
                format!("https://{host}:{}", self.inner.config.port)
            }
        };
        format!(
            "{base}{DEFAULT_MEDIA_PATH_PREFIX}/{token}/{}",
            encode_path_segment(filename)
        )
    }

    fn register_media_file(&self, path: &Path) -> String {
        let mut tokens = self
            .inner
            .media_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        tokens.retain(|_, (_, expires)| now < *expires);
        let token = uuid::Uuid::new_v4().simple().to_string();
        tokens.insert(
            token.clone(),
            (
                path.to_path_buf(),
                now + Duration::from_secs(MEDIA_TOKEN_TTL_SECONDS),
            ),
        );
        token
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return SendResult::failed("LINE adapter not connected", SendErrorKind::Transient);
        }
        let location = media.location.trim();
        if location.is_empty() {
            return SendResult::failed("LINE media location is empty", SendErrorKind::BadFormat);
        }
        let path = PathBuf::from(location);
        if !path.is_file() {
            return SendResult::failed(
                format!("LINE media file not found: {location}"),
                SendErrorKind::NotFound,
            );
        }
        if let Some(policy) = &self.inner.media_policy
            && policy
                .validate(location, crate::platform_support::now_seconds())
                .is_none()
        {
            return SendResult::failed(
                "LINE media path rejected by the media policy",
                SendErrorKind::Forbidden,
            );
        }
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) as usize;
        let (kind, limit, message_type) = match media.kind {
            MessageType::Photo => ("image", LINE_IMAGE_MAX_BYTES, "image"),
            MessageType::Voice | MessageType::Audio => ("audio", LINE_AV_MAX_BYTES, "audio"),
            MessageType::Video => ("video", LINE_AV_MAX_BYTES, "video"),
            _ => ("document", LINE_AV_MAX_BYTES, "document"),
        };
        if kind != "document" && size > limit {
            return SendResult::failed(
                format!("{kind} exceeds {} MB LINE limit", limit / (1024 * 1024)),
                SendErrorKind::TooLong,
            );
        }
        if kind == "document" {
            return SendResult::failed(
                "LINE does not support document bubbles",
                SendErrorKind::BadFormat,
            );
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("media");
        let token = self.register_media_file(&path);
        let url = self.media_url(&token, filename);
        if kind != "audio" && !url.starts_with("https://") {
            return SendResult::failed(
                format!("LINE {kind} URL must be HTTPS: {url}"),
                SendErrorKind::BadFormat,
            );
        }
        let mut messages = match message_type {
            "image" => vec![json!({
                "type": "image",
                "originalContentUrl": url,
                "previewImageUrl": url,
            })],
            "audio" => vec![json!({
                "type": "audio",
                "originalContentUrl": url,
                "duration": 1000,
            })],
            _ => vec![json!({
                "type": "video",
                "originalContentUrl": url,
                "previewImageUrl": url,
            })],
        };
        if let Some(caption) = caption.filter(|text| !text.trim().is_empty()) {
            messages.push(text_message(caption));
        }
        self.send_messages(chat_id, messages, false, false).await
    }

    async fn bot_user_id(&self) -> Option<String> {
        if let Some(id) = self
            .inner
            .bot_user_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Some(id);
        }
        let response = self
            .inner
            .client
            .get(format!(
                "{}/v2/bot/info",
                self.inner.config.api_base.trim_end_matches('/')
            ))
            .bearer_auth(&self.inner.config.channel_access_token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let value: Value = response.json().await.ok()?;
        let id = value.get("userId").and_then(Value::as_str)?.to_owned();
        *self
            .inner
            .bot_user_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id.clone());
        Some(id)
    }

    async fn fetch_content(&self, message_id: &str) -> Option<Vec<u8>> {
        let response = self
            .inner
            .client
            .get(format!(
                "{}/v2/bot/message/{message_id}/content",
                self.inner.config.data_base.trim_end_matches('/')
            ))
            .bearer_auth(&self.inner.config.channel_access_token)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = response.bytes().await.ok()?;
        if bytes.len() > LINE_AV_MAX_BYTES {
            return None;
        }
        Some(bytes.to_vec())
    }

    async fn cache_inbound_media(
        &self,
        message_id: &str,
        msg_type: &str,
        file_name: Option<&str>,
    ) -> Option<MediaAttachment> {
        let bytes = self.fetch_content(message_id).await?;
        let (kind, ext, fallback_mime) = match msg_type {
            "image" => (MediaKind::Image, ".jpg", "image/jpeg"),
            "audio" => (MediaKind::Audio, ".m4a", "audio/mp4"),
            "video" => (MediaKind::Video, ".mp4", "video/mp4"),
            _ => (MediaKind::Document, ".bin", "application/octet-stream"),
        };
        let root = self.inner.profile_root.as_ref()?;
        let path = media::cache_media_bytes(root, kind, ext, &bytes).ok()?;
        let mime = match msg_type {
            "file" => {
                let name = file_name.unwrap_or("file.bin").to_ascii_lowercase();
                if name.ends_with(".txt") || name.ends_with(".md") || name.ends_with(".json") {
                    "text/plain".to_owned()
                } else if name.ends_with(".pdf") {
                    "application/pdf".to_owned()
                } else if name.ends_with(".png") {
                    "image/png".to_owned()
                } else {
                    fallback_mime.to_owned()
                }
            }
            _ => fallback_mime.to_owned(),
        };
        let kind = match msg_type {
            "image" => MessageType::Photo,
            "audio" => MessageType::Voice,
            "video" => MessageType::Video,
            _ => MessageType::Document,
        };
        Some(MediaAttachment {
            kind,
            location: path.to_string_lossy().into_owned(),
            mime_type: Some(mime),
            file_name: file_name.map(str::to_owned),
        })
    }

    async fn dispatch_event(&self, event: &Value) {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let source = event.get("source").cloned().unwrap_or(Value::Null);
        if let Some(id) = event
            .get("webhookEventId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if !self
                .inner
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id)
            {
                return;
            }
        }
        let source_user = source.get("userId").and_then(Value::as_str).unwrap_or("");
        if let Some(bot) = self.bot_user_id().await
            && !bot.is_empty()
            && source_user == bot
        {
            return;
        }
        if !allowed_for_source(
            &source,
            self.inner.config.allow_all_users,
            &self.inner.config.allowed_users,
            &self.inner.config.allowed_groups,
            &self.inner.config.allowed_rooms,
        ) {
            return;
        }
        match event_type {
            "message" => self.handle_message_event(event).await,
            "postback" => self.handle_postback_event(event).await,
            _ => {}
        }
    }

    async fn handle_message_event(&self, event: &Value) {
        let message = event.get("message").cloned().unwrap_or(Value::Null);
        let msg_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        let message_id = message.get("id").and_then(Value::as_str).unwrap_or("");
        let reply_token = event.get("replyToken").and_then(Value::as_str).unwrap_or("");
        let source_value = event.get("source").cloned().unwrap_or(Value::Null);
        let (chat_id, chat_type) = resolve_chat(&source_value);
        if chat_id.is_empty() {
            return;
        }
        if !reply_token.is_empty() {
            if let Ok(mut tokens) = self.inner.reply_tokens.lock() {
                tokens.insert(
                    chat_id.clone(),
                    (
                        reply_token.to_owned(),
                        Instant::now() + Duration::from_secs(LINE_REPLY_TOKEN_TTL_SECONDS),
                    ),
                );
            }
        }
        let user_id = source_value
            .get("userId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(&chat_id)
            .to_owned();
        let mut media_attachments = Vec::new();
        let mut message_type = match msg_type {
            "image" => MessageType::Photo,
            "video" => MessageType::Video,
            "audio" => MessageType::Voice,
            "file" => MessageType::Document,
            "sticker" => MessageType::Sticker,
            _ => MessageType::Text,
        };
        let text = match msg_type {
            "text" => message
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            "image" | "video" | "audio" | "file" => {
                if let Some(attachment) = self
                    .cache_inbound_media(
                        message_id,
                        msg_type,
                        message
                            .get("fileName")
                            .or_else(|| message.get("file_name"))
                            .and_then(Value::as_str),
                    )
                    .await
                {
                    message_type = attachment.kind;
                    media_attachments.push(attachment);
                }
                format!("[{msg_type}]")
            }
            "sticker" => {
                let keywords = message
                    .get("keywords")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                if keywords.is_empty() {
                    "[sticker]".to_owned()
                } else {
                    format!("[sticker: {keywords}]")
                }
            }
            "location" => {
                let title = message.get("title").and_then(Value::as_str).unwrap_or("");
                let address = message.get("address").and_then(Value::as_str).unwrap_or("");
                format!("[location: {title} {address}]")
                    .trim()
                    .to_owned()
            }
            other => format!("[unsupported message type: {other}]"),
        };
        if chat_type == ChatType::Dm && !chat_id.is_empty() {
            let loading_chat = chat_id.clone();
            let client = self.inner.client.clone();
            let url = format!(
                "{}/v2/bot/chat/loading/start",
                self.inner.config.api_base.trim_end_matches('/')
            );
            let token = self.inner.config.channel_access_token.clone();
            tokio::spawn(async move {
                let _ = client
                    .post(url)
                    .bearer_auth(token)
                    .json(&json!({"chatId": loading_chat, "loadingSeconds": 5}))
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await;
            });
        }
        let mut source = SessionSource::new(PlatformId::new("line"), chat_id.clone());
        source.chat_name = Some(chat_id);
        source.chat_type = chat_type;
        source.user_id = Some(user_id.clone());
        source.user_name = Some(user_id);
        source.message_id = Some(message_id.to_owned());
        let mut event = MessageEvent {
            text,
            message_type,
            source,
            message_id: Some(message_id.to_owned()),
            media: media_attachments,
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            timestamp: event
                .get("timestamp")
                .and_then(Value::as_i64)
                .map(|ms| ms as f64 / 1000.0),
            admission_seq: None,
        };
        if event.text.starts_with('/') {
            event.message_type = MessageType::Command;
        }
        let sender = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sender) = sender {
            let _ = sender.send(event).await;
        }
    }

    async fn handle_postback_event(&self, event: &Value) {
        let reply_token = event.get("replyToken").and_then(Value::as_str).unwrap_or("");
        let source_value = event.get("source").cloned().unwrap_or(Value::Null);
        let (chat_id, _) = resolve_chat(&source_value);
        if reply_token.is_empty() {
            return;
        }
        let data = event
            .get("postback")
            .and_then(|value| value.get("data"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Ok(parsed) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if parsed.get("action").and_then(Value::as_str) != Some("show_response") {
            return;
        }
        let request_id = parsed
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let entry = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request_id)
            .filter(|entry| entry.chat_id == chat_id)
            .cloned();
        let Some(entry) = entry else {
            if !request_id.is_empty() {
                let mut buttons = self
                    .inner
                    .pending_buttons
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if buttons.get(&chat_id).map(String::as_str) == Some(request_id) {
                    buttons.remove(&chat_id);
                }
            }
            let _ = self
                .post_messages(
                    true,
                    &chat_id,
                    reply_token,
                    &[text_message(&self.inner.config.expired_text)],
                )
                .await;
            return;
        };
        let messages = match entry.state {
            State::Ready => text_messages(&entry.payload),
            State::Error => vec![text_message(if entry.payload.is_empty() {
                &self.inner.config.interrupted_text
            } else {
                &entry.payload
            })],
            State::Delivered => vec![text_message(&self.inner.config.delivered_text)],
            State::Pending => vec![text_message(&self.inner.config.pending_text)],
        };
        match self
            .post_messages(true, &chat_id, reply_token, &messages)
            .await
        {
            Ok(()) => {}
            Err(_) if entry.state == State::Ready => {
                if self
                    .post_messages(false, &chat_id, "", &messages)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => return,
        }
        if matches!(entry.state, State::Ready | State::Error) {
            self.inner
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_delivered(request_id);
            self.inner
                .pending_buttons
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&chat_id);
        }
    }
}

fn encode_path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

async fn line_webhook(
    AxumState(inner): AxumState<Arc<LineInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > inner.config.max_body_bytes {
        return (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response();
    }
    let signature = headers
        .get("x-line-signature")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !verify_line_signature(&body, signature, &inner.config.channel_secret) {
        return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "bad json").into_response();
    };
    let platform = LinePlatform {
        inner: inner.clone(),
    };
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        for event in events {
            platform.dispatch_event(event).await;
        }
    }
    (StatusCode::OK, "ok").into_response()
}

async fn line_health() -> Response {
    axum::Json(json!({"status": "ok", "platform": "line"})).into_response()
}

async fn line_media(
    AxumState(inner): AxumState<Arc<LineInner>>,
    AxumPath((token, _filename)): AxumPath<(String, String)>,
) -> Response {
    let entry = inner
        .media_tokens
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&token)
        .cloned();
    let Some((path, expires)) = entry else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if Instant::now() > expires {
        inner
            .media_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token);
        return (StatusCode::GONE, "gone").into_response();
    }
    if !path.is_file() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(_) => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let allowed = inner
        .profile_root
        .as_ref()
        .and_then(|root| root.canonicalize().ok())
        .is_some_and(|root| canonical.starts_with(root))
        || std::env::temp_dir()
            .canonicalize()
            .is_ok_and(|root| canonical.starts_with(root));
    if !allowed {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let Ok(bytes) = std::fs::read(&canonical) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let content_type = guess_content_type(&canonical);
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[async_trait]
impl Platform for LinePlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("line")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(LINE_SAFE_BUBBLE_CHARS),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            return Ok(self.set_fatal(
                "config_missing",
                "LINE_CHANNEL_ACCESS_TOKEN and LINE_CHANNEL_SECRET must be set",
                false,
            ));
        }
        let _ = self.bot_user_id().await;
        let host = self.inner.config.host.as_deref().unwrap_or("127.0.0.1");
        let bind = format!("{host}:{}", self.inner.config.port);
        let listener = match TcpListener::bind(&bind).await {
            Ok(listener) => listener,
            Err(error) => {
                return Ok(self.set_fatal(
                    "bind_failed",
                    format!("Could not bind LINE webhook on {bind}: {error}"),
                    true,
                ));
            }
        };
        *self
            .inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        let media_route = format!("{DEFAULT_MEDIA_PATH_PREFIX}/{{token}}/{{filename}}");
        let health_route = format!("{}/health", self.inner.config.webhook_path);
        let app = Router::new()
            .route(&self.inner.config.webhook_path, post(line_webhook))
            .route(&health_route, get(line_health))
            .route(&media_route, get(line_media))
            .with_state(self.inner.clone());
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        self.inner.connected.store(true, Ordering::SeqCst);
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        self.inner.connected.store(false, Ordering::SeqCst);
        if let Some(stop) = self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        self.inner
            .media_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(())
    }

    async fn listen(
        &self,
        inbound: InboundSender,
        shutdown: CancellationToken,
    ) -> Result<()> {
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbound);
        shutdown.cancelled().await;
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let pending_rid = self
            .inner
            .pending_buttons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned();
        if let Some(rid) = pending_rid
            && !Self::is_interim_send(content, metadata)
        {
            let mut cache = self
                .inner
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&rid)
                && entry.state == State::Pending
            {
                cache.set_ready(&rid, content);
                return SendResult::ok(Some(rid));
            }
            drop(cache);
            self.inner
                .pending_buttons
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(chat_id);
        }
        let messages = text_messages(content);
        self.send_messages(chat_id, messages, false, true).await
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        if chat_id.starts_with('U') {
            let _ = self
                .inner
                .client
                .post(format!(
                    "{}/v2/bot/chat/loading/start",
                    self.inner.config.api_base.trim_end_matches('/')
                ))
                .bearer_auth(&self.inner.config.channel_access_token)
                .json(&json!({"chatId": chat_id, "loadingSeconds": 5}))
                .timeout(Duration::from_secs(5))
                .send()
                .await;
        }
        Ok(())
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media(chat_id, media, caption).await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let chat_type = match chat_id.chars().next() {
            Some('U') => "dm",
            Some('C') => "group",
            Some('R') => "channel",
            _ => "dm",
        };
        json!({"name": chat_id, "type": chat_type})
    }
}

/// Registry entry: requires the channel access token and channel secret.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "line",
        "LINE",
        PlatformSource::Builtin,
        &["LINE_CHANNEL_ACCESS_TOKEN", "LINE_CHANNEL_SECRET"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = LineConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[line] channel_access_token and channel_secret are required");
                return None;
            }
            match LinePlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[line] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
