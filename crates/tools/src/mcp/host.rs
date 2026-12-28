//! Injectable host/UI seam for server-initiated interactive MCP requests.
//!
//! [`HostInteractiveRegistry`] queues sampling and elicitation requests from MCP servers so a
//! human/client surface (RPC, TUI, desktop) can inspect pending requests and answer them by id.
//! [`HostSamplingHandler`] and [`HostElicitationHandler`] plug into [`super::ClientOptions`] and
//! fail closed when the queue is full, the request is cancelled/timed out, or the answer is
//! invalid. No model call or user prompt happens inside the client itself.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};

use super::audit::append_interactive_audit;
use super::client::McpError;
use super::content::sanitize_error;
use super::interactive::{
    ElicitationHandler, ElicitationRequest, ElicitationResponse, SamplingHandler, SamplingRequest,
    SamplingResponse, validate_elicitation_content,
};
use super::schema::strip_unicode_tags_deep;

/// Bounded number of pending host interactive requests across one registry.
pub const MAX_PENDING_HOST_REQUESTS: usize = 32;
const SAMPLING_TIMEOUT: Duration = Duration::from_secs(60);
const ELICITATION_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_HOST_SAMPLING_MAX_RPM: u32 = 60;

/// Host registry lifecycle counters (bounded observability; never includes request payloads).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostInteractiveMetrics {
    pub pending: u64,
    pub enqueued: u64,
    pub sampling_requests: u64,
    pub elicitation_requests: u64,
    pub responded: u64,
    pub cancelled: u64,
    pub abandoned: u64,
    pub invalid_answers: u64,
}

/// Host sampling handler counters plus rate-limit/timeout outcomes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostSamplingMetrics {
    pub requests: u64,
    pub errors: u64,
    pub rate_limited: u64,
    pub timeouts: u64,
    pub cancelled: u64,
}

enum HostReply {
    Sampling(SamplingResponse),
    Elicitation(ElicitationResponse),
}

struct PendingHostRequest {
    id: String,
    server_name: String,
    method: &'static str,
    params: Value,
    created_at: f64,
    responder: oneshot::Sender<Result<HostReply, McpError>>,
}

impl PendingHostRequest {
    fn snapshot(&self) -> Value {
        json!({
            "id": self.id,
            "server": self.server_name,
            "method": self.method,
            "params": self.params,
            "created_at": self.created_at,
        })
    }
}

#[derive(Default)]
struct HostState {
    pending: Vec<PendingHostRequest>,
    enqueued: u64,
    sampling_requests: u64,
    elicitation_requests: u64,
    responded: u64,
    cancelled: u64,
    abandoned: u64,
    invalid_answers: u64,
}

/// Shared pending-request registry used by host handlers and RPC/UI surfaces.
#[derive(Default)]
pub struct HostInteractiveRegistry {
    state: Mutex<HostState>,
    notify: Notify,
    next_id: AtomicU64,
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn lock_state(registry: &HostInteractiveRegistry) -> MutexGuard<'_, HostState> {
    registry
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl HostInteractiveRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn enqueue(
        self: &Arc<Self>,
        server_name: &str,
        method: &'static str,
        params: Value,
    ) -> Result<(String, oneshot::Receiver<Result<HostReply, McpError>>), McpError> {
        let (sender, receiver) = oneshot::channel();
        let mut state = lock_state(self);
        if state.pending.len() >= MAX_PENDING_HOST_REQUESTS {
            return Err(McpError::Rpc {
                code: -32603,
                message: format!(
                    "MCP interactive host queue is full ({MAX_PENDING_HOST_REQUESTS} pending requests)"
                ),
                data: None,
            });
        }
        let id = loop {
            let candidate = format!(
                "mcp-host-{}",
                self.next_id.fetch_add(1, Ordering::SeqCst) + 1
            );
            if !state.pending.iter().any(|entry| entry.id == candidate) {
                break candidate;
            }
        };
        state.enqueued = state.enqueued.saturating_add(1);
        match method {
            "sampling/createMessage" => {
                state.sampling_requests = state.sampling_requests.saturating_add(1)
            }
            "elicitation/create" => {
                state.elicitation_requests = state.elicitation_requests.saturating_add(1)
            }
            _ => {}
        }
        state.pending.push(PendingHostRequest {
            id: id.clone(),
            server_name: server_name.to_owned(),
            method,
            params: strip_unicode_tags_deep(&params),
            created_at: now_secs(),
            responder: sender,
        });
        drop(state);
        self.notify.notify_waiters();
        Ok((id, receiver))
    }

