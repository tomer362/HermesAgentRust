//! Safe injectable handlers for server-initiated MCP requests: sampling
//! (`sampling/createMessage`) and elicitation (`elicitation/create`).
//!
//! The Rust client never calls a model or prompts a user by itself: server requests are answered
//! by injected handlers (or fail closed with JSON-RPC error `-32601`). `DefaultElicitationHandler`
//! declines URL-mode and unsupported forms, and `safe_consent_content` maps a binary approval to
//! the only schema-valid consent payloads upstream accepts (a required boolean or an
//! `allow_once` enum), never fabricating arbitrary fields.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::client::McpError;
use super::content::{sanitize_error, validate_media_block};
use super::schema::{normalize_input_schema, strip_tool_metadata_text, strip_unicode_tags};
use super::url_elicitation::UrlCompletionOutcome;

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

    /// Parse and validate a host/UI-supplied sampling result before it is sent to a server.
    pub fn from_json(value: &Value) -> Result<Self, McpError> {
        let object = value.as_object().ok_or_else(|| {
            McpError::Protocol("sampling response must be a JSON object".to_owned())
        })?;
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant")
            .to_owned();
        let content = object
            .get("content")
            .cloned()
            .ok_or_else(|| McpError::Protocol("sampling response is missing content".to_owned()))?;
        let model = object
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let stop_reason = object
            .get("stopReason")
            .or_else(|| object.get("stop_reason"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let response = Self {
            role,
            content,
            model,
            stop_reason,
        };
        validate_sampling_response(&response)?;
        Ok(response)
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

    /// URL-mode acceptance: the user consented to open the URL and the `content` field is
    /// omitted on the wire (MCP 2025-11-25 URL mode).
    pub fn accept_url() -> Self {
        Self {
            action: ElicitationAction::Accept,
            content: None,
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
        if self.action == ElicitationAction::Accept
            && let Some(content) = &self.content
        {
            object.insert("content".to_owned(), Value::Object(content.clone()));
        }
        Value::Object(object)
    }

    /// Parse a host/UI-supplied elicitation result (`accept` requires an object `content`;
    /// `decline`/`cancel` must not carry content).
    pub fn from_value(value: &Value) -> Result<Self, McpError> {
        Self::from_value_mode(value, false)
    }

    /// Parse a host/UI-supplied elicitation result for `url_mode`. URL-mode acceptance omits
    /// `content` (an absent/null/empty object is accepted and normalized to `None`); non-empty
    /// content is rejected fail-closed.
    pub fn from_value_mode(value: &Value, url_mode: bool) -> Result<Self, McpError> {
        let object = value.as_object().ok_or_else(|| {
            McpError::Protocol("elicitation response must be a JSON object".to_owned())
        })?;
        let action = match object.get("action").and_then(Value::as_str) {
            Some("accept") => ElicitationAction::Accept,
            Some("decline") => ElicitationAction::Decline,
            Some("cancel") => ElicitationAction::Cancel,
            other => {
                return Err(McpError::Protocol(format!(
                    "elicitation action must be accept, decline or cancel (got {other:?})"
                )));
            }
        };
        let content = match action {
            ElicitationAction::Accept if url_mode => match object.get("content") {
                None | Some(Value::Null) => None,
                Some(Value::Object(content)) if content.is_empty() => None,
                Some(_) => {
                    return Err(McpError::Protocol(
                        "URL-mode elicitation acceptance must not include content".to_owned(),
                    ));
                }
            },
            ElicitationAction::Accept => {
                let content = object
                    .get("content")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        McpError::Protocol(
                            "accept elicitation response requires an object content".to_owned(),
                        )
                    })?;
                Some(content.clone())
            }
            _ => {
                if object
                    .get("content")
                    .is_some_and(|value| !value.is_null() && !value.is_object())
                {
                    return Err(McpError::Protocol(
                        "decline/cancel elicitation response must not include content".to_owned(),
                    ));
                }
                if object
                    .get("content")
                    .and_then(Value::as_object)
                    .is_some_and(|content| !content.is_empty())
                {
                    return Err(McpError::Protocol(
                        "decline/cancel elicitation response must not include content".to_owned(),
                    ));
                }
                None
            }
        };
        Ok(Self { action, content })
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

/// One client filesystem root advertised to servers (`roots/list`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRoot {
    pub uri: String,
    pub name: Option<String>,
}

impl McpRoot {
    /// Validate and construct a root (`file://` URI, no control chars/userinfo/query/fragment).
    pub fn new(uri: impl Into<String>, name: Option<&str>) -> Result<Self, McpError> {
        let uri = uri.into();
        validate_root_uri(&uri)?;
        let name = name
            .map(strip_unicode_tags)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .map(|name| name.chars().take(256).collect());
        Ok(Self { uri, name })
    }

    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("uri".to_owned(), json!(self.uri));
        if let Some(name) = &self.name {
            object.insert("name".to_owned(), json!(name));
        }
        Value::Object(object)
    }
}

/// Validate a root URI: absolute `file://` URI with no credentials, query, fragment or control
/// characters (other URI schemes are rejected fail-closed).
pub fn validate_root_uri(uri: &str) -> Result<(), McpError> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(McpError::Protocol(
            "root URI must be non-empty and at most 2048 chars".to_owned(),
        ));
    }
    if trimmed.contains(['\r', '\n', '\0']) {
        return Err(McpError::Protocol(
            "root URI contains control characters".to_owned(),
        ));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|error| McpError::Protocol(format!("invalid root URI: {error}")))?;
    if parsed.scheme() != "file" {
        return Err(McpError::Protocol(format!(
            "root URI scheme must be file, got '{}'",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpError::Protocol(
            "root URI must not include credentials".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(McpError::Protocol(
            "root URI must not include a query or fragment".to_owned(),
        ));
    }
    if parsed.path().is_empty() {
        return Err(McpError::Protocol(
            "root URI must include an absolute path".to_owned(),
        ));
    }
    Ok(())
}

/// Injectable provider for server-initiated `roots/list` requests.
#[async_trait]
pub trait RootsProvider: Send + Sync {
    async fn list_roots(&self) -> Result<Vec<McpRoot>, McpError>;
}

/// Closure-backed roots provider.
pub struct FnRootsProvider<F>(pub F)
where
    F: Fn() -> Vec<McpRoot> + Send + Sync;

#[async_trait]
impl<F> RootsProvider for FnRootsProvider<F>
where
    F: Fn() -> Vec<McpRoot> + Send + Sync,
{
    async fn list_roots(&self) -> Result<Vec<McpRoot>, McpError> {
        Ok((self.0)())
    }
}

/// Parsed `notifications/progress` update delivered to an injected handler and notification
/// subscribers.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressUpdate {
    pub token: Value,
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

impl ProgressUpdate {
    pub fn from_params(params: &Value) -> Option<Self> {
        let token = params
            .get("progressToken")
            .or_else(|| params.get("progress_token"))?
            .clone();
        if !token.is_string() && !token.is_number() {
            return None;
        }
        let progress = params
            .get("progress")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())?;
        let total = params
            .get("total")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite());
        let message = params
            .get("message")
            .and_then(Value::as_str)
            .map(sanitize_error)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(1024).collect());
        Some(Self {
            token,
            progress,
            total,
            message,
        })
    }
}

