//! Raft wake-channel adapter, ported from upstream `plugins/platforms/raft/adapter.py`.
//!
//! Runs a loopback HTTP wake endpoint protected by `x-raft-bridge-token`. The bridge owns Raft
//! message bodies and cursors; Hermes only accepts content-free wake hints, injects the fixed
//! escalation prompt into the live gateway session, and exposes a bounded at-most-once activity
//! telemetry queue (`/activity` + `/activity/drain`). Spawning `raft agent bridge` as a child
//! process and host lifecycle telemetry hooks remain documented gaps; the wake/activity HTTP
//! surface, token/body authorization and validation are ported.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::codec::constant_time_eq;
use crate::platform::{
    ChatType, InboundSender, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendResult, SessionSource,
};
use crate::platform_support::{extra_text, extra_usize};
use crate::registry::{PlatformEntry, PlatformSource};

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 0;
pub const DEFAULT_PATH: &str = "/wake";
pub const DEFAULT_RUNTIME_SESSION: &str = "default";
pub const DEFAULT_MAX_BODY_BYTES: usize = 16_384;
pub const DEFAULT_ACTIVITY_QUEUE_CAP: usize = 500;
pub const ACTIVITY_CONTENT_CAP: usize = 4096;
pub const ACTIVITY_EVENT_SCHEMA: &str = "raft-activity.v1";
pub const ACTIVITY_DRAIN_SCHEMA: &str = "raft-activity-drain.v1";
pub const BRIDGE_TOKEN_HEADER: &str = "x-raft-bridge-token";
pub const WAKE_PROMPT: &str = "Raft wake hint received. New Raft messages may be pending. If you have not read the Raft manual in this session, run `raft manual get raft-cli-overview` before using Raft commands.";
const WAKE_ID_KEYS: [&str; 6] = [
    "eventId",
    "attemptId",
    "messageId",
    "delivery_id",
    "wake_id",
    "id",
];
const CONTENT_FIELD_NAMES: [&str; 8] = [
    "body",
    "content",
    "message",
    "messages",
    "preview",
    "snippet",
    "text",
    "transcript",
];
const MAX_SCALAR_LENGTH: usize = 120;
const ACTIVITY_ALLOWED_FIELDS: [&str; 14] = [
    "schema",
    "eventId",
    "sessionId",
    "hookEventName",
    "status",
    "occurredAt",
    "toolName",
    "toolInput",
    "toolOutput",
    "toolInputTruncated",
    "toolOutputTruncated",
    "truncated",
    "errorClass",
    "durationMs",
];

#[derive(Debug, Clone)]
pub struct RaftConfig {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub bridge_token: String,
    pub runtime_session: String,
    pub max_body_bytes: usize,
    pub activity_queue_cap: usize,
}

impl Default for RaftConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            path: DEFAULT_PATH.to_owned(),
            bridge_token: String::new(),
            runtime_session: DEFAULT_RUNTIME_SESSION.to_owned(),
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            activity_queue_cap: DEFAULT_ACTIVITY_QUEUE_CAP,
        }
    }
}

impl RaftConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let path =
            extra_text(extra, "path", "RAFT_PATH", env).unwrap_or_else(|| defaults.path.clone());
        let path = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        Self {
            host: extra_text(extra, "host", "RAFT_HOST", env).unwrap_or(defaults.host),
            port: extra_text(extra, "port", "RAFT_PORT", env)
                .and_then(|raw| raw.parse::<u16>().ok())
                .unwrap_or(defaults.port),
            path,
            bridge_token: extra
                .get("bridge_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    env("RAFT_BRIDGE_TOKEN")
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or_default(),
            runtime_session: extra
                .get("runtime_session")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    env("RAFT_RUNTIME_SESSION")
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty())
                })
                .unwrap_or_else(|| defaults.runtime_session.clone()),
            max_body_bytes: extra_usize(
                extra,
                "max_body_bytes",
                "RAFT_MAX_BODY_BYTES",
                defaults.max_body_bytes,
                env,
            ),
            activity_queue_cap: extra_usize(
                extra,
                "activity_queue_cap",
                "RAFT_ACTIVITY_QUEUE_CAP",
                defaults.activity_queue_cap,
                env,
            ),
        }
    }
}