    fn abandon(&self, id: &str) {
        let mut state = lock_state(self);
        if state.pending.iter().any(|entry| entry.id == id) {
            state.abandoned = state.abandoned.saturating_add(1);
            state.pending.retain(|entry| entry.id != id);
        }
    }

    /// Lifecycle counters for pending/answered/cancelled/abandoned requests.
    pub fn metrics(&self) -> HostInteractiveMetrics {
        let state = lock_state(self);
        HostInteractiveMetrics {
            pending: state.pending.len() as u64,
            enqueued: state.enqueued,
            sampling_requests: state.sampling_requests,
            elicitation_requests: state.elicitation_requests,
            responded: state.responded,
            cancelled: state.cancelled,
            abandoned: state.abandoned,
            invalid_answers: state.invalid_answers,
        }
    }

    /// Pending host requests in arrival order (`{id, server, method, params, created_at}`).
    pub fn pending(&self) -> Vec<Value> {
        lock_state(self)
            .pending
            .iter()
            .map(PendingHostRequest::snapshot)
            .collect()
    }

    pub fn pending_count(&self) -> usize {
        lock_state(self).pending.len()
    }

    /// Wait until at least `count` requests are pending (or `timeout` elapses). Deterministic
    /// helper for embedders/tests without polling sleeps.
    pub async fn wait_for_pending(&self, count: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.pending_count() >= count {
                return true;
            }
            let notified = self.notify.notified();
            if self.pending_count() >= count {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return self.pending_count() >= count;
            }
        }
    }

    /// Answer one pending request by id with a validated wire result object. The pending entry is
    /// removed only when validation succeeds, so a malformed answer can be retried.
    pub fn respond(&self, id: &str, result: &Value) -> Result<(), String> {
        let mut state = lock_state(self);
        let Some(index) = state.pending.iter().position(|entry| entry.id == id) else {
            return Err(format!(
                "unknown or already resolved MCP host request '{id}'"
            ));
        };
        let entry = &state.pending[index];
        let reply = match entry.method {
            "sampling/createMessage" => match SamplingResponse::from_json(result) {
                Ok(response) => HostReply::Sampling(response),
                Err(error) => {
                    state.invalid_answers = state.invalid_answers.saturating_add(1);
                    return Err(sanitize_error(&error.to_string()));
                }
            },
            "elicitation/create" => {
                let response = match ElicitationResponse::from_value(result) {
                    Ok(response) => response,
                    Err(error) => {
                        state.invalid_answers = state.invalid_answers.saturating_add(1);
                        return Err(sanitize_error(&error.to_string()));
                    }
                };
                if entry.params.get("mode").and_then(Value::as_str) == Some("url")
                    && response.action == super::interactive::ElicitationAction::Accept
                {
                    state.invalid_answers = state.invalid_answers.saturating_add(1);
                    return Err(
                        "URL-mode elicitation cannot be accepted by this surface; decline or cancel"
                            .to_owned(),
                    );
                }
                if response.action == super::interactive::ElicitationAction::Accept {
                    let schema = entry
                        .params
                        .get("requestedSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let content = response.content.clone().unwrap_or_default();
                    if let Err(error) = validate_elicitation_content(&schema, &content) {
                        state.invalid_answers = state.invalid_answers.saturating_add(1);
                        return Err(sanitize_error(&error.to_string()));
                    }
                }
                HostReply::Elicitation(response)
            }
            other => return Err(format!("unsupported host request method '{other}'")),
        };
        let request = state.pending.remove(index);
        state.responded = state.responded.saturating_add(1);
        drop(state);
        request
            .responder
            .send(Ok(reply))
            .map_err(|_| "MCP host request is no longer waiting".to_owned())
    }

    /// Withdraw one pending request fail-closed. Returns whether it was pending.
    pub fn cancel(&self, id: &str) -> bool {
        let mut state = lock_state(self);
        let Some(index) = state.pending.iter().position(|entry| entry.id == id) else {
            return false;
        };
        let request = state.pending.remove(index);
        state.cancelled = state.cancelled.saturating_add(1);
        drop(state);
        let _ = request.responder.send(Err(McpError::Rpc {
            code: -32603,
            message: "MCP interactive request was cancelled".to_owned(),
            data: None,
        }));
        true
    }
}

