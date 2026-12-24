//! Injectable host/UI seam for server-initiated interactive MCP requests.
//!
//! [`HostInteractiveRegistry`] queues sampling and elicitation requests from MCP servers so a
//! human/client surface (RPC, TUI, desktop) can inspect pending requests and answer them by id.
//! [`HostSamplingHandler`] and [`HostElicitationHandler`] plug into [`super::ClientOptions`] and
//! fail closed when the queue is full, the request is cancelled/timed out, or the answer is
//! invalid. No model call or user prompt happens inside the client itself.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};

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
            state.pending.retain(|entry| entry.id != id);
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
            "sampling/createMessage" => {
                let response = SamplingResponse::from_json(result)
                    .map_err(|error| sanitize_error(&error.to_string()))?;
                HostReply::Sampling(response)
            }
            "elicitation/create" => {
                let response = ElicitationResponse::from_value(result)
                    .map_err(|error| sanitize_error(&error.to_string()))?;
                if entry.params.get("mode").and_then(Value::as_str) == Some("url")
                    && response.action == super::interactive::ElicitationAction::Accept
                {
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
                    validate_elicitation_content(&schema, &content)
                        .map_err(|error| sanitize_error(&error.to_string()))?;
                }
                HostReply::Elicitation(response)
            }
            other => return Err(format!("unsupported host request method '{other}'")),
        };
        let request = state.pending.remove(index);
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
}

impl HostSamplingHandler {
    pub fn new(server_name: impl Into<String>, registry: Arc<HostInteractiveRegistry>) -> Self {
        Self {
            server_name: server_name.into(),
            registry,
        }
    }
}

#[async_trait]
impl SamplingHandler for HostSamplingHandler {
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        let (id, receiver) = self.registry.enqueue(
            &self.server_name,
            "sampling/createMessage",
            sampling_params(&request),
        )?;
        let _guard = PendingGuard {
            registry: Arc::clone(&self.registry),
            id,
        };
        match tokio::time::timeout(SAMPLING_TIMEOUT, receiver).await {
            Ok(Ok(Ok(HostReply::Sampling(response)))) => Ok(response),
            Ok(Ok(Ok(_))) => Err(McpError::Protocol(
                "host registry returned a mismatched interactive reply".to_owned(),
            )),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(McpError::Rpc {
                code: -32603,
                message: "MCP sampling host request was withdrawn".to_owned(),
                data: None,
            }),
            Err(_) => Err(McpError::Rpc {
                code: -32603,
                message: "Sampling handler timed out waiting for the host".to_owned(),
                data: None,
            }),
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
}
