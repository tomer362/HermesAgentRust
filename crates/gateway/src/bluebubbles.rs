//! BlueBubbles (iMessage) adapter, ported from upstream `plugins/platforms/bluebubbles/adapter.py`.
//!
//! Talks to a local BlueBubbles macOS server over its password-authenticated REST API
//! (`/api/v1/...`) with an axum webhook listener receiving `new-message`/`updated-message`
//! events (JSON or form-encoded with a JSON `payload`/`data`/`message` field). Covers webhook
//! registration/reuse/unregistration, timing-safe webhook password checks, group mention
//! gating, tapback/self filtering, sender-authorized attachment downloads into the profile
//! media cache, paragraph text chunking (4000 chars), strict chat-identifier → GUID resolution
//! (never participant-only matches), private-API replies/typing/read receipts, and multipart
//! attachment uploads. Voice-memo transcription gating and full private-API tapback sending
//! remain documented gaps.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized};
use crate::codec::{constant_time_eq, parse_form};
use crate::media::{self, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::platform_support::{
    classify_http_error, extra_bool, extra_list, extra_text, mention_patterns_from, parse_boolish,
    redact_secret, strip_leading_mention, strip_markdown,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_WEBHOOK_HOST: &str = "127.0.0.1";
pub const DEFAULT_WEBHOOK_PORT: u16 = 8645;
pub const DEFAULT_WEBHOOK_PATH: &str = "/bluebubbles-webhook";
pub const MAX_TEXT_LENGTH: usize = 4000;
pub const WEBHOOK_MAX_BODY_BYTES: usize = 1_048_576;
pub const DEFAULT_MENTION_PATTERNS: [&str; 2] = [
    r"(?i)\b@?hermes\s+agent\b[,:\-]?",
    r"(?i)\b@?hermes\b[,:\-]?",
];
const TAPBACK_CODES: std::ops::RangeInclusive<i64> = 2000..=3005;
const MESSAGE_EVENTS: [&str; 3] = ["new-message", "message", "updated-message"];
const LOCAL_HOSTS: [&str; 4] = ["0.0.0.0", "127.0.0.1", "localhost", "::"];
const GUID_CACHE_SIZE: usize = 500;

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("BLUEBUBBLES_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("BLUEBUBBLES_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct BlueBubblesConfig {
    pub server_url: String,
    pub password: String,
    pub webhook_host: String,
    pub webhook_port: u16,
    pub webhook_path: String,
    pub send_read_receipts: bool,
    pub require_mention: bool,
    pub mention_patterns: Vec<regex::Regex>,
    pub allowed_users: Vec<String>,
    pub allow_all_users: bool,
    pub profile_root: Option<PathBuf>,
    pub max_body_bytes: usize,
}

impl Default for BlueBubblesConfig {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            password: String::new(),
            webhook_host: DEFAULT_WEBHOOK_HOST.to_owned(),
            webhook_port: DEFAULT_WEBHOOK_PORT,
            webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
            send_read_receipts: true,
            require_mention: false,
            mention_patterns: Vec::new(),
            allowed_users: Vec::new(),
            allow_all_users: false,
            profile_root: None,
            max_body_bytes: WEBHOOK_MAX_BODY_BYTES,
        }
    }
}

pub fn normalize_server_url(raw: &str) -> String {
    let value = raw.trim();
    if value.is_empty() {
        return String::new();
    }
    let value = if Regex::new(r"(?i)^https?://").unwrap().is_match(value) {
        value.to_owned()
    } else {
        format!("http://{value}")
    };
    value.trim_end_matches('/').to_owned()
}

impl BlueBubblesConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let server_url = extra_text(extra, "server_url", "BLUEBUBBLES_SERVER_URL", env)
            .map(|value| normalize_server_url(&value))
            .unwrap_or_default();
        let password = extra
            .get("password")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| env("BLUEBUBBLES_PASSWORD"))
            .unwrap_or_default();
        let password = if password.trim().is_empty() {
            String::new()
        } else {
            password
        };
        let host = extra_text(extra, "webhook_host", "BLUEBUBBLES_WEBHOOK_HOST", env)
            .unwrap_or_else(|| defaults.webhook_host.clone());
        let path = extra_text(extra, "webhook_path", "BLUEBUBBLES_WEBHOOK_PATH", env)
            .unwrap_or_else(|| defaults.webhook_path.clone());
        let webhook_path = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        let require_mention = match extra.get("require_mention") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => parse_boolish(text, false),
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            None => env("BLUEBUBBLES_REQUIRE_MENTION")
                .map(|value| parse_boolish(&value, false))
                .unwrap_or(false),
            _ => false,
        };
        let mention_patterns = if extra.contains_key("mention_patterns") {
            crate::platform_support::compile_mention_patterns(extra.get("mention_patterns"))
        } else if let Some(raw) = env("BLUEBUBBLES_MENTION_PATTERNS") {
            crate::platform_support::compile_mention_patterns(Some(&Value::String(raw)))
        } else {
            mention_patterns_from(
                extra,
                "__absent__",
                "__absent__",
                &DEFAULT_MENTION_PATTERNS,
                &|_| None,
            )
        };
        let mention_patterns = if mention_patterns.is_empty() {
            mention_patterns_from(
                extra,
                "__absent__",
                "__absent__",
                &DEFAULT_MENTION_PATTERNS,
                &|_| None,
            )
        } else {
            mention_patterns
        };
        Self {
            server_url,
            password,
            webhook_host: host,
            webhook_port: extra_text(extra, "webhook_port", "BLUEBUBBLES_WEBHOOK_PORT", env)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(defaults.webhook_port),
            webhook_path,
            send_read_receipts: extra_bool(
                extra,
                "send_read_receipts",
                "BLUEBUBBLES_SEND_READ_RECEIPTS",
                defaults.send_read_receipts,
                env,
            ),
            require_mention,
            mention_patterns,
            allowed_users: extra_list(extra, "allowed_users", "BLUEBUBBLES_ALLOWED_USERS", env),
            allow_all_users: extra_bool(
                extra,
                "allow_all_users",
                "BLUEBUBBLES_ALLOW_ALL_USERS",
                false,
                env,
            ),
            profile_root: extra
                .get("profile_root")
                .and_then(Value::as_str)
                .map(PathBuf::from),
            max_body_bytes: extra_text(extra, "max_body_bytes", "BLUEBUBBLES_MAX_BODY_BYTES", env)
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(defaults.max_body_bytes)
                .max(1),
        }
    }

    pub fn configured(&self) -> bool {
        !self.server_url.is_empty() && !self.password.is_empty()
    }

    pub fn api_url(&self, path: &str) -> String {
        let separator = if path.contains('?') { '&' } else { '?' };
        format!(
            "{}{path}{separator}password={}",
            self.server_url,
            encode_query(&self.password)
        )
    }

    pub fn webhook_url(&self) -> String {
        let host = if LOCAL_HOSTS.contains(&self.webhook_host.as_str()) {
            "localhost"
        } else {
            self.webhook_host.as_str()
        };
        format!("http://{host}:{}{}", self.webhook_port, self.webhook_path)
    }

    pub fn webhook_register_url(&self) -> String {
        if self.password.is_empty() {
            self.webhook_url()
        } else {
            format!(
                "{}?password={}",
                self.webhook_url(),
                encode_query(&self.password)
            )
        }
    }
}

