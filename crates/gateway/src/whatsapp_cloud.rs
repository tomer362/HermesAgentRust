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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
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

/// Parse `Retry-After` (seconds) or Meta's `x-business-use-case-usage` JSON header.
/// The business-use-case header maps business ids to usage entries carrying
/// `estimated_time_to_regain_access` in minutes; the largest positive estimate becomes the retry
/// hint in seconds.
pub fn parse_retry_after_headers(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    if let Some(seconds) = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        return Some(seconds);
    }
    let raw = headers
        .get("x-business-use-case-usage")
        .and_then(|value| value.to_str().ok())?;
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let mut max_minutes = 0.0_f64;
    for entries in parsed.as_object()?.values() {
        let list: &[Value] = match entries.as_array() {
            Some(list) => list.as_slice(),
            None => std::slice::from_ref(entries),
        };
        for entry in list {
            if let Some(minutes) = entry
                .get("estimated_time_to_regain_access")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0)
            {
                max_minutes = max_minutes.max(minutes);
            }
        }
    }
    (max_minutes > 0.0).then_some(max_minutes * 60.0)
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

#[derive(Debug, Clone)]
struct InteractivePromptState {
    chat_id: String,
    request_id: Option<String>,
}

#[derive(Default)]
struct InteractiveStates {
    order: VecDeque<String>,
    map: HashMap<String, InteractivePromptState>,
}