struct PendingGuard {
    registry: Arc<HostInteractiveRegistry>,
    id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.registry.abandon(&self.id);
    }
}

fn sampling_params(request: &SamplingRequest) -> Value {
    let mut object = Map::new();
    object.insert(
        "messages".to_owned(),
        Value::Array(request.messages.clone()),
    );
    if let Some(preferences) = &request.model_preferences {
        object.insert("modelPreferences".to_owned(), preferences.clone());
    }
    if let Some(system_prompt) = &request.system_prompt {
        object.insert("systemPrompt".to_owned(), json!(system_prompt));
    }
    if let Some(max_tokens) = request.max_tokens {
        object.insert("maxTokens".to_owned(), json!(max_tokens));
    }
    if let Some(temperature) = request.temperature {
        object.insert("temperature".to_owned(), json!(temperature));
    }
    if !request.stop_sequences.is_empty() {
        object.insert("stopSequences".to_owned(), json!(request.stop_sequences));
    }
    if !request.tools.is_empty() {
        object.insert("tools".to_owned(), Value::Array(request.tools.clone()));
    }
    Value::Object(object)
}

fn elicitation_params(request: &ElicitationRequest) -> Value {
    let mut object = Map::new();
    object.insert("mode".to_owned(), json!(request.mode));
    object.insert("message".to_owned(), json!(request.message));
    object.insert(
        "requestedSchema".to_owned(),
        request.requested_schema.clone(),
    );
    if let Some(url) = &request.url {
        object.insert("url".to_owned(), json!(super::oauth::redact_url(url)));
    }
    if let Some(id) = &request.elicitation_id {
        object.insert("elicitationId".to_owned(), json!(id));
    }
    Value::Object(object)
}

/// Sampling handler that routes `sampling/createMessage` through a host registry/UI.
pub struct HostSamplingHandler {
    server_name: String,
    registry: Arc<HostInteractiveRegistry>,
    timeout: Duration,
    max_rpm: u32,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    rate_timestamps: Mutex<VecDeque<f64>>,
    requests: AtomicU64,
    errors: AtomicU64,
    rate_limited: AtomicU64,
    timeouts: AtomicU64,
    cancelled: AtomicU64,
    audit_root: Option<PathBuf>,
    session_id: Option<String>,
}

impl HostSamplingHandler {
    pub fn new(server_name: impl Into<String>, registry: Arc<HostInteractiveRegistry>) -> Self {
        Self {
            server_name: server_name.into(),
            registry,
            timeout: SAMPLING_TIMEOUT,
            max_rpm: DEFAULT_HOST_SAMPLING_MAX_RPM,
            clock: Arc::new(now_secs),
            rate_timestamps: Mutex::new(VecDeque::new()),
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            rate_limited: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            audit_root: None,
            session_id: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = timeout;
        }
        self
    }