/// Recursively detect any content-bearing field (wake hints must stay content-free).
pub fn has_content_field(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, nested)| {
            CONTENT_FIELD_NAMES.contains(&key.trim().to_ascii_lowercase().as_str())
                || has_content_field(nested)
        }),
        Value::Array(items) => items.iter().any(has_content_field),
        _ => false,
    }
}

fn safe_scalar(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.is_empty() || text.chars().count() > MAX_SCALAR_LENGTH {
        return None;
    }
    let allowed = Regex::new(r"^[a-zA-Z0-9._:@/ -]+$").unwrap();
    allowed.is_match(text).then(|| text.to_owned())
}

fn duration_ms(value: &Value) -> Option<u64> {
    if value.is_boolean() {
        return None;
    }
    let number = value.as_f64()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    Some(number as u64)
}

pub fn make_activity_event(
    hook_event_name: &str,
    session_id: Option<&str>,
    status: &str,
    tool_name: Option<&str>,
    tool_input: Option<&Value>,
    tool_output: Option<&Value>,
) -> Value {
    let mut event = json!({
        "schema": ACTIVITY_EVENT_SCHEMA,
        "eventId": format!("hermes-{}", uuid::Uuid::new_v4()),
        "sessionId": session_id
            .and_then(|value| safe_scalar(&Value::String(value.to_owned())))
            .unwrap_or_else(|| "unknown".to_owned()),
        "hookEventName": hook_event_name,
        "status": if status == "error" { "error" } else { "ok" },
        "occurredAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    if let Some(tool) = tool_name.and_then(|value| safe_scalar(&Value::String(value.to_owned()))) {
        event["toolName"] = json!(tool);
    }
    for (key, raw) in [("toolInput", tool_input), ("toolOutput", tool_output)] {
        let Some(raw) = raw else { continue };
        let text = raw
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| raw.to_string());
        if text.is_empty() {
            continue;
        }
        let truncated: String = text.chars().take(ACTIVITY_CONTENT_CAP).collect();
        let was_truncated = text.chars().count() > ACTIVITY_CONTENT_CAP;
        event[key] = json!(truncated);
        if was_truncated {
            event["truncated"] = json!(true);
            event[format!("{key}Truncated")] = json!(true);
        }
    }
    event
}

/// Validate and normalize one incoming activity event (upstream `_validate_activity_event`).
pub fn validate_activity_event(value: &Value) -> std::result::Result<Value, String> {
    let Some(object) = value.as_object() else {
        return Err("activity event must be an object".to_owned());
    };
    if object.get("schema").and_then(Value::as_str) != Some(ACTIVITY_EVENT_SCHEMA) {
        return Err("unsupported activity event schema".to_owned());
    }
    for key in object.keys() {
        if !ACTIVITY_ALLOWED_FIELDS.contains(&key.as_str()) {
            return Err(format!("activity event field {key} is not allowed"));
        }
    }
    for key in ["eventId", "sessionId", "hookEventName", "occurredAt"] {
        if object.get(key).and_then(safe_scalar).is_none() {
            return Err(format!(
                "activity event {key} must be a safe non-empty string"
            ));
        }
    }
    if !matches!(
        object.get("status").and_then(Value::as_str),
        Some("ok" | "error")
    ) {
        return Err("activity event status must be ok|error".to_owned());
    }
    for key in ["toolName", "errorClass"] {
        if let Some(value) = object.get(key)
            && !value.is_null()
            && safe_scalar(value).is_none()
        {
            return Err(format!("activity event {key} must be a safe string"));
        }
    }
    if let Some(value) = object.get("durationMs")
        && !value.is_null()
        && duration_ms(value).is_none()
    {
        return Err("activity event durationMs must be a non-negative number".to_owned());
    }
    for key in ["truncated", "toolInputTruncated", "toolOutputTruncated"] {
        if let Some(value) = object.get(key)
            && !value.is_null()
            && !value.is_boolean()
        {
            return Err(format!("activity event {key} must be a boolean"));
        }
    }
    let mut event = object.clone();
    if event
        .get("durationMs")
        .is_some_and(|value| !value.is_null())
    {
        let normalized = duration_ms(event.get("durationMs").unwrap()).unwrap_or(0);
        event.insert("durationMs".into(), json!(normalized));
    }
    for key in ["toolInput", "toolOutput"] {
        if let Some(content) = event.get(key) {
            if content.is_null() {
                continue;
            }
            let Some(text) = content.as_str() else {
                return Err(format!("activity event {key} must be a string"));
            };
            if text.chars().count() > ACTIVITY_CONTENT_CAP {
                let truncated: String = text.chars().take(ACTIVITY_CONTENT_CAP).collect();
                event.insert(key.into(), json!(truncated));
                event.insert("truncated".into(), json!(true));
                event.insert(format!("{key}Truncated"), json!(true));
            }
        }
    }
    Ok(Value::Object(event))
}

