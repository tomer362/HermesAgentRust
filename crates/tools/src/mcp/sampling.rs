//! Model-backed MCP sampling handler (`sampling/createMessage`).
//!
//! Ports upstream `tools/mcp/sampling.py::SamplingHandler`: per-server config
//! (`max_rpm`, `timeout`, `max_tokens_cap`, `max_tool_rounds`, `expose_client_tools`,
//! `model`, `allowed_models`), a sliding-window per-minute rate limiter, model hint resolution
//! and allowed-model gate, MCP message/tool conversion, bounded tool-use rounds, sanitized
//! errors, metrics, cancellation and best-effort redacted audit lines. Production calls resolve
//! the profile's `auxiliary.mcp` route (falling back to the main model route) through
//! [`AuxiliaryTaskClient::complete_chat`]; tests inject a scripted [`SamplingBackend`].

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hermes_contracts::{Message, TokenUsage, ToolCall};
use hermes_providers::auxiliary_client::{AuxiliaryChatRequest, AuxiliaryTaskClient};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::audit::append_interactive_audit;
use super::client::McpError;
use super::content::sanitize_error;
use super::interactive::{
    SamplingHandler, SamplingRequest, SamplingResponse, validate_sampling_response,
};
use super::schema::{normalize_input_schema, strip_unicode_tags};

const DEFAULT_MAX_RPM: u32 = 10;
const DEFAULT_TIMEOUT_SECS: f64 = 30.0;
const DEFAULT_MAX_TOKENS_CAP: u64 = 4096;
const DEFAULT_MAX_TOOL_ROUNDS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplingLogLevel {
    Debug,
    Info,
    Warning,
}

impl SamplingLogLevel {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Self::Debug,
            "warning" => Self::Warning,
            _ => Self::Info,
        }
    }
}

/// `mcp_servers.<name>.sampling` configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct SamplingConfig {
    pub enabled: bool,
    pub max_rpm: u32,
    pub timeout: Duration,
    pub max_tokens_cap: u64,
    pub max_tool_rounds: u32,
    /// Opt-in `sampling: {tools: {}}` client capability (strict servers reject unknown
    /// sub-capabilities, so this stays off by default).
    pub expose_client_tools: bool,
    pub model: Option<String>,
    pub allowed_models: Vec<String>,
    pub log_level: SamplingLogLevel,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_rpm: DEFAULT_MAX_RPM,
            timeout: Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS),
            max_tokens_cap: DEFAULT_MAX_TOKENS_CAP,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            expose_client_tools: false,
            model: None,
            allowed_models: Vec::new(),
            log_level: SamplingLogLevel::Info,
        }
    }
}

/// Per-server sampling counters (mirrors upstream `SamplingHandler.metrics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SamplingMetrics {
    pub requests: u64,
    pub errors: u64,
    pub tokens_used: u64,
    pub tool_use_count: u64,
}

/// Cancel/session context read per request by [`ModelSamplingHandler`].
#[derive(Clone, Default)]
pub struct SamplingCallContext {
    pub session_id: Option<String>,
    pub cancel: Option<CancellationToken>,
}

/// One model call requested by the sampling handler.
#[derive(Clone, Debug)]
pub struct SamplingBackendRequest {
    pub session_id: Option<String>,
    /// Explicit model override (server config override or model hint), when resolved.
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    /// Provider tool definitions (`{"type":"function","function":{...}}`).
    pub tools: Vec<Value>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub timeout: Duration,
}

/// One tool call returned by the sampling model.
#[derive(Clone, Debug, PartialEq)]
pub struct SamplingToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Structured model reply consumed by [`ModelSamplingHandler`].
#[derive(Clone, Debug)]
pub struct SamplingBackendReply {
    pub model: String,
    pub text: Option<String>,
    pub tool_calls: Vec<SamplingToolCall>,
    /// `stop`, `tool_calls` or `length`.
    pub finish_reason: String,
    pub usage: TokenUsage,
}

/// Pluggable model backend for sampling (production: [`AuxiliarySamplingBackend`]).
#[async_trait]
pub trait SamplingBackend: Send + Sync {
    async fn generate(
        &self,
        request: SamplingBackendRequest,
    ) -> Result<SamplingBackendReply, McpError>;
}

