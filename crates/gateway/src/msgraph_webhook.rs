//! Microsoft Graph webhook adapter, ported from upstream `gateway/platforms/msgraph_webhook.py`.
//!
//! Receives Graph change notifications on an authenticated-by-`clientState` HTTP listener:
//! subscription validation (`validationToken` echo), source-CIDR allowlist with fail-closed
//! public binds, body caps, accepted-resource prefix filtering, timing-safe `clientState`
//! comparison, FIFO receipt dedup, template prompt rendering and internal `webhook`-typed
//! events delivered into the live gateway session. The Teams meeting-pipeline ownership
//! handoff and durable session-authority admission remain documented gaps; notifications here
//! enter the standard gateway inbound pipeline.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use regex::Regex;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::codec::constant_time_eq;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendResult, SessionSource,
};
use crate::platform_support::{extra_text, extra_usize, parse_list};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_PORT: u16 = 8646;
pub const DEFAULT_WEBHOOK_PATH: &str = "/msgraph/webhook";
pub const DEFAULT_HEALTH_PATH: &str = "/health";
pub const DEFAULT_MAX_SEEN_RECEIPTS: usize = 5000;
pub const DEFAULT_MAX_BODY_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (address, prefix) = match raw.split_once('/') {
            Some((address, prefix)) => {
                (address.parse::<IpAddr>().ok()?, prefix.parse::<u8>().ok()?)
            }
            None => {
                let address = raw.parse::<IpAddr>().ok()?;
                let bits = if address.is_ipv4() { 32 } else { 128 };
                (address, bits)
            }
        };
        let max = if address.is_ipv4() { 32 } else { 128 };
        (prefix <= max).then_some(Self {
            network: address,
            prefix,
        })
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        match (self.network, address) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - self.prefix)
                };
                (u32::from(network) & mask) == (u32::from(address) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let net = u128::from(network);
                let addr = u128::from(address);
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - self.prefix)
                };
                (net & mask) == (addr & mask)
            }
            (IpAddr::V4(network), IpAddr::V6(address)) => {
                if let Some(mapped) = address.to_ipv4_mapped() {
                    let mask = if self.prefix == 0 {
                        0
                    } else if self.prefix >= 32 {
                        u32::MAX
                    } else {
                        u32::MAX << (32 - self.prefix)
                    };
                    (u32::from(network) & mask) == (u32::from(mapped) & mask)
                } else {
                    false
                }
            }
            (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

pub fn parse_allowed_source_cidrs(value: Option<&Value>) -> Vec<Cidr> {
    let candidates: Vec<String> = match value {
        Some(Value::String(text)) => text.split(',').map(str::to_owned).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    };
    candidates
        .into_iter()
        .filter_map(|value| Cidr::parse(&value))
        .collect()
}

fn normalize_path(value: &str, default: &str) -> String {
    let raw = value.trim();
    let raw = if raw.is_empty() { default } else { raw };
    if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("/{raw}")
    }
}

fn string_or_none(value: Option<&Value>) -> Option<String> {
    value
        .map(|value| match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => String::new(),
        })
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone)]
pub struct MSGraphConfig {
    pub host: Option<String>,
    pub port: u16,
    pub webhook_path: String,
    pub health_path: String,
    pub accepted_resources: Vec<String>,
    pub client_state: Option<String>,
    pub max_seen_receipts: usize,
    pub max_body_bytes: usize,
    pub allowed_source_cidrs: Vec<Cidr>,
    pub prompt: String,
}

impl Default for MSGraphConfig {
    fn default() -> Self {
        Self {
            host: None,
            port: DEFAULT_PORT,
            webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
            health_path: DEFAULT_HEALTH_PATH.to_owned(),
            accepted_resources: Vec::new(),
            client_state: None,
            max_seen_receipts: DEFAULT_MAX_SEEN_RECEIPTS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            allowed_source_cidrs: Vec::new(),
            prompt: String::new(),
        }
    }
}

