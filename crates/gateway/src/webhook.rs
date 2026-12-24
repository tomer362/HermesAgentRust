//! Generic webhook platform adapter, ported from upstream
//! `gateway/platforms/webhook.py` (with `webhook_filters`, `webhook_coalesce` and
//! `webhook_mcp_events`).
//!
//! Inbound is an authenticated HTTP listener: HMAC signatures (GitHub, GitLab, Linear, Svix /
//! Standard Webhooks and timestamp-bound generic V2), body caps before parsing, per-route rate
//! limiting and idempotency, event filtering, declarative route filters, prompt rendering,
//! optional per-route coalescing, direct delivery (`deliver_only`) and an opaque per-delivery
//! session chat id whose responses route back through `send()` to the configured destination.
//! Dynamic subscriptions from `webhook_subscriptions.json` reload on every request. MCP event
//! control envelopes (verification / terminated / gap) are handled without an agent run.

pub mod coalesce;
pub mod filters;
pub mod outbound;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

use crate::authz::AuthzNames;
use crate::codec::{base64_url_safe_no_pad, constant_time_eq, hex, hmac_sha256};
use crate::messaging::GatewayMessenger;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};
use hermes_tools::messaging::PlatformMessenger;

use coalesce::{Coalescer, SettledEvent};
use filters::{
    apply_route_skills, render_delivery_extra, render_prompt, route_filters_match,
    validate_coalesce_config,
};

pub use outbound::{
    DeliveryOutcome, OutboundDelivery, OutboundWebhookDispatcher, OutboundWebhookTarget,
    build_delivery, deliver_with_client, iter_configured_targets, safe_mode_enabled,
    serialize_payload,
};

pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PORT: u16 = 8644;
pub const INSECURE_NO_AUTH: &str = "INSECURE_NO_AUTH";
pub const DEFAULT_MAX_BODY_BYTES: usize = 1_048_576;
pub const DEFAULT_RATE_LIMIT: usize = 30;
pub const RATE_WINDOW_SECONDS: u64 = 60;
pub const IDEMPOTENCY_TTL_SECONDS: f64 = 3600.0;
pub const WEBHOOK_REPLAY_WINDOW_SECONDS: f64 = 300.0;
const DYNAMIC_ROUTES_FILENAME: &str = "webhook_subscriptions.json";
const MCP_STATE_FILENAME: &str = "mcp_event_subscriptions.json";
const MAX_CHALLENGE_CHARS: usize = 512;
const MAX_EVENT_DATA_CHARS: usize = 32_000;

const BUILTIN_DELIVER_PLATFORMS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "signal",
    "sms",
    "whatsapp",
    "whatsapp_cloud",
    "matrix",
    "mattermost",
    "email",
    "bluebubbles",
    "qqbot",
    "api_server",
    "teams",
    "irc",
    "google_chat",
    "ntfy",
];

fn is_known_delivery_target(target: &str) -> bool {
    matches!(target, "log" | "github_comment") || BUILTIN_DELIVER_PLATFORMS.contains(&target)
}

fn usable_secret(secret: Option<&Value>) -> bool {
    matches!(secret, Some(Value::String(text)) if !text.trim().is_empty())
}

fn route_secret<'a>(route: &'a Value, global: &'a str) -> Option<&'a str> {
    match route.get("secret") {
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => None,
        None => Some(global),
    }
}

fn signature_pin_error(route: &Value) -> Option<String> {
    let pin = route.get("signature")?;
    if pin.is_null() {
        return None;
    }
    match pin.as_str() {
        Some("generic" | "github" | "gitlab" | "linear") => None,
        _ => Some(format!(
            "route has invalid signature pin {pin}; expected one of generic, github, gitlab, linear"
        )),
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "ip6-localhost" | "ip6-loopback"
    )
}

fn route_string<'a>(route: &'a Value, key: &str) -> Option<&'a str> {
    route.get(key).and_then(Value::as_str)
}