    pub fn with_rate_limit(mut self, max_rpm: u32) -> Self {
        self.max_rpm = max_rpm.max(1);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_audit_root(mut self, root: Option<PathBuf>) -> Self {
        self.audit_root = root;
        self
    }

    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    pub fn metrics(&self) -> HostSamplingMetrics {
        HostSamplingMetrics {
            requests: self.requests.load(Ordering::SeqCst),
            errors: self.errors.load(Ordering::SeqCst),
            rate_limited: self.rate_limited.load(Ordering::SeqCst),
            timeouts: self.timeouts.load(Ordering::SeqCst),
            cancelled: self.cancelled.load(Ordering::SeqCst),
        }
    }

    fn check_rate_limit(&self) -> bool {
        let now = (self.clock)();
        let mut timestamps = self
            .rate_timestamps
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while timestamps.front().is_some_and(|stamp| *stamp <= now - 60.0) {
            timestamps.pop_front();
        }
        if timestamps.len() >= self.max_rpm as usize {
            return false;
        }
        timestamps.push_back(now);
        true
    }

    fn audit(&self, outcome: &str, detail: &str) {
        append_interactive_audit(
            self.audit_root.as_deref(),
            self.session_id.as_deref(),
            "sampling",
            &self.server_name,
            outcome,
            detail,
        );
    }

    fn fail(&self, outcome: &str, detail: &str, message: String) -> McpError {
        self.errors.fetch_add(1, Ordering::SeqCst);
        let message = sanitize_error(&message);
        self.audit(outcome, detail);
        McpError::Rpc {
            code: -1,
            message,
            data: None,
        }
    }
}

#[async_trait]
impl SamplingHandler for HostSamplingHandler {
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        if !self.check_rate_limit() {
            self.rate_limited.fetch_add(1, Ordering::SeqCst);
            return Err(self.fail(
                "error",
                &format!("mode=host reason=rate_limited max_rpm={}", self.max_rpm),
                format!(
                    "Sampling rate limit exceeded for server '{}' ({} requests/minute)",
                    self.server_name, self.max_rpm
                ),
            ));
        }
        let (id, receiver) = match self.registry.enqueue(
            &self.server_name,
            "sampling/createMessage",
            sampling_params(&request),
        ) {
            Ok(enqueued) => enqueued,
            Err(error) => {
                return Err(self.fail(
                    "error",
                    &format!("mode=host error={}", sanitize_error(&error.to_string())),
                    error.to_string(),
                ));
            }
        };
        let _guard = PendingGuard {
            registry: Arc::clone(&self.registry),
            id,
        };
        let outcome = tokio::time::timeout(self.timeout, receiver).await;
        match outcome {
            Ok(Ok(Ok(HostReply::Sampling(response)))) => {
                self.requests.fetch_add(1, Ordering::SeqCst);
                self.audit("ok", "mode=host");
                Ok(response)
            }
            Ok(Ok(Ok(_))) => Err(self.fail(
                "error",
                "mode=host reason=mismatched_reply",
                "host registry returned a mismatched interactive reply".to_owned(),
            )),
            Ok(Ok(Err(error))) => {
                if error.to_string().contains("cancelled") {
                    self.cancelled.fetch_add(1, Ordering::SeqCst);
                    return Err(self.fail(
                        "cancelled",
                        "mode=host reason=cancelled",
                        error.to_string(),
                    ));
                }
                Err(self.fail(
                    "error",
                    &format!("mode=host error={}", sanitize_error(&error.to_string())),
                    error.to_string(),
                ))
            }
            Ok(Err(_)) => Err(self.fail(
                "error",
                "mode=host reason=withdrawn",
                "MCP sampling host request was withdrawn".to_owned(),
            )),
            Err(_) => {
                self.timeouts.fetch_add(1, Ordering::SeqCst);
                Err(self.fail(
                    "timeout",
                    &format!(
                        "mode=host reason=timeout timeout={:.1}s",
                        self.timeout.as_secs_f64()
                    ),
                    "Sampling handler timed out waiting for the host".to_owned(),
                ))
            }
        }
    }
}

/// Elicitation handler that routes `elicitation/create` through a host registry/UI.
pub struct HostElicitationHandler {
    server_name: String,
    registry: Arc<HostInteractiveRegistry>,
}

impl HostElicitationHandler {
    pub fn new(server_name: impl Into<String>, registry: Arc<HostInteractiveRegistry>) -> Self {
        Self {
            server_name: server_name.into(),
            registry,
        }
    }
}