impl MSGraphConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let host = extra
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env("MSGRAPH_WEBHOOK_HOST")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            });
        let webhook_path = extra
            .get("webhook_path")
            .and_then(Value::as_str)
            .map(|value| normalize_path(value, DEFAULT_WEBHOOK_PATH))
            .unwrap_or_else(|| defaults.webhook_path.clone());
        let health_path = extra
            .get("health_path")
            .and_then(Value::as_str)
            .map(|value| normalize_path(value, DEFAULT_HEALTH_PATH))
            .unwrap_or_else(|| defaults.health_path.clone());
        let accepted_resources = parse_list(extra.get("accepted_resources"));
        let client_state = string_or_none(extra.get("client_state")).or_else(|| {
            env("MSGRAPH_WEBHOOK_CLIENT_STATE")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
        let allowed_source_cidrs = if extra.contains_key("allowed_source_cidrs") {
            parse_allowed_source_cidrs(extra.get("allowed_source_cidrs"))
        } else {
            env("MSGRAPH_WEBHOOK_ALLOWED_SOURCE_CIDRS")
                .map(|value| parse_allowed_source_cidrs(Some(&Value::String(value))))
                .unwrap_or_default()
        };
        let prompt = extra
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Self {
            host,
            port: extra_text(extra, "port", "MSGRAPH_WEBHOOK_PORT", env)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(defaults.port),
            webhook_path,
            health_path,
            accepted_resources,
            client_state,
            max_seen_receipts: extra_usize(
                extra,
                "max_seen_receipts",
                "MSGRAPH_WEBHOOK_MAX_SEEN_RECEIPTS",
                defaults.max_seen_receipts,
                env,
            ),
            max_body_bytes: extra_usize(
                extra,
                "max_body_bytes",
                "MSGRAPH_WEBHOOK_MAX_BODY_BYTES",
                defaults.max_body_bytes,
                env,
            ),
            allowed_source_cidrs,
            prompt,
        }
    }

    pub fn host_is_public(&self) -> bool {
        match self.host.as_deref() {
            None => true,
            Some(host) => !is_loopback_host(host),
        }
    }

    pub fn source_allowlist_required_but_missing(&self) -> bool {
        self.host_is_public() && self.allowed_source_cidrs.is_empty()
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim().trim_start_matches('[').trim_end_matches(']');
    matches!(
        bare.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// `{dotted.key}` placeholder substitution; unknown keys stay literal (upstream `_render_template`).
pub fn render_template(template: &str, payload: &Value) -> String {
    let pattern = Regex::new(r"\{([a-zA-Z0-9_.]+)\}").unwrap();
    pattern
        .replace_all(template, |caps: &regex::Captures| {
            let key = &caps[1];
            let mut value = payload;
            for part in key.split('.') {
                let Some(object) = value.as_object() else {
                    return format!("{{{key}}}");
                };
                match object.get(part) {
                    Some(found) => value = found,
                    None => return format!("{{{key}}}"),
                }
            }
            match value {
                Value::Object(map) => {
                    let ordered: BTreeMap<&String, &Value> = map.iter().collect();
                    Value::Object(
                        ordered
                            .into_iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    )
                    .to_string()
                    .chars()
                    .take(2000)
                    .collect()
                }
                Value::Array(_) => value.to_string().chars().take(2000).collect(),
                Value::String(text) => text.clone(),
                other => other.to_string(),
            }
        })
        .into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenReceipts {
    order: VecDeque<String>,
    set: HashSet<String>,
    cap: usize,
}

impl SeenReceipts {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap: cap.max(1),
        }
    }

    fn insert(&mut self, key: &str) -> bool {
        if self.set.contains(key) {
            return false;
        }
        self.order.push_back(key.to_owned());
        self.set.insert(key.to_owned());
        while self.order.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    Accepted,
    Duplicate,
    Auth,
    Other,
}

impl IngestOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Duplicate => "duplicate",
            Self::Auth => "auth",
            Self::Other => "other",
        }
    }
}

struct MSGraphInner {
    config: MSGraphConfig,
    connected: AtomicBool,
    inbound: Mutex<Option<InboundSender>>,
    stop: Mutex<Option<CancellationToken>>,
    bound_addr: Mutex<Option<SocketAddr>>,
    seen: Mutex<SeenReceipts>,
    accepted_count: AtomicU64,
    duplicate_count: AtomicU64,
}

pub struct MSGraphPlatform {
    inner: Arc<MSGraphInner>,
}

impl MSGraphPlatform {
    pub fn new(config: MSGraphConfig) -> Self {
        let cap = config.max_seen_receipts.max(1);
        Self {
            inner: Arc::new(MSGraphInner {
                config,
                connected: AtomicBool::new(false),
                inbound: Mutex::default(),
                stop: Mutex::default(),
                bound_addr: Mutex::default(),
                seen: Mutex::new(SeenReceipts::new(cap)),
                accepted_count: AtomicU64::new(0),
                duplicate_count: AtomicU64::new(0),
            }),
        }
    }

    pub fn config(&self) -> &MSGraphConfig {
        &self.inner.config
    }

