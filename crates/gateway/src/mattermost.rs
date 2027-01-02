//! Mattermost adapter (REST API v4 + WebSocket), ported from upstream
//! `plugins/platforms/mattermost/adapter.py`.
//!
//! Connects with a bot/personal-access token, authenticates a WebSocket session, normalizes
//! `posted` events (DMs, channels/groups, mention gating, thread roots, slash text, attachments
//! cached through authenticated REST downloads) and sends/edits/deletes posts, threads, reactions,
//! typing indicators and uploaded files over the v4 REST API.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

type AuthzEnv = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub const MAX_POST_LENGTH: usize = 4000;
const DEFAULT_MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
const DEDUP_LIMIT: usize = 2000;

/// Authorization env names declared by upstream `mattermost/gateway_env.py`.
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("MATTERMOST_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("MATTERMOST_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: Some("MATTERMOST_ALLOW_BOTS".to_owned()),
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct MattermostConfig {
    pub url: String,
    pub token: String,
    pub reply_mode: String,
    pub require_mention: bool,
    pub free_response_channels: HashSet<String>,
    pub allowed_channels: HashSet<String>,
    pub max_media_bytes: u64,
    pub max_message_length: usize,
}

impl Default for MattermostConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token: String::new(),
            reply_mode: "off".to_owned(),
            require_mention: true,
            free_response_channels: HashSet::new(),
            allowed_channels: HashSet::new(),
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
            max_message_length: MAX_POST_LENGTH,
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
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

fn parse_flag(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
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
        Some(Value::String(text)) => parse_flag(text, default),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env(env_name).map_or(default, |text| parse_flag(&text, default)),
    }
}

fn extra_csv(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> HashSet<String> {
    let raw = extra.get(key).map_or_else(
        || env(env_name).unwrap_or_default(),
        |value| match value {
            Value::String(text) => text.clone(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(","),
            _ => String::new(),
        },
    );
    crate::authz::allow_set(&raw).into_iter().collect()
}

impl MattermostConfig {
    pub fn new(url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            url: url.into().trim().trim_end_matches('/').to_owned(),
            token: token.into().trim().to_owned(),
            ..Self::default()
        }
    }

    /// Parse `platforms.mattermost` extra with `MATTERMOST_*` env fallbacks.
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let reply_mode = extra_text(extra, "reply_mode", "MATTERMOST_REPLY_MODE", env)
            .map(|mode| mode.to_ascii_lowercase())
            .filter(|mode| matches!(mode.as_str(), "thread" | "off"))
            .unwrap_or_else(|| defaults.reply_mode.clone());
        let max_message_length = extra_text(
            extra,
            "max_message_length",
            "MATTERMOST_MAX_MESSAGE_LENGTH",
            env,
        )
        .and_then(|raw| raw.parse::<usize>().ok())
        .map_or(defaults.max_message_length, |value| {
            value.clamp(200, MAX_POST_LENGTH)
        });
        Self {
            url: extra_text(extra, "url", "MATTERMOST_URL", env)
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned(),
            token: extra_text(extra, "token", "MATTERMOST_TOKEN", env).unwrap_or_default(),
            reply_mode,
            require_mention: extra_bool(
                extra,
                "require_mention",
                "MATTERMOST_REQUIRE_MENTION",
                defaults.require_mention,
                env,
            ),
            free_response_channels: extra_csv(
                extra,
                "free_response_channels",
                "MATTERMOST_FREE_RESPONSE_CHANNELS",
                env,
            ),
            allowed_channels: extra_csv(
                extra,
                "allowed_channels",
                "MATTERMOST_ALLOWED_CHANNELS",
                env,
            ),
            max_media_bytes: extra_text(
                extra,
                "max_media_bytes",
                "MATTERMOST_MAX_MEDIA_BYTES",
                env,
            )
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(defaults.max_media_bytes)
            .max(1),
            max_message_length,
        }
    }

    pub fn configured(&self) -> bool {
        !self.url.trim().is_empty() && !self.token.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
struct MattermostError {
    status: u16,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for MattermostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            write!(formatter, "Mattermost request failed: {}", self.message)
        } else {
            write!(
                formatter,
                "Mattermost API error (HTTP {}): {}",
                self.status, self.message
            )
        }
    }
}

impl std::error::Error for MattermostError {}

impl MattermostError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            message: message.into(),
            retry_after: None,
        }
    }

    fn kind(&self) -> SendErrorKind {
        let lower = self.message.to_ascii_lowercase();
        if lower.contains("too long") || self.status == 413 {
            return SendErrorKind::TooLong;
        }
        match self.status {
            400 | 422 => SendErrorKind::BadFormat,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            429 => SendErrorKind::RateLimited,
            0 => SendErrorKind::Transient,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }
}