/// Bounded at-most-once activity queue.
pub struct ActivityQueue {
    cap: usize,
    events: Mutex<VecDeque<Value>>,
    dropped: Mutex<usize>,
}

impl ActivityQueue {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            events: Mutex::new(VecDeque::new()),
            dropped: Mutex::new(0),
        }
    }

    pub fn push(&self, event: &Value) -> std::result::Result<(), String> {
        let validated = validate_activity_event(event)?;
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.push_back(validated);
        let mut dropped = self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while events.len() > self.cap {
            events.pop_front();
            *dropped += 1;
        }
        Ok(())
    }

    pub fn drain(&self, max_events: usize) -> Value {
        let limit = max_events.max(1);
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let take = limit.min(events.len());
        let drained: Vec<Value> = events.drain(..take).collect();
        let dropped = std::mem::take(
            &mut *self
                .dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        json!({"schema": ACTIVITY_DRAIN_SCHEMA, "events": drained, "dropped": dropped})
    }

    pub fn size(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

struct RaftInner {
    config: RaftConfig,
    connected: AtomicBool,
    inbound: Mutex<Option<InboundSender>>,
    activity: ActivityQueue,
    stop: Mutex<Option<CancellationToken>>,
    bound_addr: Mutex<Option<std::net::SocketAddr>>,
}

pub struct RaftPlatform {
    inner: Arc<RaftInner>,
}

impl RaftPlatform {
    pub fn new(mut config: RaftConfig) -> Self {
        if config.bridge_token.trim().is_empty() {
            config.bridge_token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
        }
        let cap = config.activity_queue_cap.max(1);
        Self {
            inner: Arc::new(RaftInner {
                config,
                connected: AtomicBool::new(false),
                inbound: Mutex::default(),
                activity: ActivityQueue::new(cap),
                stop: Mutex::default(),
                bound_addr: Mutex::default(),
            }),
        }
    }

    pub fn config(&self) -> &RaftConfig {
        &self.inner.config
    }

    pub fn bridge_token(&self) -> &str {
        &self.inner.config.bridge_token
    }

    pub fn queue_activity(&self, event: Value) -> std::result::Result<(), String> {
        self.inner.activity.push(&event)
    }

    pub fn drain_activity(&self, max: usize) -> Value {
        self.inner.activity.drain(max)
    }

    pub fn activity_size(&self) -> usize {
        self.inner.activity.size()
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
}

fn authorized(inner: &RaftInner, headers: &HeaderMap) -> bool {
    let expected = inner.config.bridge_token.as_bytes();
    if expected.is_empty() {
        return false;
    }
    let presented = headers
        .get(BRIDGE_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    constant_time_eq(presented.as_bytes(), expected)
}

async fn raft_health(State(inner): State<Arc<RaftInner>>) -> Response {
    axum::Json(json!({
        "status": "ok",
        "platform": "raft",
        "runtimeSession": inner.config.runtime_session,
        "activity": {
            "queueSize": inner.activity.size(),
            "endpoint": "/activity",
            "drainEndpoint": "/activity/drain",
        }
    }))
    .into_response()
}

async fn raft_wake(
    State(inner): State<Arc<RaftInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&inner, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "error": "unauthorized"})),
        )
            .into_response();
    }
    if body.len() > inner.config.max_body_bytes {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(json!({"ok": false, "error": "payload_too_large"})),
        )
            .into_response();
    }
    let payload: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"ok": false, "error": "invalid_json"})),
                )
                    .into_response();
            }
        }
    };
    let Some(object) = payload.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": "invalid_payload"})),
        )
            .into_response();
    };
    if has_content_field(&payload) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": "content_not_allowed"})),
        )
            .into_response();
    }
    let sender = inner
        .inbound
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(sender) = sender else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "ok": false,
                "error": "not_ready",
                "runtimeSession": inner.config.runtime_session,
            })),
        )
            .into_response();
    };
    let delivery_id = WAKE_ID_KEYS
        .iter()
        .find_map(|key| object.get(*key))
        .and_then(|value| match value {
            Value::String(text) if !text.is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| format!("raft-wake-{}", crate::platform_support::now_millis()));
    let mut source = SessionSource::new(
        PlatformId::new("raft"),
        inner.config.runtime_session.clone(),
    );
    source.chat_name = Some("Raft channel".to_owned());
    source.chat_type = ChatType::Dm;
    source.user_id = Some("raft-bridge".to_owned());
    source.user_name = Some("Raft Bridge".to_owned());
    let mut event = MessageEvent::text(source, WAKE_PROMPT);
    event.message_type = MessageType::Text;
    event.message_id = Some(delivery_id);
    if sender.send(event).await.is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "ok": false,
                "error": "not_ready",
                "runtimeSession": inner.config.runtime_session,
            })),
        )
            .into_response();
    }
    (
        StatusCode::ACCEPTED,
        axum::Json(json!({"ok": true, "runtimeSession": inner.config.runtime_session})),
    )
        .into_response()
}