/// Production sampling backend: resolves `auxiliary.mcp` (or the main route) per call through
/// the profile-scoped auxiliary client.
#[derive(Clone, Debug)]
pub struct AuxiliarySamplingBackend {
    profile_root: PathBuf,
}

impl AuxiliarySamplingBackend {
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        Self {
            profile_root: profile_root.into(),
        }
    }
}

#[async_trait]
impl SamplingBackend for AuxiliarySamplingBackend {
    async fn generate(
        &self,
        request: SamplingBackendRequest,
    ) -> Result<SamplingBackendReply, McpError> {
        let client = AuxiliaryTaskClient::new(self.profile_root.clone(), request.session_id, "mcp");
        let reply = client
            .complete_chat(AuxiliaryChatRequest {
                messages: request.messages,
                system_prompt: request.system_prompt,
                model: request.model,
                tools: request.tools,
                max_tokens: Some(request.max_tokens),
                temperature: request.temperature,
                timeout: Some(request.timeout),
            })
            .await
            .map_err(|message| {
                let unavailable =
                    message.contains("unavailable") || message.contains("could not be resolved");
                McpError::Rpc {
                    code: -1,
                    message: sanitize_error(&message),
                    data: unavailable.then(|| json!({"unavailable": true})),
                }
            })?;
        Ok(SamplingBackendReply {
            model: reply.model,
            text: reply.text,
            tool_calls: reply
                .tool_calls
                .into_iter()
                .map(|call| SamplingToolCall {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                })
                .collect(),
            finish_reason: reply.finish_reason,
            usage: reply.usage,
        })
    }
}

struct SamplingState {
    rate_timestamps: VecDeque<f64>,
    tool_loop_count: u32,
}

struct SamplingCounters {
    requests: AtomicU64,
    errors: AtomicU64,
    tokens_used: AtomicU64,
    tool_use_count: AtomicU64,
}

impl SamplingCounters {
    fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            tokens_used: AtomicU64::new(0),
            tool_use_count: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> SamplingMetrics {
        SamplingMetrics {
            requests: self.requests.load(Ordering::SeqCst),
            errors: self.errors.load(Ordering::SeqCst),
            tokens_used: self.tokens_used.load(Ordering::SeqCst),
            tool_use_count: self.tool_use_count.load(Ordering::SeqCst),
        }
    }
}

