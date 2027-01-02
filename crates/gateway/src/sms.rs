//! SMS (Twilio) platform adapter, ported from upstream `plugins/platforms/sms/adapter.py`.
//!
//! Outbound sends form-encoded messages through the injectable Twilio REST endpoint with HTTP
//! Basic auth, markdown stripping and 1600-character chunking (a failure after a delivered chunk
//! never resends the whole message). Inbound is the authenticated `/webhooks/twilio` form POST:
//! `X-Twilio-Signature` HMAC-SHA1 validation (including the default-port URL variant), body cap,
//! echo prevention and MessageSid replay deduplication, answered with empty TwiML. Signed message
//! status callbacks are recorded without dispatching a turn; optional proxy, shared-listener
//! router and a standalone outbound sender round out the adapter.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::chunking::chunk_markdown_message_with;
use crate::codec::{base64_encode, constant_time_eq, hmac_sha1, parse_form, percent_encode_form};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource, StandaloneSendRequest, StandaloneSender};

pub const MAX_SMS_LENGTH: usize = 1600;
pub const DEFAULT_WEBHOOK_PORT: u16 = 8080;
pub const DEFAULT_WEBHOOK_HOST: &str = "127.0.0.1";
pub const TWILIO_API_BASE: &str = "https://api.twilio.com/2010-04-01/Accounts";
pub const WEBHOOK_MAX_BODY_BYTES: usize = 65_536;
pub const MESSAGE_SID_TTL_SECONDS: u64 = 86_400;
const EMPTY_TWIML: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Response></Response>"#;
const SEEN_SID_LIMIT: usize = 5000;

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("SMS_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("SMS_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone)]
pub struct TwilioConfig {
    pub account_sid: String,
    pub auth_token: String,
    pub from_number: String,
    pub webhook_host: String,
    pub webhook_port: u16,
    pub webhook_url: String,
    pub insecure_no_signature: bool,
    pub api_base: String,
    /// Optional proxy URL (`platforms.sms.proxy_url` / `SMS_PROXY`).
    pub proxy_url: Option<String>,
    /// Optional Twilio status-callback URL sent as `StatusCallback` on outbound messages.
    pub status_callback_url: String,
    /// Shared-listener mode (multiplexed secondary): `connect` does not bind a port; the
    /// adapter's router is merged into the shared ingress (`webhook_router`).
    pub shared_listener: bool,
}

impl Default for TwilioConfig {
    fn default() -> Self {
        Self {
            account_sid: String::new(),
            auth_token: String::new(),
            from_number: String::new(),
            webhook_host: DEFAULT_WEBHOOK_HOST.to_owned(),
            webhook_port: DEFAULT_WEBHOOK_PORT,
            webhook_url: String::new(),
            insecure_no_signature: false,
            api_base: TWILIO_API_BASE.to_owned(),
            proxy_url: None,
            status_callback_url: String::new(),
            shared_listener: false,
        }
    }
}