fn route_bool(route: &Value, key: &str, default: bool) -> bool {
    match route.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn validate_route(
    name: &str,
    route: &Value,
    global_secret: &str,
    host: &str,
) -> Result<(), String> {
    let secret = route_secret(route, global_secret);
    if !usable_secret(secret.map(|s| Value::String(s.to_owned())).as_ref()) {
        return Err(format!(
            "[webhook] Route '{name}' HMAC secret is missing, blank, or not a string. Set 'secret' on the route or globally. For testing without auth, set secret to '{INSECURE_NO_AUTH}'."
        ));
    }
    let secret = secret.unwrap_or_default();
    if secret == INSECURE_NO_AUTH && !is_loopback_host(host) {
        return Err(format!(
            "[webhook] Route '{name}' uses INSECURE_NO_AUTH secret but is bound to non-loopback host '{host}'. Refusing to start."
        ));
    }
    if let Some(error) = signature_pin_error(route) {
        return Err(format!("[webhook] Route '{name}' {error}."));
    }
    if route_bool(route, "deliver_only", false) {
        let deliver = route_string(route, "deliver").unwrap_or("log");
        if deliver.is_empty() || deliver == "log" {
            return Err(format!(
                "[webhook] Route '{name}' has deliver_only=true but deliver is '{deliver}'. Direct delivery requires a real target."
            ));
        }
        if route
            .get("cron_job")
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        {
            return Err(format!(
                "[webhook] Route '{name}' sets both deliver_only and cron_job. They are mutually exclusive."
            ));
        }
    }
    let deliver = route_string(route, "deliver").unwrap_or("log");
    if !is_known_delivery_target(deliver) {
        return Err(format!(
            "[webhook] Route '{name}' has unknown delivery target '{deliver}'."
        ));
    }
    validate_coalesce_config(name, route)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    /// Empty or `0.0.0.0` binds all interfaces (upstream `DEFAULT_HOST = None`).
    pub host: String,
    pub port: u16,
    pub secret: String,
    pub routes: BTreeMap<String, Value>,
    pub rate_limit: usize,
    pub max_body_bytes: usize,
    pub profile_root: Option<PathBuf>,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            secret: String::new(),
            routes: BTreeMap::new(),
            rate_limit: DEFAULT_RATE_LIMIT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            profile_root: None,
        }
    }
}

fn extra_string(
    extra: &BTreeMap<String, Value>,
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

impl WebhookConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let host = extra_string(extra, "host", "WEBHOOK_HOST", env)
            .unwrap_or_else(|| defaults.host.clone());
        let port = extra_string(extra, "port", "WEBHOOK_PORT", env)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(defaults.port);
        let secret = extra_string(extra, "secret", "WEBHOOK_SECRET", env).unwrap_or_default();
        let rate_limit = extra_string(extra, "rate_limit", "WEBHOOK_RATE_LIMIT", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.rate_limit);
        let max_body_bytes = extra_string(extra, "max_body_bytes", "WEBHOOK_MAX_BODY_BYTES", env)
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(defaults.max_body_bytes)
            .max(1);
        let routes = extra
            .get("routes")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter(|(_, value)| value.is_object())
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let profile_root = extra
            .get("profile_root")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        Self {
            host,
            port,
            secret,
            routes,
            rate_limit,
            max_body_bytes,
            profile_root,
        }
    }
}

#[derive(Debug, Clone)]
struct DeliveryInfo {
    deliver: String,
    deliver_extra: BTreeMap<String, String>,
    profile: Option<String>,
    route: String,
    mirror: bool,
    created_at: Instant,
}

struct Inner {
    config: WebhookConfig,
    dynamic: Mutex<BTreeMap<String, Value>>,
    seen: Mutex<HashMap<String, Instant>>,
    rate: Mutex<HashMap<String, VecDeque<Instant>>>,
    delivery_info: Mutex<HashMap<String, DeliveryInfo>>,
    messenger: Mutex<Option<Arc<GatewayMessenger>>>,
    inbound: Mutex<Option<InboundSender>>,
    coalescer: OnceLock<Coalescer>,
    connected: Mutex<bool>,
    fatal_error: Mutex<Option<(String, String, bool)>>,
}

pub struct WebhookPlatform {
    inner: Arc<Inner>,
    listener: Mutex<Option<tokio::net::TcpListener>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    stop: Mutex<Option<tokio_util::sync::CancellationToken>>,
}

#[derive(Clone)]
struct WebhookAppState {
    inner: Arc<Inner>,
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, axum::Json(value)).into_response()
}

fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({"error": message}))
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

fn delivery_id_from_headers(headers: &HeaderMap) -> String {
    for name in ["X-GitHub-Delivery", "svix-id", "webhook-id", "X-Request-ID"] {
        let value = header_str(headers, name).trim();
        if !value.is_empty() {
            return value.to_owned();
        }
    }
    uuid::Uuid::new_v4().simple().to_string()
}

fn parse_body(raw: &[u8]) -> Option<Value> {
    if let Ok(value) = serde_json::from_slice::<Value>(raw) {
        return Some(value);
    }
    let text = std::str::from_utf8(raw).ok()?;
    let pairs = crate::codec::parse_form(text);
    if pairs.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    for (key, value) in pairs {
        map.insert(key, Value::String(value));
    }
    Some(Value::Object(map))
}

