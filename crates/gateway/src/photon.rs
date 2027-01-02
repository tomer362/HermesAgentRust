//! Photon Spectrum (iMessage) adapter, ported from upstream `plugins/platforms/photon/adapter.py`.
//!
//! Both directions run through a loopback sidecar control channel authenticated with
//! `X-Hermes-Sidecar-Token`: inbound is an NDJSON `GET /inbound` stream (dedup by message id,
//! reply unwrapping, sent-text quote fallback, reaction-on-own-send routing, poll votes,
//! rich-link preview suppression, group mention gating, inline base64 attachment/voice caching
//! and grouped payload normalization); outbound is `POST /send`, `/send-richlink`,
//! `/send-attachment`, `/send-poll`, `/typing`, `/react` and `/unreact` with retryable error
//! classification. Spawning/supervising the Node sidecar and the device-code login CLI remain
//! documented gaps; connect uses an already-running sidecar (or a test loopback URL).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::codec::base64_decode;
use crate::media::{self, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
    format_clarify_prompt,
};
use crate::platform_support::{
    extra_bool, extra_list, extra_text, mention_patterns_from, parse_boolish, strip_leading_mention,
};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_SIDECAR_PORT: u16 = 8789;
pub const DEFAULT_SIDECAR_BIND: &str = "127.0.0.1";
pub const MAX_MESSAGE_LENGTH: usize = 8000;
pub const DEDUP_MAX_SIZE: usize = 4000;
pub const DEDUP_WINDOW_SECONDS: u64 = 48 * 3600;
pub const RICHLINK_PREVIEW_SUPPRESS_SECONDS: u64 = 30;
pub const TYPING_COOLDOWN_SECONDS: u64 = 5;
pub const DEFAULT_MAX_INLINE_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_MENTION_PATTERNS: [&str; 2] = [
    r"(?i)\b@?hermes\s+agent\b[,:\-]?",
    r"(?i)\b@?hermes\b[,:\-]?",
];
const PHOTON_RETRYABLE_PATTERNS: [&str; 6] = [
    "internal sidecar error",
    "upstream connect error",
    "upstream unavailable",
    "connection dropped",
    "reset reason: overflow",
    "upstream_overflow",
];

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("PHOTON_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("PHOTON_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: false,
    }
}

pub fn is_e164(value: &str) -> bool {
    let value = value.trim();
    let Some(rest) = value.strip_prefix('+') else {
        return false;
    };
    (7..=15).contains(&rest.len())
        && rest.chars().all(|ch| ch.is_ascii_digit())
        && !rest.starts_with('0')
}

#[derive(Debug, Clone)]
pub struct PhotonConfig {
    pub project_id: String,
    pub project_secret: String,
    pub sidecar_bind: String,
    pub sidecar_port: u16,
    pub sidecar_token: String,
    pub sidecar_url: Option<String>,
    pub allowed_users: Vec<String>,
    pub allow_all_users: bool,
    pub require_mention: bool,
    pub mention_patterns: Vec<Regex>,
    pub markdown: bool,
    pub reactions: bool,
    pub profile_root: Option<PathBuf>,
    pub max_inline_attachment_bytes: usize,
    pub max_message_length: usize,
}

impl Default for PhotonConfig {
    fn default() -> Self {
        Self {
            project_id: String::new(),
            project_secret: String::new(),
            sidecar_bind: DEFAULT_SIDECAR_BIND.to_owned(),
            sidecar_port: DEFAULT_SIDECAR_PORT,
            sidecar_token: String::new(),
            sidecar_url: None,
            allowed_users: Vec::new(),
            allow_all_users: false,
            require_mention: false,
            mention_patterns: Vec::new(),
            markdown: true,
            reactions: false,
            profile_root: None,
            max_inline_attachment_bytes: DEFAULT_MAX_INLINE_ATTACHMENT_BYTES,
            max_message_length: MAX_MESSAGE_LENGTH,
        }
    }
}