fn extra_text(
    extra: &std::collections::BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(value) = extra.get(key) {
        match value {
            Value::String(text) if !text.trim().is_empty() => return Some(text.trim().to_owned()),
            Value::Number(number) => return Some(number.to_string()),
            Value::Bool(flag) => return Some(flag.to_string()),
            _ => {}
        }
    }
    env(env_name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn truthy(raw: Option<String>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

impl TwilioConfig {
    pub fn from_extra(
        extra: &std::collections::BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        Self {
            account_sid: extra_text(extra, "account_sid", "TWILIO_ACCOUNT_SID", env)
                .unwrap_or_default(),
            auth_token: extra_text(extra, "auth_token", "TWILIO_AUTH_TOKEN", env)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            from_number: extra_text(extra, "from_number", "TWILIO_PHONE_NUMBER", env)
                .or_else(|| extra_text(extra, "phone_number", "TWILIO_PHONE_NUMBER", env))
                .unwrap_or_default(),
            webhook_host: extra_text(extra, "webhook_host", "SMS_WEBHOOK_HOST", env)
                .unwrap_or_else(|| defaults.webhook_host.clone()),
            webhook_port: extra_text(extra, "webhook_port", "SMS_WEBHOOK_PORT", env)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(defaults.webhook_port),
            webhook_url: extra_text(extra, "webhook_url", "SMS_WEBHOOK_URL", env)
                .unwrap_or_default(),
            insecure_no_signature: extra.get("insecure_no_signature").is_some_and(|value| {
                match value {
                    Value::Bool(flag) => *flag,
                    Value::String(text) => truthy(Some(text.clone())),
                    _ => false,
                }
            }) || truthy(env("SMS_INSECURE_NO_SIGNATURE")),
            api_base: extra_text(extra, "api_base", "TWILIO_API_BASE", env)
                .or_else(|| extra_text(extra, "base_url", "TWILIO_API_BASE", env))
                .unwrap_or_else(|| defaults.api_base.clone()),
            proxy_url: extra_text(extra, "proxy_url", "SMS_PROXY", env),
            status_callback_url: extra_text(
                extra,
                "status_callback_url",
                "SMS_STATUS_CALLBACK_URL",
                env,
            )
            .unwrap_or_default(),
            shared_listener: extra
                .get("shared_listener")
                .map(|value| match value {
                    Value::Bool(flag) => *flag,
                    Value::String(text) => truthy(Some(text.clone())),
                    _ => false,
                })
                .unwrap_or(false)
                || truthy(env("SMS_SHARED_LISTENER")),
        }
    }

    /// Resolve the adapter config with the target profile's own dotenv scope when the platform
    /// block carries `profile_root`, so a secondary profile never borrows the launch profile's
    /// Twilio credentials (upstream `get_scoped_secret`).
    pub fn from_platform_config(config: &PlatformConfig) -> Self {
        let profile = config
            .extra
            .get("profile_root")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from);
        let profile_env = profile
            .as_deref()
            .map(hermes_config::credentials::ProfileEnv::load);
        let env = |name: &str| match &profile_env {
            Some(scope) => scope.resolve(name, |key| std::env::var(key).ok()),
            None => hermes_config::credentials::get(name),
        };
        Self::from_extra(&config.extra, &env)
    }

    pub fn new(
        account_sid: impl Into<String>,
        auth_token: impl Into<String>,
        from_number: impl Into<String>,
    ) -> Self {
        Self {
            account_sid: account_sid.into(),
            auth_token: auth_token.into(),
            from_number: from_number.into(),
            ..Self::default()
        }
    }

    pub fn messages_url(&self) -> String {
        format!(
            "{}/{}/Messages.json",
            self.api_base.trim_end_matches('/'),
            self.account_sid
        )
    }

    pub fn basic_auth(&self) -> String {
        format!(
            "Basic {}",
            base64_encode(format!("{}:{}", self.account_sid, self.auth_token).as_bytes())
        )
    }

    /// Outbound `Messages.json` form body (From/To/Body plus optional StatusCallback).
    pub fn message_form(&self, to: &str, body: &str) -> String {
        let mut form = format!(
            "From={}&To={}&Body={}",
            percent_encode_form(&self.from_number),
            percent_encode_form(to),
            percent_encode_form(body)
        );
        if !self.status_callback_url.trim().is_empty() {
            form.push_str("&StatusCallback=");
            form.push_str(&percent_encode_form(self.status_callback_url.trim()));
        }
        form
    }
}

/// Latest Twilio message-status callback recorded for an outbound/inbound `MessageSid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmsStatusCallback {
    pub message_sid: String,
    pub status: String,
    pub error_code: Option<String>,
    pub to: Option<String>,
    pub from: Option<String>,
    pub account_sid: Option<String>,
}

/// Strip markdown — SMS renders it as literal characters.
pub fn strip_markdown(content: &str) -> String {
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static ITALIC: OnceLock<Regex> = OnceLock::new();
    static DUNDER: OnceLock<Regex> = OnceLock::new();
    static UNDER: OnceLock<Regex> = OnceLock::new();
    static FENCE: OnceLock<Regex> = OnceLock::new();
    static CODE: OnceLock<Regex> = OnceLock::new();
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    static NEWLINES: OnceLock<Regex> = OnceLock::new();
    let bold = BOLD.get_or_init(|| Regex::new(r"(?s)\*\*(.+?)\*\*").unwrap());
    let italic = ITALIC.get_or_init(|| Regex::new(r"(?s)\*(.+?)\*").unwrap());
    let dunder = DUNDER.get_or_init(|| Regex::new(r"(?s)__(.+?)__").unwrap());
    let under = UNDER.get_or_init(|| Regex::new(r"(?s)_(.+?)_").unwrap());
    let fence = FENCE.get_or_init(|| Regex::new(r"```[a-z]*\n?").unwrap());
    let code = CODE.get_or_init(|| Regex::new(r"`(.+?)`").unwrap());
    let heading = HEADING.get_or_init(|| Regex::new(r"(?m)^#{1,6}\s+").unwrap());
    let link = LINK.get_or_init(|| Regex::new(r"\[([^\]]+)\]\([^\)]+\)").unwrap());
    let newlines = NEWLINES.get_or_init(|| Regex::new(r"\n{3,}").unwrap());
    let mut text = content.to_owned();
    text = bold.replace_all(&text, "$1").into_owned();
    text = italic.replace_all(&text, "$1").into_owned();
    text = dunder.replace_all(&text, "$1").into_owned();
    text = under.replace_all(&text, "$1").into_owned();
    text = fence.replace_all(&text, "").into_owned();
    text = code.replace_all(&text, "$1").into_owned();
    text = heading.replace_all(&text, "").into_owned();
    text = link.replace_all(&text, "$1").into_owned();
    text = newlines.replace_all(&text, "\n\n").into_owned();
    text.trim().to_owned()
}

/// Twilio `X-Twilio-Signature`: base64 HMAC-SHA1 of `url + sorted(key + value)`.
pub fn validate_twilio_signature(
    auth_token: &str,
    url: &str,
    params: &HashMap<String, String>,
    signature: &str,
) -> bool {
    if auth_token.is_empty() || signature.is_empty() {
        return false;
    }
    if check_twilio_signature(auth_token, url, params, signature) {
        return true;
    }
    port_variant_url(url)
        .is_some_and(|variant| check_twilio_signature(auth_token, &variant, params, signature))
}

fn check_twilio_signature(
    auth_token: &str,
    url: &str,
    params: &HashMap<String, String>,
    signature: &str,
) -> bool {
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    let mut data = url.to_owned();
    for key in keys {
        data.push_str(key);
        data.push_str(&params[key]);
    }
    let expected = base64_encode(&hmac_sha1(auth_token.as_bytes(), data.as_bytes()));
    constant_time_eq(signature.as_bytes(), expected.as_bytes())
}

fn port_variant_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let default_port = match parsed.scheme() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let host = parsed.host_str()?;
    let netloc = match parsed.port() {
        Some(port) if port == default_port => host.to_owned(),
        None => format!("{host}:{default_port}"),
        Some(_) => return None,
    };
    let mut variant = format!("{}://{netloc}{}", parsed.scheme(), parsed.path());
    if let Some(query) = parsed.query() {
        variant.push('?');
        variant.push_str(query);
    }
    Some(variant)
}