fn encode_query(value: &str) -> String {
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

pub fn format_message(content: &str) -> String {
    strip_markdown(content, true)
}

fn closed_audio_ext(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "audio/mp3" | "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/wav" => ".wav",
        "audio/x-caf" => ".mp3",
        "audio/mp4" | "audio/aac" => ".m4a",
        _ => ".mp3",
    }
}

fn closed_image_ext(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/heic" | "image/heif" | "image/tiff" => ".jpg",
        _ => ".jpg",
    }
}

pub fn is_voice_attachment(att: &Value) -> bool {
    let mime = att.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let uti = att.get("uti").and_then(Value::as_str).unwrap_or("");
    mime.to_ascii_lowercase().starts_with("audio/") || uti.ends_with("caf")
}

fn value_string(candidates: &[Option<&Value>]) -> Option<String> {
    for value in candidates.iter().copied().flatten() {
        let text = match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        };
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// Extract the message record from the nested BlueBubbles payload shapes.
pub fn extract_payload_record(payload: &Value) -> Value {
    if let Some(data) = payload.get("data") {
        if data.is_object() {
            return data.clone();
        }
        if let Some(first) = data
            .as_array()
            .and_then(|items| items.iter().find(|item| item.is_object()))
        {
            return first.clone();
        }
    }
    if let Some(message) = payload.get("message").filter(|value| value.is_object()) {
        return message.clone();
    }
    payload.clone()
}

#[derive(Debug, Clone)]
pub struct BlueBubblesWebhook {
    pub event_type: Option<String>,
    pub record: Value,
    pub chat_guid: Option<String>,
    pub chat_identifier: Option<String>,
    pub sender: Option<String>,
    pub text: String,
    pub is_group: bool,
    pub message_id: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub attachments: Vec<Value>,
    pub raw: Value,
}

/// Parse and classify one webhook body (JSON, else form-encoded with a JSON field).
pub fn parse_webhook_payload(raw: &[u8]) -> std::result::Result<Value, String> {
    let text = String::from_utf8_lossy(raw);
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => Ok(value),
        Err(_) => {
            let form: BTreeMap<String, String> = parse_form(&text).into_iter().collect();
            let payload = form
                .get("payload")
                .or_else(|| form.get("data"))
                .or_else(|| form.get("message"))
                .map(String::as_str)
                .unwrap_or("");
            if payload.is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str::<Value>(payload).map_err(|error| error.to_string())
            }
        }
    }
}

