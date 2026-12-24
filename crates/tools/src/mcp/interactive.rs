//! Safe injectable handlers for server-initiated MCP requests: sampling
//! (`sampling/createMessage`) and elicitation (`elicitation/create`).
//!
//! The Rust client never calls a model or prompts a user by itself: server requests are answered
//! by injected handlers (or fail closed with JSON-RPC error `-32601`). `DefaultElicitationHandler`
//! declines URL-mode and unsupported forms, and `safe_consent_content` maps a binary approval to
//! the only schema-valid consent payloads upstream accepts (a required boolean or an
//! `allow_once` enum), never fabricating arbitrary fields.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::client::McpError;
use super::content::sanitize_error;
use super::schema::{normalize_input_schema, strip_tool_metadata_text, strip_unicode_tags};

#[derive(Clone, Debug, PartialEq)]
pub struct SamplingRequest {
    pub messages: Vec<Value>,
    pub model_preferences: Option<Value>,
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub stop_sequences: Vec<String>,
    pub tools: Vec<Value>,
    pub raw: Value,
}

impl SamplingRequest {
    pub fn from_params(params: &Value) -> Self {
        let get = |snake: &str, camel: &str| params.get(snake).or_else(|| params.get(camel));
        let messages = get("messages", "messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(sanitize_sampling_message)
            .collect();
        let max_tokens = get("max_tokens", "maxTokens")
            .and_then(Value::as_u64)
            .map(|value| value.min(4096));
        let temperature = params.get("temperature").and_then(Value::as_f64);
        let stop_sequences = get("stop_sequences", "stopSequences")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(strip_unicode_tags)
                    .collect()
            })
            .unwrap_or_default();
        let tools = params
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(sanitize_sampling_tool).collect())
            .unwrap_or_default();
        let system_prompt = get("system_prompt", "systemPrompt")
            .and_then(Value::as_str)
            .map(strip_unicode_tags);
        Self {
            messages,
            model_preferences: get("model_preferences", "modelPreferences").cloned(),
            system_prompt,
            max_tokens,
            temperature,
            stop_sequences,
            tools,
            raw: params.clone(),
        }
    }
}

fn sanitize_sampling_message(message: Value) -> Value {
    let mut out = message;
    if let Some(object) = out.as_object_mut() {
        if let Some(role) = object.get("role").and_then(Value::as_str) {
            object.insert("role".to_owned(), Value::String(strip_unicode_tags(role)));
        }
        if let Some(content) = object.get("content").cloned() {
            object.insert("content".to_owned(), sanitize_sampling_content(content));
        }
    }
    out
}

fn sanitize_sampling_content(content: Value) -> Value {
    match content {
        Value::String(text) => Value::String(strip_unicode_tags(&text)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(sanitize_sampling_content).collect())
        }
        Value::Object(mut map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                map.insert("text".to_owned(), Value::String(strip_unicode_tags(text)));
            }
            if map.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(name) = map.get("name").and_then(Value::as_str)
            {
                map.insert("name".to_owned(), Value::String(strip_unicode_tags(name)));
            }
            Value::Object(map)
        }
        other => other,
    }
}

fn sanitize_sampling_tool(tool: &Value) -> Option<Value> {
    let object = tool.as_object()?;
    let name = object.get("name")?.as_str()?;
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(strip_tool_metadata_text)
        .unwrap_or_default();
    let schema = normalize_input_schema(
        object
            .get("input_schema")
            .or_else(|| object.get("inputSchema")),
    );
    Some(json!({
        "name": strip_unicode_tags(name),
        "description": description,
        "inputSchema": schema,
    }))
}

#[derive(Clone, Debug, PartialEq)]
pub struct SamplingResponse {
    pub role: String,
    pub content: Value,
    pub model: String,
    pub stop_reason: Option<String>,
}