    pub fn bound_port(&self) -> Option<u16> {
        self.inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|addr| addr.port())
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn accepted_count(&self) -> u64 {
        self.inner.accepted_count.load(Ordering::Relaxed)
    }

    pub fn duplicate_count(&self) -> u64 {
        self.inner.duplicate_count.load(Ordering::Relaxed)
    }

    pub fn resource_accepted(&self, resource: &str) -> bool {
        if self.inner.config.accepted_resources.is_empty() {
            return true;
        }
        let resource = resource.trim().trim_matches('/');
        for pattern in &self.inner.config.accepted_resources {
            let mut pattern = pattern.trim().trim_matches('/').to_owned();
            if pattern.ends_with('*') {
                pattern = pattern
                    .trim_end_matches('*')
                    .trim_end_matches('/')
                    .to_owned();
            }
            if !pattern.is_empty()
                && (resource == pattern || resource.starts_with(&format!("{pattern}/")))
            {
                return true;
            }
        }
        false
    }

    pub fn verify_client_state(&self, notification: &Value) -> bool {
        let Some(expected) = self.inner.config.client_state.as_deref() else {
            return false;
        };
        let presented = string_or_none(notification.get("clientState")).unwrap_or_default();
        constant_time_eq(presented.as_bytes(), expected.as_bytes())
    }

    pub fn render_prompt(&self, notification: &Value) -> String {
        if !self.inner.config.prompt.is_empty() {
            let payload = json!({
                "notification": notification,
                "resource": notification.get("resource").and_then(Value::as_str).unwrap_or(""),
                "change_type": notification.get("changeType").and_then(Value::as_str).unwrap_or(""),
                "subscription_id": notification.get("subscriptionId").and_then(Value::as_str).unwrap_or(""),
            });
            return render_template(&self.inner.config.prompt, &payload);
        }
        let sorted = sort_json(notification);
        let rendered: String = serde_json::to_string_pretty(&sorted)
            .unwrap_or_default()
            .chars()
            .take(4000)
            .collect();
        format!("Microsoft Graph change notification:\n\n```json\n{rendered}\n```")
    }

    pub fn build_event(&self, notification: &Value) -> MessageEvent {
        let message_id = receipt_key(notification).unwrap_or_else(|| {
            let sorted = sort_json(notification);
            let bytes = serde_json::to_vec(&sorted).unwrap_or_default();
            format!("sha1:{}", crate::codec::hex(&Sha1::digest(&bytes)))
        });
        let subscription = notification
            .get("subscriptionId")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let mut source = SessionSource::new(
            PlatformId::new("msgraph_webhook"),
            format!("msgraph:{subscription}"),
        );
        source.chat_name = Some("msgraph/webhook".to_owned());
        source.chat_type = ChatType::Webhook;
        source.user_id = Some("msgraph".to_owned());
        source.user_name = Some("Microsoft Graph".to_owned());
        source.message_id = Some(message_id.clone());
        let mut event = MessageEvent::text(source, self.render_prompt(notification));
        event.message_type = MessageType::Text;
        event.message_id = Some(message_id);
        event
    }

    /// Classify and schedule one notification; returns its admission outcome.
    pub async fn ingest_notification(&self, raw: &Value) -> IngestOutcome {
        let Some(object) = raw.as_object() else {
            return IngestOutcome::Other;
        };
        if !self.resource_accepted(object.get("resource").and_then(Value::as_str).unwrap_or("")) {
            return IngestOutcome::Other;
        }
        if !self.verify_client_state(raw) {
            return IngestOutcome::Auth;
        }
        let key = receipt_key(raw);
        if let Some(key) = &key {
            let mut seen = self
                .inner
                .seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert(key) {
                return IngestOutcome::Duplicate;
            }
        }
        let event = self.build_event(raw);
        let sender = self
            .inner
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(sender) = sender {
            let _ = sender.send(event).await;
        }
        self.inner.accepted_count.fetch_add(1, Ordering::Relaxed);
        IngestOutcome::Accepted
    }
}

fn sort_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let ordered: BTreeMap<&String, &Value> = map.iter().collect();
            Value::Object(
                ordered
                    .into_iter()
                    .map(|(key, nested)| (key.clone(), sort_json(nested)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json).collect()),
        other => other.clone(),
    }
}