impl PhotonConfig {
    pub fn from_extra(
        extra: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let token = extra_text(extra, "sidecar_token", "PHOTON_SIDECAR_TOKEN", env)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let patterns = if extra.contains_key("mention_patterns") {
            crate::platform_support::compile_mention_patterns(extra.get("mention_patterns"))
        } else if let Some(raw) = env("PHOTON_MENTION_PATTERNS") {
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
        let patterns = if patterns.is_empty() {
            mention_patterns_from(
                extra,
                "__absent__",
                "__absent__",
                &DEFAULT_MENTION_PATTERNS,
                &|_| None,
            )
        } else {
            patterns
        };
        let markdown = match extra.get("markdown") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => parse_boolish(text, defaults.markdown),
            _ => env("PHOTON_MARKDOWN")
                .map(|value| parse_boolish(&value, defaults.markdown))
                .unwrap_or(defaults.markdown),
        };
        Self {
            project_id: extra_text(extra, "project_id", "PHOTON_PROJECT_ID", env)
                .unwrap_or_default(),
            project_secret: extra_text(extra, "project_secret", "PHOTON_PROJECT_SECRET", env)
                .unwrap_or_default(),
            sidecar_bind: extra_text(extra, "sidecar_bind", "PHOTON_SIDECAR_BIND", env)
                .unwrap_or_else(|| defaults.sidecar_bind.clone()),
            sidecar_port: extra_text(extra, "sidecar_port", "PHOTON_SIDECAR_PORT", env)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(defaults.sidecar_port),
            sidecar_token: token.trim().to_owned(),
            sidecar_url: extra_text(extra, "sidecar_url", "PHOTON_SIDECAR_URL", env)
                .map(|value| value.trim_end_matches('/').to_owned()),
            allowed_users: extra_list(extra, "allowed_users", "PHOTON_ALLOWED_USERS", env),
            allow_all_users: extra_bool(
                extra,
                "allow_all_users",
                "PHOTON_ALLOW_ALL_USERS",
                false,
                env,
            ),
            require_mention: extra_bool(
                extra,
                "require_mention",
                "PHOTON_REQUIRE_MENTION",
                false,
                env,
            ),
            mention_patterns: patterns,
            markdown,
            reactions: extra_bool(extra, "reactions", "PHOTON_REACTIONS", false, env),
            profile_root: extra
                .get("profile_root")
                .and_then(Value::as_str)
                .map(PathBuf::from),
            max_inline_attachment_bytes: extra_text(
                extra,
                "max_inline_attachment_bytes",
                "PHOTON_MAX_INLINE_ATTACHMENT_BYTES",
                env,
            )
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.max_inline_attachment_bytes)
            .max(1),
            max_message_length: extra_text(
                extra,
                "max_message_length",
                "PHOTON_MAX_MESSAGE_LENGTH",
                env,
            )
            .and_then(|raw| raw.parse::<usize>().ok())
            .map_or(defaults.max_message_length, |value| value.max(1)),
        }
    }

    pub fn configured(&self) -> bool {
        !self.project_id.trim().is_empty() && !self.project_secret.trim().is_empty()
    }

    pub fn sidecar_base(&self) -> String {
        if let Some(url) = &self.sidecar_url {
            return url.clone();
        }
        format!("http://{}:{}", self.sidecar_bind, self.sidecar_port)
    }
}

fn url_only_candidate(text: &str) -> Option<String> {
    let candidate = text.trim();
    if !Regex::new(r"(?i)^https?://\S+$")
        .unwrap()
        .is_match(candidate)
    {
        return None;
    }
    let parsed = reqwest::Url::parse(candidate).ok()?;
    (matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some())
        .then(|| candidate.to_owned())
}

pub fn format_richlink_content(content: &Value) -> String {
    let url = content
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let title = content
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let summary = content
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let parts: Vec<&str> = [title, if summary == title { "" } else { summary }, url]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        "[Photon rich link received with no URL]".to_owned()
    } else {
        parts.join("\n")
    }
}

fn group_item_contents(content: &Value) -> Vec<Value> {
    content
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            item.get("content")
                .filter(|inner| inner.is_object())
                .cloned()
        })
        .collect()
}

fn richlink_url_from_content(content: &Value) -> Option<String> {
    match content.get("type").and_then(Value::as_str) {
        Some("text") => {
            url_only_candidate(content.get("text").and_then(Value::as_str).unwrap_or(""))
        }
        Some("richlink") => {
            url_only_candidate(content.get("url").and_then(Value::as_str).unwrap_or(""))
        }
        Some("group") => group_item_contents(content)
            .iter()
            .find_map(richlink_url_from_content),
        _ => None,
    }
}

fn is_richlink_preview_attachment(payload: &Value) -> bool {
    if payload.get("type").and_then(Value::as_str) != Some("attachment") {
        return false;
    }
    ["name", "id"].iter().any(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains(".pluginpayloadattachment")
    })
}

fn is_richlink_preview_content(content: &Value) -> bool {
    if is_richlink_preview_attachment(content) {
        return true;
    }
    if content.get("type").and_then(Value::as_str) != Some("group") {
        return false;
    }
    let items = content
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return false;
    }
    let contents = group_item_contents(content);
    contents.len() == items.len() && contents.iter().all(is_richlink_preview_attachment)
}

fn is_voice_payload(payload: &Value) -> bool {
    if payload.get("type").and_then(Value::as_str) == Some("voice") {
        return true;
    }
    if payload.get("type").and_then(Value::as_str) != Some("attachment") {
        return false;
    }
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = payload
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("");
    name.ends_with(".caf") || mime == "audio/x-caf"
}