fn system_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn format_seconds(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if (seconds - seconds.round()).abs() < 1e-9 {
        format!("{}", seconds.round() as u64)
    } else {
        format!("{seconds:.3}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

enum ModelCallOutcome {
    Cancelled,
    Timeout,
    Backend(McpError),
}

/// Model-backed `sampling/createMessage` handler with guardrails.
pub struct ModelSamplingHandler {
    server_name: String,
    config: SamplingConfig,
    backend: Arc<dyn SamplingBackend>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    call_context: Option<Arc<dyn Fn() -> Option<SamplingCallContext> + Send + Sync>>,
    state: Mutex<SamplingState>,
    counters: SamplingCounters,
    audit_root: Option<PathBuf>,
    log_level: SamplingLogLevel,
}

impl ModelSamplingHandler {
    pub fn new(
        server_name: impl Into<String>,
        profile_root: impl Into<PathBuf>,
        config: SamplingConfig,
    ) -> Self {
        let root = profile_root.into();
        let log_level = config.log_level;
        Self {
            server_name: server_name.into(),
            config,
            backend: Arc::new(AuxiliarySamplingBackend::new(root.clone())),
            clock: Arc::new(system_secs),
            call_context: None,
            state: Mutex::new(SamplingState {
                rate_timestamps: VecDeque::new(),
                tool_loop_count: 0,
            }),
            counters: SamplingCounters::new(),
            audit_root: Some(root),
            log_level,
        }
    }

    pub fn with_backend(mut self, backend: Arc<dyn SamplingBackend>) -> Self {
        self.backend = backend;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_call_context(
        mut self,
        context: Arc<dyn Fn() -> Option<SamplingCallContext> + Send + Sync>,
    ) -> Self {
        self.call_context = Some(context);
        self
    }

    pub fn with_audit_root(mut self, root: Option<PathBuf>) -> Self {
        self.audit_root = root;
        self
    }

    pub fn config(&self) -> &SamplingConfig {
        &self.config
    }

    pub fn metrics(&self) -> SamplingMetrics {
        self.counters.snapshot()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SamplingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check_rate_limit(&self) -> bool {
        let now = (self.clock)();
        let mut state = self.lock();
        while state
            .rate_timestamps
            .front()
            .is_some_and(|stamp| *stamp <= now - 60.0)
        {
            state.rate_timestamps.pop_front();
        }
        if state.rate_timestamps.len() >= self.config.max_rpm as usize {
            return false;
        }
        state.rate_timestamps.push_back(now);
        true
    }

    fn resolve_model(&self, request: &SamplingRequest) -> Option<String> {
        if let Some(model) = &self.config.model {
            return Some(model.clone());
        }
        request
            .model_preferences
            .as_ref()
            .and_then(|prefs| prefs.get("hints"))
            .and_then(Value::as_array)
            .and_then(|hints| {
                hints.iter().find_map(|hint| {
                    hint.get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
            })
    }

    fn audit(&self, session_id: Option<&str>, outcome: &str, detail: &str) {
        let _ = self.log_level;
        append_interactive_audit(
            self.audit_root.as_deref(),
            session_id,
            "sampling",
            &self.server_name,
            outcome,
            detail,
        );
    }

    fn fail(&self, session_id: Option<&str>, message: String, data: Option<Value>) -> McpError {
        self.counters.errors.fetch_add(1, Ordering::SeqCst);
        let message = sanitize_error(&message);
        self.audit(session_id, "error", &format!("error={message}"));
        McpError::Rpc {
            code: -1,
            message,
            data,
        }
    }

    async fn call_model(
        &self,
        request: SamplingBackendRequest,
        cancel: Option<CancellationToken>,
    ) -> Result<SamplingBackendReply, ModelCallOutcome> {
        let timed = tokio::time::timeout(self.config.timeout, self.backend.generate(request));
        match cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(ModelCallOutcome::Cancelled),
                    outcome = timed => match outcome {
                        Ok(reply) => reply.map_err(ModelCallOutcome::Backend),
                        Err(_) => Err(ModelCallOutcome::Timeout),
                    },
                }
            }
            None => match timed.await {
                Ok(reply) => reply.map_err(ModelCallOutcome::Backend),
                Err(_) => Err(ModelCallOutcome::Timeout),
            },
        }
    }
}

#[async_trait]
impl SamplingHandler for ModelSamplingHandler {
    fn sampling_capability(&self) -> Value {
        if self.config.expose_client_tools {
            json!({"tools": {}})
        } else {
            json!({})
        }
    }

    async fn create_message(&self, request: SamplingRequest) -> Result<SamplingResponse, McpError> {
        let context = self.call_context.as_ref().and_then(|provider| provider());
        let session_id = context.as_ref().and_then(|ctx| ctx.session_id.clone());
        let session = session_id.as_deref();

        if !self.check_rate_limit() {
            return Err(self.fail(
                session,
                format!(
                    "Sampling rate limit exceeded for server '{}' ({} requests/minute)",
                    self.server_name, self.config.max_rpm
                ),
                None,
            ));
        }
        let resolved_model = self.resolve_model(&request);
        if !self.config.allowed_models.is_empty()
            && let Some(model) = resolved_model.as_deref().filter(|model| !model.is_empty())
            && !self
                .config
                .allowed_models
                .iter()
                .any(|allowed| allowed == model)
        {
            return Err(self.fail(
                session,
                format!(
                    "Model '{model}' not allowed for server '{}'. Allowed: {}",
                    self.server_name,
                    self.config.allowed_models.join(", ")
                ),
                None,
            ));
        }

        let messages = convert_sampling_messages(&request.messages);
        let tools: Vec<Value> = request
            .tools
            .iter()
            .filter_map(sampling_tool_definition)
            .collect();
        let max_tokens = request
            .max_tokens
            .unwrap_or(self.config.max_tokens_cap)
            .min(self.config.max_tokens_cap)
            .max(1);
        let backend_request = SamplingBackendRequest {
            session_id: session_id.clone(),
            model: resolved_model
                .clone()
                .filter(|model| !model.trim().is_empty()),
            system_prompt: request.system_prompt.clone(),
            messages,
            tools,
            max_tokens,
            temperature: request.temperature,
            timeout: self.config.timeout,
        };
        let cancel = context.as_ref().and_then(|ctx| ctx.cancel.clone());
        let reply = match self.call_model(backend_request, cancel).await {
            Ok(reply) => reply,
            Err(ModelCallOutcome::Cancelled) => {
                return Err(self.fail(
                    session,
                    format!(
                        "Sampling request cancelled for server '{}'",
                        self.server_name
                    ),
                    None,
                ));
            }
            Err(ModelCallOutcome::Timeout) => {
                return Err(self.fail(
                    session,
                    format!(
                        "Sampling LLM call timed out after {}s for server '{}'",
                        format_seconds(self.config.timeout),
                        self.server_name
                    ),
                    None,
                ));
            }
            Err(ModelCallOutcome::Backend(error)) => {
                let data = match &error {
                    McpError::Rpc { data, .. } => data.clone(),
                    _ => None,
                };
                let message = format!(
                    "Sampling LLM call failed: {}",
                    sanitize_error(&error.to_string())
                );
                let unavailable = data
                    .as_ref()
                    .and_then(|data| data.get("unavailable"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if unavailable {
                    // The session wrapper may fall back to the host registry; do not count a
                    // successful host fallback as a sampling error or write an error audit line.
                    return Err(McpError::Rpc {
                        code: -1,
                        message: sanitize_error(&message),
                        data,
                    });
                }
                return Err(self.fail(session, message, data));
            }
        };

        let total_tokens = reply
            .usage
            .input_tokens
            .saturating_add(reply.usage.output_tokens);
        self.counters.requests.fetch_add(1, Ordering::SeqCst);
        self.counters
            .tokens_used
            .fetch_add(total_tokens, Ordering::SeqCst);
        let model = reply.model.trim().to_owned();
        let model = if model.is_empty() {
            resolved_model.unwrap_or_else(|| "unknown".to_owned())
        } else {
            model
        };

        if !reply.tool_calls.is_empty() {
            self.counters.tool_use_count.fetch_add(1, Ordering::SeqCst);
            let round = {
                let mut state = self.lock();
                state.tool_loop_count = state.tool_loop_count.saturating_add(1);
                state.tool_loop_count
            };
            if self.config.max_tool_rounds == 0 || round > self.config.max_tool_rounds {
                self.lock().tool_loop_count = 0;
                let message = if self.config.max_tool_rounds == 0 {
                    format!(
                        "Tool loops disabled for server '{}' (max_tool_rounds=0)",
                        self.server_name
                    )
                } else {
                    format!(
                        "Tool loop limit exceeded for server '{}' (max {} rounds)",
                        self.server_name, self.config.max_tool_rounds
                    )
                };
                return Err(self.fail(session, message, None));
            }
            let mut blocks = Vec::with_capacity(reply.tool_calls.len());
            for (index, call) in reply.tool_calls.iter().enumerate() {
                let id = strip_unicode_tags(call.id.trim());
                let id = if id.is_empty() {
                    format!("call_{index}")
                } else {
                    id
                };
                let name = strip_unicode_tags(call.name.trim());
                let input = tool_call_input(&call.arguments);
                blocks.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": input,
                }));
            }
            let response = SamplingResponse {
                role: "assistant".to_owned(),
                content: Value::Array(blocks),
                model: model.clone(),
                stop_reason: Some("toolUse".to_owned()),
            };
            validate_sampling_response(&response).map_err(|error| {
                self.fail(
                    session,
                    format!("Sampling response validation failed: {error}"),
                    None,
                )
            })?;
            self.audit(
                session,
                "ok",
                &format!(
                    "mode=tool_use model={} tool_calls={} tokens={total_tokens}",
                    sanitize_error(&model),
                    reply.tool_calls.len()
                ),
            );
            return Ok(response);
        }

        self.lock().tool_loop_count = 0;
        let text = reply.text.unwrap_or_default();
        let stop_reason = match reply.finish_reason.trim().to_ascii_lowercase().as_str() {
            "length" => "maxTokens",
            "tool_calls" => "toolUse",
            _ => "endTurn",
        };
        let response = SamplingResponse {
            role: "assistant".to_owned(),
            content: json!({"type": "text", "text": sanitize_error(&text)}),
            model: model.clone(),
            stop_reason: Some(stop_reason.to_owned()),
        };
        validate_sampling_response(&response).map_err(|error| {
            self.fail(
                session,
                format!("Sampling response validation failed: {error}"),
                None,
            )
        })?;
        self.audit(
            session,
            "ok",
            &format!(
                "mode=text model={} tokens={total_tokens}",
                sanitize_error(&model)
            ),
        );
        Ok(response)
    }
}

fn tool_call_input(arguments: &Value) -> Value {
    match arguments {
        Value::Object(map) => Value::Object(map.clone()),
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"_raw": text})),
        other => json!({"_raw": other.to_string()}),
    }
}

