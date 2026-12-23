//! Outbound hooks webhooks, ported from upstream `agent/outbound_webhooks.py`.
//!
//! `hooks.outbound` entries become notify-only callbacks: JSON POSTs signed with
//! `X-Hermes-Signature-256: sha256=<hex>` over the raw body, bounded retries (transport/5xx only,
//! never following redirects), a bounded in-process queue and one worker.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc};

use crate::codec::hmac_sha256;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 10;
pub const MAX_TIMEOUT_SECONDS: u64 = 60;
pub const MAX_DELIVERY_ATTEMPTS: usize = 2;
pub const RETRY_BACKOFF_SECONDS: u64 = 1;
pub const QUEUE_MAX_SIZE: usize = 256;

/// Upstream `VALID_HOOKS` (shared with shell hooks).
pub const VALID_HOOKS: [&str; 50] = [
    "agent_loop_stopped",
    "api_request_error",
    "gateway_platform_event",
    "kanban_task_blocked",
    "kanban_task_claimed",
    "kanban_task_completed",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_interim_message",
    "on_kanban_dispatch_tick",
    "on_kanban_task_updated",
    "on_kanban_worker_exited",
    "on_kanban_worker_spawned",
    "on_kanban_worker_stale_claim",
    "on_room_member_activity",
    "on_session_delete",
    "on_session_end",
    "on_session_finalize",
    "on_session_open",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_session_reset",
    "on_session_start",
    "on_skill_lifecycle",
    "on_stream_delta",
    "on_stream_end",
    "on_stream_start",
    "post_api_request",
    "post_approval_response",
    "post_auxiliary_call",
    "post_compaction",
    "post_curator_run",
    "post_gateway_admission",
    "post_llm_call",
    "post_tool_call",
    "pre_api_request",
    "pre_approval_request",
    "pre_auxiliary_call",
    "pre_command",
    "pre_gateway_dispatch",
    "pre_llm_call",
    "pre_tool_call",
    "pre_transcription",
    "pre_verify",
    "subagent_start",
    "subagent_stop",
    "transform_api_error_classification",
    "transform_llm_output",
    "transform_terminal_output",
    "transform_tool_result",
];

const TOP_LEVEL_KEYS: [&str; 6] = [
    "tool_name",
    "args",
    "session_id",
    "parent_session_id",
    "task_id",
    "tool_call_id",
];

fn is_tool_event(event: &str) -> bool {
    matches!(event, "pre_tool_call" | "post_tool_call")
}

#[derive(Debug, Clone)]
pub struct OutboundWebhookTarget {
    pub url: String,
    pub events: Vec<String>,
    pub name: String,
    pub secret: Option<String>,
    pub matcher: Option<String>,
    pub timeout: u64,
    compiled_matcher: Option<Regex>,
}

impl OutboundWebhookTarget {
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.url
        } else {
            &self.name
        }
    }

    pub fn matches_tool(&self, tool_name: Option<&str>) -> bool {
        let Some(matcher) = self.matcher.as_deref() else {
            return true;
        };
        let Some(tool_name) = tool_name else {
            return false;
        };
        if let Some(regex) = &self.compiled_matcher {
            regex
                .find(tool_name)
                .is_some_and(|matched| matched.start() == 0 && matched.end() == tool_name.len())
        } else {
            tool_name == matcher
        }
    }
}

/// Parse `hooks.outbound` without registering anything. Malformed entries are skipped.
pub fn iter_configured_targets(
    config: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<OutboundWebhookTarget> {
    let Some(entries) = config
        .get("hooks")
        .and_then(|hooks| hooks.get("outbound"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| parse_single_target(entry, env))
        .collect()
}

fn parse_single_target(
    raw: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<OutboundWebhookTarget> {
    let entry = raw.as_object()?;
    let url = entry.get("url")?.as_str()?.trim();
    let lower = url.to_ascii_lowercase();
    if url.is_empty() || !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    let events: Vec<String> = entry
        .get("events")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|event| VALID_HOOKS.contains(event))
        .map(str::to_owned)
        .collect();
    if events.is_empty() {
        return None;
    }
    let mut matcher = entry
        .get("matcher")
        .and_then(Value::as_str)
        .map(|matcher| matcher.trim().to_owned())
        .filter(|matcher| !matcher.is_empty());
    if matcher.is_some() && !events.iter().any(|event| is_tool_event(event)) {
        matcher = None;
    }
    let timeout = entry
        .get("timeout")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|float| float as i64))
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS as i64)
        .clamp(1, MAX_TIMEOUT_SECONDS as i64) as u64;
    let secret = match entry
        .get("secret_env")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Some(name) => env(name).filter(|value| !value.is_empty()),
        None => entry
            .get("secret")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    };
    let compiled_matcher = matcher
        .as_ref()
        .and_then(|pattern| Regex::new(pattern).ok());
    Some(OutboundWebhookTarget {
        url: url.to_owned(),
        events,
        name: entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned(),
        secret,
        matcher,
        timeout,
        compiled_matcher,
    })
}