struct SeenSids {
    order: VecDeque<(String, Instant)>,
    set: HashSet<String>,
}

impl SeenSids {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn is_duplicate(&mut self, sid: &str, now: Instant) -> bool {
        if sid.is_empty() {
            return false;
        }
        let ttl = Duration::from_secs(MESSAGE_SID_TTL_SECONDS);
        while let Some((oldest, at)) = self.order.front() {
            if now.duration_since(*at) > ttl || self.order.len() > SEEN_SID_LIMIT {
                let sid = oldest.clone();
                self.order.pop_front();
                self.set.remove(&sid);
            } else {
                break;
            }
        }
        if self.set.contains(sid) {
            return true;
        }
        self.set.insert(sid.to_owned());
        self.order.push_back((sid.to_owned(), now));
        false
    }
}

struct Inner {
    config: TwilioConfig,
    client: reqwest::Client,
    seen_sids: Mutex<SeenSids>,
    status_callbacks: Mutex<VecDeque<SmsStatusCallback>>,
    connected: Mutex<bool>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
}

pub struct SmsPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<CancellationToken>>,
}

#[derive(Clone)]
struct SmsAppState {
    inner: Arc<Inner>,
    inbound: InboundSender,
}

fn twiml_response(status: StatusCode) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/xml")],
        EMPTY_TWIML,
    )
        .into_response()
}

async fn health_handler() -> &'static str {
    "ok"
}