struct SeenPosts {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenPosts {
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
        if self.order.len() >= DEDUP_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(id.to_owned());
        self.set.insert(id.to_owned());
        true
    }
}

fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn media_kind_for_mime(mime: &str) -> MediaKind {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

fn attachment_type_for_mime(mime: &str) -> MessageType {
    let mime = mime.to_ascii_lowercase();
    if mime.starts_with("image/") {
        MessageType::Photo
    } else if mime.starts_with("audio/") {
        MessageType::Voice
    } else if mime.starts_with("video/") {
        MessageType::Video
    } else {
        MessageType::Document
    }
}

fn mime_for_filename(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("ogg" | "opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt" | "md") => "text/plain",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn strip_mentions_ci(text: &str, patterns: &[String]) -> (String, bool) {
    let mut found = false;
    let mut output = text.to_owned();
    for pattern in patterns {
        if pattern.is_empty() {
            continue;
        }
        let Ok(regex) = RegexBuilder::new(&regex::escape(pattern))
            .case_insensitive(true)
            .build()
        else {
            continue;
        };
        if regex.is_match(&output) {
            found = true;
            output = regex.replace_all(&output, "").into_owned();
        }
    }
    (output.trim().to_owned(), found)
}

pub struct MattermostPlatform {
    client: reqwest::Client,
    config: MattermostConfig,
    platform_config: PlatformConfig,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    authz_env: Option<AuthzEnv>,
    bot_user_id: Mutex<String>,
    bot_username: Mutex<String>,
    dedup: Mutex<SeenPosts>,
    last_post_failure: Mutex<Option<(u16, String)>>,
    stop: Mutex<Option<CancellationToken>>,
}

impl MattermostPlatform {
    pub fn new(config: MattermostConfig) -> Result<Self> {
        if config.url.trim().is_empty() || config.token.trim().is_empty() {
            bail!("Mattermost requires a server URL and bot token");
        }
        let client = crate::proxy::client_builder("MATTERMOST_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Mattermost HTTP client")?;
        Ok(Self {
            client,
            config,
            platform_config: PlatformConfig {
                enabled: true,
                enabled_explicit: true,
                extra: BTreeMap::new(),
            },
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            authz_env: None,
            bot_user_id: Mutex::default(),
            bot_username: Mutex::default(),
            dedup: Mutex::new(SeenPosts::new()),
            last_post_failure: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        if let Some(configured) = extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("MATTERMOST_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.client = client;
        }
        self.platform_config.extra = extra.clone();
        self
    }

    #[must_use]
    pub fn with_env(mut self, env: AuthzEnv) -> Self {
        self.authz_env = Some(env);
        self
    }

    pub fn config(&self) -> &MattermostConfig {
        &self.config
    }

    pub fn bot_user_id(&self) -> String {
        self.bot_user_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn env_value(&self, name: &str) -> Option<String> {
        match &self.authz_env {
            Some(env) => env(name),
            None => hermes_config::credentials::get(name),
        }
    }

    fn base_url(&self) -> &str {
        self.config.url.trim_end_matches('/')
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.config.token)
    }

    fn sender_authorized(&self, source: &SessionSource) -> bool {
        let env = |name: &str| self.env_value(name);
        is_authorized_with_config(
            source,
            &authz_names(),
            None,
            &env,
            Some(&self.platform_config),
        )
    }

    fn redact(&self, text: &str) -> String {
        if self.config.token.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.config.token, "<redacted>")
        }
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        payload: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, MattermostError> {
        if path.contains("..") {
            return Err(MattermostError {
                status: 400,
                message: "path traversal blocked".to_owned(),
                retry_after: None,
            });
        }
        let url = format!(
            "{}/api/v4/{}",
            self.base_url(),
            path.trim_start_matches('/')
        );
        let is_post = method == reqwest::Method::POST;
        if is_post && let Ok(mut slot) = self.last_post_failure.lock() {
            *slot = None;
        }
        let mut request = self
            .client
            .request(method, &url)
            .timeout(timeout)
            .header("Authorization", self.auth_header())
            .header("Accept", "application/json");
        if let Some(payload) = payload {
            request = request.json(payload);
        }
        let response = request
            .send()
            .await
            .map_err(|error| MattermostError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok());
        let text = response.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = parsed
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| text.chars().take(300).collect());
            if is_post && let Ok(mut slot) = self.last_post_failure.lock() {
                *slot = Some((status, message.clone()));
            }
            return Err(MattermostError {
                status,
                message,
                retry_after: retry_header,
            });
        }
        Ok(parsed)
    }

    async fn api_get(&self, path: &str) -> Result<Value, MattermostError> {
        self.request(reqwest::Method::GET, path, None, Duration::from_secs(30))
            .await
    }

    async fn api_post(&self, path: &str, payload: &Value) -> Result<Value, MattermostError> {
        self.request(
            reqwest::Method::POST,
            path,
            Some(payload),
            Duration::from_secs(30),
        )
        .await
    }

    async fn api_put(&self, path: &str, payload: &Value) -> Result<Value, MattermostError> {
        self.request(
            reqwest::Method::PUT,
            path,
            Some(payload),
            Duration::from_secs(30),
        )
        .await
    }

    async fn api_delete(&self, path: &str) -> Result<Value, MattermostError> {
        self.request(reqwest::Method::DELETE, path, None, Duration::from_secs(30))
            .await
    }

    async fn api_bytes(&self, path: &str) -> Result<(Vec<u8>, Option<String>), MattermostError> {
        let url = format!(
            "{}/api/v4/{}",
            self.base_url(),
            path.trim_start_matches('/')
        );
        let response = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(60))
            .header("Authorization", self.auth_header())
            .send()
            .await
            .map_err(|error| MattermostError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(MattermostError {
                status,
                message: format!("download failed (HTTP {status})"),
                retry_after: None,
            });
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response
            .bytes()
            .await
            .map_err(|error| MattermostError::transport(self.redact(&error.to_string())))?;
        if bytes.len() as u64 > self.config.max_media_bytes {
            return Err(MattermostError {
                status: 413,
                message: format!(
                    "attachment too large ({} > {} bytes)",
                    bytes.len(),
                    self.config.max_media_bytes
                ),
                retry_after: None,
            });
        }
        Ok((bytes.to_vec(), content_type))
    }

    async fn resolve_root_id(&self, post_id: &str) -> String {
        if post_id.is_empty() {
            return post_id.to_owned();
        }
        match self
            .api_get(&format!("posts/{}", encode_segment(post_id)))
            .await
        {
            Ok(data) => data
                .get("root_id")
                .and_then(Value::as_str)
                .filter(|root| !root.is_empty())
                .unwrap_or(post_id)
                .to_owned(),
            Err(_) => post_id.to_owned(),
        }
    }

    fn last_post_is_broken_thread_root(&self) -> bool {
        let Ok(slot) = self.last_post_failure.lock() else {
            return false;
        };
        let Some((status, body)) = slot.as_ref() else {
            return false;
        };
        if !matches!(*status, 400 | 404) || body.is_empty() {
            return false;
        }
        let lower = body.to_ascii_lowercase();
        let mentions_root = ["root_id", "rootid", "root id", "thread", "post"]
            .iter()
            .any(|marker| lower.contains(marker));
        let invalid = ["invalid", "not found", "does not exist", "missing"]
            .iter()
            .any(|marker| lower.contains(marker));
        mentions_root && invalid
    }

    async fn post_preserving_thread(
        &self,
        chat_id: &str,
        payload: Value,
        metadata: Option<&Value>,
    ) -> Result<Value, MattermostError> {
        let first = self.api_post("posts", &payload).await;
        let notify = metadata
            .and_then(|metadata| metadata.get("notify"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_root = payload.get("root_id").is_some();
        if first.is_ok() || !has_root || !notify || !self.last_post_is_broken_thread_root() {
            return first;
        }
        let mut flat = payload;
        if let Some(object) = flat.as_object_mut() {
            object.remove("root_id");
            let body = object
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let warning = format!(
                "⚠️ Mattermost thread delivery failed; posting final reply in channel.\n\n{body}"
            );
            object.insert("message".to_owned(), json!(warning.trim()));
        }
        let _ = chat_id;
        self.api_post("posts", &flat).await
    }

    async fn build_post_payload(
        &self,
        chat_id: &str,
        message: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
        file_ids: Option<&[String]>,
    ) -> Value {
        let mut payload = serde_json::Map::new();
        payload.insert("channel_id".to_owned(), json!(chat_id));
        payload.insert("message".to_owned(), json!(message));
        if let Some(file_ids) = file_ids {
            payload.insert("file_ids".to_owned(), json!(file_ids));
        }
        payload.insert("props".to_owned(), json!({"disable_mentions": true}));
        if self.config.reply_mode == "thread" {
            let metadata_candidate = metadata.and_then(|metadata| {
                metadata
                    .get("root_id")
                    .or_else(|| metadata.get("thread_id"))
                    .and_then(|value| match value {
                        Value::String(text) if !text.is_empty() => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    })
            });
            let candidate = reply_to
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or(metadata_candidate);
            if let Some(candidate) = candidate {
                let root_id = self.resolve_root_id(&candidate).await;
                if !root_id.is_empty() {
                    payload.insert("root_id".to_owned(), json!(root_id));
                }
            }
        }
        Value::Object(payload)
    }

    fn send_result(data: Result<Value, MattermostError>, fallback: &str) -> SendResult {
        match data {
            Ok(value) => match value.get("id").and_then(Value::as_str) {
                Some(id) => SendResult::ok(Some(id.to_owned())),
                None => SendResult::failed(fallback, SendErrorKind::Unknown),
            },
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn upload_file(
        &self,
        channel_id: &str,
        bytes: Vec<u8>,
        filename: &str,
        content_type: &str,
    ) -> Result<String, MattermostError> {
        let url = format!("{}/api/v4/files", self.base_url());
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(content_type)
            .map_err(|error| MattermostError::transport(error.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .text("channel_id", channel_id.to_owned())
            .part("files", part);
        let response = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(90))
            .header("Authorization", self.auth_header())
            .multipart(form)
            .send()
            .await
            .map_err(|error| MattermostError::transport(self.redact(&error.to_string())))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(MattermostError {
                status,
                message,
                retry_after: None,
            });
        }
        payload
            .pointer("/file_infos/0/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| MattermostError::transport("upload response missing file_infos"))
    }

    fn configured_proxy(&self) -> Option<String> {
        self.platform_config
            .extra
            .get("proxy_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    async fn media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let (bytes, filename, mime) = if location.starts_with("http://")
            || location.starts_with("https://")
        {
            let policy = FetchPolicy {
                allow_private: self.allow_private_urls,
                max_bytes: self.config.max_media_bytes,
                proxy_platform_env: Some("MATTERMOST_PROXY"),
                configured_proxy: self.configured_proxy(),
                ..FetchPolicy::default()
            };
            let fetched = match media::fetch_media(&self.client, location, None, &policy).await {
                Ok(fetched) => fetched,
                Err(_error) => {
                    let fallback = format!("{} {}", caption.unwrap_or_default().trim(), location);
                    let mut result = self
                        .send(chat_id, fallback.trim(), reply_to, metadata)
                        .await;
                    if result.success {
                        result.error_kind = Some(SendErrorKind::BadFormat);
                    }
                    return result;
                }
            };
            let mime = fetched
                .content_type
                .clone()
                .or_else(|| attachment.mime_type.clone())
                .unwrap_or_else(|| mime_for_filename(location).to_owned());
            let filename = attachment
                .file_name
                .clone()
                .or_else(|| {
                    location
                        .split('?')
                        .next()
                        .and_then(|url| url.rsplit('/').next())
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "image.png".to_owned());
            (fetched.bytes, filename, mime)
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return SendResult::ok(None);
            }
            if let Some(policy) = &self.media_policy {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0);
                if policy.validate(path_text, now).is_none() {
                    return SendResult::failed(
                        format!("media delivery blocked by policy: {path_text}"),
                        SendErrorKind::Forbidden,
                    );
                }
            }
            let Ok(metadata) = std::fs::metadata(path) else {
                return SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                );
            };
            if metadata.len() > self.config.max_media_bytes {
                return SendResult::failed(
                    format!(
                        "media too large ({} > {} bytes)",
                        metadata.len(),
                        self.config.max_media_bytes
                    ),
                    SendErrorKind::TooLong,
                );
            }
            let Ok(bytes) = std::fs::read(path) else {
                return SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                );
            };
            let filename = attachment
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
                .unwrap_or_else(|| mime_for_filename(&filename).to_owned());
            (bytes, filename, mime)
        };
        let file_id = match self.upload_file(chat_id, bytes, &filename, &mime).await {
            Ok(id) => id,
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                return failed;
            }
        };
        let payload = self
            .build_post_payload(
                chat_id,
                caption.unwrap_or_default(),
                None,
                metadata,
                Some(&[file_id]),
            )
            .await;
        Self::send_result(
            self.post_preserving_thread(chat_id, payload, metadata)
                .await,
            "Failed to post with file",
        )
    }

    async fn resolve_batch_image(
        &self,
        location: &str,
        alt_text: &str,
    ) -> Result<(Vec<u8>, String, String), SendResult> {
        let location = location.trim();
        if location.is_empty() {
            return Err(SendResult::failed(
                "media location is empty",
                SendErrorKind::BadFormat,
            ));
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            let policy = FetchPolicy {
                allow_private: self.allow_private_urls,
                max_bytes: self.config.max_media_bytes,
                proxy_platform_env: Some("MATTERMOST_PROXY"),
                configured_proxy: self.configured_proxy(),
                ..FetchPolicy::default()
            };
            let fetched = media::fetch_media(&self.client, location, None, &policy)
                .await
                .map_err(|error| {
                    let kind = if error.contains("Blocked") {
                        SendErrorKind::Forbidden
                    } else {
                        SendErrorKind::BadFormat
                    };
                    SendResult::failed(error, kind)
                })?;
            let mime = fetched
                .content_type
                .clone()
                .filter(|mime| !mime.is_empty())
                .unwrap_or_else(|| mime_for_filename(location).to_owned());
            let filename = location
                .split('?')
                .next()
                .and_then(|url| url.rsplit('/').next())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("image_{}.png", alt_text.len()));
            Ok((fetched.bytes, filename, mime))
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return Err(SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                ));
            }
            if let Some(policy) = &self.media_policy {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0);
                if policy.validate(path_text, now).is_none() {
                    return Err(SendResult::failed(
                        format!("media delivery blocked by policy: {path_text}"),
                        SendErrorKind::Forbidden,
                    ));
                }
            }
            let metadata = std::fs::metadata(path).map_err(|error| {
                SendResult::failed(
                    format!("Cannot read file {path_text}: {error}"),
                    SendErrorKind::Unknown,
                )
            })?;
            if metadata.len() > self.config.max_media_bytes {
                return Err(SendResult::failed(
                    format!(
                        "media too large ({} > {} bytes)",
                        metadata.len(),
                        self.config.max_media_bytes
                    ),
                    SendErrorKind::TooLong,
                ));
            }
            let bytes = std::fs::read(path).map_err(|error| {
                SendResult::failed(
                    format!("Cannot read file {path_text}: {error}"),
                    SendErrorKind::Unknown,
                )
            })?;
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| "image.png".to_owned());
            let mime = mime_for_filename(&filename).to_owned();
            Ok((bytes, filename, mime))
        }
    }

    /// Send a batch of images as one post per Mattermost 5-`file_ids` chunk; each image is
    /// uploaded once and captions join with newlines. Refused remote links fall back to a text
    /// reply; a failed post falls back to per-image `send_media`.
    pub async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let mut delivered = false;
        for chunk in images.chunks(5) {
            let mut file_ids: Vec<String> = Vec::new();
            let mut uploaded: Vec<(String, String)> = Vec::new();
            let mut captions: Vec<String> = Vec::new();
            for (location, alt_text) in chunk {
                let alt = alt_text.trim();
                match self.resolve_batch_image(location, alt).await {
                    Ok((bytes, filename, mime)) => {
                        if !alt.is_empty() {
                            captions.push(alt.to_owned());
                        }
                        match self.upload_file(chat_id, bytes, &filename, &mime).await {
                            Ok(file_id) => {
                                file_ids.push(file_id);
                                uploaded.push((location.clone(), alt.to_owned()));
                            }
                            Err(error) => {
                                if location.starts_with("http://")
                                    || location.starts_with("https://")
                                {
                                    let fallback = if alt.is_empty() {
                                        location.clone()
                                    } else {
                                        format!("{alt}\n{location}")
                                    };
                                    let sent = self.send(chat_id, &fallback, None, metadata).await;
                                    delivered |= sent.success;
                                } else {
                                    eprintln!(
                                        "[mattermost] batch image upload failed for {location}: {}",
                                        self.redact(&error.to_string())
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if location.starts_with("http://") || location.starts_with("https://") {
                            let fallback = if alt.is_empty() {
                                location.clone()
                            } else {
                                format!("{alt}\n{location}")
                            };
                            let sent = self.send(chat_id, &fallback, None, metadata).await;
                            delivered |= sent.success;
                        } else {
                            eprintln!(
                                "[mattermost] skipping batch image {location}: {}",
                                error.error.unwrap_or_else(|| "invalid media".to_owned())
                            );
                        }
                    }
                }
            }
            if file_ids.is_empty() {
                continue;
            }
            let caption = captions.join("\n");
            let payload = self
                .build_post_payload(chat_id, &caption, None, metadata, Some(&file_ids))
                .await;
            match self
                .post_preserving_thread(chat_id, payload, metadata)
                .await
            {
                Ok(value) if value.get("id").and_then(Value::as_str).is_some() => {
                    delivered = true;
                }
                Ok(_) | Err(_) => {
                    for (location, alt) in uploaded {
                        let attachment = MediaAttachment {
                            kind: MessageType::Photo,
                            location,
                            mime_type: None,
                            file_name: None,
                        };
                        let caption = (!alt.is_empty()).then_some(alt.as_str());
                        let result = self
                            .media_with(chat_id, &attachment, caption, None, None)
                            .await;
                        delivered |= result.success;
                    }
                }
            }
        }
        if delivered {
            SendResult::ok(None)
        } else {
            SendResult::failed("all images failed to send", SendErrorKind::Unknown)
        }
    }

    fn apply_channel_gating(&self, channel_id: &str, message: &str) -> Option<String> {
        if !self.config.allowed_channels.is_empty()
            && !self.config.allowed_channels.contains(channel_id)
        {
            return None;
        }
        let patterns = vec![
            format!(
                "@{}",
                self.bot_username
                    .lock()
                    .ok()
                    .map(|value| value.clone())
                    .unwrap_or_default()
            ),
            format!("@{}", self.bot_user_id()),
        ];
        let patterns: Vec<String> = patterns
            .into_iter()
            .filter(|pattern| pattern.len() > 1)
            .collect();
        let (cleaned, has_mention) = strip_mentions_ci(message, &patterns);
        let require_mention =
            self.config.require_mention && !self.config.free_response_channels.contains(channel_id);
        if require_mention && !has_mention {
            return None;
        }
        if has_mention {
            Some(cleaned)
        } else {
            Some(message.to_owned())
        }
    }

    async fn download_attachments(
        &self,
        file_ids: &[String],
        profile: &Path,
    ) -> Vec<MediaAttachment> {
        let mut media = Vec::new();
        for file_id in file_ids {
            let encoded = encode_segment(file_id);
            let info = match self.api_get(&format!("files/{encoded}/info")).await {
                Ok(info) => info,
                Err(_) => continue,
            };
            let file_name = info
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("file_{file_id}"));
            let mime = info
                .get("mime_type")
                .and_then(Value::as_str)
                .filter(|mime| !mime.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| mime_for_filename(&file_name).to_owned());
            let (bytes, content_type) = match self.api_bytes(&format!("files/{encoded}")).await {
                Ok((bytes, content_type)) => (bytes, content_type),
                Err(_) => continue,
            };
            if bytes.is_empty() {
                continue;
            }
            let mime = content_type
                .filter(|value| !value.is_empty() && value != "application/octet-stream")
                .unwrap_or(mime);
            let kind = media_kind_for_mime(&mime);
            let extension = Path::new(&file_name)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| format!(".{ext}"))
                .unwrap_or_else(|| media::extension_for_mime(&mime, ".bin"));
            let Ok(path) = media::cache_media_bytes(profile, kind, &extension, &bytes) else {
                continue;
            };
            media.push(MediaAttachment {
                kind: attachment_type_for_mime(&mime),
                location: path.to_string_lossy().into_owned(),
                mime_type: Some(mime),
                file_name: Some(file_name),
            });
        }
        media
    }

    /// Normalize one Mattermost WebSocket `posted` event into a gateway event.
    pub async fn normalize_event(&self, event: &Value) -> Option<MessageEvent> {
        if event.get("event").and_then(Value::as_str) != Some("posted") {
            return None;
        }
        let data = event.get("data").and_then(Value::as_object)?;
        let post = match data.get("post") {
            Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok()?,
            Some(value @ Value::Object(_)) => value.clone(),
            _ => return None,
        };
        let sender_id = post
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let post_id = post.get("id").and_then(Value::as_str).unwrap_or_default();
        if sender_id == self.bot_user_id() {
            return None;
        }
        if post
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| !kind.is_empty())
        {
            return None;
        }
        if !post_id.is_empty() {
            let mut dedup = self
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !dedup.insert(post_id) {
                return None;
            }
        }
        let channel_id = post
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let channel_type = data
            .get("channel_type")
            .and_then(Value::as_str)
            .unwrap_or("O");
        let is_dm = channel_type == "D";
        let mut text = post
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !is_dm {
            text = self.apply_channel_gating(&channel_id, &text)?;
        }
        if text.starts_with(char::is_whitespace) && text.trim_start().starts_with('/') {
            text = text.trim_start().to_owned();
        }
        let root_id = post
            .get("root_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let thread_id = root_id.clone().or_else(|| {
            (self.config.reply_mode == "thread" && !is_dm && !post_id.is_empty())
                .then(|| post_id.to_owned())
        });
        let chat_type = match channel_type {
            "D" => ChatType::Dm,
            "G" | "P" => ChatType::Group,
            _ => ChatType::Channel,
        };
        let props = post.get("props").and_then(Value::as_object);
        let from_bot = props
            .and_then(|props| props.get("from_bot"))
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let is_bot = from_bot || self.configured_bot(sender_id);
        let sender_name = data
            .get("sender_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_start_matches('@')
            .to_owned();
        let mut source = SessionSource::new(PlatformId::new("mattermost"), channel_id.clone());
        source.chat_type = chat_type;
        source.user_id = (!sender_id.is_empty()).then(|| sender_id.to_owned());
        source.user_name = Some(if sender_name.is_empty() {
            sender_id.to_owned()
        } else {
            sender_name
        });
        source.thread_id = thread_id;
        source.message_id = (!post_id.is_empty()).then(|| post_id.to_owned());
        source.is_bot = is_bot;
        let file_ids: Vec<String> = post
            .get("file_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let media = if !file_ids.is_empty()
            && self.sender_authorized(&source)
            && let Some(profile) = self.profile.clone()
        {
            self.download_attachments(&file_ids, &profile).await
        } else {
            Vec::new()
        };
        if text.trim().is_empty() && media.is_empty() {
            return None;
        }
        let message_type = if text.starts_with('/') {
            MessageType::Command
        } else if media.is_empty() {
            MessageType::Text
        } else if media.iter().any(|item| item.kind == MessageType::Photo) {
            MessageType::Photo
        } else if media.iter().any(|item| item.kind == MessageType::Voice) {
            MessageType::Voice
        } else if media.iter().any(|item| item.kind == MessageType::Video) {
            MessageType::Video
        } else {
            MessageType::Document
        };
        let timestamp = post
            .get("create_at")
            .and_then(Value::as_i64)
            .map(|milliseconds| milliseconds as f64 / 1000.0);
        let channel_prompt = crate::channel_config::resolve_channel_prompt(
            &self.platform_config.extra,
            &channel_id,
            None,
        );
        Some(MessageEvent {
            text,
            message_type,
            source,
            message_id: (!post_id.is_empty()).then(|| post_id.to_owned()),
            media,
            reply_to_message_id: root_id,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt,
            timestamp,
            admission_seq: None,
        })
    }

    fn configured_bot(&self, user_id: &str) -> bool {
        if let Some(value) = self.platform_config.extra.get("bot_users") {
            let listed = match value {
                Value::Array(items) => items.iter().any(|item| item.as_str() == Some(user_id)),
                Value::String(text) => crate::authz::allow_set(text)
                    .iter()
                    .any(|item| item == user_id),
                _ => false,
            };
            if listed {
                return true;
            }
        }
        self.env_value("MATTERMOST_BOT_USERS").is_some_and(|text| {
            crate::authz::allow_set(&text)
                .iter()
                .any(|item| item == user_id)
        })
    }

    async fn handle_ws_event(&self, raw: &str, inbound: &InboundSender) {
        let Ok(event) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        if let Some(message) = self.normalize_event(&event).await {
            let _ = inbound.send(message).await;
        }
    }

    fn format_message(&self, content: &str) -> String {
        static IMAGE_RE: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").unwrap());
        IMAGE_RE.replace_all(content, "$2").into_owned()
    }
}