pub fn classify_webhook(payload: &Value) -> Option<BlueBubblesWebhook> {
    let event_type = value_string(&[payload.get("type"), payload.get("event")]);
    if let Some(event) = &event_type
        && !event.is_empty()
        && !MESSAGE_EVENTS.contains(&event.as_str())
    {
        return None;
    }
    let record = extract_payload_record(payload);
    let from_me = record
        .get("isFromMe")
        .or_else(|| record.get("fromMe"))
        .or_else(|| record.get("is_from_me"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if from_me {
        return None;
    }
    if let Some(assoc) = record.get("associatedMessageType").and_then(Value::as_i64)
        && TAPBACK_CODES.contains(&assoc)
    {
        return None;
    }
    let text = value_string(&[
        record.get("text"),
        record.get("message"),
        record.get("body"),
    ])
    .unwrap_or_default();
    let mut chat_guid = value_string(&[
        record.get("chatGuid"),
        payload.get("chatGuid"),
        record.get("chat_guid"),
        payload.get("chat_guid"),
        payload.get("guid"),
    ]);
    if chat_guid.is_none()
        && let Some(first) = record
            .get("chats")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(Value::as_object)
    {
        chat_guid = value_string(&[first.get("guid"), first.get("chatGuid")]);
    }
    let mut chat_identifier = value_string(&[
        record.get("chatIdentifier"),
        record.get("identifier"),
        payload.get("chatIdentifier"),
        payload.get("identifier"),
    ]);
    let handle_address = record
        .get("handle")
        .and_then(Value::as_object)
        .and_then(|handle| handle.get("address"));
    let mut sender = value_string(&[
        handle_address,
        record.get("sender"),
        record.get("from"),
        record.get("address"),
    ]);
    if chat_guid.is_none() && chat_identifier.is_none() && sender.is_some() {
        chat_identifier = sender.clone();
    }
    if sender.is_none() {
        sender = chat_identifier.clone().or_else(|| chat_guid.clone());
    }
    let is_group = record
        .get("isGroup")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || chat_guid
            .as_deref()
            .is_some_and(|guid| guid.contains(";+;"));
    let attachments: Vec<Value> = record
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| item.is_object())
        .collect();
    Some(BlueBubblesWebhook {
        event_type,
        record: record.clone(),
        chat_guid,
        chat_identifier,
        sender,
        text,
        is_group,
        message_id: value_string(&[
            record.get("guid"),
            record.get("messageGuid"),
            record.get("id"),
        ]),
        reply_to_message_id: value_string(&[
            record.get("threadOriginatorGuid"),
            record.get("associatedMessageGuid"),
        ]),
        attachments,
        raw: payload.clone(),
    })
}

struct BlueBubblesInner {
    config: BlueBubblesConfig,
    authz: AuthzNames,
    client: reqwest::Client,
    connected: AtomicBool,
    private_api: AtomicBool,
    helper_connected: AtomicBool,
    fatal: Mutex<Option<(String, String, bool)>>,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    bound_addr: Mutex<Option<std::net::SocketAddr>>,
    profile_root: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    guid_cache: Mutex<VecDeque<(String, String)>>,
}

pub struct BlueBubblesPlatform {
    inner: Arc<BlueBubblesInner>,
}

impl BlueBubblesPlatform {
    pub fn new(config: BlueBubblesConfig) -> Result<Self> {
        let client = crate::proxy::client_builder("BLUEBUBBLES_PROXY", None)
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the BlueBubbles HTTP client")?;
        let profile_root = config.profile_root.clone();
        let media_policy = profile_root
            .as_ref()
            .map(|root| MediaPolicy::from_profile(root));
        Ok(Self {
            inner: Arc::new(BlueBubblesInner {
                config,
                authz: authz_names(),
                client,
                connected: AtomicBool::new(false),
                private_api: AtomicBool::new(false),
                helper_connected: AtomicBool::new(false),
                fatal: Mutex::default(),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                bound_addr: Mutex::default(),
                profile_root,
                media_policy,
                guid_cache: Mutex::default(),
            }),
        })
    }

    pub fn config(&self) -> &BlueBubblesConfig {
        &self.inner.config
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn bound_port(&self) -> Option<u16> {
        self.inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|addr| addr.port())
    }

    pub fn format_message(&self, content: &str) -> String {
        format_message(content)
    }

    fn safe_error(&self, text: &str) -> String {
        redact_secret(text, &self.inner.config.password)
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

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn sender_authorized(&self, sender: &str, chat_type: ChatType, chat_id: &str) -> bool {
        if self.inner.config.allow_all_users
            || self
                .inner
                .config
                .allowed_users
                .iter()
                .any(|entry| entry == "*" || entry == sender)
        {
            return true;
        }
        if !self.inner.config.allowed_users.is_empty() {
            return false;
        }
        let mut source = SessionSource::new(PlatformId::new("bluebubbles"), chat_id.to_owned());
        source.chat_type = chat_type;
        source.user_id = Some(sender.to_owned());
        let env = |name: &str| hermes_config::credentials::get(name);
        is_authorized(&source, &self.inner.authz, None, &env)
    }

    async fn api_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, (String, SendErrorKind)> {
        let mut request = self
            .inner
            .client
            .request(method, self.inner.config.api_url(path));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|error| {
            (
                self.safe_error(&error.to_string()),
                classify_http_error(&error),
            )
        })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err((
                self.safe_error(&format!("BlueBubbles HTTP {}: {}", status.as_u16(), text)),
                crate::platform_support::classify_status(status.as_u16()),
            ));
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str::<Value>(&text).map_err(|error| {
            (
                self.safe_error(&format!("BlueBubbles invalid JSON: {error}")),
                SendErrorKind::Unknown,
            )
        })
    }

    async fn post_message_result(&self, path: &str, payload: Value) -> SendResult {
        match self
            .api_json(reqwest::Method::POST, path, Some(payload))
            .await
        {
            Ok(response) => {
                let data = response.get("data").cloned().unwrap_or(Value::Null);
                let id = value_string(&[data.get("guid"), data.get("messageGuid")])
                    .unwrap_or_else(|| "ok".to_owned());
                SendResult::ok(Some(id))
            }
            Err((error, kind)) => SendResult::failed(error, kind),
        }
    }

    async fn resolve_chat_guid(&self, target: &str) -> Option<String> {
        let target = target.trim();
        if target.is_empty() {
            return None;
        }
        if target.contains(';') {
            return Some(target.to_owned());
        }
        {
            let mut cache = self
                .inner
                .guid_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(position) = cache.iter().position(|(key, _)| key == target)
                && let Some(entry) = cache.remove(position)
            {
                let guid = entry.1.clone();
                cache.push_back(entry);
                return Some(guid);
            }
        }
        let response = self
            .api_json(
                reqwest::Method::POST,
                "/api/v1/chat/query",
                Some(json!({"limit": 100, "offset": 0})),
            )
            .await
            .ok()?;
        for chat in response
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let identifier = chat
                .get("chatIdentifier")
                .and_then(Value::as_str)
                .or_else(|| chat.get("identifier").and_then(Value::as_str));
            if identifier != Some(target) {
                continue;
            }
            if let Some(guid) = chat
                .get("guid")
                .and_then(Value::as_str)
                .or_else(|| chat.get("chatGuid").and_then(Value::as_str))
                .filter(|guid| !guid.is_empty())
            {
                let mut cache = self
                    .inner
                    .guid_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.push_back((target.to_owned(), guid.to_owned()));
                while cache.len() > GUID_CACHE_SIZE {
                    cache.pop_front();
                }
                return Some(guid.to_owned());
            }
        }
        None
    }

    fn temp_guid() -> String {
        format!("temp-{}", uuid::Uuid::new_v4().simple())
    }

    fn private_api_ready(&self) -> bool {
        self.inner.private_api.load(Ordering::SeqCst)
            && self.inner.helper_connected.load(Ordering::SeqCst)
    }

    async fn private_api_chat_call(&self, chat_id: &str, action: &str, delete: bool) -> bool {
        if !self.private_api_ready() {
            return false;
        }
        let Some(guid) = self.resolve_chat_guid(chat_id).await else {
            return false;
        };
        let url = self
            .inner
            .config
            .api_url(&format!("/api/v1/chat/{}/{action}", encode_query(&guid)));
        let request = if delete {
            self.inner.client.delete(url)
        } else {
            self.inner.client.post(url)
        };
        request.timeout(Duration::from_secs(5)).send().await.is_ok()
    }

    fn webhook_register_url(&self) -> String {
        self.inner.config.webhook_register_url()
    }

    async fn find_registered_webhooks(&self, url: &str) -> Vec<Value> {
        let Ok(response) = self
            .api_json(reqwest::Method::GET, "/api/v1/webhook", None)
            .await
        else {
            return Vec::new();
        };
        response
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.get("url").and_then(Value::as_str) == Some(url))
            .collect()
    }

    pub async fn register_webhook(&self) -> bool {
        let url = self.webhook_register_url();
        if !self.find_registered_webhooks(&url).await.is_empty() {
            return true;
        }
        match self
            .api_json(
                reqwest::Method::POST,
                "/api/v1/webhook",
                Some(json!({"url": url, "events": ["new-message", "updated-message"]})),
            )
            .await
        {
            Ok(response) => {
                let status = response
                    .get("status")
                    .and_then(Value::as_u64)
                    .unwrap_or(200);
                (200..300).contains(&status)
            }
            Err(_) => false,
        }
    }

    pub async fn unregister_webhook(&self) -> bool {
        let url = self.webhook_register_url();
        let mut removed = false;
        for entry in self.find_registered_webhooks(&url).await {
            let Some(id) = entry.get("id").and_then(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            }) else {
                continue;
            };
            if self
                .api_json(
                    reqwest::Method::DELETE,
                    &format!("/api/v1/webhook/{id}"),
                    None,
                )
                .await
                .is_ok()
            {
                removed = true;
            }
        }
        removed
    }

    async fn download_attachment(&self, att_guid: &str, att: &Value) -> Option<MediaAttachment> {
        if att_guid.is_empty() {
            return None;
        }
        let response = self
            .inner
            .client
            .get(self.inner.config.api_url(&format!(
                "/api/v1/attachment/{}/download",
                encode_query(att_guid)
            )))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = response.bytes().await.ok()?;
        let mime = att
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let root = self.inner.profile_root.as_ref()?;
        let voice = is_voice_attachment(att);
        let effective_mime = if voice && !mime.starts_with("audio/") {
            "audio/x-caf".to_owned()
        } else if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        };
        let transfer_name = att
            .get("transferName")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("file_{}.bin", uuid::Uuid::new_v4().simple()));
        let (kind, media_kind, ext) = if effective_mime.starts_with("image/") {
            (
                MessageType::Photo,
                MediaKind::Image,
                closed_image_ext(&effective_mime).to_owned(),
            )
        } else if effective_mime.starts_with("audio/") {
            (
                if voice {
                    MessageType::Voice
                } else {
                    MessageType::Audio
                },
                MediaKind::Audio,
                closed_audio_ext(&effective_mime).to_owned(),
            )
        } else if effective_mime.starts_with("video/") {
            (MessageType::Video, MediaKind::Video, ".mp4".to_owned())
        } else {
            let ext = Path::new(&transfer_name)
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| format!(".{value}"))
                .unwrap_or_else(|| ".bin".to_owned());
            (MessageType::Document, MediaKind::Document, ext)
        };
        let path = media::cache_media_bytes(root, media_kind, &ext, &bytes).ok()?;
        Some(MediaAttachment {
            kind,
            location: path.to_string_lossy().into_owned(),
            mime_type: Some(effective_mime),
            file_name: Some(transfer_name),
        })
    }

    async fn collect_attachments(&self, attachments: &[Value]) -> Vec<MediaAttachment> {
        let mut media_out = Vec::new();
        for att in attachments {
            let guid = att.get("guid").and_then(Value::as_str).unwrap_or("");
            if let Some(attachment) = self.download_attachment(guid, att).await {
                media_out.push(attachment);
            }
        }
        media_out
    }

    async fn mark_read(&self, chat_id: &str) -> bool {
        self.private_api_chat_call(chat_id, "read", false).await
    }
}