fn receipt_key(notification: &Value) -> Option<String> {
    notification
        .get("id")
        .and_then(|value| match value {
            Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .map(|id| format!("id:{id}"))
}

fn source_ip_allowed(config: &MSGraphConfig, remote: Option<IpAddr>) -> bool {
    if config.source_allowlist_required_but_missing() {
        return false;
    }
    if config.allowed_source_cidrs.is_empty() {
        return true;
    }
    let Some(remote) = remote else {
        return false;
    };
    config
        .allowed_source_cidrs
        .iter()
        .any(|network| network.contains(remote))
}

async fn graph_health(
    State(inner): State<Arc<MSGraphInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if !source_ip_allowed(&inner.config, Some(addr.ip())) {
        return StatusCode::FORBIDDEN.into_response();
    }
    axum::Json(json!({
        "status": "ok",
        "platform": "msgraph_webhook",
        "webhook_path": inner.config.webhook_path,
        "accepted": inner.accepted_count.load(Ordering::Relaxed),
        "duplicates": inner.duplicate_count.load(Ordering::Relaxed),
    }))
    .into_response()
}

async fn graph_validation(
    State(inner): State<Arc<MSGraphInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if !source_ip_allowed(&inner.config, Some(addr.ip())) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(token) = query
        .get("validationToken")
        .filter(|token| !token.is_empty())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/plain")
        .body(axum::body::Body::from(token.clone()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn graph_notification(
    State(inner): State<Arc<MSGraphInner>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    if !source_ip_allowed(&inner.config, Some(addr.ip())) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(token) = query
        .get("validationToken")
        .filter(|token| !token.is_empty())
    {
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body(axum::body::Body::from(token.clone()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    if let Some(length) = headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        && length > inner.config.max_body_bytes
    {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    if body.len() > inner.config.max_body_bytes {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(notifications) = payload.get("value").and_then(Value::as_array) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let platform = MSGraphPlatform {
        inner: inner.clone(),
    };
    let mut counts = [0usize; 4];
    for raw in notifications {
        let outcome = platform.ingest_notification(raw).await;
        match outcome {
            IngestOutcome::Accepted => counts[0] += 1,
            IngestOutcome::Duplicate => counts[1] += 1,
            IngestOutcome::Auth => counts[2] += 1,
            IngestOutcome::Other => counts[3] += 1,
        }
    }
    inner
        .duplicate_count
        .fetch_add(counts[1] as u64, Ordering::Relaxed);
    if counts[0] > 0 || counts[1] > 0 {
        return StatusCode::ACCEPTED.into_response();
    }
    if counts[2] > 0 && counts[3] == 0 {
        return StatusCode::FORBIDDEN.into_response();
    }
    StatusCode::BAD_REQUEST.into_response()
}

#[async_trait]
impl Platform for MSGraphPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("msgraph_webhook")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            max_message_length: None,
            length_unit: LengthUnit::Chars,
            ..PlatformCapabilities::default()
        }
    }

    async fn connect(&self) -> Result<bool> {
        if self.inner.config.client_state.is_none() {
            eprintln!("[msgraph_webhook] Refusing to start without client_state configured");
            return Ok(false);
        }
        if self.inner.config.source_allowlist_required_but_missing() {
            eprintln!(
                "[msgraph_webhook] Refusing to start: binding to {} requires allowed_source_cidrs (or bind loopback)",
                self.inner
                    .config
                    .host
                    .as_deref()
                    .unwrap_or("<all interfaces>")
            );
            return Ok(false);
        }
        let host = self.inner.config.host.as_deref().unwrap_or("0.0.0.0");
        let bind_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let bind = format!("{bind_host}:{}", self.inner.config.port);
        let listener = match TcpListener::bind(&bind).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("[msgraph_webhook] could not bind {bind}: {error}");
                return Ok(false);
            }
        };
        *self
            .inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        let app = Router::new()
            .route(&self.inner.config.health_path, get(graph_health))
            .route(
                &self.inner.config.webhook_path,
                get(graph_validation).post(graph_notification),
            )
            .with_state(self.inner.clone());
        let shutdown = CancellationToken::new();
        *self
            .inner
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shutdown.clone());
        tokio::spawn(async move {
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, service)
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
        eprintln!(
            "[msgraph_webhook] Response for {chat_id} ({} chars)",
            content.len()
        );
        SendResult::ok(None)
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": chat_id, "type": "webhook"})
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "msgraph_webhook",
        "Microsoft Graph webhook",
        PlatformSource::Builtin,
        &[],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = MSGraphConfig::from_extra(&config.extra, &env);
            if parsed.client_state.is_none() {
                eprintln!("[msgraph_webhook] client_state is required");
                return None;
            }
            Some(Box::new(MSGraphPlatform::new(parsed)) as Box<dyn Platform>)
        },
    )
}

#[cfg(test)]
mod tests;