fn mention_gate_text(content: &Value) -> String {
    match content.get("type").and_then(Value::as_str) {
        Some("text") => content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Some("richlink") => format_richlink_content(content),
        Some("group") => group_item_contents(content)
            .iter()
            .map(mention_gate_text)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn attachment_message_type(mime: &str) -> MessageType {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MessageType::Photo
    } else if lower.starts_with("video/") {
        MessageType::Video
    } else if lower.starts_with("audio/") {
        MessageType::Audio
    } else {
        MessageType::Document
    }
}

struct SidecarError {
    message: String,
    error_class: String,
    retryable: bool,
}

struct SeenIds {
    order: VecDeque<(String, Instant)>,
    set: HashSet<String>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn duplicate(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let window = Duration::from_secs(DEDUP_WINDOW_SECONDS);
        while let Some((_, seen)) = self.order.front() {
            if now.duration_since(*seen) < window && self.order.len() < DEDUP_MAX_SIZE {
                break;
            }
            if let Some((oldest, _)) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        if self.set.contains(id) {
            return true;
        }
        self.order.push_back((id.to_owned(), now));
        self.set.insert(id.to_owned());
        false
    }
}

struct PhotonInner {
    config: PhotonConfig,
    client: reqwest::Client,
    connected: AtomicBool,
    fatal: Mutex<Option<(String, String, bool)>>,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    dedup: Mutex<SeenIds>,
    sent_ids: Mutex<VecDeque<(String, Instant)>>,
    sent_texts: Mutex<VecDeque<(String, String, String)>>,
    last_inbound: Mutex<HashMap<String, String>>,
    recent_richlinks: Mutex<HashMap<String, Instant>>,
    typing_last: Mutex<HashMap<String, Instant>>,
    media_policy: Option<MediaPolicy>,
}

pub struct PhotonPlatform {
    inner: Arc<PhotonInner>,
}

fn normalize_chat_key(chat_id: &str) -> String {
    let pattern = Regex::new(r"^any;-;(\+\d{6,})$").unwrap();
    pattern
        .captures(chat_id)
        .and_then(|caps| caps.get(1))
        .map_or_else(|| chat_id.to_owned(), |m| m.as_str().to_owned())
}

impl PhotonPlatform {
    pub fn new(config: PhotonConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the Photon HTTP client")?;
        let media_policy = config
            .profile_root
            .as_ref()
            .map(|root| MediaPolicy::from_profile(root));
        Ok(Self {
            inner: Arc::new(PhotonInner {
                config,
                client,
                connected: AtomicBool::new(false),
                fatal: Mutex::default(),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                dedup: Mutex::new(SeenIds::new()),
                sent_ids: Mutex::default(),
                sent_texts: Mutex::default(),
                last_inbound: Mutex::default(),
                recent_richlinks: Mutex::default(),
                typing_last: Mutex::default(),
                media_policy,
            }),
        })
    }

    pub fn config(&self) -> &PhotonConfig {
        &self.inner.config
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn format_message(&self, content: &str) -> String {
        if self.inner.config.markdown {
            content.to_owned()
        } else {
            crate::platform_support::strip_markdown(content, true)
        }
    }

    fn sidecar_headers(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.header("X-Hermes-Sidecar-Token", &self.inner.config.sidecar_token)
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

    fn sidecar_error_from_response(
        path: &str,
        status: u16,
        text: &str,
        data: Option<&Value>,
    ) -> SidecarError {
        let parsed = data
            .cloned()
            .unwrap_or_else(|| serde_json::from_str::<Value>(text).unwrap_or(Value::Null));
        let error_class = parsed
            .get("error_class")
            .or_else(|| parsed.get("errorClass"))
            .and_then(Value::as_str)
            .unwrap_or(if status >= 500 {
                "sidecar_error"
            } else {
                "auth_or_config"
            })
            .to_owned();
        let message = parsed
            .get("error")
            .or_else(|| parsed.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| text.chars().take(300).collect());
        let retryable = parsed
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                let lower = message.to_ascii_lowercase();
                PHOTON_RETRYABLE_PATTERNS
                    .iter()
                    .any(|pattern| lower.contains(pattern))
            });
        SidecarError {
            message: format!(
                "Photon sidecar {path} failed (HTTP {status}, {error_class}): {message}"
            ),
            error_class,
            retryable,
        }
    }

    async fn sidecar_call(
        &self,
        path: &str,
        body: Value,
    ) -> std::result::Result<Value, SidecarError> {
        if !self.inner.connected.load(Ordering::SeqCst) {
            return Err(SidecarError {
                message: "Photon adapter not connected".to_owned(),
                error_class: "auth_or_config".to_owned(),
                retryable: false,
            });
        }
        let url = format!("{}{}", self.inner.config.sidecar_base(), path);
        let request = self
            .sidecar_headers(self.inner.client.post(url).json(&body))
            .timeout(Duration::from_secs(30));
        let response = request.send().await.map_err(|error| SidecarError {
            message: error.to_string(),
            error_class: "sidecar_error".to_owned(),
            retryable: true,
        })?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status != 200 || parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Self::sidecar_error_from_response(
                path,
                status,
                &text,
                Some(&parsed),
            ));
        }
        Ok(parsed)
    }

    fn record_sent_message(&self, message_id: Option<&str>) {
        let Some(message_id) = message_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let mut sent = self
            .inner
            .sent_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sent.push_back((message_id.to_owned(), Instant::now()));
        while sent.len() > 1000 {
            sent.pop_front();
        }
    }

    fn record_sent_text(&self, chat_id: &str, message_id: Option<&str>, text: &str) {
        let Some(message_id) = message_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let mut texts = self
            .inner
            .sent_texts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        texts.push_back((
            normalize_chat_key(chat_id),
            message_id.to_owned(),
            text.to_owned(),
        ));
        while texts.len() > 1000 {
            texts.pop_front();
        }
    }

    fn lookup_sent_text(&self, chat_id: &str, message_id: &str) -> Option<String> {
        let key = normalize_chat_key(chat_id);
        self.inner
            .sent_texts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|(chat, id, _)| chat == &key && id == message_id)
            .map(|(_, _, text)| text.clone())
    }

    fn is_own_sent(&self, message_id: &str) -> bool {
        let now = Instant::now();
        self.inner
            .sent_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(id, seen)| {
                id == message_id && now.duration_since(*seen) < Duration::from_secs(86_400)
            })
    }

    fn record_recent_richlink(&self, chat_id: &str, text: &str) {
        if !chat_id.is_empty() && url_only_candidate(text).is_some() {
            self.inner
                .recent_richlinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(normalize_chat_key(chat_id), Instant::now());
        }
    }

    fn is_recent_richlink_preview(&self, chat_id: &str, content: &Value) -> bool {
        if chat_id.is_empty() || !is_richlink_preview_content(content) {
            return false;
        }
        let key = normalize_chat_key(chat_id);
        let mut links = self
            .inner
            .recent_richlinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(last) = links.get(&key).copied() else {
            return false;
        };
        if last.elapsed() > Duration::from_secs(RICHLINK_PREVIEW_SUPPRESS_SECONDS) {
            links.remove(&key);
            return false;
        }
        true
    }

    fn record_last_inbound(&self, chat_id: &str, message_id: &str) {
        if chat_id.is_empty() || message_id.is_empty() {
            return;
        }
        let mut last = self
            .inner
            .last_inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        last.insert(normalize_chat_key(chat_id), message_id.to_owned());
        if last.len() > 200
            && let Some(key) = last.keys().next().cloned()
        {
            last.remove(&key);
        }
    }

    fn cache_inline_attachment(
        &self,
        payload: &Value,
        name: &str,
        mime: &str,
        force_audio: bool,
    ) -> Option<MediaAttachment> {
        let encoded = payload.get("data").and_then(Value::as_str)?;
        let bytes = base64_decode(encoded).ok()?;
        if bytes.len() > self.inner.config.max_inline_attachment_bytes {
            return None;
        }
        let root = self.inner.config.profile_root.as_ref()?;
        let is_voice = force_audio || is_voice_payload(payload);
        let effective_mime = if is_voice {
            if mime.to_ascii_lowercase().starts_with("audio/") {
                mime.to_owned()
            } else if name.to_ascii_lowercase().ends_with(".caf") {
                "audio/x-caf".to_owned()
            } else {
                "audio/mp4".to_owned()
            }
        } else if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime.to_owned()
        };
        let (kind, media_kind, ext) = if is_voice {
            (
                MessageType::Voice,
                MediaKind::Audio,
                if name.to_ascii_lowercase().ends_with(".caf") {
                    ".caf".to_owned()
                } else {
                    media::extension_for_mime(&effective_mime, ".m4a")
                },
            )
        } else if effective_mime.starts_with("image/") {
            (
                MessageType::Photo,
                MediaKind::Image,
                media::extension_for_mime(&effective_mime, ".jpg"),
            )
        } else if effective_mime.starts_with("audio/") {
            (
                MessageType::Audio,
                MediaKind::Audio,
                media::extension_for_mime(&effective_mime, ".mp3"),
            )
        } else if effective_mime.starts_with("video/") {
            (
                MessageType::Video,
                MediaKind::Video,
                media::extension_for_mime(&effective_mime, ".mp4"),
            )
        } else {
            let ext = Path::new(name)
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
            file_name: Some(name.to_owned()),
        })
    }

    fn normalize_content(&self, content: &Value) -> (String, MessageType, Vec<MediaAttachment>) {
        match content.get("type").and_then(Value::as_str) {
            Some("text") => (
                content
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                MessageType::Text,
                Vec::new(),
            ),
            Some("richlink") => (
                format_richlink_content(content),
                MessageType::Text,
                Vec::new(),
            ),
            Some("attachment") | Some("voice") => {
                let is_voice = is_voice_payload(content);
                let name = content
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(if is_voice { "voice" } else { "(unnamed)" });
                let mime = content
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mtype = if is_voice {
                    MessageType::Voice
                } else {
                    attachment_message_type(mime)
                };
                if let Some(attachment) =
                    self.cache_inline_attachment(content, name, mime, is_voice)
                {
                    let label = if is_voice { "(voice)" } else { "(attachment)" };
                    return (label.to_owned(), mtype, vec![attachment]);
                }
                let label = if is_voice { "voice" } else { "attachment" };
                let duration = content
                    .get("duration")
                    .and_then(Value::as_f64)
                    .map(|seconds| format!(", duration: {seconds}s"))
                    .unwrap_or_default();
                (
                    format!(
                        "[Photon {label} received: {name} ({}{duration})]",
                        if mime.is_empty() {
                            "unknown MIME"
                        } else {
                            mime
                        }
                    ),
                    mtype,
                    Vec::new(),
                )
            }
            Some("group") => {
                let mut text_parts = Vec::new();
                let mut media = Vec::new();
                let mut mtype = MessageType::Text;
                for item in group_item_contents(content) {
                    match item.get("type").and_then(Value::as_str) {
                        Some("attachment") | Some("voice") => {
                            let (marker, item_type, item_media) = self.normalize_content(&item);
                            if mtype == MessageType::Text {
                                mtype = item_type;
                            }
                            if item_media.is_empty() {
                                text_parts.push(marker);
                            } else {
                                media.extend(item_media);
                            }
                        }
                        Some("text") => text_parts.push(
                            item.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                        Some("richlink") => text_parts.push(format_richlink_content(&item)),
                        Some(other) => {
                            text_parts.push(format!("[Photon content type not handled: {other}]"))
                        }
                        None => {}
                    }
                }
                if !media.is_empty() && mtype == MessageType::Text {
                    mtype = MessageType::Document;
                }
                let text = text_parts
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = if text.is_empty() {
                    if media.is_empty() {
                        "[Photon empty group received]".to_owned()
                    } else {
                        "(attachment)".to_owned()
                    }
                } else {
                    text
                };
                (text, mtype, media)
            }
            Some(other) => (
                format!("[Photon content type not handled: {other}]"),
                MessageType::Text,
                Vec::new(),
            ),
            None => (
                "[Photon content type not handled: None]".to_owned(),
                MessageType::Text,
                Vec::new(),
            ),
        }
    }

    /// Normalize and dispatch one sidecar NDJSON line.
    pub async fn handle_inbound_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let message_id = event.get("messageId").and_then(Value::as_str).unwrap_or("");
        if !message_id.is_empty()
            && self
                .inner
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .duplicate(message_id)
        {
            return;
        }
        let space = event.get("space").cloned().unwrap_or(Value::Null);
        let sender = event.get("sender").cloned().unwrap_or(Value::Null);
        let space_id = space.get("id").and_then(Value::as_str).unwrap_or("");
        if space_id.is_empty() {
            return;
        }
        let chat_type = if space.get("type").and_then(Value::as_str) == Some("group") {
            ChatType::Group
        } else {
            ChatType::Dm
        };
        let sender_id = sender
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| space.get("phone").and_then(Value::as_str))
            .unwrap_or(space_id)
            .to_owned();
        let timestamp = event
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|value| value.timestamp_millis() as f64 / 1000.0);
        let mut content = event.get("content").cloned().unwrap_or(Value::Null);
        let mut reply_to_message_id = None;
        let mut reply_to_text = None;
        let mut reply_to_is_own_message = false;
        if content.get("type").and_then(Value::as_str) == Some("reply")
            && content
                .get("content")
                .is_some_and(|inner| inner.get("type").and_then(Value::as_str).is_some())
            && content
                .get("content")
                .and_then(|inner| inner.get("type"))
                .and_then(Value::as_str)
                != Some("unknown")
        {
            let target_id = content
                .get("targetMessageId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let target_text = content
                .get("targetText")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            let stored = target_id
                .as_deref()
                .filter(|_| target_text.is_none())
                .and_then(|id| self.lookup_sent_text(space_id, id));
            let is_own = content.get("targetDirection").and_then(Value::as_str) == Some("outbound")
                || target_id.as_deref().is_some_and(|id| self.is_own_sent(id))
                || stored.is_some();
            reply_to_message_id = target_id;
            reply_to_text = target_text.or(stored);
            reply_to_is_own_message = is_own;
            content = content.get("content").cloned().unwrap_or(Value::Null);
        }
        let ctype = content.get("type").and_then(Value::as_str).unwrap_or("");
        let make_source = |message_id: Option<&str>| {
            let mut source = SessionSource::new(PlatformId::new("photon"), space_id.to_owned());
            source.chat_name = Some(space_id.to_owned());
            source.chat_type = chat_type;
            source.user_id = Some(sender_id.clone());
            source.user_name = Some(sender_id.clone());
            source.message_id = message_id.map(str::to_owned);
            source
        };
        if matches!(ctype, "read" | "read_receipt") {
            return;
        }
        if ctype == "reaction" {
            let target_id = content
                .get("targetMessageId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_ours = content.get("targetDirection").and_then(Value::as_str)
                == Some("outbound")
                || self.is_own_sent(target_id);
            if !is_ours {
                return;
            }
            let emoji = content.get("emoji").and_then(Value::as_str).unwrap_or("");
            let event = MessageEvent {
                text: format!("reaction:added:{emoji}"),
                message_type: MessageType::Text,
                source: make_source(Some(message_id)),
                message_id: Some(message_id.to_owned()),
                media: Vec::new(),
                reply_to_message_id: (!target_id.is_empty()).then(|| target_id.to_owned()),
                reply_to_text: content
                    .get("targetText")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                reply_to_is_own_message: true,
                channel_prompt: None,
                timestamp,
                admission_seq: None,
            };
            let sender_channel = self
                .inner
                .inbound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(sender_channel) = sender_channel {
                let _ = sender_channel.send(event).await;
            }
            return;
        }
        if ctype == "text"
            && content
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim() == "\u{fffc}")
        {
            return;
        }
        if self.is_recent_richlink_preview(space_id, &content) {
            return;
        }
        self.record_last_inbound(space_id, message_id);
        if ctype == "poll_option" {
            if content.get("selected").and_then(Value::as_bool) == Some(false) {
                return;
            }
            let choice = content
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if choice.is_empty() {
                return;
            }
            let mut event = MessageEvent::text(make_source(Some(message_id)), choice);
            event.message_id = Some(message_id.to_owned());
            event.timestamp = timestamp;
            let sender_channel = self
                .inner
                .inbound
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(sender_channel) = sender_channel {
                let _ = sender_channel.send(event).await;
            }
            return;
        }
        let gated = chat_type == ChatType::Group && self.inner.config.require_mention;
        if gated {
            let gate_text = mention_gate_text(&content);
            if !self
                .inner
                .config
                .mention_patterns
                .iter()
                .any(|pattern| pattern.is_match(&gate_text))
            {
                return;
            }
        }
        let (mut text, message_type, media) = self.normalize_content(&content);
        if gated {
            text = strip_leading_mention(&text, &self.inner.config.mention_patterns);
        }
        self.record_recent_richlink(
            space_id,
            &richlink_url_from_content(&content).unwrap_or_else(|| text.clone()),
        );
        let source = make_source(Some(message_id));
        let mut event = MessageEvent {
            text,
            message_type,
            source,
            message_id: Some(message_id.to_owned()),
            media,
            reply_to_message_id,
            reply_to_text,
            reply_to_is_own_message,
            channel_prompt: None,
            timestamp,
            admission_seq: None,
        };
        if event.text.starts_with('/') {
            event.message_type = MessageType::Command;
        }
        let sender_channel = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sender_channel) = sender_channel {
            let _ = sender_channel.send(event).await;
        }
    }

    async fn sidecar_send(
        &self,
        space_id: &str,
        text: &str,
        richlink: bool,
        mut markdown: bool,
    ) -> SendResult {
        let rich_url = if richlink && self.inner.config.markdown {
            url_only_candidate(text)
        } else {
            None
        };
        if let Some(url) = rich_url {
            match self
                .sidecar_call("/send-richlink", json!({"spaceId": space_id, "url": url}))
                .await
            {
                Ok(response) => {
                    let id = response
                        .get("messageId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.record_sent_message(id.as_deref());
                    self.record_sent_text(space_id, id.as_deref(), text);
                    return SendResult::ok(id);
                }
                Err(_) => {
                    // Fall through to plain text without markdown.
                    markdown = false;
                }
            }
        }
        let send_markdown = markdown && self.inner.config.markdown;
        let payload_text = if send_markdown
            && !Regex::new(r#"https?://[^\s)'"<>]+"#)
                .unwrap()
                .is_match(text)
        {
            text.to_owned()
        } else {
            crate::platform_support::strip_markdown(text, true)
        };
        let payload_text: String = payload_text
            .chars()
            .take(self.inner.config.max_message_length)
            .collect();
        let mut body = json!({"spaceId": space_id, "text": payload_text});
        if send_markdown {
            body["format"] = json!("markdown");
        }
        match self.sidecar_call("/send", body).await {
            Ok(response) => {
                let id = response
                    .get("messageId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.record_sent_message(id.as_deref());
                self.record_sent_text(space_id, id.as_deref(), text);
                SendResult::ok(id)
            }
            Err(error) => {
                let kind = if error.error_class == "target_not_allowed" {
                    SendErrorKind::Forbidden
                } else {
                    SendErrorKind::Transient
                };
                let mut result = SendResult::failed(error.message, kind);
                result.retryable = error.retryable;
                result
            }
        }
    }

    async fn sidecar_send_poll(
        &self,
        space_id: &str,
        title: &str,
        options: &[String],
    ) -> SendResult {
        let opts: Vec<String> = options
            .iter()
            .map(|option| option.trim().to_owned())
            .filter(|option| !option.is_empty())
            .collect();
        if title.trim().is_empty() {
            return SendResult::failed("poll title is required", SendErrorKind::BadFormat);
        }
        if opts.len() < 2 {
            return SendResult::failed("poll needs at least two options", SendErrorKind::BadFormat);
        }
        let body = json!({
            "spaceId": space_id,
            "title": title.trim().chars().take(self.inner.config.max_message_length).collect::<String>(),
            "options": opts,
        });
        match self.sidecar_call("/send-poll", body).await {
            Ok(response) => {
                let id = response
                    .get("messageId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.record_sent_message(id.as_deref());
                self.record_sent_text(space_id, id.as_deref(), title.trim());
                SendResult::ok(id)
            }
            Err(error) => SendResult::failed(error.message, SendErrorKind::Transient),
        }
    }

    async fn sidecar_send_attachment(
        &self,
        space_id: &str,
        path: &str,
        caption: Option<&str>,
        kind: &str,
        name: Option<&str>,
    ) -> SendResult {
        let path_obj = Path::new(path);
        if !path_obj.is_file() {
            return SendResult::failed(
                format!("unsafe or missing attachment path: {path}"),
                SendErrorKind::NotFound,
            );
        }
        if let Some(policy) = &self.inner.media_policy
            && policy
                .validate(path, crate::platform_support::now_seconds())
                .is_none()
        {
            return SendResult::failed(
                "Photon attachment path rejected by the media policy",
                SendErrorKind::Forbidden,
            );
        }
        let mime = "application/octet-stream".to_owned();
        let mut body = json!({"spaceId": space_id, "path": path, "kind": kind});
        if let Some(name) = name.filter(|value| !value.is_empty()) {
            body["name"] = json!(name);
        }
        if !mime.is_empty() {
            body["mimeType"] = json!(mime);
        }
        if let Some(caption) = caption.filter(|value| !value.is_empty()) {
            body["caption"] = json!(caption);
        }
        let label = caption
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("[{}: {}]", kind, name.unwrap_or(path)));
        match self.sidecar_call("/send-attachment", body).await {
            Ok(response) => {
                let id = response
                    .get("messageId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.record_sent_message(id.as_deref());
                self.record_sent_text(space_id, id.as_deref(), &label);
                SendResult::ok(id)
            }
            Err(error) => {
                let kind = if error.error_class == "target_not_allowed" {
                    SendErrorKind::Forbidden
                } else {
                    SendErrorKind::Transient
                };
                let mut result = SendResult::failed(error.message, kind);
                result.retryable = error.retryable;
                result
            }
        }
    }

    async fn sidecar_try(&self, path: &str, body: Value) -> bool {
        self.sidecar_call(path, body).await.is_ok()
    }

    async fn stop_typing(&self, chat_id: &str) {
        self.inner
            .typing_last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(chat_id);
        let _ = self
            .sidecar_try("/typing", json!({"spaceId": chat_id, "state": "stop"}))
            .await;
    }

    pub async fn add_reaction(
        &self,
        chat_id: &str,
        emoji: &str,
        message_id: Option<&str>,
    ) -> std::result::Result<String, String> {
        let target = message_id
            .map(str::to_owned)
            .or_else(|| {
                self.inner
                    .last_inbound
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&normalize_chat_key(chat_id))
                    .cloned()
            })
            .ok_or_else(|| "no message to react to".to_owned())?;
        if !self
            .sidecar_try(
                "/react",
                json!({"spaceId": chat_id, "messageId": target, "emoji": emoji}),
            )
            .await
        {
            return Err("reaction failed".to_owned());
        }
        Ok(target)
    }
}

#[async_trait]
impl Platform for PhotonPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("photon")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: false,
            supports_media: true,
            supports_draft_streaming: false,
            max_message_length: Some(self.inner.config.max_message_length),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if !self.inner.config.configured() {
            return Ok(self.set_fatal(
                "MISSING_CREDENTIALS",
                "PHOTON_PROJECT_ID and PHOTON_PROJECT_SECRET are required",
                false,
            ));
        }
        self.inner.connected.store(true, Ordering::SeqCst);
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let url = format!("{}/inbound", inner.config.sidecar_base());
            let mut backoff_ms = 250u64;
            loop {
                if shutdown.is_cancelled() {
                    break;
                }
                let request = inner
                    .client
                    .get(&url)
                    .header("X-Hermes-Sidecar-Token", &inner.config.sidecar_token);
                match request.send().await {
                    Ok(response) if response.status().is_success() => {
                        backoff_ms = 250;
                        let mut stream = response.bytes_stream();
                        let mut pending = String::new();
                        while let Some(chunk) = tokio::select! {
                            () = shutdown.cancelled() => None,
                            chunk = stream.next() => chunk,
                        } {
                            let Ok(chunk) = chunk else { break };
                            pending.push_str(&String::from_utf8_lossy(&chunk));
                            while let Some(index) = pending.find('\n') {
                                let line: String = pending[..index].to_owned();
                                pending = pending[index + 1..].to_owned();
                                let platform = PhotonPlatform {
                                    inner: inner.clone(),
                                };
                                platform.handle_inbound_line(&line).await;
                            }
                        }
                        if !pending.trim().is_empty() {
                            let platform = PhotonPlatform {
                                inner: inner.clone(),
                            };
                            platform.handle_inbound_line(&pending).await;
                        }
                    }
                    Ok(_) | Err(_) => {
                        let sleep = Duration::from_millis(backoff_ms);
                        tokio::select! {
                            () = shutdown.cancelled() => break,
                            () = tokio::time::sleep(sleep) => {}
                        }
                        backoff_ms = (backoff_ms * 2).min(30_000);
                    }
                }
            }
            inner.connected.store(false, Ordering::SeqCst);
        });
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
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        self.sidecar_send(chat_id, content, true, true).await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        let kind = if media.kind == MessageType::Voice {
            "voice"
        } else {
            "attachment"
        };
        self.sidecar_send_attachment(
            chat_id,
            &media.location,
            caption,
            kind,
            media.file_name.as_deref(),
        )
        .await
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        multi_select: bool,
        _clarify_id: &str,
        _session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let valid: Vec<String> = choices
            .iter()
            .map(|choice| choice.trim().to_owned())
            .filter(|choice| !choice.is_empty())
            .collect();
        if !multi_select && (2..=12).contains(&valid.len()) {
            let result = self.sidecar_send_poll(chat_id, question, &valid).await;
            if result.success {
                return result;
            }
        }
        let text = format_clarify_prompt(question, choices, multi_select);
        self.send(chat_id, &text, None, metadata).await
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        if self
            .sidecar_try(
                "/react",
                json!({"spaceId": chat_id, "messageId": message_id, "emoji": emoji}),
            )
            .await
        {
            SendResult::ok(Some(message_id.to_owned()))
        } else {
            SendResult::failed("Photon react failed", SendErrorKind::Transient)
        }
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, _emoji: &str) -> SendResult {
        if self
            .sidecar_try(
                "/unreact",
                json!({"spaceId": chat_id, "messageId": message_id}),
            )
            .await
        {
            SendResult::ok(Some(message_id.to_owned()))
        } else {
            SendResult::failed("Photon unreact failed", SendErrorKind::Transient)
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let now = Instant::now();
        {
            let mut last = self
                .inner
                .typing_last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.get(chat_id).is_some_and(|seen| {
                now.duration_since(*seen) < Duration::from_secs(TYPING_COOLDOWN_SECONDS)
            }) {
                return Ok(());
            }
            last.insert(chat_id.to_owned(), now);
        }
        self.sidecar_try("/typing", json!({"spaceId": chat_id, "state": "start"}))
            .await;
        Ok(())
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": chat_id, "type": "dm", "id": chat_id})
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        if !self.inner.config.reactions {
            return;
        }
        if let Some(message_id) = &event.message_id {
            let _ = self
                .sidecar_try(
                    "/react",
                    json!({"spaceId": event.source.chat_id, "messageId": message_id, "emoji": "👀"}),
                )
                .await;
        }
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        if !self.inner.config.reactions {
            return;
        }
        if let Some(message_id) = &event.message_id {
            self.stop_typing(&event.source.chat_id).await;
            let _ = self
                .sidecar_try(
                    "/unreact",
                    json!({"spaceId": event.source.chat_id, "messageId": message_id}),
                )
                .await;
            let emoji = if success { "👍" } else { "👎" };
            let _ = self
                .sidecar_try(
                    "/react",
                    json!({"spaceId": event.source.chat_id, "messageId": message_id, "emoji": emoji}),
                )
                .await;
        }
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "photon",
        "iMessage via Photon",
        PlatformSource::Builtin,
        &["PHOTON_PROJECT_ID", "PHOTON_PROJECT_SECRET"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = PhotonConfig::from_extra(&config.extra, &env);
            if !parsed.configured() {
                eprintln!("[photon] project_id and project_secret are required");
                return None;
            }
            match PhotonPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[photon] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