fn sampling_tool_definition(tool: &Value) -> Option<Value> {
    let object = tool.as_object()?;
    let name = strip_unicode_tags(object.get("name")?.as_str()?.trim());
    if name.is_empty() {
        return None;
    }
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(strip_unicode_tags)
        .unwrap_or_default();
    let parameters = object
        .get("inputSchema")
        .or_else(|| object.get("input_schema"))
        .map(|schema| normalize_input_schema(Some(schema)))
        .unwrap_or_else(|| normalize_input_schema(None));
    Some(json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    }))
}

fn blocks_of(message: &Value) -> Vec<Value> {
    match message.get("content") {
        Some(Value::String(text)) => vec![json!({"type": "text", "text": text})],
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(_)) => vec![message["content"].clone()],
        _ => Vec::new(),
    }
}

fn tool_result_id(block: &Value) -> Option<&str> {
    block
        .get("toolUseId")
        .or_else(|| block.get("tool_use_id"))
        .and_then(Value::as_str)
}

fn tool_result_text(block: &Value) -> String {
    fn collect(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(text) => out.push(strip_unicode_tags(text)),
            Value::Array(items) => {
                for item in items {
                    collect(item, out);
                }
            }
            Value::Object(map) => {
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    out.push(strip_unicode_tags(text));
                } else if let Some(content) = map.get("content") {
                    collect(content, out);
                }
            }
            _ => {}
        }
    }
    let Some(content) = block.get("content") else {
        return String::new();
    };
    let mut parts = Vec::new();
    collect(content, &mut parts);
    parts.join("\n")
}

