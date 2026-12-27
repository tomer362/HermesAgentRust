//! WhatsApp Business Cloud API adapter, ported from upstream
//! `plugins/platforms/whatsapp_cloud/adapter.py`.
//!
//! Inbound is an authenticated webhook server: GET subscription verification (`hub.verify_token`),
//! POST payloads verified with `X-Hub-Signature-256` HMAC-SHA256 over the raw body (constant-time,
//! unset app secret refuses delivery), WABA/phone-number identity matching, wamid deduplication,
//! and normalization of text/media/button/interactive messages into [`MessageEvent`]s. Media is
//! downloaded through the two-step Graph `/media` flow and cached under `<profile>/cache/...`.
//! Outbound uses the Graph `/<version>/<phone_number_id>/messages` endpoint with bearer auth,
//! 4096-character chunking, reply context, media uploads (policy checked against
//! [`MediaPolicy`]), reactions and read/typing indicators.
//!
//! Remaining gaps: group chats (Meta only sends DM-shaped payloads), templates, document text
//! inlining, voice-note transcoding, and full approval/clarify prompt state for button taps.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const DEFAULT_API_VERSION: &str = "v20.0";
pub const DEFAULT_GRAPH_BASE: &str = "https://graph.facebook.com";
pub const DEFAULT_WEBHOOK_HOST: &str = "0.0.0.0";
pub const DEFAULT_WEBHOOK_PORT: u16 = 8090;
pub const DEFAULT_WEBHOOK_PATH: &str = "/whatsapp/webhook";
pub const WEBHOOK_MAX_BODY_BYTES: usize = 3 * 1024 * 1024;
/// Text-readable document extensions inlined into the event body (upstream `_TEXT_INJECT_EXTS`).
pub const TEXT_INJECT_EXTS: &[&str] = &[
    ".txt", ".md", ".csv", ".json", ".xml", ".yaml", ".yml", ".log", ".py", ".js", ".ts", ".html",
    ".css",
];
/// Cap on inlined document text (upstream `_MAX_TEXT_INJECT_BYTES`).
pub const MAX_TEXT_INJECT_BYTES: u64 = 100 * 1024;
const WAMID_DEDUP_CACHE_SIZE: usize = 5000;
const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;

/// Authorization env names declared by upstream `whatsapp_cloud/gateway_env.py`.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("WHATSAPP_CLOUD_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("WHATSAPP_CLOUD_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct WhatsAppCloudConfig {
    pub phone_number_id: String,
    pub access_token: String,
    pub app_secret: String,
    pub verify_token: String,
    pub waba_id: String,
    pub api_version: String,
    pub graph_base_url: String,
    pub webhook_host: String,
    pub webhook_port: u16,
    pub webhook_path: String,
    pub max_download_bytes: u64,
}

impl Default for WhatsAppCloudConfig {
    fn default() -> Self {
        Self {
            phone_number_id: String::new(),
            access_token: String::new(),
            app_secret: String::new(),
            verify_token: String::new(),
            waba_id: String::new(),
            api_version: DEFAULT_API_VERSION.to_owned(),
            graph_base_url: DEFAULT_GRAPH_BASE.to_owned(),
            webhook_host: DEFAULT_WEBHOOK_HOST.to_owned(),
            webhook_port: DEFAULT_WEBHOOK_PORT,
            webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
        }
    }
}

fn extra_string(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_default()
}