/// Build the wire body: shell-hooks stdin shape plus delivery metadata.
pub fn serialize_payload(
    event: &str,
    kwargs: &Map<String, Value>,
    delivery_id: &str,
    profile: &str,
    timestamp: &str,
) -> Vec<u8> {
    let tool_input = kwargs
        .get("args")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let mut extra = Map::new();
    for (key, value) in kwargs {
        if !TOP_LEVEL_KEYS.contains(&key.as_str()) {
            extra.insert(key.clone(), value.clone());
        }
    }
    let payload = json!({
        "hook_event_name": event,
        "profile": profile,
        "tool_name": kwargs.get("tool_name").cloned().unwrap_or(Value::Null),
        "tool_input": tool_input,
        "session_id": kwargs.get("session_id").or_else(|| kwargs.get("parent_session_id")).and_then(Value::as_str).unwrap_or(""),
        "cwd": std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default(),
        "extra": extra,
        "delivery_id": delivery_id,
        "timestamp": timestamp,
    });
    serde_json::to_vec(&payload).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundDelivery {
    pub url: String,
    pub label: String,
    pub event: String,
    pub body: Vec<u8>,
    pub timeout: u64,
    pub signed: bool,
}

impl OutboundDelivery {
    pub fn headers(&self, secret: Option<&str>) -> Vec<(String, String)> {
        let delivery_id = serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|value| {
                value
                    .get("delivery_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "User-Agent".to_owned(),
                "Hermes-Agent-Outbound-Webhook".to_owned(),
            ),
            ("X-Hermes-Event".to_owned(), self.event.clone()),
            ("X-Hermes-Delivery".to_owned(), delivery_id),
        ];
        if let Some(secret) = secret.filter(|_| self.signed) {
            let digest = crate::codec::hex(&hmac_sha256(secret.as_bytes(), &self.body));
            headers.push((
                "X-Hermes-Signature-256".to_owned(),
                format!("sha256={digest}"),
            ));
        }
        headers
    }
}

pub fn build_delivery(
    event: &str,
    target: &OutboundWebhookTarget,
    body: Vec<u8>,
) -> OutboundDelivery {
    OutboundDelivery {
        url: target.url.clone(),
        label: target.label().to_owned(),
        event: event.to_owned(),
        body,
        timeout: target.timeout,
        signed: target.secret.is_some(),
    }
}

pub fn safe_mode_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(
        env("HERMES_SAFE_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryOutcome {
    pub url: String,
    pub label: String,
    pub event: String,
    pub success: bool,
    pub status: Option<u16>,
    pub attempts: usize,
    pub error: Option<String>,
}

pub struct OutboundWebhookDispatcher {
    targets: Vec<OutboundWebhookTarget>,
    client: reqwest::Client,
    queue: Mutex<Option<mpsc::Sender<QueuedDelivery>>>,
    pending: Arc<AtomicUsize>,
    notify: Arc<Notify>,
    profile: String,
    safe_mode: bool,
}

struct QueuedDelivery {
    delivery: OutboundDelivery,
    secret: Option<String>,
}

impl OutboundWebhookDispatcher {
    pub fn new(
        targets: Vec<OutboundWebhookTarget>,
        profile: impl Into<String>,
        safe_mode: bool,
    ) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let pending = Arc::new(AtomicUsize::new(0));
        let notify = Arc::new(Notify::new());
        let (sender, mut receiver) = mpsc::channel::<QueuedDelivery>(QUEUE_MAX_SIZE);
        let worker_client = client.clone();
        let worker_pending = Arc::clone(&pending);
        let worker_notify = Arc::clone(&notify);
        tokio::spawn(async move {
            while let Some(queued) = receiver.recv().await {
                let _ = deliver_with_client(
                    &worker_client,
                    &queued.delivery,
                    queued.secret.as_deref(),
                )
                .await;
                worker_pending.fetch_sub(1, Ordering::SeqCst);
                worker_notify.notify_waiters();
            }
        });
        Self {
            targets,
            client,
            queue: Mutex::new(Some(sender)),
            pending,
            notify,
            profile: profile.into(),
            safe_mode,
        }
    }

    pub fn targets(&self) -> &[OutboundWebhookTarget] {
        &self.targets
    }

    /// Queue deliveries for one event; returns the number enqueued. Never blocks agent flow.
    pub fn enqueue_event(&self, event: &str, kwargs: &Map<String, Value>) -> usize {
        if self.safe_mode {
            return 0;
        }
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let mut count = 0;
        for target in &self.targets {
            if !target.events.iter().any(|name| name == event) {
                continue;
            }
            if is_tool_event(event)
                && !target.matches_tool(kwargs.get("tool_name").and_then(Value::as_str))
            {
                continue;
            }
            let delivery_id = uuid::Uuid::new_v4().simple().to_string();
            let body = serialize_payload(event, kwargs, &delivery_id, &self.profile, &timestamp);
            let delivery = build_delivery(event, target, body);
            let sender = self
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let Some(sender) = sender else {
                continue;
            };
            self.pending.fetch_add(1, Ordering::SeqCst);
            match sender.try_send(QueuedDelivery {
                delivery,
                secret: target.secret.clone(),
            }) {
                Ok(()) => count += 1,
                Err(_) => {
                    self.pending.fetch_sub(1, Ordering::SeqCst);
                    eprintln!(
                        "[outbound_webhook] queue full ({QUEUE_MAX_SIZE} pending) — dropping {event} for {}",
                        target.label()
                    );
                }
            }
        }
        count
    }

    /// Wait until every queued delivery finished.
    pub async fn flush(&self) {
        loop {
            if self.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            let notified = self.notify.notified();
            if self.pending.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Deliver one event synchronously to all matching targets (used by tests and `hooks test`).
    pub async fn dispatch_now(
        &self,
        event: &str,
        kwargs: &Map<String, Value>,
    ) -> Vec<DeliveryOutcome> {
        if self.safe_mode {
            return Vec::new();
        }
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let mut outcomes = Vec::new();
        for target in &self.targets {
            if !target.events.iter().any(|name| name == event) {
                continue;
            }
            if is_tool_event(event)
                && !target.matches_tool(kwargs.get("tool_name").and_then(Value::as_str))
            {
                continue;
            }
            let delivery_id = uuid::Uuid::new_v4().simple().to_string();
            let body = serialize_payload(event, kwargs, &delivery_id, &self.profile, &timestamp);
            let delivery = build_delivery(event, target, body);
            outcomes.push(
                deliver_with_client(&self.client, &delivery, target.secret.as_deref()).await,
            );
        }
        outcomes
    }
}

/// POST one delivery with bounded retries: transport errors and 5xx retry once; 3xx/4xx are final.
pub async fn deliver_with_client(
    client: &reqwest::Client,
    delivery: &OutboundDelivery,
    secret: Option<&str>,
) -> DeliveryOutcome {
    let headers = delivery.headers(secret);
    let mut last_error = String::new();
    let mut last_status = None;
    for attempt in 1..=MAX_DELIVERY_ATTEMPTS {
        let mut request = client
            .post(&delivery.url)
            .timeout(Duration::from_secs(delivery.timeout))
            .body(delivery.body.clone());
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                last_status = Some(status);
                if (200..300).contains(&status) {
                    return DeliveryOutcome {
                        url: delivery.url.clone(),
                        label: delivery.label.clone(),
                        event: delivery.event.clone(),
                        success: true,
                        status: Some(status),
                        attempts: attempt,
                        error: None,
                    };
                }
                last_error = format!("HTTP {status}");
                if (300..500).contains(&status) {
                    return DeliveryOutcome {
                        url: delivery.url.clone(),
                        label: delivery.label.clone(),
                        event: delivery.event.clone(),
                        success: false,
                        status: Some(status),
                        attempts: attempt,
                        error: Some(last_error),
                    };
                }
            }
            Err(error) => {
                last_error = error.to_string();
            }
        }
        if attempt < MAX_DELIVERY_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs(RETRY_BACKOFF_SECONDS * attempt as u64)).await;
        }
    }
    DeliveryOutcome {
        url: delivery.url.clone(),
        label: delivery.label.clone(),
        event: delivery.event.clone(),
        success: false,
        status: last_status,
        attempts: MAX_DELIVERY_ATTEMPTS,
        error: Some(last_error),
    }
}