fn dispatchable_target(route: &Value) -> bool {
    is_known_delivery_target(route_string(route, "deliver").unwrap_or("log"))
}

fn mcp_event_block(route: &Value) -> Option<&Value> {
    route.get("mcp_event").filter(|value| value.is_object())
}

fn mcp_event_delivery_id(route: &Value, payload: &Value) -> Option<String> {
    mcp_event_block(route)?;
    let event_id = payload.get("eventId")?.as_str()?;
    (!event_id.is_empty()).then(|| format!("mcp-event:{event_id}"))
}

fn render_mcp_event_prompt(
    route: &Value,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> Option<String> {
    mcp_event_block(route)?;
    let template = route_string(route, "prompt")?;
    if !template.contains("{data}") {
        return None;
    }
    let mut data = serde_json::to_string_pretty(payload.get("data").unwrap_or(&Value::Null))
        .unwrap_or_default();
    if data.chars().count() > MAX_EVENT_DATA_CHARS {
        let head: String = data.chars().take(MAX_EVENT_DATA_CHARS).collect();
        data = format!(
            "{head}\n[truncated: the first {MAX_EVENT_DATA_CHARS} of {} characters]",
            data.chars().count()
        );
    }
    let rendered: Vec<String> = template
        .split("{data}")
        .map(|part| {
            if part.is_empty() {
                String::new()
            } else {
                render_prompt(part, payload, event_type, route_name)
            }
        })
        .collect();
    Some(rendered.join(&data))
}

/// Verify a webhook signature for one secret/pin. Exposed for tests and route validation.
pub fn validate_signature(
    headers: &HeaderMap,
    body: &[u8],
    secret: &str,
    scheme: Option<&str>,
    route_name: &str,
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let svix = {
        let direct = [
            header_str(headers, "svix-id"),
            header_str(headers, "svix-timestamp"),
            header_str(headers, "svix-signature"),
        ];
        if direct.iter().any(|value| !value.is_empty()) {
            direct
        } else {
            [
                header_str(headers, "webhook-id"),
                header_str(headers, "webhook-timestamp"),
                header_str(headers, "webhook-signature"),
            ]
        }
    };
    let v2 = header_str(headers, "X-Webhook-Signature-V2");
    let v1 = header_str(headers, "X-Webhook-Signature");
    let github = header_str(headers, "X-Hub-Signature-256");
    let gitlab = header_str(headers, "X-Gitlab-Token");
    let linear = header_str(headers, "linear-signature");
    let family = if svix.iter().any(|value| !value.is_empty()) {
        "standard"
    } else if !linear.is_empty() {
        "linear"
    } else if !github.is_empty() {
        "github"
    } else if !gitlab.is_empty() {
        "gitlab"
    } else if !v2.is_empty() {
        "v2"
    } else if !v1.is_empty() {
        "v1"
    } else {
        return false;
    };
    if family == "v1" {
        let _ = route_name;
        return false;
    }
    let allowed = match scheme {
        None => true,
        Some("generic") => matches!(family, "v2" | "standard"),
        Some("github") => family == "github",
        Some("gitlab") => matches!(family, "gitlab" | "standard"),
        Some("linear") => family == "linear",
        Some(_) => false,
    };
    if !allowed {
        return false;
    }
    match family {
        "standard" => validate_svix(body, secret, &svix),
        "linear" => constant_time_eq(
            linear.as_bytes(),
            hex(&hmac_sha256(secret.as_bytes(), body)).as_bytes(),
        ),
        "github" => {
            let expected = format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body)));
            constant_time_eq(github.as_bytes(), expected.as_bytes())
        }
        "gitlab" => constant_time_eq(gitlab.as_bytes(), secret.as_bytes()),
        "v2" => {
            let timestamp = header_str(headers, "X-Webhook-Timestamp");
            if timestamp.is_empty() || !timestamp_fresh(timestamp) {
                return false;
            }
            let mut signed = timestamp.as_bytes().to_vec();
            signed.push(b'.');
            signed.extend_from_slice(body);
            let expected = hex(&hmac_sha256(secret.as_bytes(), &signed));
            constant_time_eq(v2.as_bytes(), expected.as_bytes())
        }
        _ => false,
    }
}

fn timestamp_fresh(raw: &str) -> bool {
    let Ok(seconds) = raw.trim().parse::<i64>() else {
        return false;
    };
    (now_epoch() - seconds as f64).abs() <= WEBHOOK_REPLAY_WINDOW_SECONDS
}

