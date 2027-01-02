//! Network delivery seam for MCP supervisor snapshot push events.
//!
//! [`super::snapshot_hub::SnapshotHub`] is an in-process callback registry; dashboards and remote
//! supervisors also need a network delivery path. This module adds an injectable
//! [`SnapshotHttpTransport`], a validated webhook-style endpoint configuration, bounded retry with
//! injectable sleep/backoff, and [`subscribe_snapshot_delivery`] to forward hub events to a sink.
//! No real HTTP is performed by the default trait implementations in tests; the seam is pure so
//! delivery semantics (retryable statuses, attempt bounds, redaction, history) are deterministic.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::content::sanitize_error;
use super::snapshot_hub::{SnapshotEvent, SnapshotHub, SnapshotSubscription};

pub const DEFAULT_DELIVERY_MAX_ATTEMPTS: usize = 3;
pub const DEFAULT_DELIVERY_BASE_BACKOFF: Duration = Duration::from_millis(100);
pub const DEFAULT_DELIVERY_MAX_BACKOFF: Duration = Duration::from_secs(5);
pub const MAX_DELIVERY_ATTEMPTS: usize = 10;
pub const MAX_DELIVERY_HISTORY: usize = 32;
const MAX_AUTH_TOKEN_CHARS: usize = 4096;
const MAX_ERROR_CHARS: usize = 240;

/// Validated webhook delivery settings. `auth_token` is never printed by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotDeliveryConfig {
    pub endpoint: String,
    pub auth_token: Option<String>,
    pub max_attempts: usize,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl fmt::Debug for SnapshotDeliveryConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnapshotDeliveryConfig")
            .field("endpoint", &self.endpoint)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .field("max_attempts", &self.max_attempts)
            .field("base_backoff", &self.base_backoff)
            .field("max_backoff", &self.max_backoff)
            .finish()
    }
}

impl SnapshotDeliveryConfig {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            auth_token: None,
            max_attempts: DEFAULT_DELIVERY_MAX_ATTEMPTS,
            base_backoff: DEFAULT_DELIVERY_BASE_BACKOFF,
            max_backoff: DEFAULT_DELIVERY_MAX_BACKOFF,
        }
    }

    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        self.auth_token = Some(token.into());
        self
    }

    pub fn with_retry(mut self, max_attempts: usize, base: Duration, max: Duration) -> Self {
        self.max_attempts = max_attempts;
        self.base_backoff = base;
        self.max_backoff = max;
        self
    }

    /// Endpoint must be an absolute http(s) URL without credentials/query/fragment; plain `http`
    /// is only accepted for loopback hosts so bearer tokens never travel in clear text off-box.
    pub fn validate(&self) -> Result<(), String> {
        let raw = self.endpoint.trim();
        if raw.is_empty() || raw.chars().count() > 2048 || raw.chars().any(char::is_control) {
            return Err("snapshot delivery endpoint is empty or invalid".to_owned());
        }
        let parsed = reqwest::Url::parse(raw)
            .map_err(|_| "snapshot delivery endpoint must be a valid URL".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("snapshot delivery endpoint must use http or https".to_owned());
        }
        if parsed.host_str().is_none_or(str::is_empty) {
            return Err("snapshot delivery endpoint must include a host".to_owned());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("snapshot delivery endpoint must not include credentials".to_owned());
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(
                "snapshot delivery endpoint must not include a query or fragment".to_owned(),
            );
        }
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
        if parsed.scheme() == "http" && !loopback {
            return Err(
                "snapshot delivery endpoint must use https unless it targets loopback".to_owned(),
            );
        }
        if let Some(token) = self.auth_token.as_deref()
            && (token.trim().is_empty()
                || token.chars().count() > MAX_AUTH_TOKEN_CHARS
                || token.chars().any(char::is_control))
        {
            return Err("snapshot delivery auth token is empty or invalid".to_owned());
        }
        if self.max_attempts == 0 || self.max_attempts > MAX_DELIVERY_ATTEMPTS {
            return Err(format!(
                "snapshot delivery max_attempts must be between 1 and {MAX_DELIVERY_ATTEMPTS}"
            ));
        }
        if self.base_backoff > self.max_backoff {
            return Err("snapshot delivery base_backoff must not exceed max_backoff".to_owned());
        }
        if self.max_backoff > Duration::from_secs(60) {
            return Err("snapshot delivery max_backoff must not exceed 60s".to_owned());
        }
        Ok(())
    }

    /// Deterministic exponential backoff for retry `attempt` (1-based), capped at max_backoff.
    pub fn backoff_for(&self, attempt: usize) -> Duration {
        let base = self.base_backoff.as_secs_f64().max(0.0);
        let max = self.max_backoff.as_secs_f64().max(base);
        let factor = 2.0_f64.powi(attempt.saturating_sub(1).min(20) as i32);
        Duration::from_secs_f64((base * factor).min(max))
    }
}