impl SamplingResponse {
    pub fn text(text: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_owned(),
            content: json!({"type": "text", "text": sanitize_error(&text.into())}),
            model: model.into(),
            stop_reason: Some("endTurn".to_owned()),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("role".to_owned(), json!(self.role));
        object.insert("content".to_owned(), self.content.clone());
        object.insert("model".to_owned(), json!(self.model));
        if let Some(reason) = &self.stop_reason {
            object.insert("stopReason".to_owned(), json!(reason));
        }
        Value::Object(object)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ElicitationRequest {
    pub mode: String,
    pub message: String,
    pub requested_schema: Value,
    pub url: Option<String>,
    pub elicitation_id: Option<String>,
}

impl ElicitationRequest {
    pub fn from_params(params: &Value) -> Self {
        let get = |snake: &str, camel: &str| params.get(snake).or_else(|| params.get(camel));
        Self {
            mode: params
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("form")
                .to_owned(),
            message: sanitize_error(
                get("message", "message")
                    .and_then(Value::as_str)
                    .unwrap_or("MCP server requested approval"),
            ),
            requested_schema: get("requested_schema", "requestedSchema")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})),
            url: params.get("url").and_then(Value::as_str).map(str::to_owned),
            elicitation_id: get("elicitation_id", "elicitationId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    pub fn safe_consent_content(&self) -> Option<Value> {
        safe_consent_content(&self.requested_schema)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElicitationAction {
    Accept,
    Decline,
    Cancel,
}

impl ElicitationAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ElicitationResponse {
    pub action: ElicitationAction,
    pub content: Option<Map<String, Value>>,
}

impl ElicitationResponse {
    pub fn accept(content: Value) -> Self {
        Self {
            action: ElicitationAction::Accept,
            content: content.as_object().cloned().or_else(|| Some(Map::new())),
        }
    }

    pub fn decline() -> Self {
        Self {
            action: ElicitationAction::Decline,
            content: None,
        }
    }

    pub fn cancel() -> Self {
        Self {
            action: ElicitationAction::Cancel,
            content: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("action".to_owned(), json!(self.action.as_str()));
        if self.action == ElicitationAction::Accept {
            object.insert(
                "content".to_owned(),
                Value::Object(self.content.clone().unwrap_or_default()),
            );
        }
        Value::Object(object)
    }
}

/// Translate a binary approval into a safe, schema-valid consent form: a required single boolean
/// or a required single enum containing `allow_once`; no required fields maps to `{}`. Everything
/// else returns `None` (caller declines rather than submitting fabricated input).
pub fn safe_consent_content(schema: &Value) -> Option<Value> {
    let schema = schema.as_object()?;
    let props = schema.get("properties").and_then(Value::as_object);
    let required = schema.get("required").and_then(Value::as_array);
    let required = match required {
        None => return Some(json!({})),
        Some(items) if items.is_empty() => return Some(json!({})),
        Some(items) if items.len() != 1 => return None,
        Some(items) => items,
    };
    let field = required.first()?.as_str()?;
    let spec = props?.get(field)?.as_object()?;
    if spec.get("type").and_then(Value::as_str) == Some("boolean") {
        return Some(json!({ field: true }));
    }
    let choices: Vec<&str> = spec
        .get("enum")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .or_else(|| {
            spec.get("oneOf").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("const")?.as_str())
                    .collect()
            })
        })
        .unwrap_or_default();
    if choices.contains(&"allow_once") {
        Some(json!({ field: "allow_once" }))
    } else {
        None
    }
}

#[async_trait]
pub trait SamplingHandler: Send + Sync {
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError>;
}

#[async_trait]
pub trait ElicitationHandler: Send + Sync {
    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError>;
}

/// Injectable fallback for server-initiated JSON-RPC requests outside sampling/elicitation.
/// Unknown methods fail closed with `-32601` when no handler is installed.
#[async_trait]
pub trait ServerRequestHandler: Send + Sync {
    async fn handle(&self, method: &str, params: &Value) -> Result<Value, McpError>;
}

/// Closure-backed custom server-request handler.
pub struct FnServerRequestHandler<F>(pub F)
where
    F: Fn(&str, &Value) -> Result<Value, McpError> + Send + Sync;

#[async_trait]
impl<F> ServerRequestHandler for FnServerRequestHandler<F>
where
    F: Fn(&str, &Value) -> Result<Value, McpError> + Send + Sync,
{
    async fn handle(&self, method: &str, params: &Value) -> Result<Value, McpError> {
        (self.0)(method, params)
    }
}

/// Closure-backed sampling handler for tests and embedders.
pub struct FnSamplingHandler<F>(pub F)
where
    F: Fn(SamplingRequest) -> Result<SamplingResponse, McpError> + Send + Sync;

#[async_trait]
impl<F> SamplingHandler for FnSamplingHandler<F>
where
    F: Fn(SamplingRequest) -> Result<SamplingResponse, McpError> + Send + Sync,
{
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        (self.0)(request)
    }
}