fn validate_svix(body: &[u8], secret: &str, headers: &[&str; 3]) -> bool {
    let (msg_id, timestamp, signature_header) = (headers[0], headers[1], headers[2]);
    if msg_id.is_empty()
        || timestamp.is_empty()
        || signature_header.is_empty()
        || !timestamp_fresh(timestamp)
    {
        return false;
    }
    let key = if let Some(rest) = secret.strip_prefix("whsec_") {
        let Ok(decoded) = crate::codec::base64_decode(rest) else {
            return false;
        };
        if decoded
            .iter()
            .all(|byte| byte.is_ascii_whitespace() || *byte == 0)
        {
            return false;
        }
        decoded
    } else {
        secret.as_bytes().to_vec()
    };
    let mut signed = msg_id.as_bytes().to_vec();
    signed.push(b'.');
    signed.extend_from_slice(timestamp.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    let expected = crate::codec::base64_encode(&hmac_sha256(&key, &signed));
    signature_header.split_whitespace().any(|part| {
        let Some((version, signature)) = part.split_once(',') else {
            return false;
        };
        version == "v1" && constant_time_eq(signature.as_bytes(), expected.as_bytes())
    })
}

impl Inner {
    fn profile_root(&self) -> Option<&Path> {
        self.config.profile_root.as_deref()
    }

    fn reload_dynamic_routes(&self) {
        let Some(root) = self.profile_root() else {
            return;
        };
        let path = root.join(DYNAMIC_ROUTES_FILENAME);
        let Ok(text) = std::fs::read_to_string(&path) else {
            if self
                .dynamic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                return;
            }
            self.dynamic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            return;
        };
        let Ok(Value::Object(entries)) =
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        else {
            return;
        };
        let mut allowed = BTreeMap::new();
        for (name, route) in entries {
            if self.config.routes.contains_key(&name) || !route.is_object() {
                continue;
            }
            let global = self.config.secret.clone();
            let effective_ok = match route.get("secret") {
                Some(Value::String(text)) => !text.trim().is_empty(),
                Some(_) => false,
                None => !global.trim().is_empty(),
            };
            if !effective_ok {
                eprintln!(
                    "[webhook] Dynamic route '{name}' skipped: secret is missing, blank, or not a string"
                );
                continue;
            }
            let secret = route_secret(&route, &global).unwrap_or_default();
            if secret == INSECURE_NO_AUTH && !is_loopback_host(&self.config.host) {
                eprintln!(
                    "[webhook] Dynamic route '{name}' skipped: INSECURE_NO_AUTH is only allowed on loopback hosts"
                );
                continue;
            }
            if signature_pin_error(&route).is_some()
                || !dispatchable_target(&route)
                || validate_coalesce_config(&name, &route).is_err()
            {
                continue;
            }
            allowed.insert(name, route);
        }
        *self
            .dynamic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = allowed;
    }

    fn route(&self, name: &str) -> Option<Value> {
        self.reload_dynamic_routes();
        self.config.routes.get(name).cloned().or_else(|| {
            self.dynamic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(name)
                .cloned()
        })
    }

    fn record_rate_limit_hit(&self, route_name: &str, now: Instant) -> bool {
        let mut windows = self
            .rate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let window = windows.entry(route_name.to_owned()).or_default();
        let cutoff = now
            .checked_sub(Duration::from_secs(RATE_WINDOW_SECONDS))
            .unwrap_or(now);
        while window.front().is_some_and(|instant| *instant < cutoff) {
            window.pop_front();
        }
        if window.len() >= self.config.rate_limit {
            return false;
        }
        window.push_back(now);
        true
    }

    fn record_delivery_id(&self, identity: &str, now: Instant) -> bool {
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(seen_at) = seen.get(identity) {
            if now.duration_since(*seen_at).as_secs_f64() < IDEMPOTENCY_TTL_SECONDS {
                return false;
            }
            seen.remove(identity);
        }
        seen.insert(identity.to_owned(), now);
        if seen.len() > self.config.rate_limit.saturating_mul(2).max(128) {
            let ttl = Duration::from_secs_f64(IDEMPOTENCY_TTL_SECONDS);
            seen.retain(|_, seen_at| now.duration_since(*seen_at) < ttl);
        }
        true
    }

    fn release_delivery_id(&self, identity: &str) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(identity);
    }

    fn prune_delivery_info(&self, now: Instant) {
        let mut info = self
            .delivery_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if info.len() <= 1024 {
            return;
        }
        let ttl = Duration::from_secs_f64(IDEMPOTENCY_TTL_SECONDS);
        info.retain(|_, entry| now.duration_since(entry.created_at) < ttl);
    }

    fn home_channel(&self, platform: &str) -> Option<crate::settings::HomeChannel> {
        let root = self.profile_root()?;
        let env = |name: &str| hermes_config::credentials::get(name);
        let settings = crate::settings::GatewaySettings::load(root, &env).ok()?;
        settings.home_channel(platform)
    }

    async fn deliver_message(
        &self,
        deliver: &str,
        extra: &BTreeMap<String, String>,
        content: &str,
        _profile: Option<&str>,
    ) -> SendResult {
        match deliver {
            "log" => {
                eprintln!("[webhook] Response ({} chars)", content.len());
                SendResult::ok(None)
            }
            "github_comment" => SendResult::failed(
                "github_comment delivery is not supported in this port",
                SendErrorKind::Unknown,
            ),
            other => {
                let mut thread = extra
                    .get("message_thread_id")
                    .or_else(|| extra.get("thread_id"))
                    .filter(|value| !value.is_empty())
                    .cloned();
                let chat_id = match extra
                    .get("chat_id")
                    .filter(|value| !value.trim().is_empty())
                {
                    Some(chat_id) => chat_id.clone(),
                    None => match self.home_channel(other) {
                        Some(home) => {
                            if thread.is_none() {
                                thread = home.thread_id;
                            }
                            home.chat_id
                        }
                        None => {
                            return SendResult::failed(
                                format!("No chat_id or home channel for {other}"),
                                SendErrorKind::NotFound,
                            );
                        }
                    },
                };
                let messenger = self
                    .messenger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let Some(messenger) = messenger else {
                    return SendResult::failed(
                        "No gateway runner for cross-platform delivery",
                        SendErrorKind::NotFound,
                    );
                };
                let target = match thread.as_deref() {
                    Some(thread) => format!("{other}:{chat_id}:{thread}"),
                    None => format!("{other}:{chat_id}"),
                };
                match messenger.send_agent_message(&target, content, false).await {
                    Ok(delivery) => SendResult::ok(delivery.message_id),
                    Err(error) => SendResult::failed(error, SendErrorKind::Unknown),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_event(
        &self,
        profile: Option<String>,
        route_name: &str,
        route_config: &Value,
        payload: &Value,
        prompt: &str,
        event_type: &str,
        delivery_id: &str,
    ) -> Result<()> {
        let identity = session_chat_id(
            profile.as_deref().unwrap_or("default"),
            route_name,
            delivery_id,
        );
        let deliver = route_string(route_config, "deliver")
            .unwrap_or("log")
            .to_owned();
        let extra = render_delivery_extra(route_config.get("deliver_extra"), payload);
        let now = Instant::now();
        {
            let mut info = self
                .delivery_info
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            info.insert(
                identity.clone(),
                DeliveryInfo {
                    deliver,
                    deliver_extra: extra,
                    profile: profile.clone(),
                    route: route_name.to_owned(),
                    mirror: route_bool(route_config, "mirror_to_session", false),
                    created_at: now,
                },
            );
        }
        self.prune_delivery_info(now);
        let mut source = SessionSource::new(PlatformId::new("webhook"), identity);
        source.chat_name = Some(format!("webhook/{route_name}"));
        source.chat_type = ChatType::Dm;
        source.user_id = Some(format!("webhook:{route_name}"));
        source.user_name = Some(route_name.to_owned());
        source.profile = profile;
        source.message_id = Some(delivery_id.to_owned());
        let mut event = MessageEvent::text(source, prompt);
        event.message_id = Some(delivery_id.to_owned());
        event.timestamp = Some(0.0);
        let _ = event_type;
        let sender = self
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sender) = sender else {
            bail!("webhook ingress is not listening");
        };
        sender
            .send(event)
            .await
            .map_err(|_| anyhow::anyhow!("webhook inbound channel closed"))
    }

    async fn dispatch_settled(&self, event: SettledEvent) {
        let delivery_id = event.delivery_id.clone();
        let identity = format!(
            "{}|{}|{}",
            event.profile.as_deref().unwrap_or("default"),
            event.route_name,
            delivery_id
        );
        if self
            .admit_event(
                event.profile.clone(),
                &event.route_name,
                &event.route_config,
                &event.payload,
                &event.prompt,
                &event.event_type,
                &delivery_id,
            )
            .await
            .is_err()
        {
            eprintln!(
                "[webhook] Coalesced delivery {delivery_id} on route {} was not admitted",
                event.route_name
            );
            self.release_delivery_id(&identity);
            for superseded in &event.superseded {
                self.release_delivery_id(&format!(
                    "{}|{}|{}",
                    event.profile.as_deref().unwrap_or("default"),
                    event.route_name,
                    superseded
                ));
            }
        }
    }
}

fn session_chat_id(profile: &str, route: &str, delivery_id: &str) -> String {
    let payload = serde_json::to_vec(&json!([profile, route, delivery_id])).unwrap_or_default();
    format!("webhook:v2:{}", base64_url_safe_no_pad(&payload))
}

fn route_matches_profile(route: &Value, request_profile: Option<&str>) -> bool {
    let configured = match route.get("profile") {
        None => "default",
        Some(Value::String(text)) => text.trim(),
        Some(_) => return false,
    };
    !configured.is_empty() && configured == request_profile.unwrap_or("default")
}

fn store_mcp_cursor(root: &Path, route_name: &str, cursor: &str) {
    let path = root.join(MCP_STATE_FILENAME);
    let mut state = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    if !state.is_object() {
        state = json!({});
    }
    state[route_name] = json!({"cursor": cursor});
    let _ = std::fs::write(
        path,
        serde_json::to_string_pretty(&state).unwrap_or_default(),
    );
}

fn remove_mcp_route(root: &Path, route_name: &str) {
    for filename in [DYNAMIC_ROUTES_FILENAME, MCP_STATE_FILENAME] {
        let path = root.join(filename);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(map) = value.as_object_mut() {
            map.remove(route_name);
            let _ = std::fs::write(
                path,
                serde_json::to_string_pretty(&value).unwrap_or_default(),
            );
        }
    }
}

async fn health_handler() -> Response {
    json_response(
        StatusCode::OK,
        json!({"status": "ok", "platform": "webhook"}),
    )
}

async fn webhook_handler(
    State(state): State<WebhookAppState>,
    AxumPath(route_name): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_webhook(state.inner, None, route_name, headers, body).await
}

async fn profile_webhook_handler(
    State(state): State<WebhookAppState>,
    AxumPath((profile, route_name)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_webhook(state.inner, Some(profile), route_name, headers, body).await
}

async fn handle_webhook(
    inner: Arc<Inner>,
    request_profile: Option<String>,
    route_name: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(route_config) = inner.route(&route_name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    };
    if !route_matches_profile(&route_config, request_profile.as_deref()) {
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    }
    if route_config.get("enabled") == Some(&Value::Bool(false)) {
        return error_response(
            StatusCode::FORBIDDEN,
            &format!("Route disabled: {route_name}"),
        );
    }
    if body.len() > inner.config.max_body_bytes
        || headers
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            .is_some_and(|length| length > inner.config.max_body_bytes)
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large");
    }
    let secret = route_secret(&route_config, &inner.config.secret).unwrap_or_default();
    if secret.trim().is_empty() {
        return error_response(
            StatusCode::FORBIDDEN,
            "Webhook route is missing an HMAC secret",
        );
    }
    if signature_pin_error(&route_config).is_some() {
        return error_response(
            StatusCode::FORBIDDEN,
            "Webhook route has an invalid signature pin",
        );
    }
    if secret != INSECURE_NO_AUTH
        && !validate_signature(
            &headers,
            &body,
            secret,
            route_string(&route_config, "signature"),
            &route_name,
        )
    {
        eprintln!("[webhook] Invalid signature for route {route_name}");
        return error_response(
            StatusCode::NOT_FOUND,
            &format!("Unknown route: {route_name}"),
        );
    }
    let now_instant = Instant::now();
    if !inner.record_rate_limit_hit(&route_name, now_instant) {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "Rate limit exceeded");
    }
    let Some(payload) = parse_body(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "Cannot parse body");
    };
    let profile = request_profile.clone();
    if mcp_event_block(&route_config).is_some() && payload.is_object() {
        if let Some(kind) = payload.get("type").and_then(Value::as_str) {
            match kind {
                "verification" => {
                    let challenge = payload
                        .get("challenge")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if challenge.is_empty() || challenge.chars().count() > MAX_CHALLENGE_CHARS {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "Invalid verification challenge",
                        );
                    }
                    return json_response(StatusCode::OK, json!({"challenge": challenge}));
                }
                "terminated" => {
                    if let Some(root) = inner.profile_root() {
                        remove_mcp_route(root, &route_name);
                        inner
                            .dynamic
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&route_name);
                    }
                    return json_response(StatusCode::OK, json!({"status": "terminated"}));
                }
                "gap" => {
                    if let (Some(root), Some(cursor)) = (
                        inner.profile_root(),
                        payload
                            .get("cursor")
                            .and_then(Value::as_str)
                            .filter(|c| !c.is_empty()),
                    ) {
                        store_mcp_cursor(root, &route_name, cursor);
                    }
                    return json_response(StatusCode::OK, json!({"status": "gap"}));
                }
                other => {
                    return json_response(
                        StatusCode::OK,
                        json!({"status": "ignored", "type": other}),
                    );
                }
            }
        }
        if let (Some(root), Some(cursor)) = (
            inner.profile_root(),
            payload
                .get("cursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty()),
        ) {
            store_mcp_cursor(root, &route_name, cursor);
        }
    }
    let mut delivery_id = mcp_event_delivery_id(&route_config, &payload)
        .unwrap_or_else(|| delivery_id_from_headers(&headers));
    let _ = &mut delivery_id;
    let event_type = {
        let from_header = [
            header_str(&headers, "X-GitHub-Event"),
            header_str(&headers, "X-GitLab-Event"),
        ]
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .map(str::to_owned);
        from_header
            .or_else(|| {
                payload
                    .get("event_type")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| {
                payload
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_owned())
    };
    if let Some(allowed) = route_config.get("events").and_then(Value::as_array)
        && !allowed.is_empty()
        && !allowed
            .iter()
            .any(|event| event.as_str() == Some(event_type.as_str()))
    {
        return json_response(
            StatusCode::OK,
            json!({"status": "ignored", "event": event_type}),
        );
    }
    if !route_filters_match(
        &route_config,
        &payload,
        &event_type,
        &headers,
        inner.profile_root(),
    ) {
        return json_response(
            StatusCode::OK,
            json!({"status": "ignored", "reason": "filter", "route": route_name}),
        );
    }
    if route_config
        .get("script")
        .and_then(Value::as_str)
        .is_some_and(|script| !script.trim().is_empty())
    {
        eprintln!(
            "[webhook] Route '{route_name}' configures a script; route script transforms are not supported in this port — ignoring event"
        );
        return json_response(
            StatusCode::OK,
            json!({"status": "ignored", "reason": "script", "route": route_name}),
        );
    }
    let prompt = render_mcp_event_prompt(&route_config, &payload, &event_type, &route_name)
        .unwrap_or_else(|| {
            render_prompt(
                route_string(&route_config, "prompt").unwrap_or(""),
                &payload,
                &event_type,
                &route_name,
            )
        });
    let prompt = if route_config
        .get("cron_job")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    {
        prompt
    } else {
        apply_route_skills(inner.profile_root(), &prompt, &route_config)
    };
    let now = now_epoch();
    let identity = format!(
        "{}|{}|{}",
        profile.as_deref().unwrap_or("default"),
        route_name,
        delivery_id
    );
    if !inner.record_delivery_id(&identity, Instant::now()) {
        return json_response(
            StatusCode::OK,
            json!({"status": "duplicate", "delivery_id": delivery_id}),
        );
    }
    if route_config
        .get("cron_job")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            "cron_job webhook triggers are not supported in this port",
        );
    }
    let deliver = route_string(&route_config, "deliver").unwrap_or("log");
    if route_bool(&route_config, "deliver_only", false) {
        let extra = render_delivery_extra(route_config.get("deliver_extra"), &payload);
        eprintln!(
            "[webhook] direct-deliver event={event_type} route={route_name} target={deliver} msg_len={} delivery={delivery_id}",
            prompt.len()
        );
        let result = inner
            .deliver_message(deliver, &extra, &prompt, profile.as_deref())
            .await;
        if result.success {
            return json_response(
                StatusCode::OK,
                json!({"status": "delivered", "route": route_name, "target": deliver, "delivery_id": delivery_id}),
            );
        }
        return json_response(
            StatusCode::BAD_GATEWAY,
            json!({"status": "error", "error": "Delivery failed", "delivery_id": delivery_id}),
        );
    }
    if let Some(coalesce) = route_config
        .get("coalesce")
        .filter(|value| value.is_object())
    {
        let Some(engine) = inner.coalescer.get() else {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "Coalescer unavailable");
        };
        if engine.enqueue(
            &route_name,
            coalesce,
            payload.clone(),
            &event_type,
            prompt.clone(),
            delivery_id.clone(),
            profile.clone(),
            route_config.clone(),
            now,
        ) {
            return json_response(
                StatusCode::ACCEPTED,
                json!({"status": "coalesced", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
            );
        }
    }
    match inner
        .admit_event(
            profile.clone(),
            &route_name,
            &route_config,
            &payload,
            &prompt,
            &event_type,
            &delivery_id,
        )
        .await
    {
        Ok(()) => json_response(
            StatusCode::ACCEPTED,
            json!({"status": "accepted", "route": route_name, "event": event_type, "delivery_id": delivery_id}),
        ),
        Err(error) => {
            inner.release_delivery_id(&identity);
            eprintln!("[webhook] admission failed for {route_name}: {error:#}");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Admission unavailable; retry this delivery",
            )
        }
    }
}