/// One outgoing delivery request.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotDeliveryRequest {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl fmt::Debug for SnapshotDeliveryRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: BTreeMap<&str, &str> = self
            .headers
            .iter()
            .map(|(key, value)| {
                let shown = if key.eq_ignore_ascii_case("authorization") {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (key.as_str(), shown)
            })
            .collect();
        formatter
            .debug_struct("SnapshotDeliveryRequest")
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Response returned by a transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDeliveryResponse {
    pub status: u16,
    pub body: Option<String>,
}

/// Injectable network transport seam; tests use a scripted fake, production code injects an HTTP
/// client (for example `reqwest` in a blocking thread).
pub trait SnapshotHttpTransport: Send + Sync {
    fn post(&self, request: &SnapshotDeliveryRequest) -> Result<SnapshotDeliveryResponse, String>;
}

/// Injectable retry sleeper so tests never sleep.
pub trait SnapshotRetrySleeper: Send + Sync {
    fn sleep(&self, duration: Duration);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSnapshotRetrySleeper;

impl SnapshotRetrySleeper for SystemSnapshotRetrySleeper {
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Build the bounded JSON body delivered for one snapshot event.
pub fn snapshot_delivery_payload(event: &SnapshotEvent) -> Value {
    json!({
        "type": "mcp.snapshot",
        "version": 1,
        "event": event.to_json(),
    })
}

/// Production HTTP transport backed by `reqwest::blocking::Client`. Redirects are never followed
/// (so bearer tokens cannot be replayed to another origin), bodies and errors are bounded, and
/// the client is injectable for tests/embedders.
#[derive(Clone)]
pub struct ReqwestSnapshotTransport {
    client: reqwest::blocking::Client,
    timeout: Duration,
}

impl fmt::Debug for ReqwestSnapshotTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReqwestSnapshotTransport")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl ReqwestSnapshotTransport {
    /// Build a client with a bounded total timeout and no redirect following.
    pub fn new(timeout: Duration) -> Result<Self, String> {
        let timeout = timeout.clamp(Duration::from_millis(50), Duration::from_secs(120));
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                bounded_error(&format!("could not build snapshot HTTP client: {error}"))
            })?;
        Ok(Self { client, timeout })
    }

    /// Wrap an existing blocking client (tests/embedders); `timeout` bounds each request.
    pub fn with_client(client: reqwest::blocking::Client, timeout: Duration) -> Self {
        Self {
            client,
            timeout: timeout.clamp(Duration::from_millis(50), Duration::from_secs(120)),
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl SnapshotHttpTransport for ReqwestSnapshotTransport {
    fn post(&self, request: &SnapshotDeliveryRequest) -> Result<SnapshotDeliveryResponse, String> {
        let mut builder = self
            .client
            .post(&request.url)
            .timeout(self.timeout)
            .body(request.body.clone());
        for (name, value) in &request.headers {
            let header_name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|error| {
                    bounded_error(&format!("invalid delivery header name: {error}"))
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                bounded_error(&format!("invalid delivery header value: {error}"))
            })?;
            builder = builder.header(header_name, header_value);
        }
        let response = builder.send().map_err(|error| {
            let message = if error.is_timeout() {
                "snapshot delivery request timed out".to_owned()
            } else {
                format!("snapshot delivery request failed: {error}")
            };
            bounded_error(&message)
        })?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .ok()
            .map(|text| text.chars().take(512).collect::<String>());
        Ok(SnapshotDeliveryResponse { status, body })
    }
}

/// Wire encoding for the streaming delivery bindings (SSE / WebSocket) that servers can expose
/// for supervisor push events. Pure framing so transports stay injectable and testable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotStreamMode {
    Sse,
    WebSocket,
}

/// Encode one snapshot event as an SSE frame (`event: mcp.snapshot` + JSON `data`) or a
/// WebSocket text frame (the same JSON payload).
pub fn encode_snapshot_frame(mode: SnapshotStreamMode, event: &SnapshotEvent) -> String {
    let payload = snapshot_delivery_payload(event);
    match mode {
        SnapshotStreamMode::Sse => format!("event: mcp.snapshot\ndata: {payload}\n\n"),
        SnapshotStreamMode::WebSocket => payload.to_string(),
    }
}

/// Forward hub events into a bounded broadcast channel of pre-encoded SSE/WebSocket frames.
/// Typical server bindings await `receiver.recv()` from an SSE/WebSocket handler; dropping the
/// returned subscription unregisters the forwarding callback.
pub fn subscribe_snapshot_frames(
    hub: &Arc<SnapshotHub>,
    mode: SnapshotStreamMode,
    capacity: usize,
) -> (
    tokio::sync::broadcast::Receiver<String>,
    SnapshotSubscription,
) {
    subscribe_snapshot_frames_filtered(hub, mode, capacity, |_| true)
}

/// Like [`subscribe_snapshot_frames`], but only encodes and forwards events matching `filter`
/// (for example a dashboard stream bound to one profile). Filtering happens before channel
/// insertion so unrelated profile events never consume the bounded buffer.
pub fn subscribe_snapshot_frames_filtered<F>(
    hub: &Arc<SnapshotHub>,
    mode: SnapshotStreamMode,
    capacity: usize,
    filter: F,
) -> (
    tokio::sync::broadcast::Receiver<String>,
    SnapshotSubscription,
)
where
    F: Fn(&SnapshotEvent) -> bool + Send + Sync + 'static,
{
    let (sender, receiver) = tokio::sync::broadcast::channel(capacity.clamp(1, 1024));
    let subscription = hub.subscribe(Arc::new(move |event| {
        if filter(event) {
            let _ = sender.send(encode_snapshot_frame(mode, event));
        }
    }));
    (receiver, subscription)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotDeliveryOutcome {
    Delivered { attempts: usize, status: u16 },
    Failed { attempts: usize, error: String },
}

impl SnapshotDeliveryOutcome {
    pub fn attempts(&self) -> usize {
        match self {
            Self::Delivered { attempts, .. } | Self::Failed { attempts, .. } => *attempts,
        }
    }

    pub fn is_delivered(&self) -> bool {
        matches!(self, Self::Delivered { .. })
    }
}

/// Bounded one-line delivery history record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDeliveryRecord {
    pub server_name: String,
    pub change: String,
    pub delivered: bool,
    pub attempts: usize,
    pub status: Option<u16>,
    pub error: Option<String>,
}

/// Injectable snapshot delivery sink.
pub trait SnapshotDeliverySink: Send + Sync {
    fn deliver(&self, event: &SnapshotEvent) -> SnapshotDeliveryOutcome;
}

fn bounded_error(error: &str) -> String {
    let sanitized = sanitize_error(error);
    if sanitized.trim().is_empty() {
        "error".to_owned()
    } else {
        sanitized.chars().take(MAX_ERROR_CHARS).collect()
    }
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || (500..=599).contains(&status)
}

/// Webhook-style snapshot sink with bounded retries and a bounded delivery history.
pub struct WebhookSnapshotSink {
    transport: Arc<dyn SnapshotHttpTransport>,
    config: SnapshotDeliveryConfig,
    sleeper: Arc<dyn SnapshotRetrySleeper>,
    history: Mutex<VecDeque<SnapshotDeliveryRecord>>,
}

impl fmt::Debug for WebhookSnapshotSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebhookSnapshotSink")
            .field("config", &self.config)
            .field("history", &self.history().len())
            .finish()
    }
}