impl InteractiveStates {
    fn insert(&mut self, key: &str, state: InteractivePromptState) {
        if !self.map.contains_key(key) {
            self.order.push_back(key.to_owned());
        }
        self.map.insert(key.to_owned(), state);
        while self.order.len() > WAMID_DEDUP_CACHE_SIZE.min(1000) {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    fn get(&self, key: &str) -> Option<&InteractivePromptState> {
        self.map.get(key)
    }

    fn remove(&mut self, key: &str) -> Option<InteractivePromptState> {
        self.order.retain(|item| item != key);
        self.map.remove(key)
    }

    fn remove_by_request(&mut self, request_id: &str) -> Option<InteractivePromptState> {
        let key = self
            .map
            .iter()
            .find(|(_, state)| state.request_id.as_deref() == Some(request_id))
            .map(|(key, _)| key.clone())?;
        self.remove(&key)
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
    approval_registry: Mutex<Option<std::sync::Arc<crate::approval::ApprovalRegistry>>>,
    clarify_registry: Mutex<Option<std::sync::Arc<crate::clarify::ClarifyRegistry>>>,
    clarify_states: Mutex<InteractiveStates>,
    approval_states: Mutex<InteractiveStates>,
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
                approval_registry: Mutex::default(),
                clarify_registry: Mutex::default(),
                clarify_states: Mutex::default(),
                approval_states: Mutex::default(),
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
        let retry_after = parse_retry_after_headers(headers);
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

    fn truncate_button_label(text: &str, limit: usize) -> String {
        let trimmed = text.trim();
        let length = trimmed.chars().count();
        if length <= limit {
            return trimmed.to_owned();
        }
        let keep = limit.saturating_sub(1).max(1);
        let mut cut: String = trimmed.chars().take(keep).collect();
        cut.push('…');
        cut
    }

    fn truncate_body(text: &str, limit: usize) -> String {
        let length = text.chars().count();
        if length <= limit {
            return text.to_owned();
        }
        let keep = limit.saturating_sub(3);
        let mut cut: String = text.chars().take(keep).collect();
        cut.push_str("...");
        cut
    }

    fn reply_button(id: &str, title: &str) -> Value {
        json!({
            "type": "reply",
            "reply": {"id": id, "title": title},
        })
    }

    fn button_interactive(body_text: &str, buttons: &[(String, String)]) -> Value {
        let action_buttons: Vec<Value> = buttons
            .iter()
            .map(|(id, title)| Self::reply_button(id, &Self::truncate_button_label(title, 20)))
            .collect();
        json!({
            "type": "button",
            "body": {"text": Self::truncate_body(body_text, 1024)},
            "action": {"buttons": action_buttons},
        })
    }

    fn tap_authorized(sender: &str) -> bool {
        let env = |name: &str| hermes_config::credentials::get(name);
        for name in [
            "WHATSAPP_CLOUD_ALLOW_ALL_USERS",
            "WHATSAPP_ALLOW_ALL_USERS",
            "GATEWAY_ALLOW_ALL_USERS",
        ] {
            if env(name).is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            }) {
                return true;
            }
        }
        let mut allowed = HashSet::new();
        for name in [
            "WHATSAPP_CLOUD_ALLOWED_USERS",
            "WHATSAPP_CLOUD_ALLOW_FROM",
            "WHATSAPP_ALLOWED_USERS",
            "WHATSAPP_ALLOW_FROM",
            "GATEWAY_ALLOWED_USERS",
        ] {
            if let Some(raw) = env(name) {
                for entry in crate::authz::allow_set(&raw) {
                    allowed.insert(entry);
                }
            }
        }
        if allowed.is_empty() {
            return true;
        }
        allowed.iter().any(|entry| entry == "*" || entry == sender)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_interactive_prompt(
        &self,
        chat_id: &str,
        interactive: Value,
        metadata: Option<&Value>,
        approval: bool,
        state_key: &str,
        _session_key: &str,
        request_id: Option<&str>,
    ) -> SendResult {
        let reply_to = metadata
            .and_then(|metadata| metadata.get("reply_to_message_id"))
            .and_then(Value::as_str);
        let payload = Self::outbound_payload(chat_id, "interactive", interactive, reply_to);
        match self.post_messages(&payload).await {
            Ok(ids) => {
                let state = InteractivePromptState {
                    chat_id: chat_id.to_owned(),
                    request_id: request_id.map(str::to_owned),
                };
                if approval {
                    self.inner
                        .approval_states
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(state_key, state);
                } else {
                    self.inner
                        .clarify_states
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(state_key, state);
                }
                SendResult::ok(
                    ids.first()
                        .and_then(|message| message.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                )
            }
            Err(error) => self.failure(error),
        }
    }

    /// Send an Approve/Deny interactive button prompt bound to a live approval request.
    pub async fn send_approval_card(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        let approval_id = card.request_id.replace(':', "_");
        let mut body = format!("⚠️ Approval required\n\n{}", card.command);
        if let Some(description) = card
            .description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            body.push_str("\n\n");
            body.push_str(description);
        }
        let mut buttons = Vec::new();
        if card.allow_once || card.allow_session || card.allow_permanent {
            buttons.push((format!("appr:{approval_id}:approve"), "Approve".to_owned()));
        }
        buttons.push((format!("appr:{approval_id}:deny"), "Deny".to_owned()));
        // Keep the wire state key matching the button id even when the request id was sanitized.
        let interactive = Self::button_interactive(&body, &buttons);
        self.send_interactive_prompt(
            chat_id,
            interactive,
            metadata,
            true,
            &approval_id,
            &card.session_key,
            Some(&card.request_id),
        )
        .await
    }

    /// Dispatch an inbound interactive button/list tap (`cl:`/`appr:` ids). Returns `true` when the
    /// tap was claimed (resolved, refused, or stale/expired); `false` falls back to text dispatch.
    pub async fn dispatch_interactive_tap(&self, raw_message: &Value) -> bool {
        let Some(inner) = interactive_inner(raw_message) else {
            return false;
        };
        let button_id = inner
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let sender = string_field(raw_message, "from").unwrap_or("");
        if button_id.is_empty() || sender.is_empty() {
            return false;
        }
        if !(button_id.starts_with("cl:") || button_id.starts_with("appr:")) {
            return false;
        }
        if !Self::tap_authorized(sender) {
            let _ = self
                .send(
                    sender,
                    "You are not authorized to answer this prompt.",
                    None,
                    None,
                )
                .await;
            return true;
        }
        let parts: Vec<&str> = button_id.splitn(3, ':').collect();
        if parts.len() != 3 || parts[1].is_empty() || parts[2].is_empty() {
            return false;
        }
        match parts[0] {
            "cl" => self.dispatch_clarify_tap(sender, parts[1], parts[2]).await,
            "appr" => self.dispatch_approval_tap(sender, parts[1], parts[2]).await,
            _ => false,
        }
    }

    async fn dispatch_clarify_tap(&self, sender: &str, clarify_id: &str, choice: &str) -> bool {
        let state = self
            .inner
            .clarify_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(clarify_id)
            .cloned();
        let Some(state) = state else {
            return false;
        };
        let registry = self
            .inner
            .clarify_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(registry) = registry else {
            return false;
        };
        if choice == "other" {
            match registry.mark_awaiting_text_from_actor(clarify_id, sender, &[], true) {
                Ok(true) => {
                    let _ = self
                        .send(
                            &state.chat_id,
                            "Reply with your answer as the next message.",
                            None,
                            None,
                        )
                        .await;
                    // Keep the state mapping so the next typed message resolves the clarify.
                    return true;
                }
                Ok(false) => return true,
                Err(refusal) => {
                    let _ = self.send(&state.chat_id, &refusal.text(), None, None).await;
                    return true;
                }
            }
        }
        let Some(pending) = registry.get_pending(clarify_id) else {
            self.inner
                .clarify_states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(clarify_id);
            return true;
        };
        let choices = pending.choices.clone().unwrap_or_default();
        let Ok(index) = choice.parse::<usize>() else {
            return true;
        };
        let Some(selected) = choices
            .get(index)
            .map(|value| crate::clarify::strip_recommended(value).trim().to_owned())
        else {
            let _ = self
                .send(&state.chat_id, "Invalid selection.", None, None)
                .await;
            return true;
        };
        match registry.resolve_from_actor(clarify_id, &selected, sender, &[], true) {
            Err(refusal) => {
                let _ = self.send(&state.chat_id, &refusal.text(), None, None).await;
            }
            Ok(resolved) => {
                self.inner
                    .clarify_states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(clarify_id);
                if !resolved {
                    let _ = self
                        .send(&state.chat_id, "This question has expired.", None, None)
                        .await;
                }
            }
        }
        true
    }

    async fn dispatch_approval_tap(&self, sender: &str, approval_id: &str, choice: &str) -> bool {
        let state = self
            .inner
            .approval_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(approval_id)
            .cloned();
        let Some(state) = state else {
            return false;
        };
        let mapped = match choice {
            "approve" => "once",
            "deny" => "deny",
            _ => return true,
        };
        let Some((_, prompt_choice)) = crate::approval::prompt_choice(mapped) else {
            return true;
        };
        let registry = self
            .inner
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(registry) = registry else {
            return false;
        };
        let Some(request_id) = state.request_id.as_deref() else {
            return false;
        };
        match registry.resolve_request_for_actor(request_id, prompt_choice, sender, &[], true) {
            Err(refusal) => {
                let _ = self.send(&state.chat_id, &refusal.text(), None, None).await;
                true
            }
            Ok(None) => {
                self.inner
                    .approval_states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(approval_id);
                let _ = self
                    .send(
                        &state.chat_id,
                        "This approval prompt has expired.",
                        None,
                        None,
                    )
                    .await;
                true
            }
            Ok(Some(_)) => {
                self.inner
                    .approval_states
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(approval_id);
                let confirmation = if choice == "deny" {
                    "Denied."
                } else {
                    "Approved."
                };
                let _ = self.send(&state.chat_id, confirmation, None, None).await;
                true
            }
        }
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

fn payload_messages(payload: &Value) -> Vec<&Value> {
    let mut messages = Vec::new();
    for entry in payload
        .get("entry")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for change in entry
            .get("changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if change.get("field").and_then(Value::as_str) != Some("messages") {
                continue;
            }
            for raw in change
                .get("value")
                .and_then(|value| value.get("messages"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                messages.push(raw);
            }
        }
    }
    messages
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
    let platform = WhatsAppCloudPlatform {
        inner: Arc::clone(&state.inner),
        listener: Mutex::default(),
        bound_addr: Mutex::default(),
        stop: Mutex::default(),
    };
    let mut claimed_taps: HashSet<String> = HashSet::new();
    for raw in payload_messages(&payload) {
        if raw.get("type").and_then(Value::as_str) == Some("interactive")
            && let Some(wamid) = string_field(raw, "id")
            && platform.dispatch_interactive_tap(raw).await
        {
            claimed_taps.insert(wamid.to_owned());
        }
    }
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
        if claimed_taps.contains(&wamid) {
            continue;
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

    fn attach_approval_registry(
        &self,
        registry: std::sync::Arc<crate::approval::ApprovalRegistry>,
    ) {
        *self
            .inner
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn attach_clarify_registry(&self, registry: std::sync::Arc<crate::clarify::ClarifyRegistry>) {
        *self
            .inner
            .clarify_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn renders_approval_buttons(&self) -> bool {
        true
    }

    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_approval_card(chat_id, card, metadata).await
    }

    async fn retire_approval_card(&self, request_id: &str, notice: &str) {
        let removed = self
            .inner
            .approval_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_by_request(request_id);
        if let Some(state) = removed
            && !notice.trim().is_empty()
        {
            let _ = self.send(&state.chat_id, notice, None, None).await;
        }
    }

    fn renders_clarify_buttons(&self) -> bool {
        true
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        multi_select: bool,
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let choices_list: Vec<String> = choices
            .iter()
            .map(|choice| choice.trim().to_owned())
            .filter(|choice| !choice.is_empty())
            .take(10)
            .collect();
        if multi_select || choices_list.is_empty() {
            let text = crate::platform::format_clarify_prompt(question, choices, multi_select);
            return self.send(chat_id, &text, None, metadata).await;
        }
        let question = question.trim();
        let body = format!(
            "❓ {question}\n\n{}",
            choices_list
                .iter()
                .enumerate()
                .map(|(index, choice)| format!("{}. {choice}", index + 1))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let interactive = if choices_list.len() <= 3 {
            let buttons: Vec<(String, String)> = choices_list
                .iter()
                .enumerate()
                .map(|(index, _)| (format!("cl:{clarify_id}:{index}"), (index + 1).to_string()))
                .collect();
            Self::button_interactive(&body, &buttons)
        } else {
            let mut rows: Vec<Value> = choices_list
                .iter()
                .enumerate()
                .map(|(index, choice)| {
                    json!({
                        "id": format!("cl:{clarify_id}:{index}"),
                        "title": Self::truncate_button_label(&(index + 1).to_string(), 24),
                        "description": Self::truncate_button_label(choice, 72),
                    })
                })
                .collect();
            rows.push(json!({
                "id": format!("cl:{clarify_id}:other"),
                "title": Self::truncate_button_label("Other", 24),
                "description": Self::truncate_button_label("Type your own answer", 72),
            }));
            json!({
                "type": "list",
                "body": {"text": Self::truncate_body(&body, 1024)},
                "action": {
                    "button": "Choose",
                    "sections": [{"title": "Options", "rows": rows}],
                },
            })
        };
        self.send_interactive_prompt(
            chat_id,
            interactive,
            metadata,
            false,
            clarify_id,
            session_key,
            None,
        )
        .await
    }

    async fn retire_clarify_card(&self, clarify_id: &str, notice: &str) {
        let removed = self
            .inner
            .clarify_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(clarify_id);
        if let Some(state) = removed
            && !notice.trim().is_empty()
        {
            let _ = self.send(&state.chat_id, notice, None, None).await;
        }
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
                Err(error) => {
                    let mut failed = self.failure(error);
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

    async fn send_media_in(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, reply_to, metadata)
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