fn content_block_text(block: &Value) -> Option<String> {
    if let Some(text) = block.get("text").and_then(Value::as_str) {
        return Some(strip_unicode_tags(text));
    }
    match block.get("type").and_then(Value::as_str) {
        Some("image") => {
            let mime = block
                .get("mimeType")
                .or_else(|| block.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("image/*");
            Some(format!("[image: {}]", strip_unicode_tags(mime)))
        }
        Some("audio") => {
            let mime = block
                .get("mimeType")
                .or_else(|| block.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("audio/*");
            Some(format!("[audio: {}]", strip_unicode_tags(mime)))
        }
        _ => None,
    }
}

fn tool_use_block(block: &Value) -> Option<SamplingToolCall> {
    let object = block.as_object()?;
    let is_tool_use = object.get("type").and_then(Value::as_str) == Some("tool_use")
        || (object.contains_key("name") && object.contains_key("input"));
    if !is_tool_use {
        return None;
    }
    let name = strip_unicode_tags(object.get("name")?.as_str()?);
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(strip_unicode_tags)
        .unwrap_or_default();
    let arguments = tool_call_input(object.get("input").unwrap_or(&Value::Null));
    Some(SamplingToolCall {
        id,
        name,
        arguments,
    })
}

/// Convert MCP `SamplingMessage` payloads to runtime messages: tool results first, then an
/// assistant tool-call message or plain content. Image/audio blocks become bounded text
/// markers (the runtime message model is text-only).
pub fn convert_sampling_messages(raw_messages: &[Value]) -> Vec<Message> {
    let mut out = Vec::new();
    for message in raw_messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .map(strip_unicode_tags)
            .unwrap_or_else(|| "user".to_owned());
        let blocks = blocks_of(message);
        let (tool_results, others): (Vec<Value>, Vec<Value>) = blocks
            .into_iter()
            .partition(|block| tool_result_id(block).is_some());
        for block in tool_results {
            let Some(id) = tool_result_id(&block).map(strip_unicode_tags) else {
                continue;
            };
            if id.trim().is_empty() {
                continue;
            }
            out.push(Message::Tool {
                tool_call_id: id,
                content: tool_result_text(&block),
                effect_disposition: None,
            });
        }
        let (tool_uses, content_blocks): (Vec<Value>, Vec<Value>) = others
            .into_iter()
            .partition(|block| tool_use_block(block).is_some());
        let assistant = role == "assistant";
        if !tool_uses.is_empty() {
            let calls: Vec<ToolCall> = tool_uses
                .iter()
                .enumerate()
                .filter_map(|(index, block)| {
                    let mut call = tool_use_block(block)?;
                    if call.id.trim().is_empty() {
                        call.id = format!("call_{index}");
                    }
                    Some(ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments: call.arguments,
                    })
                })
                .collect();
            let text_parts: Vec<String> = content_blocks
                .iter()
                .filter_map(content_block_text)
                .collect();
            let content = if text_parts.is_empty() {
                None
            } else {
                Some(text_parts.join("\n"))
            };
            out.push(Message::AssistantToolCalls {
                calls,
                content,
                reasoning: Vec::new(),
            });
            continue;
        }
        let parts: Vec<String> = content_blocks
            .iter()
            .filter_map(content_block_text)
            .collect();
        if parts.is_empty() {
            continue;
        }
        let content = parts.join("\n");
        if assistant {
            out.push(Message::Assistant {
                content,
                reasoning: Vec::new(),
            });
        } else {
            out.push(Message::User { content });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct ScriptedBackend {
        replies: Mutex<VecDeque<Result<SamplingBackendReply, McpError>>>,
        requests: Mutex<Vec<SamplingBackendRequest>>,
        calls: AtomicUsize,
    }

    impl ScriptedBackend {
        fn new(replies: Vec<Result<SamplingBackendReply, McpError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl SamplingBackend for ScriptedBackend {
        async fn generate(
            &self,
            request: SamplingBackendRequest,
        ) -> Result<SamplingBackendReply, McpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err(McpError::Rpc {
                    code: -1,
                    message: "no scripted reply".to_owned(),
                    data: None,
                })
            })
        }
    }

    fn text_reply(text: &str, model: &str) -> Result<SamplingBackendReply, McpError> {
        Ok(SamplingBackendReply {
            model: model.to_owned(),
            text: Some(text.to_owned()),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        })
    }

    fn tool_reply() -> Result<SamplingBackendReply, McpError> {
        Ok(SamplingBackendReply {
            model: "test-model".to_owned(),
            text: None,
            tool_calls: vec![SamplingToolCall {
                id: "call_1".to_owned(),
                name: "get_weather".to_owned(),
                arguments: json!({"city": "London"}),
            }],
            finish_reason: "tool_calls".to_owned(),
            usage: TokenUsage::default(),
        })
    }

    fn make_handler(backend: Arc<ScriptedBackend>, config: SamplingConfig) -> ModelSamplingHandler {
        ModelSamplingHandler::new("srv", PathBuf::from("."), config)
            .with_backend(backend)
            .with_audit_root(None)
    }

    fn params(extra: Value) -> SamplingRequest {
        let mut base = json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "hello"}}],
            "maxTokens": 100
        });
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                base[key] = value;
            }
        }
        SamplingRequest::from_params(&base)
    }

    #[tokio::test]
    async fn text_sampling_forwards_messages_tools_and_temperature() {
        let backend = Arc::new(ScriptedBackend::new(vec![text_reply(
            "Hello there",
            "test-model",
        )]));
        let handler = make_handler(Arc::clone(&backend), SamplingConfig::default());
        let request = params(json!({
            "systemPrompt": "be nice",
            "temperature": 0.2,
            "modelPreferences": {"hints": [{"name": "hint-model"}]},
            "tools": [{"name": "ask", "description": "Ask", "inputSchema": {"type": "object"}}]
        }));
        let response = handler.create_message(request).await.unwrap();
        assert_eq!(response.content["text"], json!("Hello there"));
        assert_eq!(response.model, "test-model");
        assert_eq!(response.stop_reason.as_deref(), Some("endTurn"));
        let requests = backend.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model.as_deref(), Some("hint-model"));
        assert_eq!(requests[0].system_prompt.as_deref(), Some("be nice"));
        assert_eq!(requests[0].temperature, Some(0.2));
        assert_eq!(requests[0].max_tokens, 100);
        assert_eq!(requests[0].tools[0]["type"], json!("function"));
        assert_eq!(
            requests[0].tools[0]["function"]["parameters"]["required"],
            json!([])
        );
        assert_eq!(
            handler.metrics(),
            SamplingMetrics {
                requests: 1,
                errors: 0,
                tokens_used: 15,
                tool_use_count: 0,
            }
        );
    }

    #[tokio::test]
    async fn tool_use_rounds_are_bounded_and_zero_disables() {
        let backend = Arc::new(ScriptedBackend::new(vec![
            tool_reply(),
            tool_reply(),
            tool_reply(),
            tool_reply(),
        ]));
        let config = SamplingConfig {
            max_tool_rounds: 2,
            ..SamplingConfig::default()
        };
        let handler = make_handler(Arc::clone(&backend), config);
        let first = handler.create_message(params(json!({}))).await.unwrap();
        assert_eq!(first.stop_reason.as_deref(), Some("toolUse"));
        assert_eq!(first.content[0]["type"], json!("tool_use"));
        assert_eq!(first.content[0]["input"], json!({"city": "London"}));
        assert!(handler.create_message(params(json!({}))).await.is_ok());
        let limited = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(limited.to_string().contains("Tool loop limit exceeded"));
        assert_eq!(handler.metrics().errors, 1);
        assert_eq!(handler.metrics().tool_use_count, 3);

        let backend = Arc::new(ScriptedBackend::new(vec![tool_reply()]));
        let handler = make_handler(
            backend,
            SamplingConfig {
                max_tool_rounds: 0,
                ..SamplingConfig::default()
            },
        );
        let disabled = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(disabled.to_string().contains("Tool loops disabled"));
    }

    #[test]
    fn malformed_tool_arguments_are_wrapped_raw() {
        let backend = Arc::new(ScriptedBackend::new(vec![Ok(SamplingBackendReply {
            model: "m".to_owned(),
            text: None,
            tool_calls: vec![SamplingToolCall {
                id: "call_x".to_owned(),
                name: "some_tool".to_owned(),
                arguments: json!("not valid json {{{"),
            }],
            finish_reason: "tool_calls".to_owned(),
            usage: TokenUsage::default(),
        })]));
        let handler = make_handler(backend, SamplingConfig::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let response = runtime
            .block_on(handler.create_message(params(json!({}))))
            .unwrap();
        assert_eq!(
            response.content[0]["input"],
            json!({"_raw": "not valid json {{{"})
        );
    }

    #[tokio::test]
    async fn rate_limit_uses_sliding_window_and_injectable_clock() {
        let now = Arc::new(Mutex::new(1000.0_f64));
        let clock_now = Arc::clone(&now);
        let backend = Arc::new(ScriptedBackend::new(vec![
            text_reply("a", "m"),
            text_reply("b", "m"),
            text_reply("c", "m"),
        ]));
        let handler = make_handler(
            Arc::clone(&backend),
            SamplingConfig {
                max_rpm: 2,
                ..SamplingConfig::default()
            },
        )
        .with_clock(Arc::new(move || *clock_now.lock().unwrap()));
        assert!(handler.create_message(params(json!({}))).await.is_ok());
        assert!(handler.create_message(params(json!({}))).await.is_ok());
        let limited = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(limited.to_string().contains("rate limit"));
        assert_eq!(handler.metrics().errors, 1);
        *now.lock().unwrap() = 1061.0;
        assert!(handler.create_message(params(json!({}))).await.is_ok());
    }

    #[tokio::test]
    async fn model_override_and_allowed_models_gate() {
        let backend = Arc::new(ScriptedBackend::new(vec![text_reply("ok", "override")]));
        let handler = make_handler(
            Arc::clone(&backend),
            SamplingConfig {
                model: Some("override".to_owned()),
                allowed_models: vec!["override".to_owned()],
                ..SamplingConfig::default()
            },
        );
        let response = handler
            .create_message(params(json!({
                "modelPreferences": {"hints": [{"name": "hint"}]}
            })))
            .await
            .unwrap();
        assert_eq!(response.model, "override");
        assert_eq!(
            backend.requests.lock().unwrap()[0].model.as_deref(),
            Some("override")
        );

        let backend = Arc::new(ScriptedBackend::new(Vec::new()));
        let handler = make_handler(
            backend,
            SamplingConfig {
                model: Some("test-model".to_owned()),
                allowed_models: vec!["other".to_owned()],
                ..SamplingConfig::default()
            },
        );
        let error = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(error.to_string().contains("not allowed"));
    }

    struct HangingBackend;

    #[async_trait]
    impl SamplingBackend for HangingBackend {
        async fn generate(
            &self,
            _request: SamplingBackendRequest,
        ) -> Result<SamplingBackendReply, McpError> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    #[tokio::test]
    async fn timeout_and_cancellation_fail_closed() {
        let handler = ModelSamplingHandler::new(
            "srv",
            PathBuf::from("."),
            SamplingConfig {
                timeout: Duration::from_millis(10),
                ..SamplingConfig::default()
            },
        )
        .with_backend(Arc::new(HangingBackend))
        .with_audit_root(None);
        let error = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert_eq!(handler.metrics().errors, 1);

        let cancel = CancellationToken::new();
        cancel.cancel();
        let handler =
            ModelSamplingHandler::new("srv", PathBuf::from("."), SamplingConfig::default())
                .with_backend(Arc::new(HangingBackend))
                .with_audit_root(None)
                .with_call_context(Arc::new(move || {
                    Some(SamplingCallContext {
                        session_id: None,
                        cancel: Some(cancel.clone()),
                    })
                }));
        let error = handler.create_message(params(json!({}))).await.unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
    }

    #[test]
    fn sampling_messages_convert_tool_use_and_tool_results() {
        let messages = convert_sampling_messages(&[
            json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "call_2", "name": "get_weather", "input": {"city": "London"}}]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "toolUseId": "call_2", "content": [{"type": "text", "text": "sunny"}]}]
            }),
        ]);
        assert_eq!(messages.len(), 2);
        match &messages[0] {
            Message::AssistantToolCalls { calls, .. } => {
                assert_eq!(calls[0].name, "get_weather");
                assert_eq!(calls[0].arguments, json!({"city": "London"}));
            }
            other => panic!("unexpected {other:?}"),
        }
        match &messages[1] {
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call_2");
                assert_eq!(content, "sunny");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn failures_are_redacted_and_audited_without_prompt_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(ScriptedBackend::new(vec![Err(McpError::Rpc {
            code: -1,
            message: "provider failed token=supersecret".to_owned(),
            data: None,
        })]));
        let handler = ModelSamplingHandler::new("srv", dir.path(), SamplingConfig::default())
            .with_backend(backend);
        let request = params(json!({
            "systemPrompt": "private system prompt",
            "messages": [{"role": "user", "content": {"type": "text", "text": "private user secret"}}]
        }));
        let error = handler.create_message(request).await.unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
        assert!(!rendered.contains("supersecret"), "{rendered}");
        let log = std::fs::read(dir.path().join("logs/agent.log"))
            .or_else(|_| std::fs::read(dir.path().join("logs").join("agent.log")))
            .unwrap();
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("mcp.interactive.sampling"), "{log}");
        assert!(log.contains("outcome='error'"), "{log}");
        assert!(!log.contains("supersecret"), "{log}");
        assert!(!log.contains("private user secret"), "{log}");
        assert!(!log.contains("private system prompt"), "{log}");
    }

    #[test]
    fn capability_shape_is_opt_in() {
        let backend = Arc::new(ScriptedBackend::new(Vec::new()));
        let default_handler = make_handler(Arc::clone(&backend), SamplingConfig::default());
        assert_eq!(default_handler.sampling_capability(), json!({}));
        let tools_handler = make_handler(
            backend,
            SamplingConfig {
                expose_client_tools: true,
                ..SamplingConfig::default()
            },
        );
        assert_eq!(tools_handler.sampling_capability(), json!({"tools": {}}));
    }
}