async fn bluebubbles_health() -> Response {
    (StatusCode::OK, "ok").into_response()
}

fn webhook_token(headers: &HeaderMap, query: &BTreeMap<String, String>) -> Option<String> {
    query
        .get("password")
        .or_else(|| query.get("guid"))
        .cloned()
        .or_else(|| {
            headers
                .get("x-password")
                .or_else(|| headers.get("x-guid"))
                .or_else(|| headers.get("x-bluebubbles-guid"))
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
}

async fn bluebubbles_webhook(
    State(inner): State<Arc<BlueBubblesInner>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    let token = webhook_token(&headers, &query).unwrap_or_default();
    if inner.config.password.is_empty()
        || !constant_time_eq(token.as_bytes(), inner.config.password.as_bytes())
    {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    if body.len() > inner.config.max_body_bytes {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let payload = match parse_webhook_payload(&body) {
        Ok(payload) => payload,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid payload"})),
            )
                .into_response();
        }
    };
    let Some(webhook) = classify_webhook(&payload) else {
        return (StatusCode::OK, "ok").into_response();
    };
    let platform = BlueBubblesPlatform {
        inner: inner.clone(),
    };
    let mut text = webhook.text;
    if webhook.is_group && inner.config.require_mention {
        if !text.is_empty()
            && !inner
                .config
                .mention_patterns
                .iter()
                .any(|pattern| pattern.is_match(&text))
        {
            return (StatusCode::OK, "ok").into_response();
        }
        text = strip_leading_mention(&text, &inner.config.mention_patterns);
    }
    let session_chat_id = webhook
        .chat_guid
        .clone()
        .or_else(|| webhook.chat_identifier.clone())
        .unwrap_or_default();
    let sender = webhook.sender.clone().unwrap_or_default();
    if sender.is_empty() || session_chat_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "missing message fields"})),
        )
            .into_response();
    }
    let chat_type = if webhook.is_group {
        ChatType::Group
    } else {
        ChatType::Dm
    };
    let authorized = platform.sender_authorized(&sender, chat_type, &session_chat_id);
    let mut media = Vec::new();
    if !webhook.attachments.is_empty() && authorized {
        media = platform.collect_attachments(&webhook.attachments).await;
    }
    if text.is_empty() && (!media.is_empty() || !webhook.attachments.is_empty()) {
        text = "(attachment)".to_owned();
    }
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "missing message fields"})),
        )
            .into_response();
    }
    let message_type = if media.iter().any(|item| item.kind == MessageType::Photo) {
        MessageType::Photo
    } else if media.iter().any(|item| item.kind == MessageType::Voice) {
        MessageType::Voice
    } else if media.iter().any(|item| item.kind == MessageType::Video) {
        MessageType::Video
    } else if !media.is_empty() {
        MessageType::Document
    } else {
        MessageType::Text
    };
    let mut source = SessionSource::new(PlatformId::new("bluebubbles"), session_chat_id.clone());
    source.chat_name = Some(
        webhook
            .chat_identifier
            .clone()
            .unwrap_or_else(|| sender.clone()),
    );
    source.chat_type = chat_type;
    source.user_id = Some(sender.clone());
    source.user_name = Some(sender.clone());
    source.message_id = webhook.message_id.clone();
    let mut event = MessageEvent {
        text,
        message_type,
        source,
        message_id: webhook.message_id.clone(),
        media,
        reply_to_message_id: webhook.reply_to_message_id.clone(),
        reply_to_text: None,
        reply_to_is_own_message: false,
        channel_prompt: None,
        timestamp: None,
        admission_seq: None,
    };
    if event.text.starts_with('/') {
        event.message_type = MessageType::Command;
    }
    let sender_channel = inner
        .inbound
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(sender_channel) = sender_channel {
        let _ = sender_channel.send(event).await;
    }
    if inner.config.send_read_receipts && authorized {
        let inner_clone = inner.clone();
        let chat = session_chat_id;
        tokio::spawn(async move {
            let platform = BlueBubblesPlatform { inner: inner_clone };
            let _ = platform.mark_read(&chat).await;
        });
    }
    (StatusCode::OK, "ok").into_response()
}