async fn webhook_handler(
    State(state): State<SmsAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_webhook(state.inner, state.inbound, headers, body).await
}

async fn handle_webhook(
    inner: Arc<Inner>,
    inbound: InboundSender,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > WEBHOOK_MAX_BODY_BYTES
        || headers
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            .is_some_and(|length| length > WEBHOOK_MAX_BODY_BYTES)
    {
        return twiml_response(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let Ok(raw) = std::str::from_utf8(&body) else {
        return twiml_response(StatusCode::BAD_REQUEST);
    };
    let pairs = parse_form(raw);
    let mut form: HashMap<String, String> = HashMap::new();
    for (key, value) in pairs {
        form.entry(key).or_insert(value);
    }
    if !inner.config.webhook_url.is_empty() {
        let signature = headers
            .get("X-Twilio-Signature")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if signature.is_empty() {
            eprintln!("[sms] Rejected: missing X-Twilio-Signature header");
            return twiml_response(StatusCode::FORBIDDEN);
        }
        if !validate_twilio_signature(
            &inner.config.auth_token,
            &inner.config.webhook_url,
            &form,
            signature,
        ) {
            eprintln!("[sms] Rejected: invalid Twilio signature");
            return twiml_response(StatusCode::FORBIDDEN);
        }
    }
    let get = |key: &str| {
        form.get(key)
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    };
    let text = get("Body");
    let status = form
        .get("MessageStatus")
        .or_else(|| form.get("SmsStatus"))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    // Twilio message-status callbacks carry no Body; record them against the MessageSid
    // without dispatching an inbound turn (signature validation already ran above).
    if text.is_empty()
        && let Some(status) = status
    {
        let account_sid = get("AccountSid");
        if !inner.config.account_sid.is_empty()
            && !account_sid.is_empty()
            && account_sid != inner.config.account_sid
        {
            eprintln!("[sms] ignoring status callback for another AccountSid");
            return twiml_response(StatusCode::OK);
        }
        let message_sid = {
            let primary = get("MessageSid");
            if primary.is_empty() {
                get("SmsSid")
            } else {
                primary
            }
        };
        if !message_sid.is_empty() {
            let error_raw = get("ErrorCode");
            let to = get("To");
            let from = get("From");
            let callback = SmsStatusCallback {
                message_sid: message_sid.clone(),
                status,
                error_code: (!error_raw.is_empty()).then_some(error_raw),
                to: (!to.is_empty()).then_some(to),
                from: (!from.is_empty()).then_some(from),
                account_sid: (!account_sid.is_empty()).then_some(account_sid),
            };
            let mut callbacks = inner
                .status_callbacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            callbacks.retain(|entry| entry.message_sid != message_sid);
            callbacks.push_back(callback);
            while callbacks.len() > 512 {
                callbacks.pop_front();
            }
        }
        return twiml_response(StatusCode::OK);
    }
    let from_number = get("From");
    let message_sid = get("MessageSid");
    if from_number.is_empty() || text.is_empty() {
        return twiml_response(StatusCode::OK);
    }
    if from_number == inner.config.from_number {
        return twiml_response(StatusCode::OK);
    }
    {
        let mut seen = inner
            .seen_sids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.is_duplicate(&message_sid, Instant::now()) {
            eprintln!("[sms] ignoring repeat MessageSid {message_sid}");
            return twiml_response(StatusCode::OK);
        }
    }
    let mut source = SessionSource::new(PlatformId::new("sms"), from_number.clone());
    source.chat_name = Some(from_number.clone());
    source.chat_type = ChatType::Dm;
    source.user_id = Some(from_number.clone());
    source.user_name = Some(from_number);
    source.message_id = Some(message_sid.clone());
    let mut event = MessageEvent::text(source, text);
    event.message_id = Some(message_sid);
    let _ = inbound.send(event).await;
    twiml_response(StatusCode::OK)
}

impl SmsPlatform {
    pub fn new(config: TwilioConfig) -> Result<Self> {
        let client = build_sms_client(&config)?;
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                client,
                seen_sids: Mutex::new(SeenSids::new()),
                status_callbacks: Mutex::default(),
                connected: Mutex::new(false),
                fatal_error: Mutex::default(),
            }),
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    /// Pre-bind the webhook listener (shared-listener embedders and deterministic tests).
    #[must_use]
    pub fn with_listener(self, listener: TcpListener) -> Self {
        *self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
        self
    }

    /// Router serving the Twilio webhook endpoints for a shared ingress listener
    /// (`/webhooks/twilio` and `/p/{profile}/webhooks/twilio`). Shared-listener mode
    /// (`shared_listener = true`) merges this router into the host listener instead of binding.
    pub fn webhook_router(&self, inbound: InboundSender) -> Router {
        let state = SmsAppState {
            inner: Arc::clone(&self.inner),
            inbound,
        };
        Router::new()
            .route("/webhooks/twilio", post(webhook_handler))
            .route("/p/{profile}/webhooks/twilio", post(webhook_handler))
            .route("/health", get(health_handler))
            .with_state(state)
            .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY_BYTES + 1))
    }

    /// Latest recorded Twilio message-status callback for `message_sid`.
    pub fn status_callback(&self, message_sid: &str) -> Option<SmsStatusCallback> {
        self.inner
            .status_callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|entry| entry.message_sid == message_sid)
            .cloned()
    }

    pub fn config(&self) -> &TwilioConfig {
        &self.inner.config
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_fatal(&self, code: &str, detail: &str, retryable: bool) -> bool {
        eprintln!("[sms] {detail}");
        *self
            .inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((code.to_owned(), detail.to_owned(), retryable));
        false
    }
}

