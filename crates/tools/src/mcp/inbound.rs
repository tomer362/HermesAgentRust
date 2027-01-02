//! Shared incoming JSON-RPC message dispatch for every MCP transport (stdio, in-memory,
//! Streamable HTTP and legacy SSE).
//!
//! Server-initiated requests (sampling, elicitation, roots/list, custom methods) are routed to
//! the injected [`super::client::ClientOptions`] handlers and answered through a
//! transport-specific [`ReplySink`]; unknown request methods fail closed with `-32601`.
//! Notifications (`tools/list_changed`, `progress`, `cancelled`, `message`, ...) are broadcast to
//! subscribers, and `notifications/progress` also reaches the injected progress handler.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::client::{ClientOptions, McpError, McpNotification, dispatch_server_request};
use super::content::sanitize_error;
use super::interactive::ProgressUpdate;
use super::protocol::FrameTransport;

/// Transport-specific way to send a JSON-RPC response (or request) frame/message.
#[async_trait]
pub trait ReplySink: Send + Sync {
    async fn send_reply(&self, message: Value) -> Result<(), McpError>;
}

/// Reply sink backed by a newline-delimited [`FrameTransport`] (stdio / in-memory).
pub struct FrameReplySink {
    transport: Arc<dyn FrameTransport>,
}

impl FrameReplySink {
    pub fn new(transport: Arc<dyn FrameTransport>) -> Self {
        Self { transport }
    }
}

#[async_trait]
impl ReplySink for FrameReplySink {
    async fn send_reply(&self, message: Value) -> Result<(), McpError> {
        let mut line = serde_json::to_vec(&message)
            .map_err(|error| McpError::Protocol(format!("encode MCP reply: {error}")))?;
        line.push(b'\n');
        self.transport.send_frame(line).await
    }
}

/// Parsed `notifications/cancelled` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct CancelledNotification {
    pub request_id: Value,
    pub reason: Option<String>,
}

impl CancelledNotification {
    pub fn from_params(params: &Value) -> Option<Self> {
        let request_id = params
            .get("requestId")
            .or_else(|| params.get("request_id"))?
            .clone();
        if !request_id.is_number() && !request_id.is_string() {
            return None;
        }
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .map(sanitize_error)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(1024).collect());
        Some(Self { request_id, reason })
    }
}

/// Dispatches incoming server messages. Shared across a client's transports.
pub struct InboundDispatcher {
    options: ClientOptions,
    notifications: broadcast::Sender<McpNotification>,
}

impl InboundDispatcher {
    pub fn new(
        options: ClientOptions,
        notifications: broadcast::Sender<McpNotification>,
    ) -> Arc<Self> {
        Arc::new(Self {
            options,
            notifications,
        })
    }

    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    /// Handle one JSON-RPC message. Returns `true` when the message was a notification or a
    /// server-initiated request (handled here), `false` for a response matched by the transport.
    pub async fn dispatch_message(
        self: &Arc<Self>,
        message: Value,
        reply: Arc<dyn ReplySink>,
    ) -> bool {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return false;
        };
        let method = method.to_owned();
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if let Some(id) = id.filter(|id| !id.is_null()) {
            let options = self.options.clone();
            tokio::spawn(async move {
                let outcome = dispatch_server_request(&method, &params, &options).await;
                let reply_message = match outcome {
                    Ok(result) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    }),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": code, "message": message}
                    }),
                };
                let _ = reply.send_reply(reply_message).await;
            });
            return true;
        }
        self.emit_notification(&method, Some(params).filter(|value| !value.is_null()));
        true
    }

    /// Broadcast one notification and deliver parsed progress/cancelled data to injected hooks.
    pub fn emit_notification(&self, method: &str, params: Option<Value>) {
        if let Some(cache) = self.options.response_cache.as_deref() {
            match method {
                "notifications/resources/list_changed" => cache.invalidate_resources(),
                "notifications/prompts/list_changed" => cache.invalidate_prompts(),
                "notifications/resources/updated" => {
                    if let Some(uri) = params
                        .as_ref()
                        .and_then(|value| value.get("uri"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|uri| !uri.is_empty())
                    {
                        cache.invalidate_resource(uri);
                    } else {
                        // A malformed update cannot identify one URI; invalidate conservatively.
                        cache.invalidate_resources();
                    }
                }
                _ => {}
            }
        }
        if method == "notifications/progress"
            && let Some(update) = params.as_ref().and_then(ProgressUpdate::from_params)
            && let Some(handler) = self.options.progress.as_ref()
        {
            handler.on_progress(&update);
        }
        if method == "notifications/elicitation/complete"
            && let Some(elicitation_id) = params
                .as_ref()
                .and_then(super::url_elicitation::completion_notification_id)
            && let Some(handler) = self.options.elicitation.as_ref()
        {
            handler.on_elicitation_complete(&elicitation_id);
        }
        let _ = self.notifications.send(McpNotification {
            method: method.to_owned(),
            params,
        });
    }
}