/// Synchronous progress callback (kept short; notifications are also broadcast).
pub trait ProgressHandler: Send + Sync {
    fn on_progress(&self, update: &ProgressUpdate);
}

/// Closure-backed progress handler.
pub struct FnProgressHandler<F>(pub F)
where
    F: Fn(&ProgressUpdate) + Send + Sync;

impl<F> ProgressHandler for FnProgressHandler<F>
where
    F: Fn(&ProgressUpdate) + Send + Sync,
{
    fn on_progress(&self, update: &ProgressUpdate) {
        (self.0)(update);
    }
}

/// Validate elicitation form `content` against the requested schema (required fields present and
/// top-level JSON types/enums match). Fail-closed on malformed schemas.
pub fn validate_elicitation_content(
    schema: &Value,
    content: &Map<String, Value>,
) -> Result<(), McpError> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required.iter().filter_map(Value::as_str) {
            if !content.contains_key(field) {
                return Err(McpError::Protocol(format!(
                    "elicitation content is missing required field '{field}'"
                )));
            }
        }
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (name, value) in content {
        let Some(spec) = properties.get(name).and_then(Value::as_object) else {
            continue;
        };
        if let Some(expected) = spec.get("type").and_then(Value::as_str) {
            let valid = match expected {
                "string" => value.is_string(),
                "number" => value.is_number(),
                "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                "boolean" => value.is_boolean(),
                "object" => value.is_object(),
                "array" => value.is_array(),
                "null" => value.is_null(),
                _ => false,
            };
            if !valid {
                return Err(McpError::Protocol(format!(
                    "elicitation field '{name}' must be of type {expected}"
                )));
            }
        }
        if let Some(choices) = spec.get("enum").and_then(Value::as_array)
            && !choices.iter().any(|choice| choice == value)
        {
            return Err(McpError::Protocol(format!(
                "elicitation field '{name}' is not one of the allowed values"
            )));
        }
        if let Some(choices) = spec.get("oneOf").and_then(Value::as_array) {
            let constants: Vec<&Value> = choices
                .iter()
                .filter_map(|choice| choice.get("const"))
                .collect();
            if !constants.is_empty() && !constants.contains(&value) {
                return Err(McpError::Protocol(format!(
                    "elicitation field '{name}' is not one of the allowed values"
                )));
            }
        }
    }
    Ok(())
}