impl WebhookSnapshotSink {
    pub fn new(
        transport: Arc<dyn SnapshotHttpTransport>,
        config: SnapshotDeliveryConfig,
    ) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            transport,
            config,
            sleeper: Arc::new(SystemSnapshotRetrySleeper),
            history: Mutex::new(VecDeque::new()),
        })
    }

    pub fn with_sleeper(mut self, sleeper: Arc<dyn SnapshotRetrySleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    pub fn config(&self) -> &SnapshotDeliveryConfig {
        &self.config
    }

    pub fn history(&self) -> Vec<SnapshotDeliveryRecord> {
        self.history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    fn record(&self, record: SnapshotDeliveryRecord) {
        let mut history = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while history.len() >= MAX_DELIVERY_HISTORY {
            history.pop_front();
        }
        history.push_back(record);
    }

    fn build_request(&self, event: &SnapshotEvent) -> Result<SnapshotDeliveryRequest, String> {
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert("User-Agent".to_owned(), "hermes-mcp-supervisor".to_owned());
        if let Some(token) = self.config.auth_token.as_deref() {
            headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
        }
        let body = serde_json::to_string(&snapshot_delivery_payload(event))
            .map_err(|error| error.to_string())?;
        Ok(SnapshotDeliveryRequest {
            url: self.config.endpoint.clone(),
            headers,
            body,
        })
    }
}

impl SnapshotDeliverySink for WebhookSnapshotSink {
    fn deliver(&self, event: &SnapshotEvent) -> SnapshotDeliveryOutcome {
        let request = match self.build_request(event) {
            Ok(request) => request,
            Err(error) => {
                let error = bounded_error(&error);
                self.record(SnapshotDeliveryRecord {
                    server_name: event.server_name.clone(),
                    change: event.change.as_str().to_owned(),
                    delivered: false,
                    attempts: 0,
                    status: None,
                    error: Some(error.clone()),
                });
                return SnapshotDeliveryOutcome::Failed { attempts: 0, error };
            }
        };
        let max_attempts = self.config.max_attempts;
        let mut last_error = "delivery failed".to_owned();
        for attempt in 1..=max_attempts {
            match self.transport.post(&request) {
                Ok(response) if (200..300).contains(&response.status) => {
                    self.record(SnapshotDeliveryRecord {
                        server_name: event.server_name.clone(),
                        change: event.change.as_str().to_owned(),
                        delivered: true,
                        attempts: attempt,
                        status: Some(response.status),
                        error: None,
                    });
                    return SnapshotDeliveryOutcome::Delivered {
                        attempts: attempt,
                        status: response.status,
                    };
                }
                Ok(response) if retryable_status(response.status) => {
                    last_error = format!("delivery failed with HTTP {}", response.status);
                    if attempt < max_attempts {
                        self.sleeper.sleep(self.config.backoff_for(attempt));
                        continue;
                    }
                    break;
                }
                Ok(response) => {
                    let error =
                        bounded_error(&format!("delivery failed with HTTP {}", response.status));
                    self.record(SnapshotDeliveryRecord {
                        server_name: event.server_name.clone(),
                        change: event.change.as_str().to_owned(),
                        delivered: false,
                        attempts: attempt,
                        status: Some(response.status),
                        error: Some(error.clone()),
                    });
                    return SnapshotDeliveryOutcome::Failed {
                        attempts: attempt,
                        error,
                    };
                }
                Err(error) => {
                    last_error = bounded_error(&error);
                    if attempt < max_attempts {
                        self.sleeper.sleep(self.config.backoff_for(attempt));
                        continue;
                    }
                    break;
                }
            }
        }
        let error = bounded_error(&last_error);
        self.record(SnapshotDeliveryRecord {
            server_name: event.server_name.clone(),
            change: event.change.as_str().to_owned(),
            delivered: false,
            attempts: max_attempts,
            status: None,
            error: Some(error.clone()),
        });
        SnapshotDeliveryOutcome::Failed {
            attempts: max_attempts,
            error,
        }
    }
}

/// Forward every snapshot hub event to `sink`; the returned subscription unregisters on drop.
pub fn subscribe_snapshot_delivery(
    hub: &Arc<SnapshotHub>,
    sink: Arc<dyn SnapshotDeliverySink>,
) -> SnapshotSubscription {
    hub.subscribe(Arc::new(move |event| {
        let _ = sink.deliver(event);
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::supervisor::{SupervisedServerSnapshot, SupervisorState};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn snapshot(name: &str, generation: u64) -> SupervisedServerSnapshot {
        SupervisedServerSnapshot {
            name: name.to_owned(),
            state: SupervisorState::Connected,
            generation,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            error: None,
            reconnect_attempts: 0,
            consecutive_failures: 0,
            circuit_open_until: None,
            session_proven: false,
            park_reason: None,
            parked_probe_failures: 0,
        }
    }

    fn event(name: &str, generation: u64) -> SnapshotEvent {
        SnapshotEvent {
            profile: None,
            server_name: name.to_owned(),
            change: crate::mcp::snapshot_hub::SnapshotChange::Connected,
            snapshot: snapshot(name, generation),
        }
    }

    #[derive(Default)]
    struct ScriptedTransport {
        responses: Mutex<VecDeque<Result<SnapshotDeliveryResponse, String>>>,
        requests: Mutex<Vec<SnapshotDeliveryRequest>>,
    }

    impl ScriptedTransport {
        fn push(&self, response: Result<SnapshotDeliveryResponse, String>) {
            self.responses.lock().unwrap().push_back(response);
        }

        fn requests(&self) -> Vec<SnapshotDeliveryRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl SnapshotHttpTransport for ScriptedTransport {
        fn post(
            &self,
            request: &SnapshotDeliveryRequest,
        ) -> Result<SnapshotDeliveryResponse, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(SnapshotDeliveryResponse {
                    status: 200,
                    body: None,
                }))
        }
    }

    #[derive(Default)]
    struct RecordingSleeper {
        sleeps: Mutex<Vec<Duration>>,
    }

    impl SnapshotRetrySleeper for RecordingSleeper {
        fn sleep(&self, duration: Duration) {
            self.sleeps.lock().unwrap().push(duration);
        }
    }

    #[test]
    fn config_validation_and_redacted_debug() {
        SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
            .with_auth_token("secret-token")
            .validate()
            .unwrap();
        SnapshotDeliveryConfig::new("http://127.0.0.1:8080/hook")
            .validate()
            .unwrap();
        for bad in [
            "",
            "ftp://example.test/hook",
            "http://hooks.example.test/mcp",
            "https://user:pass@example.test/mcp",
            "https://hooks.example.test/mcp?token=1",
            "https://hooks.example.test/mcp#frag",
        ] {
            assert!(
                SnapshotDeliveryConfig::new(bad).validate().is_err(),
                "{bad}"
            );
        }
        assert!(
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
                .with_auth_token("bad\ntoken")
                .validate()
                .is_err()
        );
        assert!(
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
                .with_retry(0, Duration::from_millis(1), Duration::from_millis(2))
                .validate()
                .is_err()
        );
        let config = SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
            .with_auth_token("super-secret");
        let debug = format!("{config:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert_eq!(
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
                .with_retry(5, Duration::from_millis(100), Duration::from_secs(1))
                .backoff_for(1),
            Duration::from_millis(100)
        );
        assert_eq!(
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
                .with_retry(5, Duration::from_millis(100), Duration::from_secs(1))
                .backoff_for(2),
            Duration::from_millis(200)
        );
        assert_eq!(
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
                .with_retry(5, Duration::from_millis(100), Duration::from_secs(1))
                .backoff_for(10),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn webhook_sink_retries_retryable_failures_with_backoff_and_redacts_auth() {
        let transport = Arc::new(ScriptedTransport::default());
        transport.push(Err("connection reset".to_owned()));
        transport.push(Ok(SnapshotDeliveryResponse {
            status: 500,
            body: None,
        }));
        transport.push(Ok(SnapshotDeliveryResponse {
            status: 204,
            body: None,
        }));
        let sleeper = Arc::new(RecordingSleeper::default());
        let config = SnapshotDeliveryConfig::new("https://hooks.example.test/mcp")
            .with_auth_token("secret-token")
            .with_retry(4, Duration::from_millis(5), Duration::from_millis(12));
        let sink = WebhookSnapshotSink::new(transport.clone(), config)
            .unwrap()
            .with_sleeper(sleeper.clone());
        let outcome = sink.deliver(&event("srv", 3));
        assert_eq!(
            outcome,
            SnapshotDeliveryOutcome::Delivered {
                attempts: 3,
                status: 204
            }
        );
        assert_eq!(
            sleeper.sleeps.lock().unwrap().as_slice(),
            &[Duration::from_millis(5), Duration::from_millis(10)]
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].headers.get("Authorization").map(String::as_str),
            Some("Bearer secret-token")
        );
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["type"], "mcp.snapshot");
        assert_eq!(body["event"]["server"], "srv");
        assert_eq!(body["event"]["state"], "connected");
        assert_eq!(body["event"]["generation"], 3);
        let request_debug = format!("{:?}", requests[0]);
        assert!(!request_debug.contains("secret-token"), "{request_debug}");
        assert_eq!(sink.history().len(), 1);
        assert!(sink.history()[0].delivered);
        assert_eq!(sink.history()[0].attempts, 3);
        let sink_debug = format!("{sink:?}");
        assert!(!sink_debug.contains("secret-token"), "{sink_debug}");
    }

    #[test]
    fn webhook_sink_fails_fast_on_non_retryable_and_bounds_history() {
        let transport = Arc::new(ScriptedTransport::default());
        transport.push(Ok(SnapshotDeliveryResponse {
            status: 400,
            body: Some("bad".to_owned()),
        }));
        let sleeper = Arc::new(RecordingSleeper::default());
        let sink = WebhookSnapshotSink::new(
            transport,
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp"),
        )
        .unwrap()
        .with_sleeper(sleeper.clone());
        let outcome = sink.deliver(&event("srv", 1));
        assert_eq!(
            outcome,
            SnapshotDeliveryOutcome::Failed {
                attempts: 1,
                error: "delivery failed with HTTP 400".to_owned()
            }
        );
        assert!(sleeper.sleeps.lock().unwrap().is_empty());

        let transport = Arc::new(ScriptedTransport::default());
        for _ in 0..(MAX_DELIVERY_HISTORY + 5) {
            transport.push(Ok(SnapshotDeliveryResponse {
                status: 500,
                body: None,
            }));
        }
        let sink = WebhookSnapshotSink::new(
            transport,
            SnapshotDeliveryConfig::new("https://hooks.example.test/mcp").with_retry(
                1,
                Duration::from_millis(1),
                Duration::from_millis(1),
            ),
        )
        .unwrap();
        for index in 0..(MAX_DELIVERY_HISTORY + 5) {
            let outcome = sink.deliver(&event(&format!("srv-{index}"), 1));
            assert!(!outcome.is_delivered());
        }
        let history = sink.history();
        assert_eq!(history.len(), MAX_DELIVERY_HISTORY);
        assert_eq!(history[0].server_name, "srv-5");
    }

    #[test]
    fn subscription_forwards_hub_events_until_dropped() {
        struct CountingSink {
            count: AtomicUsize,
        }
        impl SnapshotDeliverySink for CountingSink {
            fn deliver(&self, event: &SnapshotEvent) -> SnapshotDeliveryOutcome {
                self.count.fetch_add(1, Ordering::SeqCst);
                SnapshotDeliveryOutcome::Delivered {
                    attempts: 1,
                    status: 200 + event.snapshot.generation as u16,
                }
            }
        }
        let hub = Arc::new(SnapshotHub::new());
        let sink = Arc::new(CountingSink {
            count: AtomicUsize::new(0),
        });
        let subscription = subscribe_snapshot_delivery(&hub, sink.clone());
        hub.publish(event("srv", 0));
        hub.publish(event("srv", 1));
        assert_eq!(sink.count.load(Ordering::SeqCst), 2);
        assert_eq!(hub.subscriber_count(), 1);
        drop(subscription);
        assert_eq!(hub.subscriber_count(), 0);
        hub.publish(event("srv", 2));
        assert_eq!(sink.count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn snapshot_stream_frames_filter_by_profile_and_encode_sse_and_websocket_frames() {
        let hub = Arc::new(SnapshotHub::new());
        let (mut receiver, subscription) =
            subscribe_snapshot_frames_filtered(&hub, SnapshotStreamMode::Sse, 4, |event| {
                event.profile.is_some()
            });
        assert_eq!(hub.subscriber_count(), 1);
        hub.publish(event("unscoped", 1));
        assert!(receiver.try_recv().is_err());
        hub.publish(SnapshotEvent {
            profile: Some(std::path::PathBuf::from("/tmp/profile-a")),
            server_name: "srv".to_owned(),
            change: crate::mcp::snapshot_hub::SnapshotChange::Connected,
            snapshot: snapshot("srv", 2),
        });
        let frame = receiver.try_recv().unwrap();
        assert!(frame.starts_with("event: mcp.snapshot\ndata: "), "{frame}");
        assert!(frame.ends_with("\n\n"), "{frame:?}");
        let payload: Value = serde_json::from_str(
            frame
                .trim_start_matches("event: mcp.snapshot\ndata: ")
                .trim_end(),
        )
        .unwrap();
        assert_eq!(payload["type"], "mcp.snapshot");
        assert_eq!(payload["event"]["server"], "srv");
        assert_eq!(payload["event"]["generation"], 2);
        drop(subscription);

        let (mut receiver, subscription) =
            subscribe_snapshot_frames(&hub, SnapshotStreamMode::Sse, 4);
        assert_eq!(hub.subscriber_count(), 1);
        hub.publish(event("srv", 2));
        let frame = receiver.try_recv().unwrap();
        assert!(frame.starts_with("event: mcp.snapshot\ndata: "), "{frame}");
        assert!(frame.ends_with("\n\n"), "{frame:?}");
        let payload: Value = serde_json::from_str(
            frame
                .trim_start_matches("event: mcp.snapshot\ndata: ")
                .trim_end(),
        )
        .unwrap();
        assert_eq!(payload["type"], "mcp.snapshot");
        assert_eq!(payload["event"]["server"], "srv");
        assert_eq!(payload["event"]["generation"], 2);

        let frame = encode_snapshot_frame(SnapshotStreamMode::WebSocket, &event("srv", 3));
        assert!(!frame.contains("event:"), "{frame}");
        let payload: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(payload["type"], "mcp.snapshot");
        assert_eq!(payload["event"]["generation"], 3);

        drop(subscription);
        assert_eq!(hub.subscriber_count(), 0);
        hub.publish(event("srv", 4));
        assert!(receiver.try_recv().is_err());
    }

    fn find_header_end(bytes: &[u8]) -> Option<usize> {
        bytes.windows(4).position(|window| window == b"\r\n\r\n")
    }

    #[test]
    fn reqwest_transport_posts_headers_and_bounds_response_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 1024];
            let (header_end, body_start) = loop {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed before sending the request");
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(header_end) = find_header_end(&buffer) {
                    break (header_end, header_end + 4);
                }
            };
            let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buffer.len() < body_start + content_length {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed before sending the body");
                buffer.extend_from_slice(&chunk[..read]);
            }
            let captured =
                String::from_utf8_lossy(&buffer[..body_start + content_length]).into_owned();
            let body = "x".repeat(600);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            captured
        });

        let transport = ReqwestSnapshotTransport::new(Duration::from_secs(5)).unwrap();
        assert_eq!(transport.timeout(), Duration::from_secs(5));
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert("Authorization".to_owned(), "Bearer secret-token".to_owned());
        let request = SnapshotDeliveryRequest {
            url: format!("http://{address}/hook"),
            headers,
            body: "{\"ok\":true}".to_owned(),
        };
        let response = transport.post(&request).unwrap();
        assert_eq!(response.status, 200);
        // Response bodies are bounded to 512 chars.
        assert_eq!(response.body.as_deref().map(str::len), Some(512));
        let captured = server.join().unwrap();
        assert!(captured.starts_with("POST /hook HTTP/1.1"), "{captured}");
        let lower = captured.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer secret-token"),
            "{captured}"
        );
        assert!(captured.ends_with("{\"ok\":true}"), "{captured}");

        // Invalid URLs/headers fail before any request without echoing header values.
        let invalid = transport
            .post(&SnapshotDeliveryRequest {
                url: "not a url".to_owned(),
                headers: BTreeMap::new(),
                body: String::new(),
            })
            .unwrap_err();
        assert!(!invalid.is_empty());
        let mut bad_headers = BTreeMap::new();
        bad_headers.insert("X-Bad".to_owned(), "line\nbreak".to_owned());
        let error = transport
            .post(&SnapshotDeliveryRequest {
                url: "https://hooks.example.test/mcp".to_owned(),
                headers: bad_headers,
                body: String::new(),
            })
            .unwrap_err();
        assert!(error.contains("invalid delivery header value"), "{error}");
        assert!(!error.contains("line"));
        assert!(!error.contains('\n'));
        assert_eq!(
            ReqwestSnapshotTransport::new(Duration::ZERO)
                .unwrap()
                .timeout(),
            Duration::from_millis(50)
        );
        assert!(format!("{transport:?}").contains("ReqwestSnapshotTransport"));
    }
}