#[async_trait]
impl Platform for MattermostPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("mattermost")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let me = self
            .api_get("users/me")
            .await
            .context("Mattermost authentication failed")?;
        let Some(id) = me
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            bail!("Mattermost /users/me response had no id");
        };
        *self
            .bot_user_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id.to_owned();
        *self
            .bot_username
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = me
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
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
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let ws_base = if let Some(rest) = self.config.url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.config.url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            self.config.url.clone()
        };
        let ws_url = format!("{}/api/v4/websocket", ws_base.trim_end_matches('/'));
        let mut backoff = Duration::from_secs(2);
        loop {
            if shutdown.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            let connect = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                result = tokio_tungstenite::connect_async(&ws_url) => result,
            };
            match connect {
                Ok((stream, _)) => {
                    backoff = Duration::from_secs(2);
                    let (mut write, mut read) = stream.split();
                    let auth = json!({
                        "seq": 1,
                        "action": "authentication_challenge",
                        "data": {"token": self.config.token},
                    });
                    if write
                        .send(Message::Text(auth.to_string().into()))
                        .await
                        .is_err()
                    {
                        continue;
                    }
                    loop {
                        let next = tokio::select! {
                            () = shutdown.cancelled() => return Ok(()),
                            () = stop.cancelled() => return Ok(()),
                            message = read.next() => message,
                        };
                        match next {
                            Some(Ok(Message::Text(text))) => {
                                self.handle_ws_event(text.as_str(), &inbound).await;
                            }
                            Some(Ok(Message::Binary(bytes))) => {
                                if let Ok(text) = String::from_utf8(bytes.to_vec()) {
                                    self.handle_ws_event(&text, &inbound).await;
                                }
                            }
                            Some(Ok(Message::Ping(payload))) => {
                                let _ = write.send(Message::Pong(payload)).await;
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Err(error)) => {
                                eprintln!(
                                    "[mattermost] WebSocket error: {}",
                                    self.redact(&error.to_string())
                                );
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                Err(error) => {
                    eprintln!(
                        "[mattermost] WebSocket connect failed: {}; retrying in {backoff:?}",
                        self.redact(&error.to_string())
                    );
                }
            }
            if shutdown.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if content.is_empty() {
            return SendResult::ok(None);
        }
        let formatted = self.format_message(content);
        let chunks = chunk_markdown_message_with(
            &formatted,
            self.config.max_message_length.max(1),
            |text| text.chars().count(),
        );
        let mut last_id = None;
        let mut continuation = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let payload = self
                .build_post_payload(chat_id, chunk, reply_to, metadata, None)
                .await;
            match self
                .post_preserving_thread(chat_id, payload, metadata)
                .await
            {
                Ok(value) => match value.get("id").and_then(Value::as_str) {
                    Some(id) => {
                        if let Some(previous) = last_id.replace(id.to_owned()) {
                            continuation.push(previous);
                        }
                    }
                    None => {
                        let mut failed =
                            SendResult::failed("Failed to create post", SendErrorKind::Unknown);
                        failed.mark_partial_delivery(index, chunks.len());
                        return failed;
                    }
                },
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    failed.mark_partial_delivery(index, chunks.len());
                    return failed;
                }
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

    async fn edit_message(&self, _chat_id: &str, message_id: &str, content: &str) -> SendResult {
        let payload = json!({
            "message": self.format_message(content),
            "props": {"disable_mentions": true},
        });
        let result = self
            .api_put(
                &format!("posts/{}/patch", encode_segment(message_id)),
                &payload,
            )
            .await;
        match result {
            Ok(value) => SendResult::ok(
                value
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| Some(message_id.to_owned())),
            ),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn delete_message(&self, _chat_id: &str, message_id: &str) -> bool {
        self.api_delete(&format!("posts/{}", encode_segment(message_id)))
            .await
            .is_ok()
    }

    async fn react(&self, _chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let user_id = self.bot_user_id();
        if user_id.is_empty() {
            return SendResult::failed(
                "Mattermost bot user is not connected",
                SendErrorKind::Unknown,
            );
        }
        let emoji_name = emoji.trim().trim_matches(':');
        let payload = json!({
            "user_id": user_id,
            "post_id": message_id,
            "emoji_name": emoji_name,
        });
        match self.api_post("reactions", &payload).await {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn remove_reaction(&self, _chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let user_id = self.bot_user_id();
        if user_id.is_empty() {
            return SendResult::failed(
                "Mattermost bot user is not connected",
                SendErrorKind::Unknown,
            );
        }
        let emoji_name = emoji.trim().trim_matches(':');
        let path = format!(
            "users/{}/posts/{}/reactions/{}",
            encode_segment(&user_id),
            encode_segment(message_id),
            encode_segment(emoji_name)
        );
        match self.api_delete(&path).await {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let user_id = self.bot_user_id();
        if user_id.is_empty() {
            return Ok(());
        }
        let _ = self
            .api_post(
                &format!("users/{}/typing", encode_segment(&user_id)),
                &json!({"channel_id": chat_id}),
            )
            .await;
        Ok(())
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.media_with(chat_id, attachment, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.media_with(chat_id, attachment, caption, reply_to, metadata)
            .await
    }

    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        MattermostPlatform::send_multiple_images(self, chat_id, images, metadata).await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        match self
            .api_get(&format!("channels/{}", encode_segment(chat_id)))
            .await
        {
            Ok(data) => {
                let name = data
                    .get("display_name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .or_else(|| data.get("name").and_then(Value::as_str))
                    .unwrap_or(chat_id);
                let kind = match data.get("type").and_then(Value::as_str).unwrap_or("O") {
                    "D" => "dm",
                    "G" | "P" => "group",
                    _ => "channel",
                };
                json!({"name": name, "type": kind, "chat_id": chat_id})
            }
            Err(_) => json!({"name": chat_id, "type": "channel", "chat_id": chat_id}),
        }
    }
}

/// Registry entry: enabled with `MATTERMOST_URL` + `MATTERMOST_TOKEN` or a config block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "mattermost",
        "Mattermost",
        PlatformSource::Builtin,
        &["MATTERMOST_URL", "MATTERMOST_TOKEN"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = MattermostConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[mattermost] url and token are required");
                return None;
            }
            match MattermostPlatform::new(parsed) {
                Ok(mut platform) => {
                    platform = platform.with_extra(config.extra.clone());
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
                    eprintln!("[mattermost] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