#[async_trait]
impl ElicitationHandler for HostElicitationHandler {
    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError> {
        let (id, receiver) = self.registry.enqueue(
            &self.server_name,
            "elicitation/create",
            elicitation_params(&request),
        )?;
        let _guard = PendingGuard {
            registry: Arc::clone(&self.registry),
            id,
        };
        match tokio::time::timeout(ELICITATION_TIMEOUT, receiver).await {
            Ok(Ok(Ok(HostReply::Elicitation(response)))) => Ok(response),
            Ok(Ok(Ok(_))) => Err(McpError::Protocol(
                "host registry returned a mismatched interactive reply".to_owned(),
            )),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(McpError::Rpc {
                code: -32603,
                message: "MCP elicitation host request was withdrawn".to_owned(),
                data: None,
            }),
            Err(_) => Err(McpError::Rpc {
                code: -32603,
                message: "Elicitation handler timed out waiting for the host".to_owned(),
                data: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_sampling_round_trip_and_validation() {
        let registry = HostInteractiveRegistry::new();
        let handler = HostSamplingHandler::new("srv", Arc::clone(&registry));
        let task = tokio::spawn(async move {
            handler
                .create_message(SamplingRequest::from_params(&json!({
                    "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
                    "maxTokens": 10
                })))
                .await
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let pending = registry.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["method"], json!("sampling/createMessage"));
        assert_eq!(pending[0]["server"], json!("srv"));
        let id = pending[0]["id"].as_str().unwrap().to_owned();

        // Invalid answer leaves the request pending for a retry.
        assert!(
            registry
                .respond(
                    &id,
                    &json!({"role": "assistant", "content": {"type": "bogus"}, "model": "m"})
                )
                .is_err()
        );
        assert_eq!(registry.pending_count(), 1);
        registry
            .respond(
                &id,
                &json!({
                    "role": "assistant",
                    "content": {"type": "text", "text": "ok"},
                    "model": "m",
                    "stopReason": "endTurn"
                }),
            )
            .unwrap();
        let response = task.await.unwrap().unwrap();
        assert_eq!(response, SamplingResponse::text("ok", "m"));
        assert_eq!(registry.pending_count(), 0);
        assert!(registry.respond(&id, &json!({})).is_err());
    }

    #[tokio::test]
    async fn host_elicitation_validates_schema_and_cancel() {
        let registry = HostInteractiveRegistry::new();
        let handler = HostElicitationHandler::new("srv", Arc::clone(&registry));
        let task = tokio::spawn(async move {
            handler
                .elicit(ElicitationRequest::from_params(&json!({
                    "mode": "form",
                    "message": "Approve?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"approved": {"type": "boolean"}},
                        "required": ["approved"]
                    }
                })))
                .await
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        assert!(
            registry
                .respond(&id, &json!({"action": "accept", "content": {}}))
                .is_err()
        );
        assert!(
            registry
                .respond(
                    &id,
                    &json!({"action": "accept", "content": {"approved": "yes"}})
                )
                .is_err()
        );
        assert_eq!(registry.pending_count(), 1);
        registry
            .respond(
                &id,
                &json!({"action": "accept", "content": {"approved": true}}),
            )
            .unwrap();
        assert_eq!(
            task.await.unwrap().unwrap().to_json(),
            json!({"action": "accept", "content": {"approved": true}})
        );

        let handler = HostElicitationHandler::new("srv", Arc::clone(&registry));
        let task = tokio::spawn(async move {
            handler
                .elicit(ElicitationRequest::from_params(
                    &json!({"mode": "url", "url": "https://x.test"}),
                ))
                .await
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        assert!(
            registry
                .respond(&id, &json!({"action": "accept", "content": {}}))
                .is_err()
        );
        assert!(registry.cancel(&id));
        assert_eq!(registry.pending_count(), 0);
        assert!(task.await.unwrap().is_err());
        assert!(!registry.cancel(&id));
    }
    #[tokio::test]
    async fn host_sampling_rate_limit_audit_and_metrics_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HostInteractiveRegistry::new();
        let now = Arc::new(Mutex::new(1000.0_f64));
        let clock_now = Arc::clone(&now);
        let handler = Arc::new(
            HostSamplingHandler::new("srv", Arc::clone(&registry))
                .with_rate_limit(1)
                .with_timeout(Duration::from_secs(1))
                .with_clock(Arc::new(move || *clock_now.lock().unwrap()))
                .with_audit_root(Some(dir.path().to_path_buf()))
                .with_session_id(Some("sess-1".to_owned())),
        );
        let request = SamplingRequest::from_params(&json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "private prompt token=supersecret"}}],
            "maxTokens": 10
        }));
        let first = tokio::spawn({
            let request = request.clone();
            let handler = Arc::clone(&handler);
            async move { handler.create_message(request).await }
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        assert_eq!(registry.metrics().sampling_requests, 1);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        registry
            .respond(
                &id,
                &json!({
                    "role": "assistant",
                    "content": {"type": "text", "text": "answer"},
                    "model": "host-model",
                    "stopReason": "endTurn"
                }),
            )
            .unwrap();
        assert_eq!(
            first.await.unwrap().unwrap().content["text"],
            json!("answer")
        );
        assert_eq!(
            handler.metrics(),
            HostSamplingMetrics {
                requests: 1,
                errors: 0,
                rate_limited: 0,
                timeouts: 0,
                cancelled: 0,
            }
        );
        let limited = handler.create_message(request.clone()).await.unwrap_err();
        assert!(limited.to_string().contains("rate limit"), "{limited}");
        assert_eq!(
            handler.metrics(),
            HostSamplingMetrics {
                requests: 1,
                errors: 1,
                rate_limited: 1,
                timeouts: 0,
                cancelled: 0,
            }
        );
        assert_eq!(registry.pending_count(), 0);
        let metrics = registry.metrics();
        assert_eq!(metrics.enqueued, 1);
        assert_eq!(metrics.responded, 1);
        let log = std::fs::read_to_string(dir.path().join("logs/agent.log")).unwrap();
        assert!(log.contains("mode=host"), "{log}");
        assert!(log.contains("reason=rate_limited"), "{log}");
        assert!(!log.contains("supersecret"), "{log}");
        assert!(!log.contains("private prompt"), "{log}");
        assert!(!log.contains("answer"), "{log}");
        *now.lock().unwrap() = 1061.0;
        let second_clock = Arc::clone(&now);
        let second = tokio::spawn({
            let request = request.clone();
            let handler = HostSamplingHandler::new("srv", Arc::clone(&registry))
                .with_rate_limit(1)
                .with_clock(Arc::new(move || *second_clock.lock().unwrap()));
            async move { handler.create_message(request).await }
        });
        assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
        let id = registry.pending()[0]["id"].as_str().unwrap().to_owned();
        assert!(registry.cancel(&id));
        assert!(second.await.unwrap().is_err());
        assert_eq!(registry.metrics().cancelled, 1);
        assert_eq!(registry.pending_count(), 0);
    }

    #[tokio::test]
    async fn host_sampling_timeout_records_metrics_and_abandons_pending() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HostInteractiveRegistry::new();
        let handler = HostSamplingHandler::new("srv", Arc::clone(&registry))
            .with_timeout(Duration::from_millis(5))
            .with_audit_root(Some(dir.path().to_path_buf()))
            .with_session_id(Some("sess-2".to_owned()));
        let error = handler
            .create_message(SamplingRequest::from_params(&json!({
                "messages": [{"role": "user", "content": {"type": "text", "text": "wait"}}],
                "maxTokens": 5
            })))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert_eq!(handler.metrics().timeouts, 1);
        assert_eq!(handler.metrics().errors, 1);
        assert_eq!(registry.pending_count(), 0);
        assert_eq!(registry.metrics().abandoned, 1);
        let log = std::fs::read_to_string(dir.path().join("logs/agent.log")).unwrap();
        assert!(log.contains("outcome='timeout'"), "{log}");
        assert!(log.contains("mode=host reason=timeout"), "{log}");
    }
}