fn build_sms_client(config: &TwilioConfig) -> Result<reqwest::Client> {
    crate::proxy::client_builder("SMS_PROXY", config.proxy_url.as_deref())
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build the SMS HTTP client")
}

async fn post_chunk_with(
    client: &reqwest::Client,
    config: &TwilioConfig,
    to: &str,
    chunk: &str,
) -> SendResult {
    let url = config.messages_url();
    let form = config.message_form(to, chunk);
    let response = client
        .post(&url)
        .header(header::AUTHORIZATION, config.basic_auth())
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(30))
        .body(form)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return SendResult::failed(
                format!("Twilio send error: {error}"),
                SendErrorKind::Transient,
            );
        }
    };
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok());
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    if status >= 400 {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| body.to_string());
        let lower = message.to_ascii_lowercase();
        let kind = match status {
            429 => SendErrorKind::RateLimited,
            401 | 403 => SendErrorKind::Forbidden,
            404 => SendErrorKind::NotFound,
            400 if lower.contains("too long") => SendErrorKind::TooLong,
            status if status >= 500 => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        };
        let mut failed = SendResult::failed(format!("Twilio {status}: {message}"), kind);
        failed.retry_after_secs = retry_after;
        return failed;
    }
    SendResult::ok(body.get("sid").and_then(Value::as_str).map(str::to_owned))
}

async fn send_sms_with_client(
    client: &reqwest::Client,
    config: &TwilioConfig,
    to: &str,
    content: &str,
) -> SendResult {
    if content.trim().is_empty() {
        return SendResult::ok(None);
    }
    let formatted = strip_markdown(content);
    let chunks =
        chunk_markdown_message_with(&formatted, MAX_SMS_LENGTH, |part| part.chars().count());
    if chunks.is_empty() {
        return SendResult::ok(None);
    }
    let mut message_id = None;
    let mut continuation = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        let result = post_chunk_with(client, config, to, chunk).await;
        if !result.success {
            let mut failed = result;
            failed.continuation_message_ids = continuation;
            failed.mark_partial_delivery(index, chunks.len());
            return failed;
        }
        if let Some(id) = result.message_id {
            if index + 1 < chunks.len() {
                continuation.push(id.clone());
            }
            message_id = Some(id);
        }
    }
    SendResult {
        success: true,
        message_id,
        continuation_message_ids: continuation,
        ..SendResult::default()
    }
}

/// Out-of-process standalone SMS sender (upstream `standalone_sender_fn`): one-shot Twilio
/// REST delivery using the target profile's scoped credentials and optional proxy.
pub struct SmsStandaloneSender;