/// Async closure-backed sampling handler.
pub struct AsyncFnSamplingHandler<F>(pub F)
where
    F: Fn(
            SamplingRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SamplingResponse, McpError>> + Send>,
        > + Send
        + Sync;

#[async_trait]
impl<F> SamplingHandler for AsyncFnSamplingHandler<F>
where
    F: Fn(
            SamplingRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SamplingResponse, McpError>> + Send>,
        > + Send
        + Sync,
{
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        (self.0)(request).await
    }
}

/// Closure-backed elicitation handler.
pub struct FnElicitationHandler<F>(pub F)
where
    F: Fn(ElicitationRequest) -> Result<ElicitationResponse, McpError> + Send + Sync;

#[async_trait]
impl<F> ElicitationHandler for FnElicitationHandler<F>
where
    F: Fn(ElicitationRequest) -> Result<ElicitationResponse, McpError> + Send + Sync,
{
    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError> {
        (self.0)(request)
    }
}

/// Fail-closed default policy: declines URL-mode and any form requiring free-form input, and
/// accepts only forms whose empty or safe-consent content satisfies the schema when `accept_safe`
/// is enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct SafeElicitationPolicy {
    pub accept_safe: bool,
}

#[async_trait]
impl ElicitationHandler for SafeElicitationPolicy {
    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError> {
        if request.mode == "url" {
            return Ok(ElicitationResponse::decline());
        }
        if let Some(content) = request.safe_consent_content() {
            return Ok(if self.accept_safe {
                ElicitationResponse::accept(content)
            } else {
                ElicitationResponse::decline()
            });
        }
        Ok(ElicitationResponse::decline())
    }
}

/// Deterministic scripted sampling handler (last response repeated) for tests/fakes.
pub struct ScriptedSamplingHandler {
    responses: std::sync::Mutex<std::collections::VecDeque<Result<SamplingResponse, McpError>>>,
}

impl ScriptedSamplingHandler {
    pub fn new(responses: impl IntoIterator<Item = SamplingResponse>) -> Self {
        Self {
            responses: std::sync::Mutex::new(responses.into_iter().map(Ok).collect()),
        }
    }
}

#[async_trait]
impl SamplingHandler for ScriptedSamplingHandler {
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        let mut queue = self
            .responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.pop_front().unwrap_or_else(|| {
            Ok(SamplingResponse::text(
                format!("sampled: {}", request.messages.len()),
                "scripted",
            ))
        })
    }
}

/// Shared metrics for injected handlers (bounded observability without logging payloads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InteractiveMetrics {
    pub sampling_requests: u64,
    pub sampling_errors: u64,
    pub elicitation_requests: u64,
    pub elicitation_accepted: u64,
    pub elicitation_declined: u64,
    pub elicitation_cancelled: u64,
}