impl WhatsAppCloudConfig {
    /// Parse from `platforms.whatsapp_cloud` extra with `WHATSAPP_CLOUD_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let api_version = extra_string(extra, "api_version", "WHATSAPP_CLOUD_API_VERSION", env);
        let graph_base_url = extra_string(extra, "graph_api_base", "WHATSAPP_CLOUD_API_BASE", env);
        let hosted_base = extra_string(extra, "graph_base_url", "WHATSAPP_CLOUD_API_BASE", env);
        let graph_base_url = if graph_base_url.is_empty() {
            if hosted_base.is_empty() {
                defaults.graph_base_url
            } else {
                hosted_base
            }
        } else {
            graph_base_url
        };
        let webhook_host = extra_string(extra, "webhook_host", "WHATSAPP_CLOUD_WEBHOOK_HOST", env);
        let webhook_path = extra_string(extra, "webhook_path", "WHATSAPP_CLOUD_WEBHOOK_PATH", env);
        let port_raw = extra_string(extra, "webhook_port", "WHATSAPP_CLOUD_WEBHOOK_PORT", env);
        let max_raw = extra_string(
            extra,
            "max_attachment_bytes",
            "WHATSAPP_CLOUD_MAX_ATTACHMENT_BYTES",
            env,
        );
        let path = if webhook_path.is_empty() {
            defaults.webhook_path
        } else if webhook_path.starts_with('/') {
            webhook_path
        } else {
            format!("/{webhook_path}")
        };
        Self {
            phone_number_id: extra_string(
                extra,
                "phone_number_id",
                "WHATSAPP_CLOUD_PHONE_NUMBER_ID",
                env,
            ),
            access_token: extra_string(extra, "access_token", "WHATSAPP_CLOUD_ACCESS_TOKEN", env),
            app_secret: extra_string(extra, "app_secret", "WHATSAPP_CLOUD_APP_SECRET", env),
            verify_token: extra_string(extra, "verify_token", "WHATSAPP_CLOUD_VERIFY_TOKEN", env),
            waba_id: extra_string(extra, "waba_id", "WHATSAPP_CLOUD_WABA_ID", env),
            api_version: if api_version.is_empty() {
                defaults.api_version
            } else {
                api_version
            },
            graph_base_url,
            webhook_host: if webhook_host.is_empty() {
                defaults.webhook_host
            } else {
                webhook_host
            },
            webhook_port: port_raw.parse().unwrap_or(defaults.webhook_port),
            webhook_path: path,
            max_download_bytes: max_raw
                .parse()
                .unwrap_or(defaults.max_download_bytes)
                .max(1),
        }
    }

    pub fn new(phone_number_id: impl Into<String>, access_token: impl Into<String>) -> Self {
        Self {
            phone_number_id: phone_number_id.into(),
            access_token: access_token.into(),
            ..Self::default()
        }
    }
}

struct SeenWamids {
    order: VecDeque<String>,
    set: std::collections::HashSet<String>,
}

impl SeenWamids {
    fn insert(&mut self, wamid: &str) -> bool {
        if wamid.is_empty() {
            return true;
        }
        if self.set.contains(wamid) {
            return false;
        }
        if self.order.len() >= WAMID_DEDUP_CACHE_SIZE
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(wamid.to_owned());
        self.set.insert(wamid.to_owned());
        true
    }
}

struct Inner {
    client: reqwest::Client,
    config: WhatsAppCloudConfig,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    seen: Mutex<SeenWamids>,
    last_inbound_wamid: Mutex<HashMap<String, String>>,
    sent_text: Mutex<HashMap<String, String>>,
    connected: Mutex<bool>,
}

pub struct WhatsAppCloudPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<CancellationToken>>,
}

/// Graph API failure mapped to a gateway [`SendErrorKind`].
#[derive(Debug, Clone)]
struct GraphError {
    status: u16,
    code: Option<i64>,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(
                formatter,
                "graph error {code} (HTTP {}): {}",
                self.status, self.message
            ),
            None => write!(formatter, "HTTP {}: {}", self.status, self.message),
        }
    }
}

impl std::error::Error for GraphError {}

impl GraphError {
    fn kind(&self) -> SendErrorKind {
        let lower = self.message.to_ascii_lowercase();
        match self.status {
            429 => SendErrorKind::RateLimited,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            400 if lower.contains("too long") || lower.contains("size") => SendErrorKind::TooLong,
            400 if lower.contains("parse") || lower.contains("invalid") => SendErrorKind::BadFormat,
            status if status >= 500 => SendErrorKind::Transient,
            _ => match self.code {
                Some(429) | Some(80007) | Some(130429) => SendErrorKind::RateLimited,
                Some(131047) | Some(131056) => SendErrorKind::RateLimited,
                _ => SendErrorKind::Unknown,
            },
        }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: None,
            message: message.into(),
            retry_after: None,
        }
    }
}