#[async_trait]
impl StandaloneSender for SmsStandaloneSender {
    async fn send(&self, request: &StandaloneSendRequest) -> SendResult {
        let mut config = request.config.clone();
        if let Some(root) = request.profile_root.as_ref() {
            config
                .extra
                .entry("profile_root".to_owned())
                .or_insert_with(|| Value::String(root.to_string_lossy().into_owned()));
        }
        let twilio = TwilioConfig::from_platform_config(&config);
        if twilio.account_sid.trim().is_empty()
            || twilio.auth_token.trim().is_empty()
            || twilio.from_number.trim().is_empty()
        {
            return SendResult::failed(
                "SMS not configured (TWILIO_ACCOUNT_SID, TWILIO_AUTH_TOKEN, TWILIO_PHONE_NUMBER required)",
                SendErrorKind::Forbidden,
            );
        }
        let client = match build_sms_client(&twilio) {
            Ok(client) => client,
            Err(error) => {
                return SendResult::failed(error.to_string(), SendErrorKind::Unknown);
            }
        };
        send_sms_with_client(&client, &twilio, &request.chat_id, &request.message).await
    }
}

#[async_trait]
impl Platform for SmsPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("sms")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: false,
            supports_reactions: false,
            supports_typing: false,
            supports_threads: false,
            supports_media: false,
            supports_draft_streaming: false,
            max_message_length: Some(MAX_SMS_LENGTH),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        if self.inner.config.from_number.is_empty() {
            return Ok(self.set_fatal(
                "sms_missing_phone_number",
                "TWILIO_PHONE_NUMBER not set — cannot send replies",
                false,
            ));
        }
        if self.inner.config.webhook_url.is_empty() && !self.inner.config.insecure_no_signature {
            let detail = "Refusing to start: SMS_WEBHOOK_URL is required for Twilio signature validation. Set it to the public URL configured in your Twilio console (e.g. https://example.com/webhooks/twilio). For local development without validation, set SMS_INSECURE_NO_SIGNATURE=true (NOT recommended for production).";
            return Ok(self.set_fatal("sms_missing_webhook_url", detail, false));
        }
        if self.inner.config.insecure_no_signature && self.inner.config.webhook_url.is_empty() {
            eprintln!(
                "[sms] SMS_INSECURE_NO_SIGNATURE=true — Twilio signature validation is DISABLED. Any client that can reach port {} can inject messages.",
                self.inner.config.webhook_port
            );
        }
        if !self.inner.config.shared_listener {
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
                        "bind the Twilio webhook on {bind_host}:{}",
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
        }
        *self
            .inner
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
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
            None if self.inner.config.shared_listener => {
                anyhow::bail!(
                    "SMS shared-listener mode requires a pre-bound listener; merge `webhook_router` into the shared ingress"
                );
            }
            None => {
                let host = self.inner.config.webhook_host.trim();
                let bind_host = if host.is_empty() {
                    DEFAULT_WEBHOOK_HOST
                } else {
                    host
                };
                TcpListener::bind((bind_host, self.inner.config.webhook_port))
                    .await
                    .context("bind the Twilio webhook")?
            }
        };
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let app = self.webhook_router(inbound);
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
        axum::serve(listener, app)
            .with_graceful_shutdown(combined.cancelled_owned())
            .await
            .context("SMS webhook server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        send_sms_with_client(&self.inner.client, &self.inner.config, chat_id, content).await
    }

    async fn send_media(
        &self,
        _chat_id: &str,
        _media: &crate::platform::MediaAttachment,
        _caption: Option<&str>,
    ) -> SendResult {
        SendResult::failed(
            "SMS (Twilio) adapter is text-only; media attachments are not supported",
            SendErrorKind::Forbidden,
        )
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        serde_json::json!({"name": chat_id, "type": "dm"})
    }
}

/// Registry entry. Enabled with Twilio credentials or an explicit `platforms.sms` block.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "sms",
        "SMS (Twilio)",
        PlatformSource::Builtin,
        &[
            "TWILIO_ACCOUNT_SID",
            "TWILIO_AUTH_TOKEN",
            "TWILIO_PHONE_NUMBER",
        ],
        |config: &PlatformConfig| {
            let parsed = TwilioConfig::from_platform_config(config);
            if parsed.account_sid.is_empty() || parsed.auth_token.is_empty() {
                eprintln!("[sms] TWILIO_ACCOUNT_SID and TWILIO_AUTH_TOKEN are required");
                return None;
            }
            match SmsPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[sms] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_standalone_sender(Arc::new(SmsStandaloneSender))
}

#[cfg(test)]
mod tests;