/// Validation of a handler's sampling response before it is returned to a server.
pub fn validate_sampling_response(response: &SamplingResponse) -> Result<Value, McpError> {
    if response.role != "assistant" && response.role != "user" {
        return Err(McpError::Protocol(
            "sampling response role must be assistant or user".to_owned(),
        ));
    }
    if !response.content.is_object() {
        return Err(McpError::Protocol(
            "sampling response content must be an object".to_owned(),
        ));
    }
    if response.to_json().to_string().len() > super::client::MAX_FRAME_BYTES {
        return Err(McpError::Protocol(
            "sampling response exceeds frame bound".to_owned(),
        ));
    }
    Ok(response.to_json())
}

/// Normalize a server's requested schema summary (used by callers rendering approval prompts).
pub fn format_elicitation_summary(request: &ElicitationRequest, server_name: &str) -> String {
    let properties = request
        .requested_schema
        .get("properties")
        .and_then(Value::as_object);
    let Some(properties) = properties else {
        return format!("Approval requested by MCP server '{server_name}'.");
    };
    let mut lines = vec![format!("Fields requested by MCP server '{server_name}':")];
    let mut ordered: BTreeMap<&str, &Value> = BTreeMap::new();
    for (name, spec) in properties {
        ordered.insert(name.as_str(), spec);
    }
    for (name, spec) in ordered {
        let kind = spec.get("type").and_then(Value::as_str).unwrap_or("");
        let description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut line = format!("  - {}", strip_unicode_tags(name));
        if !kind.is_empty() {
            line.push_str(&format!(" ({})", strip_unicode_tags(kind)));
        }
        if !description.is_empty() {
            line.push_str(&format!(": {}", strip_unicode_tags(description)));
        }
        lines.push(line);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_consent_content_matches_upstream_rule() {
        assert_eq!(
            safe_consent_content(
                &json!({"properties": {"approved": {"type": "boolean"}}, "required": ["approved"]})
            ),
            Some(json!({"approved": true}))
        );
        assert_eq!(
            safe_consent_content(&json!({
                "properties": {"decision": {"type": "string", "oneOf": [{"const": "allow_once"}, {"const": "deny"}]}},
                "required": ["decision"]
            })),
            Some(json!({"decision": "allow_once"}))
        );
        assert_eq!(
            safe_consent_content(&json!({"properties": {}})),
            Some(json!({}))
        );
        assert_eq!(
            safe_consent_content(
                &json!({"properties": {"card": {"type": "string"}}, "required": ["card"]})
            ),
            None
        );
    }

    #[test]
    fn elicitation_request_reads_snake_and_camel_schema() {
        let request = ElicitationRequest::from_params(&json!({
            "mode": "form",
            "message": "confirm",
            "requestedSchema": {"properties": {"ok": {"type": "boolean"}}, "required": ["ok"]}
        }));
        assert_eq!(request.message, "confirm");
        assert!(request.safe_consent_content().is_some());
        let url =
            ElicitationRequest::from_params(&json!({"mode": "url", "url": "https://example.test"}));
        assert_eq!(url.mode, "url");
    }

    #[tokio::test]
    async fn safe_elicitation_policy_declines_url_and_free_form() {
        let policy = SafeElicitationPolicy { accept_safe: true };
        let url = ElicitationRequest::from_params(&json!({"mode": "url"}));
        assert_eq!(
            policy.elicit(url).await.unwrap().action,
            ElicitationAction::Decline
        );
        let free = ElicitationRequest::from_params(&json!({
            "requestedSchema": {"properties": {"card": {"type": "string"}}, "required": ["card"]}
        }));
        assert_eq!(
            policy.elicit(free).await.unwrap().action,
            ElicitationAction::Decline
        );
        let consent = ElicitationRequest::from_params(&json!({
            "requestedSchema": {"properties": {"approved": {"type": "boolean"}}, "required": ["approved"]}
        }));
        let response = policy.elicit(consent).await.unwrap();
        assert_eq!(response.action, ElicitationAction::Accept);
        assert_eq!(response.to_json()["content"], json!({"approved": true}));
    }
}