impl WhatsAppCloudPlatform {
    pub fn new(config: WhatsAppCloudConfig) -> Result<Self> {
        let config = WhatsAppCloudConfig {
            phone_number_id: config.phone_number_id.trim().to_owned(),
            access_token: config.access_token.trim().to_owned(),
            ..config
        };
        if config.phone_number_id.is_empty() || config.access_token.is_empty() {
            bail!("WhatsApp Cloud requires a phone number id and access token");
        }
        let client = crate::proxy::client_builder("WHATSAPP_CLOUD_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the WhatsApp Cloud HTTP client")?;
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                config,
                profile: None,
                media_policy: None,
                allow_private_urls: false,
                seen: Mutex::new(SeenWamids {
                    order: VecDeque::new(),
                    set: std::collections::HashSet::new(),
                }),
                last_inbound_wamid: Mutex::default(),
                sent_text: Mutex::default(),
                connected: Mutex::new(false),
            }),
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    fn inner_mut(&mut self) -> &mut Inner {
        Arc::get_mut(&mut self.inner).expect("adapter is not shared during configuration")
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.inner_mut().profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.inner_mut().media_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.inner_mut().allow_private_urls = allow;
        self
    }

    #[must_use]
    pub fn with_max_download_bytes(mut self, bytes: u64) -> Self {
        self.inner_mut().config.max_download_bytes = bytes.max(1);
        self
    }

    pub fn config(&self) -> &WhatsAppCloudConfig {
        &self.inner.config
    }

    pub fn webhook_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn graph_url(&self, path: &str) -> String {
        format!(
            "{}/{}/{}/{}",
            self.inner.config.graph_base_url.trim_end_matches('/'),
            self.inner.config.api_version,
            self.inner.config.phone_number_id,
            path.trim_start_matches('/')
        )
    }

    fn media_meta_url(&self, media_id: &str) -> String {
        format!(
            "{}/{}/{}",
            self.inner.config.graph_base_url.trim_end_matches('/'),
            self.inner.config.api_version,
            media_id
        )
    }

    fn parse_graph_error(
        status: u16,
        headers: &reqwest::header::HeaderMap,
        body: &Value,
    ) -> GraphError {
        let error = body.get("error");
        let message = error
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| body.get("raw").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "unknown error".to_owned());
        let code = error
            .and_then(|error| error.get("code"))
            .and_then(Value::as_i64);
        let retry_after = headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        GraphError {
            status,
            code,
            message,
            retry_after,
        }
    }

    async fn graph_post_json(&self, path: &str, body: &Value) -> Result<Value, GraphError> {
        let response = self
            .inner
            .client
            .post(self.graph_url(path))
            .bearer_auth(&self.inner.config.access_token)
            .json(body)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|error| GraphError::transport(error.to_string()))?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(payload);
        }
        Err(Self::parse_graph_error(status, &headers, &payload))
    }

    async fn post_messages(&self, payload: &Value) -> Result<Vec<Value>, GraphError> {
        let response = self.graph_post_json("messages", payload).await?;
        Ok(response
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn outbound_payload(chat_id: &str, kind: &str, block: Value, reply_to: Option<&str>) -> Value {
        let mut payload = json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": chat_id,
            "type": kind,
            kind: block,
        });
        if let Some(reply_to) = reply_to.filter(|value| !value.trim().is_empty()) {
            payload["context"] = json!({"message_id": reply_to.trim()});
        }
        payload
    }

    fn failure(&self, error: GraphError) -> SendResult {
        let mut failed = SendResult::failed(error.to_string(), error.kind());
        failed.retry_after_secs = error.retry_after;
        failed
    }

    fn validate_outbound_media(&self, location: &str) -> Option<SendResult> {
        let policy = self.inner.media_policy.as_ref()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        if policy.validate(location, now).is_none() {
            return Some(SendResult::failed(
                format!("media delivery blocked by policy: {location}"),
                SendErrorKind::Forbidden,
            ));
        }
        None
    }

    fn download_policy(&self) -> FetchPolicy {
        FetchPolicy {
            allow_private: self.inner.allow_private_urls,
            fake_ip_ranges: Vec::new(),
            max_bytes: self.inner.config.max_download_bytes,
            require_slack_cdn: false,
            max_redirects: 3,
            proxy_platform_env: Some("WHATSAPP_CLOUD_PROXY"),
            ..FetchPolicy::default()
        }
    }

    fn media_kind_name(kind: MessageType) -> &'static str {
        match kind {
            MessageType::Photo | MessageType::Sticker => "image",
            MessageType::Video => "video",
            MessageType::Audio | MessageType::Voice => "audio",
            _ => "document",
        }
    }

    fn media_size_limit(kind: MessageType) -> u64 {
        match kind {
            MessageType::Photo => 5 * 1024 * 1024,
            MessageType::Sticker => 100 * 1024,
            MessageType::Video | MessageType::Audio | MessageType::Voice => 16 * 1024 * 1024,
            _ => 100 * 1024 * 1024,
        }
    }

    fn default_media_mime(kind: MessageType) -> &'static str {
        match kind {
            MessageType::Photo => "image/jpeg",
            MessageType::Sticker => "image/webp",
            MessageType::Video => "video/mp4",
            MessageType::Audio | MessageType::Voice => "audio/mpeg",
            _ => "application/octet-stream",
        }
    }

    async fn upload_media(
        &self,
        bytes: Vec<u8>,
        file_name: String,
        kind: MessageType,
        mime: String,
    ) -> Result<String, GraphError> {
        let part = match reqwest::multipart::Part::bytes(bytes.clone())
            .file_name(file_name)
            .mime_str(&mime)
        {
            Ok(part) => part,
            Err(_) => reqwest::multipart::Part::bytes(bytes).file_name("attachment.bin"),
        };
        let form = reqwest::multipart::Form::new()
            .text("messaging_product", "whatsapp")
            .text("type", mime)
            .part("file", part);
        let _ = kind;
        let response = self
            .inner
            .client
            .post(self.graph_url("media"))
            .bearer_auth(&self.inner.config.access_token)
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|error| GraphError::transport(error.to_string()))?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(Self::parse_graph_error(status, &headers, &payload));
        }
        payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| GraphError::transport("upload response missing 'id'"))
    }

    /// Upload a media attachment (local file policy-checked) or send a public link, then post the
    /// media message.
    pub async fn send_media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let kind_name = Self::media_kind_name(attachment.kind);
        let block = if location.starts_with("http://") || location.starts_with("https://") {
            let policy = self.download_policy();
            if let Err(error) = media::validate_fetch_url(location, &policy).await {
                return SendResult::failed(error, SendErrorKind::Forbidden);
            }
            let mut block = json!({"link": location});
            if let Some(caption) = caption.filter(|value| !value.trim().is_empty())
                && matches!(kind_name, "image" | "video" | "document")
            {
                block["caption"] = json!(caption);
            }
            if attachment.kind == MessageType::Document
                && let Some(name) = attachment
                    .file_name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
            {
                block["filename"] = json!(name);
            }
            block
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                );
            }
            if let Some(blocked) = self.validate_outbound_media(path_text) {
                return blocked;
            }
            let Ok(bytes) = std::fs::read(path) else {
                return SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                );
            };
            let cap = Self::media_size_limit(attachment.kind);
            if bytes.len() as u64 > cap {
                return SendResult::failed(
                    format!(
                        "File {} is {} bytes; Cloud API {} cap is {cap} bytes",
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(path_text),
                        bytes.len(),
                        kind_name
                    ),
                    SendErrorKind::TooLong,
                );
            }
            let file_name = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "attachment.bin".to_owned());
            let mime = attachment
                .mime_type
                .clone()
                .unwrap_or_else(|| Self::default_media_mime(attachment.kind).to_owned());
            let media_id = match self
                .upload_media(bytes, file_name.clone(), attachment.kind, mime)
                .await
            {
                Ok(id) => id,
                Err(error) => return self.failure(error),
            };
            let mut block = json!({"id": media_id});
            if let Some(caption) = caption.filter(|value| !value.trim().is_empty())
                && matches!(kind_name, "image" | "video" | "document")
            {
                block["caption"] = json!(caption);
            }
            if attachment.kind == MessageType::Document {
                block["filename"] = json!(file_name);
            }
            block
        };
        let payload = Self::outbound_payload(chat_id, kind_name, block, reply_to);
        match self.post_messages(&payload).await {
            Ok(ids) => {
                let message_id = ids
                    .first()
                    .and_then(|message| message.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                SendResult::ok(message_id)
            }
            Err(error) => self.failure(error),
        }
    }

    /// Prepend cached text-readable document contents (<=100 KiB) to the event body. Slash
    /// command captions are left untouched so a command cannot be pushed off character zero.
    pub fn inline_document_text(event: &mut MessageEvent) {
        if event.text.trim_start().starts_with('/') {
            return;
        }
        for attachment in &event.media {
            if attachment.kind != MessageType::Document {
                continue;
            }
            let path = Path::new(&attachment.location);
            if !path.is_file() {
                continue;
            }
            let name = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let extension = Path::new(&name)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                .unwrap_or_default();
            if !TEXT_INJECT_EXTS.contains(&extension.as_str()) {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            if metadata.len() > MAX_TEXT_INJECT_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let content = String::from_utf8_lossy(&bytes);
            let content = content.trim_start_matches('\u{feff}');
            let injection = format!("[Content of {name}]:\n{content}");
            event.text = if event.text.trim().is_empty() {
                injection
            } else {
                format!("{injection}\n\n{}", event.text)
            };
        }
    }

    /// Download and cache an event's `whatsapp-cloud:<media_id>` attachments.
    pub async fn cache_event_media(&self, event: &mut MessageEvent) {
        let Some(profile) = self.inner.profile.clone() else {
            return;
        };
        let mut notices = Vec::new();
        for attachment in &mut event.media {
            let Some(media_id) = attachment.location.strip_prefix("whatsapp-cloud:") else {
                continue;
            };
            let media_id = media_id.trim().to_owned();
            if media_id.is_empty()
                || !media_id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
            {
                notices.push("attachment: malformed media id".to_owned());
                continue;
            }
            let meta = self
                .inner
                .client
                .get(self.media_meta_url(&media_id))
                .bearer_auth(&self.inner.config.access_token)
                .timeout(Duration::from_secs(30))
                .send()
                .await;
            let meta = match meta {
                Ok(response) if response.status().is_success() => {
                    response.json::<Value>().await.unwrap_or(Value::Null)
                }
                Ok(response) => {
                    notices.push(format!(
                        "{}: metadata fetch failed with HTTP {}",
                        media_id,
                        response.status().as_u16()
                    ));
                    continue;
                }
                Err(error) => {
                    notices.push(format!("{media_id}: {error}"));
                    continue;
                }
            };
            let temp_url = meta
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty());
            let Some(temp_url) = temp_url else {
                notices.push(format!("{media_id}: metadata missing url"));
                continue;
            };
            let meta_mime = meta
                .get("mime_type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let bearer = format!("Bearer {}", self.inner.config.access_token);
            match media::fetch_media_with_headers(
                &self.inner.client,
                temp_url,
                &[("Authorization", bearer.as_str())],
                &self.download_policy(),
            )
            .await
            {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .or(meta_mime)
                        .or_else(|| attachment.mime_type.clone());
                    let kind = match attachment.kind {
                        MessageType::Photo | MessageType::Sticker => MediaKind::Image,
                        MessageType::Video => MediaKind::Video,
                        MessageType::Audio | MessageType::Voice => MediaKind::Audio,
                        _ => mime
                            .as_deref()
                            .map_or(MediaKind::Document, MediaKind::from_mime),
                    };
                    let ext = attachment
                        .file_name
                        .as_deref()
                        .and_then(|name| Path::new(name).extension().and_then(|e| e.to_str()))
                        .map(|ext| format!(".{ext}"))
                        .unwrap_or_else(|| {
                            media::extension_for_mime(mime.as_deref().unwrap_or(""), ".bin")
                        });
                    match media::cache_media_bytes(&profile, kind, &ext, &fetched.bytes) {
                        Ok(path) => {
                            attachment.mime_type = mime;
                            attachment.location = path.to_string_lossy().into_owned();
                        }
                        Err(error) => {
                            notices.push(format!("{media_id}: cache write failed: {error}"))
                        }
                    }
                }
                Err(error) => notices.push(format!("{media_id}: {error}")),
            }
        }
        if !notices.is_empty() {
            let block = format!(
                "[WhatsApp attachment notice]\n{}",
                notices
                    .iter()
                    .map(|notice| format!("- {notice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            event.text = if event.text.trim().is_empty() {
                block
            } else {
                format!("{block}\n\n{}", event.text)
            };
        }
    }
}

// ---------------------------------------------------------------------------
// HMAC-SHA256 webhook signature verification (no unsafe, no extra dependency)
// ---------------------------------------------------------------------------

fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = sha256(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; BLOCK];
    let mut outer_pad = [0u8; BLOCK];
    for index in 0..BLOCK {
        inner_pad[index] = key_block[index] ^ 0x36;
        outer_pad[index] = key_block[index] ^ 0x5c;
    }
    let mut inner = Vec::with_capacity(BLOCK + data.len());
    inner.extend_from_slice(&inner_pad);
    inner.extend_from_slice(data);
    let inner_hash = sha256(&inner);
    let mut outer = Vec::with_capacity(BLOCK + 32);
    outer.extend_from_slice(&outer_pad);
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

fn hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok())
        .collect()
}