async fn raft_activity(
    State(inner): State<Arc<RaftInner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&inner, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "error": "unauthorized"})),
        )
            .into_response();
    }
    if body.len() > inner.config.max_body_bytes {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(json!({"ok": false, "error": "payload_too_large"})),
        )
            .into_response();
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": "invalid_json"})),
        )
            .into_response();
    };
    match inner.activity.push(&value) {
        Ok(()) => (StatusCode::ACCEPTED, axum::Json(json!({"ok": true}))).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": error})),
        )
            .into_response(),
    }
}

async fn raft_activity_drain(
    State(inner): State<Arc<RaftInner>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if !authorized(&inner, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"ok": false, "error": "unauthorized"})),
        )
            .into_response();
    }
    let max = query
        .get("max")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(200);
    axum::Json(inner.activity.drain(max)).into_response()
}

#[async_trait]
impl Platform for RaftPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("raft")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::default()
    }

    async fn connect(&self) -> Result<bool> {
        let bind = format!("{}:{}", self.inner.config.host, self.inner.config.port);
        let listener = TcpListener::bind(&bind)
            .await
            .with_context(|| format!("bind Raft wake endpoint on {bind}"))?;
        *self
            .inner
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener.local_addr().ok();
        let path = self.inner.config.path.clone();
        let app = Router::new()
            .route("/health", get(raft_health))
            .route(&path, post(raft_wake))
            .route("/activity", post(raft_activity))
            .route("/activity/drain", get(raft_activity_drain))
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
        _chat_id: &str,
        _content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        SendResult::ok(None)
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        json!({"name": format!("raft/{chat_id}"), "type": "raft"})
    }
}

pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "raft",
        "Raft",
        PlatformSource::Builtin,
        &["RAFT_PROFILE"],
        |config: &PlatformConfig| {
            let env = |name: &str| hermes_config::credentials::get(name);
            let parsed = RaftConfig::from_extra(&config.extra, &env);
            Some(Box::new(RaftPlatform::new(parsed)) as Box<dyn Platform>)
        },
    )
}

#[cfg(test)]
mod tests;