#[async_trait]
impl Platform for BlueBubblesPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("bluebubbles")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(MAX_TEXT_LENGTH),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            return Ok(self.set_fatal(
                "config_missing",
                "BLUEBUBBLES_SERVER_URL and BLUEBUBBLES_PASSWORD are required",
                false,
            ));
        }
        if self
            .api_json(reqwest::Method::GET, "/api/v1/ping", None)
            .await
            .is_err()
        {
            return Ok(self.set_fatal(
                "connect_failed",
                format!(
                    "cannot reach BlueBubbles server at {}",
                    self.inner.config.server_url
                ),
                true,
            ));
        }
        if let Ok(info) = self
            .api_json(reqwest::Method::GET, "/api/v1/server/info", None)
            .await
        {
            let data = info.get("data").cloned().unwrap_or(Value::Null);
            self.inner.private_api.store(
                data.get("private_api")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                Ordering::SeqCst,
            );
            self.inner.helper_connected.store(
                data.get("helper_connected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                Ordering::SeqCst,
            );
        }
        let bind = format!(
            "{}:{}",
            self.inner.config.webhook_host, self.inner.config.webhook_port
        );
        let listener = TcpListener::bind(&bind)
            .await
            .with_context(|| format!("bind BlueBubbles webhook listener on {bind}"))?;
        *self
            .inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        let path = self.inner.config.webhook_path.clone();
        let app = Router::new()
            .route("/health", get(bluebubbles_health))
            .route(&path, post(bluebubbles_webhook))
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
        let _ = self.register_webhook().await;
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        self.inner.connected.store(false, Ordering::SeqCst);
        let _ = self.unregister_webhook().await;
        if let Some(stop) = self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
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
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let text = format_message(content);
        if text.trim().is_empty() {
            return SendResult::failed("BlueBubbles send requires text", SendErrorKind::BadFormat);
        }
        let paragraphs: Vec<String> = text
            .split("\n\n")
            .map(str::trim)
            .filter(|paragraph| !paragraph.is_empty())
            .map(str::to_owned)
            .collect();
        let paragraphs = if paragraphs.is_empty() {
            vec![text]
        } else {
            paragraphs
        };
        let mut chunks = Vec::new();
        for paragraph in paragraphs {
            if paragraph.chars().count() <= MAX_TEXT_LENGTH {
                chunks.push(paragraph);
            } else {
                chunks.extend(crate::platform::split_message(&paragraph, MAX_TEXT_LENGTH));
            }
        }
        let mut last = SendResult::ok(None);
        let total_chunks = chunks.len();
        for (index, chunk) in chunks.into_iter().enumerate() {
            let guid = self.resolve_chat_guid(chat_id).await;
            let Some(guid) = guid else {
                if self.inner.private_api.load(Ordering::SeqCst)
                    && (chat_id.contains('@') || chat_id.starts_with('+'))
                {
                    let result = self
                        .post_message_result(
                            "/api/v1/chat/new",
                            json!({
                                "addresses": [chat_id],
                                "message": chunk,
                                "tempGuid": Self::temp_guid(),
                            }),
                        )
                        .await;
                    if !result.success {
                        let mut failed = result;
                        failed.mark_partial_delivery(index, total_chunks);
                        return failed;
                    }
                    last = result;
                    continue;
                }
                let mut failed = SendResult::failed(
                    format!("BlueBubbles chat not found for target: {chat_id}"),
                    SendErrorKind::NotFound,
                );
                failed.mark_partial_delivery(index, total_chunks);
                return failed;
            };
            let mut payload = json!({
                "chatGuid": guid,
                "tempGuid": Self::temp_guid(),
                "message": chunk,
            });
            if let Some(reply_to) = reply_to.filter(|id| !id.is_empty())
                && self.private_api_ready()
            {
                payload["method"] = json!("private-api");
                payload["selectedMessageGuid"] = json!(reply_to);
                payload["partIndex"] = json!(0);
            }
            last = self
                .post_message_result("/api/v1/message/text", payload)
                .await;
            if !last.success {
                last.mark_partial_delivery(index, total_chunks);
                return last;
            }
        }
        last
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        let path = Path::new(&media.location);
        if !path.is_file() {
            return SendResult::failed(
                format!("File not found: {}", media.location),
                SendErrorKind::NotFound,
            );
        }
        if let Some(policy) = &self.inner.media_policy
            && policy
                .validate(&media.location, crate::platform_support::now_seconds())
                .is_none()
        {
            return SendResult::failed(
                "BlueBubbles attachment path rejected by the media policy",
                SendErrorKind::Forbidden,
            );
        }
        let Some(guid) = self.resolve_chat_guid(chat_id).await else {
            return SendResult::failed(
                format!("Chat not found: {chat_id}"),
                SendErrorKind::NotFound,
            );
        };
        let filename = media
            .file_name
            .clone()
            .or_else(|| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "attachment".to_owned());
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return SendResult::failed(
                    self.safe_error(&error.to_string()),
                    SendErrorKind::NotFound,
                );
            }
        };
        let is_voice = media.kind == MessageType::Voice;
        let part = reqwest::multipart::Part::bytes(bytes).file_name(filename.clone());
        let mut form = reqwest::multipart::Form::new()
            .text("chatGuid", guid)
            .text("name", filename)
            .text("tempGuid", uuid::Uuid::new_v4().simple().to_string());
        if is_voice {
            form = form.text("isAudioMessage", "true");
        }
        let form = form.part("attachment", part);
        let response = self
            .inner
            .client
            .post(self.inner.config.api_url("/api/v1/message/attachment"))
            .multipart(form)
            .timeout(Duration::from_secs(120))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                return SendResult::failed(
                    self.safe_error(&error.to_string()),
                    classify_http_error(&error),
                );
            }
        };
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return SendResult::failed(
                self.safe_error(&format!("BlueBubbles HTTP {}: {}", status.as_u16(), text)),
                crate::platform_support::classify_status(status.as_u16()),
            );
        }
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(caption) = caption.filter(|text| !text.trim().is_empty()) {
            let _ = self.send(chat_id, caption, None, None).await;
        }
        let response_status = parsed.get("status").and_then(Value::as_u64).unwrap_or(200);
        if response_status != 200 {
            return SendResult::failed(
                parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Attachment upload failed"),
                SendErrorKind::Unknown,
            );
        }
        let id = parsed
            .get("data")
            .and_then(|data| data.get("guid"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        SendResult::ok(id)
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let _ = self.private_api_chat_call(chat_id, "typing", false).await;
        Ok(())
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let is_group = chat_id.contains(";+;");
        let mut info = json!({"name": chat_id, "type": if is_group { "group" } else { "dm" }});
        if let Some(guid) = self.resolve_chat_guid(chat_id).await
            && let Ok(response) = self
                .api_json(
                    reqwest::Method::GET,
                    &format!("/api/v1/chat/{}?with=participants", encode_query(&guid)),
                    None,
                )
                .await
        {
            let data = response.get("data").cloned().unwrap_or(Value::Null);
            if let Some(name) = value_string(&[data.get("displayName"), data.get("chatIdentifier")])
            {
                info["name"] = json!(name);
            }
            let participants: Vec<String> = data
                .get("participants")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|participant| {
                    participant
                        .get("address")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
                .collect();
            if !participants.is_empty() {
                info["participants"] = json!(participants);
            }
        }
        info
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "bluebubbles",
        "BlueBubbles (iMessage)",
        PlatformSource::Builtin,
        &["BLUEBUBBLES_SERVER_URL", "BLUEBUBBLES_PASSWORD"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = BlueBubblesConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[bluebubbles] server_url and password are required");
                return None;
            }
            match BlueBubblesPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[bluebubbles] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