/// Verify `X-Hub-Signature-256: sha256=<hex>` against the raw body (constant-time compare).
pub fn verify_signature(app_secret: &str, body: &[u8], header: &str) -> bool {
    if app_secret.is_empty() {
        return false;
    }
    let Some(expected_hex) = header.strip_prefix("sha256=").map(str::trim) else {
        return false;
    };
    let Some(provided) = hex(expected_hex) else {
        return false;
    };
    let computed = hmac_sha256(app_secret.as_bytes(), body);
    provided.len() == computed.len() && provided.ct_eq(&computed).into()
}

/// Meta subscription handshake response (`hub.mode`, `hub.verify_token`, `hub.challenge`).
pub fn verify_handshake(
    verify_token: &str,
    mode: Option<&str>,
    token: Option<&str>,
    challenge: Option<&str>,
) -> Result<String, (StatusCode, &'static str)> {
    if verify_token.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "verify_token not configured",
        ));
    }
    if mode != Some("subscribe") {
        return Err((StatusCode::BAD_REQUEST, "bad mode"));
    }
    match token {
        Some(token) if token.as_bytes().ct_eq(verify_token.as_bytes()).into() => {}
        _ => return Err((StatusCode::FORBIDDEN, "verify_token mismatch")),
    }
    match challenge {
        Some(challenge) if !challenge.is_empty() => Ok(challenge.to_owned()),
        _ => Err((StatusCode::BAD_REQUEST, "missing challenge")),
    }
}