#[async_trait]
pub trait SamplingHandler: Send + Sync {
    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError>;

    /// Client-advertised `capabilities.sampling` object. Defaults to `{}`; handlers that expose
    /// opt-in sub-capabilities (such as `tools`) override this.
    fn sampling_capability(&self) -> Value {
        json!({})
    }
}

#[async_trait]
pub trait ElicitationHandler: Send + Sync {
    async fn elicit(&self, request: ElicitationRequest) -> Result<ElicitationResponse, McpError>;

    /// Client-advertised `capabilities.elicitation` object. Defaults to `{}` (form mode);
    /// handlers that also support URL mode return `{"form": {}, "url": {}}`.
    fn elicitation_capability(&self) -> Value {
        json!({})
    }

    /// Notify the handler about `notifications/elicitation/complete`; unknown/repeated ids are
    /// ignored by implementations.
    fn on_elicitation_complete(&self, elicitation_id: &str) {
        let _ = elicitation_id;
    }

    /// Bounded wait for `notifications/elicitation/complete` after an accepted URL-mode
    /// elicitation during automatic `-32042` retry. Handlers that do not track completion treat
    /// acceptance as complete.
    async fn wait_for_url_completion(
        &self,
        elicitation_id: &str,
        timeout: Duration,
    ) -> UrlCompletionOutcome {
        let _ = (elicitation_id, timeout);
        UrlCompletionOutcome::Completed
    }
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

fn validate_sampling_content_block(block: &Value) -> Result<(), McpError> {
    let object = block.as_object().ok_or_else(|| {
        McpError::Protocol("sampling content block must be a JSON object".to_owned())
    })?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::Protocol("sampling content block is missing type".to_owned()))?;
    match kind {
        "text" => {
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return Err(McpError::Protocol(
                    "sampling text content block is missing string text".to_owned(),
                ));
            };
            if text.len() > super::client::MAX_FRAME_BYTES {
                return Err(McpError::Protocol(
                    "sampling text content block exceeds frame bound".to_owned(),
                ));
            }
            Ok(())
        }
        "image" | "audio" => validate_media_block(block, kind)
            .map(|_| ())
            .map_err(|error| {
                McpError::Protocol(format!("invalid sampling {kind} content block: {error}"))
            }),
        "tool_use" => {
            let id_ok = object
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
            let name_ok = object
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty());
            let input_ok = object.get("input").is_some_and(Value::is_object);
            if !id_ok || !name_ok || !input_ok {
                return Err(McpError::Protocol(
                    "sampling tool_use content block requires string id/name and object input"
                        .to_owned(),
                ));
            }
            Ok(())
        }
        other => Err(McpError::Protocol(format!(
            "unsupported sampling content block type '{other}'"
        ))),
    }
}

/// Validation of a handler's sampling response before it is returned to a server: role, model,
/// text/media/tool_use block shape, base64/media limits and frame bound.
pub fn validate_sampling_response(response: &SamplingResponse) -> Result<Value, McpError> {
    if response.role != "assistant" && response.role != "user" {
        return Err(McpError::Protocol(
            "sampling response role must be assistant or user".to_owned(),
        ));
    }
    if response.model.trim().is_empty() || response.model.chars().count() > 200 {
        return Err(McpError::Protocol(
            "sampling response model must be a non-empty string (max 200 chars)".to_owned(),
        ));
    }
    if let Some(reason) = &response.stop_reason
        && (reason.is_empty() || reason.chars().count() > 64)
    {
        return Err(McpError::Protocol(
            "sampling response stopReason must be 1..64 chars".to_owned(),
        ));
    }
    match &response.content {
        Value::Object(_) => validate_sampling_content_block(&response.content)?,
        Value::Array(items) if !items.is_empty() && items.len() <= 16 => {
            for item in items {
                validate_sampling_content_block(item)?;
            }
        }
        _ => {
            return Err(McpError::Protocol(
                "sampling response content must be a content block object or a 1..16 item array"
                    .to_owned(),
            ));
        }
    }
    let serialized = response.to_json();
    if serialized.to_string().len() > super::client::MAX_FRAME_BYTES {
        return Err(McpError::Protocol(
            "sampling response exceeds frame bound".to_owned(),
        ));
    }
    Ok(serialized)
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