impl WebhookPlatform {
    pub fn new(config: WebhookConfig) -> Result<Self> {
        if config.max_body_bytes == 0 {
            bail!("max_body_bytes must be positive");
        }
        let inner = Arc::new(Inner {
            config,
            dynamic: Mutex::default(),
            seen: Mutex::default(),
            rate: Mutex::default(),
            delivery_info: Mutex::default(),
            messenger: Mutex::default(),
            inbound: Mutex::default(),
            coalescer: OnceLock::new(),
            connected: Mutex::new(false),
            fatal_error: Mutex::default(),
        });
        let weak = Arc::downgrade(&inner);
        let _ = inner.coalescer.set(Coalescer::new(Arc::new(move |event| {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(inner) = weak.upgrade() {
                    inner.dispatch_settled(event).await;
                }
            })
        })));
        Ok(Self {
            inner,
            listener: Mutex::default(),
            bound_addr: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    pub fn config(&self) -> &WebhookConfig {
        &self.inner.config
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn attach_messenger(&self, messenger: Arc<GatewayMessenger>) {
        *self
            .inner
            .messenger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(messenger);
    }

    pub fn fatal_error(&self) -> Option<(String, String, bool)> {
        self.inner
            .fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn validate_all(&self) -> Result<()> {
        for (name, route) in &self.inner.config.routes {
            validate_route(
                name,
                route,
                &self.inner.config.secret,
                &self.inner.config.host,
            )
            .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
}

#[async_trait]
impl Platform for WebhookPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("webhook")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_media: false,
            max_message_length: None,
            length_unit: LengthUnit::Chars,
            ..PlatformCapabilities::default()
        }
    }

    async fn connect(&self) -> Result<bool> {
        if let Err(error) = self.validate_all() {
            eprintln!("{error}");
            *self
                .inner
                .fatal_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(("webhook_invalid_route".to_owned(), error.to_string(), false));
            return Ok(false);
        }
        let host = if self.inner.config.host.trim().is_empty() {
            DEFAULT_HOST
        } else {
            self.inner.config.host.trim()
        };
        let listener = tokio::net::TcpListener::bind((host, self.inner.config.port))
            .await
            .with_context(|| {
                format!(
                    "bind the webhook server on {host}:{}",
                    self.inner.config.port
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
        if let Some(engine) = self.inner.coalescer.get() {
            engine.flush().await;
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

    async fn listen(
        &self,
        inbound: InboundSender,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let listener = {
            let mut slot = self
                .listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.take()
        };
        let listener = match listener {
            Some(listener) => listener,
            None => {
                let host = if self.inner.config.host.trim().is_empty() {
                    DEFAULT_HOST
                } else {
                    self.inner.config.host.trim()
                };
                tokio::net::TcpListener::bind((host, self.inner.config.port))
                    .await
                    .context("bind the webhook server")?
            }
        };
        *self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbound);
        let stop = tokio_util::sync::CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let app = Router::new()
            .route("/health", get(health_handler))
            .route("/webhooks/{route_name}", post(webhook_handler))
            .route(
                "/p/{profile}/webhooks/{route_name}",
                post(profile_webhook_handler),
            )
            .with_state(WebhookAppState {
                inner: Arc::clone(&self.inner),
            })
            .layer(DefaultBodyLimit::max(self.inner.config.max_body_bytes + 1));
        let combined = tokio_util::sync::CancellationToken::new();
        {
            let combined = combined.clone();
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
            .context("webhook HTTP server")?;
        Ok(())
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        let info = self
            .inner
            .delivery_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned();
        let Some(info) = info else {
            eprintln!("[webhook] Destination unavailable for {chat_id}");
            return SendResult::failed(
                "Webhook destination unavailable or unauthorized",
                SendErrorKind::Forbidden,
            );
        };
        let _ = (&info.profile, &info.route, info.mirror);
        self.inner
            .deliver_message(
                &info.deliver,
                &info.deliver_extra,
                content,
                info.profile.as_deref(),
            )
            .await
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": chat_id, "type": "dm"})
    }
}

pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("WEBHOOK_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("WEBHOOK_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
        group_users_env: None,
        group_chats_env: None,
        allowlist_suppresses_pairing: true,
    }
}

/// Registry entry (`platforms.webhook`). Runs when explicitly enabled or `WEBHOOK_ENABLED=true`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "webhook",
        "Webhook",
        PlatformSource::Builtin,
        &[],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let mut parsed = WebhookConfig::from_extra(&config.extra, &env);
            if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                parsed.profile_root = Some(PathBuf::from(root));
            }
            match WebhookPlatform::new(parsed) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[webhook] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