// ---------------------------------------------------------------------------
// Inbound normalization
// ---------------------------------------------------------------------------

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn interactive_inner(raw: &Value) -> Option<&Value> {
    let interactive = raw.get("interactive")?;
    interactive
        .get("button_reply")
        .or_else(|| interactive.get("list_reply"))
}

fn inbound_media(raw: &Value, kind: &str) -> Option<MediaAttachment> {
    let block = raw.get(kind)?;
    let media_id = string_field(block, "id")?;
    let attachment_kind = match kind {
        "image" | "sticker" => MessageType::Photo,
        "video" => MessageType::Video,
        "audio" => MessageType::Audio,
        "voice" => MessageType::Voice,
        _ => MessageType::Document,
    };
    Some(MediaAttachment {
        kind: attachment_kind,
        location: format!("whatsapp-cloud:{media_id}"),
        mime_type: string_field(block, "mime_type").map(str::to_owned),
        file_name: string_field(block, "filename").map(str::to_owned),
    })
}

/// Normalize a verified webhook payload into gateway events (dedup is applied by the adapter).
pub fn parse_webhook_payload(
    payload: &Value,
    phone_number_id: &str,
    waba_id: &str,
) -> Vec<MessageEvent> {
    if payload.get("object").and_then(Value::as_str) != Some("whatsapp_business_account") {
        return Vec::new();
    }
    let mut events = Vec::new();
    for entry in payload
        .get("entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let entry_id = string_field(entry, "id").unwrap_or("");
        if !waba_id.is_empty() && entry_id != waba_id {
            continue;
        }
        for change in entry
            .get("changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if change.get("field").and_then(Value::as_str) != Some("messages") {
                continue;
            }
            let Some(value) = change.get("value") else {
                continue;
            };
            let metadata = value.get("metadata").cloned().unwrap_or(Value::Null);
            if !phone_number_id.is_empty()
                && string_field(&metadata, "phone_number_id") != Some(phone_number_id)
            {
                continue;
            }
            let mut contacts: HashMap<String, String> = HashMap::new();
            for contact in value
                .get("contacts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(wa_id) = string_field(contact, "wa_id")
                    && let Some(name) = contact
                        .get("profile")
                        .and_then(|profile| string_field(profile, "name"))
                {
                    contacts.insert(wa_id.to_owned(), name.to_owned());
                }
            }
            for raw in value
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(event) = normalize_message(raw, &contacts, &metadata) {
                    events.push(event);
                }
            }
        }
    }
    events
}

fn normalize_message(
    raw: &Value,
    contacts: &HashMap<String, String>,
    metadata: &Value,
) -> Option<MessageEvent> {
    let kind = string_field(raw, "type")
        .unwrap_or("text")
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "system" | "reaction" | "unsupported" | "unknown"
    ) {
        return None;
    }
    let from = string_field(raw, "from")?.to_owned();
    // Group-shaped payloads are not supported by the Cloud DM contract.
    if raw.get("chat").is_some() {
        return None;
    }
    let mut media = Vec::new();
    let text = match kind.as_str() {
        "text" => raw
            .get("text")
            .and_then(|text| string_field(text, "body"))
            .unwrap_or("")
            .to_owned(),
        "button" => raw
            .get("button")
            .and_then(|button| string_field(button, "text"))
            .unwrap_or("")
            .to_owned(),
        "interactive" => interactive_inner(raw)
            .and_then(|inner| string_field(inner, "title"))
            .unwrap_or("")
            .to_owned(),
        "location" => {
            let location = raw.get("location").cloned().unwrap_or(Value::Null);
            let latitude = location.get("latitude").and_then(Value::as_f64);
            let longitude = location.get("longitude").and_then(Value::as_f64);
            match (latitude, longitude) {
                (Some(lat), Some(lon)) => {
                    let name = string_field(&location, "name")
                        .or_else(|| string_field(&location, "address"));
                    name.map_or_else(
                        || format!("[Location: {lat}, {lon}]"),
                        |name| format!("[Location: {name} ({lat}, {lon})]"),
                    )
                }
                _ => "[Location shared]".to_owned(),
            }
        }
        "contacts" => "[Contacts shared]".to_owned(),
        "image" | "video" | "audio" | "voice" | "document" | "sticker" => {
            if let Some(attachment) = inbound_media(raw, &kind) {
                media.push(attachment);
            }
            raw.get(&kind)
                .and_then(|block| string_field(block, "caption"))
                .unwrap_or("")
                .to_owned()
        }
        _ => String::new(),
    };
    if text.is_empty() && media.is_empty() {
        return None;
    }
    let message_id = string_field(raw, "id").map(str::to_owned);
    let name = contacts.get(&from).cloned();
    let mut source = SessionSource::new(PlatformId::new("whatsapp_cloud"), from.clone());
    source.chat_type = ChatType::Dm;
    source.chat_name = name.clone().or_else(|| Some(from.clone()));
    source.user_id = Some(from);
    source.user_name = name;
    source.message_id.clone_from(&message_id);
    let mut event = MessageEvent::text(source, text);
    if event.message_type != MessageType::Command
        && let Some(first) = media.first()
    {
        event.message_type = first.kind;
    }
    event.media = media;
    event.message_id = message_id;
    let context = raw.get("context");
    event.reply_to_message_id = context
        .and_then(|context| string_field(context, "id"))
        .map(str::to_owned);
    let _ = metadata;
    event.timestamp = string_field(raw, "timestamp").and_then(|raw| raw.parse::<f64>().ok());
    Some(event)
}

// ---------------------------------------------------------------------------
// Webhook HTTP handlers
// ---------------------------------------------------------------------------

struct WebhookState {
    inner: Arc<Inner>,
    inbound: InboundSender,
}

async fn verify_handler(
    State(state): State<Arc<WebhookState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let token = query
        .get("hub.verify_token")
        .or_else(|| query.get("hub_verify_token"))
        .map(String::as_str);
    // Some clients/proxies encode the dotted query keys differently; also check dotted aliases.
    let mode = query
        .get("hub.mode")
        .or_else(|| query.get("hub_mode"))
        .map(String::as_str);
    let challenge = query
        .get("hub.challenge")
        .or_else(|| query.get("hub_challenge"))
        .map(String::as_str);
    match verify_handshake(&state.inner.config.verify_token, mode, token, challenge) {
        Ok(challenge) => (StatusCode::OK, challenge).into_response(),
        Err((status, message)) => (status, message).into_response(),
    }
}

async fn health_handler(State(state): State<Arc<WebhookState>>) -> Response {
    axum::Json(json!({
        "status": "ok",
        "platform": "whatsapp_cloud",
        "phone_number_id": state.inner.config.phone_number_id,
        "webhook_path": state.inner.config.webhook_path,
        "verify_token_configured": !state.inner.config.verify_token.is_empty(),
        "app_secret_configured": !state.inner.config.app_secret.is_empty(),
    }))
    .into_response()
}

async fn webhook_handler(
    State(state): State<Arc<WebhookState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > WEBHOOK_MAX_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response();
    }
    if state.inner.config.app_secret.is_empty() {
        return (StatusCode::SERVICE_UNAVAILABLE, "app_secret not configured").into_response();
    }
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !verify_signature(&state.inner.config.app_secret, &body, signature) {
        eprintln!("[whatsapp_cloud] rejected webhook: invalid X-Hub-Signature-256");
        return (StatusCode::UNAUTHORIZED, "invalid signature").into_response();
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload @ Value::Object(_)) => payload,
        _ => return (StatusCode::BAD_REQUEST, "invalid JSON").into_response(),
    };
    let events = parse_webhook_payload(
        &payload,
        &state.inner.config.phone_number_id,
        &state.inner.config.waba_id,
    );
    for mut event in events {
        let wamid = event.message_id.clone().unwrap_or_default();
        {
            let mut seen = state
                .inner
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert(&wamid) {
                continue;
            }
        }
        if let Some(wamid) = event.message_id.as_deref() {
            state
                .inner
                .last_inbound_wamid
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(event.source.chat_id.clone(), wamid.to_owned());
        }
        if let Some(reply_id) = event.reply_to_message_id.as_deref() {
            let sent = state
                .inner
                .sent_text
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(text) = sent.get(reply_id) {
                event.reply_to_text = Some(text.clone());
            }
        }
        let platform = WhatsAppCloudPlatform {
            inner: Arc::clone(&state.inner),
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        };
        if !event.media.is_empty() {
            platform.cache_event_media(&mut event).await;
            if event
                .media
                .iter()
                .any(|attachment| attachment.kind == MessageType::Document)
            {
                WhatsAppCloudPlatform::inline_document_text(&mut event);
            }
        }
        if state.inbound.send(event).await.is_err() {
            break;
        }
    }
    StatusCode::OK.into_response()
}

#[async_trait]
impl Platform for WhatsAppCloudPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("whatsapp_cloud")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let host = self.inner.config.webhook_host.trim();
        let bind_host = if host.is_empty() {
            DEFAULT_WEBHOOK_HOST
        } else {
            host
        };
        let listener = TcpListener::bind((bind_host, self.inner.config.webhook_port))
            .await
            .with_context(|| {
                format!(
                    "bind the WhatsApp Cloud webhook on {bind_host}:{}",
                    self.inner.config.webhook_port
                )
            })?;
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        *self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        if self.inner.config.app_secret.is_empty() {
            eprintln!(
                "[whatsapp_cloud] app_secret is not set — incoming webhook POSTs will be refused"
            );
        }
        if self.inner.config.verify_token.is_empty() {
            eprintln!(
                "[whatsapp_cloud] verify_token is not set — the GET subscription handshake will fail"
            );
        }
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
        let _ = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let listener = {
            let mut slot = self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.take()
        };
        let listener = match listener {
            Some(listener) => listener,
            None => TcpListener::bind((
                self.inner.config.webhook_host.as_str(),
                self.inner.config.webhook_port,
            ))
            .await
            .context("bind the WhatsApp Cloud webhook")?,
        };
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let state = Arc::new(WebhookState {
            inner: Arc::clone(&self.inner),
            inbound,
        });
        let path = self.inner.config.webhook_path.clone();
        let app = Router::new()
            .route(&path, get(verify_handler).post(webhook_handler))
            .route("/health", get(health_handler))
            .with_state(state)
            .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY_BYTES + 1));
        let combined = CancellationToken::new();
        {
            let combined = combined.clone();
            let shutdown = shutdown.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = shutdown.cancelled() => combined.cancel(),
                    () = stop.cancelled() => combined.cancel(),
                }
            });
        }
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(combined.cancelled_owned())
            .await;
        result.context("WhatsApp Cloud webhook server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        if content.trim().is_empty() {
            return SendResult::ok(None);
        }
        let chunks =
            chunk_markdown_message_with(content, MAX_MESSAGE_LENGTH, |part| part.chars().count());
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let payload = Self::outbound_payload(
                chat_id,
                "text",
                json!({"body": chunk, "preview_url": true}),
                if index == 0 { reply_to } else { None },
            );
            match self.post_messages(&payload).await {
                Ok(ids) => {
                    let id = ids
                        .first()
                        .and_then(|message| message.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(id) = id {
                        self.inner
                            .sent_text
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(id.clone(), chunk.clone());
                        if let Some(previous) = last_id.replace(id) {
                            continuation.push(previous);
                        }
                    }
                }
                Err(error) => return self.failure(error),
            }
        }
        if continuation.is_empty() {
            SendResult::ok(last_id)
        } else {
            SendResult {
                success: true,
                message_id: last_id,
                continuation_message_ids: continuation,
                ..SendResult::default()
            }
        }
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let payload = Self::outbound_payload(
            chat_id,
            "reaction",
            json!({"message_id": message_id, "emoji": emoji}),
            None,
        );
        match self.post_messages(&payload).await {
            Ok(ids) => SendResult::ok(
                ids.first()
                    .and_then(|message| message.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(error) => self.failure(error),
        }
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, _emoji: &str) -> SendResult {
        let payload = Self::outbound_payload(
            chat_id,
            "reaction",
            json!({"message_id": message_id, "emoji": ""}),
            None,
        );
        match self.post_messages(&payload).await {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => self.failure(error),
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let wamid = self
            .inner
            .last_inbound_wamid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned();
        let Some(wamid) = wamid else {
            return Ok(());
        };
        let payload = json!({
            "messaging_product": "whatsapp",
            "status": "read",
            "message_id": wamid,
            "typing_indicator": {"type": "text"},
        });
        if let Err(error) = self.graph_post_json("messages", &payload).await {
            eprintln!("[whatsapp_cloud] typing indicator failed: {error}");
        }
        Ok(())
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, None, None)
            .await
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        if let Some(message_id) = event.message_id.as_deref() {
            let _ = self.react(&event.source.chat_id, message_id, "👀").await;
        }
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        if let Some(message_id) = event.message_id.as_deref() {
            let _ = self
                .react(
                    &event.source.chat_id,
                    message_id,
                    if success { "👍" } else { "👎" },
                )
                .await;
        }
    }
}

/// Registry entry: enabled with `WHATSAPP_CLOUD_PHONE_NUMBER_ID` + `WHATSAPP_CLOUD_ACCESS_TOKEN`
/// or a `platforms.whatsapp_cloud` config block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "whatsapp_cloud",
        "WhatsApp Business (Cloud)",
        PlatformSource::Builtin,
        &[
            "WHATSAPP_CLOUD_PHONE_NUMBER_ID",
            "WHATSAPP_CLOUD_ACCESS_TOKEN",
        ],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let mut parsed = WhatsAppCloudConfig::from_extra(&config.extra, &env);
            if parsed.phone_number_id.is_empty() || parsed.access_token.is_empty() {
                eprintln!("[whatsapp_cloud] phone_number_id and access_token are required");
                return None;
            }
            if let Some(version) = config.extra.get("api_version").and_then(Value::as_str) {
                parsed.api_version = version.trim().to_owned();
            }
            match WhatsAppCloudPlatform::new(parsed) {
                Ok(mut platform) => {
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    let allow_private = config
                        .extra
                        .get("allow_private_urls")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    platform = platform.with_allow_private_urls(allow_private);
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[whatsapp_cloud] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
