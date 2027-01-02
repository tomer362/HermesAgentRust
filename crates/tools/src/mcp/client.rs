//! Bounded MCP client: stdio (newline-delimited JSON-RPC 2.0) plus Streamable HTTP and legacy
//! HTTP+SSE remote transports, request/response matching, connect/initialize, paginated
//! `tools/list`, `tools/call`, resources/prompts discovery, server notification dispatch,
//! injectable sampling/elicitation request handling, timeouts, OAuth bearer refresh,
//! reconnect/retry controls and a safe child env.
//!
//! Ports the core transport/discovery contract of upstream `tools/mcp/{client,transport,
//! config,handlers,sampling}.py` without the Python `mcp` SDK.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::blob_cache::McpBlobCache;
use super::cache::config_fingerprint;
use super::config::{LifecycleConfig, ServerConfig};
use super::content::{
    CallToolResult, render_resource_blob, sanitize_error, tool_error_json, truncate_mcp_text_result,
};
use super::elicitation_retry::{
    MAX_URL_ELICITATION_RETRIES, URL_ELICITATION_COMPLETION_TIMEOUT,
    fulfill_required_url_elicitations, is_url_elicitation_required,
    sanitized_url_elicitation_error,
};
use super::inbound::{FrameReplySink, InboundDispatcher, ReplySink};
use super::interactive::{
    ElicitationHandler, ElicitationRequest, ProgressHandler, RootsProvider, SamplingHandler,
    SamplingRequest, ServerRequestHandler, validate_elicitation_content, validate_root_uri,
    validate_sampling_response,
};
use super::interactive_session::{CallContextGuard, CallContextSlot, SessionInteractiveContext};
use super::protocol::{
    FrameTransport, ProtocolMode, STATELESS_PROTOCOL_VERSION, is_acceptable_discover_version,
    is_modern_handshake_rejection, is_supported_protocol_version, result_protocol_version,
};
use super::schema::{strip_unicode_tags, strip_unicode_tags_deep};
use super::transport::{HttpTransport, RemoteTransport, is_streamable_http_rejection};

pub const PROTOCOL_VERSION: &str = "2025-03-26";
pub const MAX_LIST_PAGES: usize = 50;
/// Upper bound for a single stdout JSON-RPC frame (bytes).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INTERNAL_ERROR: i64 = -32603;
/// Maximum generated utility/list payload returned to the model (chars, same cap as tool results).
const MAX_INTERACTIVE_PAYLOAD_CHARS: usize = 2_000_000;

/// Injectable server-request handlers and capability advertisement options.
#[derive(Clone, Default)]
pub struct ClientOptions {
    pub sampling: Option<Arc<dyn SamplingHandler>>,
    pub elicitation: Option<Arc<dyn ElicitationHandler>>,
    /// Consent gate for `subscribe_event`; absent fails closed (approval unavailable).
    pub events_consent: Option<Arc<dyn super::events::EventsConsentHandler>>,
    /// Optional fallback handler for other server-initiated request methods.
    pub server_requests: Option<Arc<dyn ServerRequestHandler>>,
    /// Filesystem roots advertised via `roots/list` (capability only advertised when present).
    pub roots: Option<Arc<dyn RootsProvider>>,
    /// Optional progress callback receiving parsed `notifications/progress` updates.
    pub progress: Option<Arc<dyn ProgressHandler>>,
    /// Shared per-connection slot used to bind each tool call's interactive session context.
    pub call_context: Option<Arc<CallContextSlot>>,
    /// Optional cache for MCP image/audio/resource binary blobs.
    pub blob_cache: Option<Arc<dyn McpBlobCache>>,
    /// Optional profile-scoped response cache for `resources/read` and `prompts/get`.
    pub response_cache: Option<Arc<dyn super::response_cache::McpResponseCache>>,
    /// TTL applied to new response cache entries (default 60s).
    pub response_cache_ttl: Option<Duration>,
}

impl std::fmt::Debug for ClientOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClientOptions")
            .field("sampling", &self.sampling.is_some())
            .field("elicitation", &self.elicitation.is_some())
            .field("events_consent", &self.events_consent.is_some())
            .field("server_requests", &self.server_requests.is_some())
            .field("roots", &self.roots.is_some())
            .field("progress", &self.progress.is_some())
            .field("call_context", &self.call_context.is_some())
            .field("blob_cache", &self.blob_cache.is_some())
            .field("response_cache", &self.response_cache.is_some())
            .finish()
    }
}

/// Server notification (e.g. `notifications/tools/list_changed`) relayed to subscribers.
#[derive(Clone, Debug, PartialEq)]
pub struct McpNotification {
    pub method: String,
    pub params: Option<Value>,
}

/// SEP-2549 cache hints from the last `tools/list` response.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolsListMeta {
    pub ttl_ms: Option<f64>,
    pub cache_scope: Option<String>,
}

/// Generated utility tool family dispatched to MCP resources/prompts/events methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UtilityKind {
    ListResources,
    ReadResource,
    SubscribeResource,
    UnsubscribeResource,
    ListPrompts,
    GetPrompt,
    ListEventTypes,
    SubscribeEvent,
    UnsubscribeEvent,
}

impl UtilityKind {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::ListResources => "list_resources",
            Self::ReadResource => "read_resource",
            Self::SubscribeResource => "subscribe_resource",
            Self::UnsubscribeResource => "unsubscribe_resource",
            Self::ListPrompts => "list_prompts",
            Self::GetPrompt => "get_prompt",
            Self::ListEventTypes => "list_event_types",
            Self::SubscribeEvent => "subscribe_event",
            Self::UnsubscribeEvent => "unsubscribe_event",
        }
    }

    /// Parse a cached `handler_key`/tool name back into its utility family (the inverse of
    /// [`Self::tool_name`]); unknown keys are ignored fail-closed.
    pub fn from_tool_name(name: &str) -> Option<Self> {
        match name {
            "list_resources" => Some(Self::ListResources),
            "read_resource" => Some(Self::ReadResource),
            "subscribe_resource" => Some(Self::SubscribeResource),
            "unsubscribe_resource" => Some(Self::UnsubscribeResource),
            "list_prompts" => Some(Self::ListPrompts),
            "get_prompt" => Some(Self::GetPrompt),
            "list_event_types" => Some(Self::ListEventTypes),
            "subscribe_event" => Some(Self::SubscribeEvent),
            "unsubscribe_event" => Some(Self::UnsubscribeEvent),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListedResource {
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    pub annotations: Option<Value>,
}

impl ListedResource {
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let uri = object.get("uri")?.as_str()?.to_owned();
        if uri.is_empty() {
            return None;
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(strip_unicode_tags);
        let mime_type = object
            .get("mimeType")
            .or_else(|| object.get("mime_type"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        Some(Self {
            uri,
            name,
            description,
            mime_type,
            annotations: object
                .get("annotations")
                .filter(|value| value.is_object())
                .cloned(),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("uri".to_owned(), json!(self.uri));
        entry.insert("name".to_owned(), json!(self.name));
        if let Some(description) = &self.description {
            entry.insert("description".to_owned(), json!(description));
        }
        if let Some(mime) = &self.mime_type {
            entry.insert("mimeType".to_owned(), json!(mime));
        }
        Value::Object(entry)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PromptArgument {
    pub name: String,
    pub description: Option<String>,
    pub required: bool,
}

impl PromptArgument {
    pub fn to_json(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("name".to_owned(), json!(self.name));
        if let Some(description) = &self.description {
            entry.insert("description".to_owned(), json!(description));
        }
        if self.required {
            entry.insert("required".to_owned(), json!(true));
        }
        Value::Object(entry)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListedPrompt {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Vec<PromptArgument>,
}

impl ListedPrompt {
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        if name.is_empty() {
            return None;
        }
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(strip_unicode_tags);
        let arguments = object
            .get("arguments")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let object = item.as_object()?;
                        let name = object.get("name")?.as_str()?.to_owned();
                        if name.is_empty() {
                            return None;
                        }
                        Some(PromptArgument {
                            name,
                            description: object
                                .get("description")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty())
                                .map(strip_unicode_tags),
                            required: object
                                .get("required")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            name,
            description,
            arguments,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("name".to_owned(), json!(self.name));
        if let Some(description) = &self.description {
            entry.insert("description".to_owned(), json!(description));
        }
        if !self.arguments.is_empty() {
            entry.insert(
                "arguments".to_owned(),
                Value::Array(self.arguments.iter().map(PromptArgument::to_json).collect()),
            );
        }
        Value::Object(entry)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResourceReadResult {
    pub contents: Vec<Value>,
}

impl ResourceReadResult {
    pub fn from_json(value: &Value) -> Self {
        let contents = value
            .get("contents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Self { contents }
    }

    pub fn render_for_model(&self, server_name: &str) -> String {
        self.render_for_model_with_cache(server_name, None)
    }

    /// Render resource contents, materializing binary blobs through an optional cache.
    pub fn render_for_model_with_cache(
        &self,
        server_name: &str,
        blob_cache: Option<&dyn McpBlobCache>,
    ) -> String {
        let _ = server_name;
        let mut parts = Vec::new();
        for block in &self.contents {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                parts.push(strip_unicode_tags(text));
                continue;
            }
            if let Some(blob) = block.get("blob").and_then(Value::as_str) {
                let uri = block
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(strip_unicode_tags)
                    .unwrap_or_default();
                let mime = block
                    .get("mimeType")
                    .or_else(|| block.get("mime_type"))
                    .and_then(Value::as_str)
                    .map(strip_unicode_tags)
                    .unwrap_or_default();
                parts.push(render_resource_blob(blob, &uri, &mime, blob_cache));
            }
        }
        json!({"result": truncate_mcp_text_result(&parts.join("\n"))}).to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PromptGetResult {
    pub description: Option<String>,
    pub messages: Vec<Value>,
}

impl PromptGetResult {
    pub fn from_json(value: &Value) -> Self {
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(strip_unicode_tags);
        let messages = value
            .get("messages")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|message| {
                        let mut entry = Map::new();
                        if let Some(role) = message.get("role").and_then(Value::as_str) {
                            entry.insert("role".to_owned(), json!(strip_unicode_tags(role)));
                        }
                        if let Some(content) = message.get("content") {
                            let content =
                                if let Some(text) = content.get("text").and_then(Value::as_str) {
                                    Value::String(strip_unicode_tags(text))
                                } else if let Some(text) = content.as_str() {
                                    Value::String(strip_unicode_tags(text))
                                } else {
                                    strip_unicode_tags_deep(content)
                                };
                            entry.insert("content".to_owned(), content);
                        }
                        strip_unicode_tags_deep(&Value::Object(entry))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            description,
            messages,
        }
    }

    pub fn render_for_model(&self) -> String {
        let mut payload = Map::new();
        payload.insert("messages".to_owned(), Value::Array(self.messages.clone()));
        if let Some(description) = &self.description {
            payload.insert("description".to_owned(), json!(description));
        }
        Value::Object(payload).to_string()
    }
}

const SAFE_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR",
];
const SAFE_ENV_KEYS_CASE_INSENSITIVE: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

#[derive(Clone, Debug, PartialEq)]
pub enum McpError {
    Config(String),
    Transport(String),
    Timeout {
        method: String,
        timeout: Duration,
    },
    Protocol(String),
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    Closed(String),
    Cancelled(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) | Self::Transport(message) | Self::Protocol(message) => {
                formatter.write_str(message)
            }
            Self::Timeout { method, timeout } => write!(
                formatter,
                "MCP request '{method}' timed out after {:.1}s",
                timeout.as_secs_f64()
            ),
            Self::Rpc {
                code,
                message,
                data,
            } => match data {
                Some(data) => write!(formatter, "MCP error {code}: {message} ({data})"),
                None => write!(formatter, "MCP error {code}: {message}"),
            },
            Self::Closed(message) => write!(formatter, "MCP connection closed: {message}"),
            Self::Cancelled(message) => write!(formatter, "MCP request cancelled: {message}"),
        }
    }
}

impl std::error::Error for McpError {}

impl McpError {
    /// Permanent errors (config/URL/non-MCP/auth rejection) are not retried by the reconnect
    /// budget; transport/timeout/closed errors are transient.
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Config(_) => true,
            Self::Rpc { code, .. } => *code != -32603,
            Self::Protocol(_) => true,
            Self::Transport(_) | Self::Timeout { .. } | Self::Closed(_) | Self::Cancelled(_) => {
                false
            }
        }
    }

    pub fn is_auth_error(&self) -> bool {
        let message = self.to_string().to_ascii_lowercase();
        message.contains("credentials rejected")
            || message.contains("authentication failed")
            || message.contains("http 401")
            || message.contains("http 403")
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    pub fn is_method_not_found(&self) -> bool {
        match self {
            Self::Rpc { code, message, .. } => {
                *code == JSONRPC_METHOD_NOT_FOUND
                    || message.to_ascii_lowercase().contains("method not found")
                    || message.to_ascii_lowercase().contains("unknown method")
            }
            _ => false,
        }
    }

    pub fn model_message(&self) -> String {
        sanitize_error(&format!("MCP call failed: {self}"))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: Option<Value>,
    pub server_info: Option<Value>,
}

impl InitializeResult {
    fn advertises(&self, family: &str) -> bool {
        match &self.capabilities {
            None => true,
            Some(Value::Object(capabilities)) => capabilities
                .get(family)
                .is_some_and(|capability| !capability.is_null()),
            Some(_) => true,
        }
    }

    /// False only when the server explicitly advertised capabilities without `tools`
    /// (prompt-/resource-only servers); missing capability info keeps the legacy fallback.
    pub fn advertises_tools(&self) -> bool {
        self.advertises("tools")
    }

    pub fn advertises_resources(&self) -> bool {
        self.advertises("resources")
    }

    /// True only when the server explicitly advertises `resources.subscribe: true`.
    pub fn advertises_resource_subscribe(&self) -> bool {
        self.capability_value("resources")
            .and_then(|value| value.get("subscribe"))
            .and_then(Value::as_bool)
            == Some(true)
    }

    pub fn advertises_prompts(&self) -> bool {
        self.advertises("prompts")
    }

    pub fn advertises_sampling(&self) -> bool {
        self.advertises("sampling")
    }

    pub fn advertises_elicitation(&self) -> bool {
        self.advertises("elicitation")
    }

    pub fn capability_value(&self, family: &str) -> Option<&Value> {
        self.capabilities
            .as_ref()?
            .as_object()?
            .get(family)
            .filter(|value| !value.is_null())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ListedTool {
    pub name: String,
    pub description: String,
    pub input_schema: Option<Value>,
    pub read_only_hint: bool,
    pub annotations: Option<Value>,
}

impl ListedTool {
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let name = object.get("name")?.as_str()?.to_owned();
        if name.is_empty() {
            return None;
        }
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let input_schema = object
            .get("inputSchema")
            .or_else(|| object.get("input_schema"))
            .filter(|value| value.is_object())
            .cloned();
        let annotations = object
            .get("annotations")
            .filter(|value| value.is_object())
            .cloned();
        let read_only_hint = annotations
            .as_ref()
            .and_then(|value| {
                value
                    .get("readOnlyHint")
                    .or_else(|| value.get("read_only_hint"))
            })
            .and_then(Value::as_bool)
            == Some(true);
        Some(Self {
            name,
            description,
            input_schema,
            read_only_hint,
            annotations,
        })
    }
}

pub fn build_safe_env(user_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars() {
        let upper = key.to_ascii_uppercase();
        if SAFE_ENV_KEYS.contains(&key.as_str())
            || SAFE_ENV_KEYS_CASE_INSENSITIVE
                .iter()
                .any(|safe| *safe == upper)
            || key.starts_with("XDG_")
            || matches!(key.as_str(), "HERMES_KANBAN_DB" | "HERMES_KANBAN_BOARD")
        {
            env.insert(key, value);
        }
    }
    if let Ok(home) = std::env::var("HERMES_HOME")
        && !home.is_empty()
    {
        env.insert("HERMES_HOME".to_owned(), home);
    }
    for (key, value) in user_env {
        env.insert(key.clone(), value.clone());
    }
    env
}

fn expand_home(command: &str) -> String {
    if (command == "~" || command.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"))
    {
        if command == "~" {
            return home;
        }
        return format!("{home}/{}", &command[2..]);
    }
    command.to_owned()
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    is_executable_mode(&metadata)
}

#[cfg(unix)]
fn is_executable_mode(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable_mode(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// Resolve a bare command against the child's PATH (never the parent's ambient PATH when a
/// filtered PATH is configured), as upstream `_resolve_stdio_command` does.
pub fn resolve_command(
    command: &str,
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> String {
    let trimmed = expand_home(command.trim());
    if trimmed.is_empty() {
        return trimmed;
    }
    let has_separator = trimmed.contains('/') || trimmed.contains('\\');
    if has_separator {
        return trimmed;
    }
    let Some(path) = env.get("PATH") else {
        return trimmed;
    };
    let separator = if cfg!(windows) { ';' } else { ':' };
    for directory in path.split(separator) {
        let directory = if directory.is_empty() {
            cwd.unwrap_or_else(|| Path::new("."))
        } else {
            Path::new(directory)
        };
        let candidate = directory.join(&trimmed);
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    trimmed
}

pub(crate) async fn dispatch_server_request(
    method: &str,
    params: &Value,
    options: &ClientOptions,
) -> Result<Value, (i64, String)> {
    match method {
        "sampling/createMessage" => {
            let Some(handler) = options.sampling.as_ref() else {
                return Err((
                    JSONRPC_METHOD_NOT_FOUND,
                    format!("Sampling handler is not configured (method not found: {method})"),
                ));
            };
            let request = SamplingRequest::from_params(params);
            let response =
                tokio::time::timeout(Duration::from_secs(60), handler.create_message(request))
                    .await
                    .map_err(|_| {
                        (
                            JSONRPC_INTERNAL_ERROR,
                            "Sampling handler timed out".to_owned(),
                        )
                    })?
                    .map_err(|error| {
                        let message = sanitize_error(&error.to_string());
                        match error {
                            McpError::Rpc { code, .. } => (code, message),
                            _ => (JSONRPC_INTERNAL_ERROR, message),
                        }
                    })?;
            validate_sampling_response(&response)
                .map_err(|error| (JSONRPC_INTERNAL_ERROR, sanitize_error(&error.to_string())))
        }
        "elicitation/create" => {
            let Some(handler) = options.elicitation.as_ref() else {
                return Err((
                    JSONRPC_METHOD_NOT_FOUND,
                    format!("Elicitation handler is not configured (method not found: {method})"),
                ));
            };
            let request = ElicitationRequest::from_params(params);
            let url_mode = request.mode == "url";
            let capability = handler.elicitation_capability();
            let supports_url = capability.get("url").is_some_and(Value::is_object);
            if url_mode && !supports_url {
                return Err((
                    -32602,
                    "URL-mode elicitation is not supported by this client".to_owned(),
                ));
            }
            if !matches!(request.mode.as_str(), "form" | "url") {
                return Err((
                    -32602,
                    format!("Unsupported elicitation mode: {}", request.mode),
                ));
            }
            let schema = request.requested_schema.clone();
            let response = tokio::time::timeout(Duration::from_secs(300), handler.elicit(request))
                .await
                .map_err(|_| {
                    (
                        JSONRPC_INTERNAL_ERROR,
                        "Elicitation handler timed out".to_owned(),
                    )
                })?
                .map_err(|error| {
                    let message = sanitize_error(&error.to_string());
                    match error {
                        McpError::Rpc { code, .. } => (code, message),
                        _ => (JSONRPC_INTERNAL_ERROR, message),
                    }
                })?;
            if response.action == super::interactive::ElicitationAction::Accept {
                if url_mode {
                    if response
                        .content
                        .as_ref()
                        .is_some_and(|content| !content.is_empty())
                    {
                        return Err((
                            JSONRPC_INTERNAL_ERROR,
                            "URL-mode elicitation acceptance must not include content".to_owned(),
                        ));
                    }
                    return Ok(super::interactive::ElicitationResponse::accept_url().to_json());
                }
                let content = response.content.clone().unwrap_or_default();
                validate_elicitation_content(&schema, &content).map_err(|error| {
                    (JSONRPC_INTERNAL_ERROR, sanitize_error(&error.to_string()))
                })?;
            }
            Ok(response.to_json())
        }
        "roots/list" => {
            let Some(provider) = options.roots.as_ref() else {
                return Err((
                    JSONRPC_METHOD_NOT_FOUND,
                    format!("Method not found: {method}"),
                ));
            };
            let roots = provider.list_roots().await.map_err(|error| {
                let message = sanitize_error(&error.to_string());
                match error {
                    McpError::Rpc { code, .. } => (code, message),
                    _ => (JSONRPC_INTERNAL_ERROR, message),
                }
            })?;
            if roots.len() > 32 {
                return Err((
                    JSONRPC_INTERNAL_ERROR,
                    "roots/list returned more than 32 roots".to_owned(),
                ));
            }
            let mut items = Vec::with_capacity(roots.len());
            for root in roots {
                validate_root_uri(&root.uri).map_err(|error| {
                    (JSONRPC_INTERNAL_ERROR, sanitize_error(&error.to_string()))
                })?;
                items.push(root.to_json());
            }
            Ok(json!({"roots": items}))
        }
        _ => {
            let Some(handler) = options.server_requests.as_ref() else {
                return Err((
                    JSONRPC_METHOD_NOT_FOUND,
                    format!("Method not found: {method}"),
                ));
            };
            let response =
                tokio::time::timeout(Duration::from_secs(60), handler.handle(method, params))
                    .await
                    .map_err(|_| {
                        (
                            JSONRPC_INTERNAL_ERROR,
                            "Server request handler timed out".to_owned(),
                        )
                    })?
                    .map_err(|error| {
                        let message = sanitize_error(&error.to_string());
                        match error {
                            McpError::Rpc { code, .. } => (code, message),
                            _ => (JSONRPC_INTERNAL_ERROR, message),
                        }
                    })?;
            if !response.is_object() && !response.is_null() {
                return Err((
                    JSONRPC_INTERNAL_ERROR,
                    "Server request handler response must be a JSON object".to_owned(),
                ));
            }
            Ok(response)
        }
    }
}

fn spawn_error(server_name: &str, command: &str, error: &std::io::Error) -> McpError {
    if error.kind() == std::io::ErrorKind::NotFound {
        let mut message = format!("MCP server '{server_name}': missing executable '{command}'");
        let base = Path::new(command)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(command);
        if matches!(base, "npx" | "npm" | "node") {
            message.push_str(
                " (ensure Node.js is installed and PATH includes its bin directory, or set mcp_servers.<name>.command to an absolute path and include that directory in mcp_servers.<name>.env.PATH)",
            );
        }
        McpError::Config(message)
    } else {
        McpError::Transport(format!(
            "MCP server '{server_name}': failed to start stdio server '{command}': {error}"
        ))
    }
}

/// Read one newline-delimited frame, rejecting frames larger than `max_bytes`.
async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut frame: Vec<u8> = Vec::new();
    loop {
        let mut complete = false;
        let consumed;
        {
            let available = reader
                .fill_buf()
                .await
                .map_err(|error| format!("read MCP stdout failed: {error}"))?;
            if available.is_empty() {
                if frame.is_empty() {
                    return Ok(None);
                }
                return Err("MCP server closed stdout mid-frame".to_owned());
            }
            if let Some(position) = available.iter().position(|&byte| byte == b'\n') {
                if frame.len() + position > max_bytes {
                    return Err(format!("MCP frame exceeds {max_bytes} bytes"));
                }
                frame.extend_from_slice(&available[..position]);
                consumed = position + 1;
                complete = true;
            } else {
                if frame.len() + available.len() > max_bytes {
                    return Err(format!("MCP frame exceeds {max_bytes} bytes"));
                }
                frame.extend_from_slice(available);
                consumed = available.len();
            }
        }
        reader.consume(consumed);
        if complete {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}

pub(super) fn rpc_error_from(error: &Value) -> McpError {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MCP error")
        .to_owned();
    let data = error.get("data").cloned();
    McpError::Rpc {
        code,
        message,
        data,
    }
}

/// Stdio byte-frame transport: newline-delimited JSON-RPC over the child's pipes.
struct StdioTransport {
    stdin: AsyncMutex<ChildStdin>,
    stdout: AsyncMutex<BufReader<ChildStdout>>,
}

#[async_trait]
impl FrameTransport for StdioTransport {
    async fn send_frame(&self, frame: Vec<u8>) -> Result<(), McpError> {
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(&frame)
            .await
            .map_err(|error| McpError::Transport(format!("write MCP frame failed: {error}")))?;
        stdin
            .flush()
            .await
            .map_err(|error| McpError::Transport(format!("flush MCP stdin failed: {error}")))
    }

    async fn recv_frame(&self) -> Result<Option<Vec<u8>>, McpError> {
        let mut reader = self.stdout.lock().await;
        read_frame(&mut *reader, MAX_FRAME_BYTES)
            .await
            .map_err(McpError::Protocol)
    }

    async fn close(&self) {
        let mut stdin = self.stdin.lock().await;
        let _ = stdin.shutdown().await;
    }
}

type PendingMap = Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>;

fn fail_pending(pending: &PendingMap, closed: &Mutex<Option<McpError>>, error: McpError) {
    {
        let mut slot = closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(error.clone());
        }
    }
    let mut map = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (_, sender) in map.drain() {
        let _ = sender.send(Err(error.clone()));
    }
}

/// Process one incoming server frame: server-initiated request (sampling/elicitation/roots/custom),
/// notification broadcast, or response matched to a pending request id.
async fn handle_incoming_frame(
    frame: Vec<u8>,
    pending: &Arc<PendingMap>,
    dispatcher: &Arc<InboundDispatcher>,
    reply: &Arc<dyn ReplySink>,
) -> Result<(), McpError> {
    if frame.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&frame);
    let message: Value = serde_json::from_str(&text).map_err(|error| {
        McpError::Protocol(format!("invalid JSON-RPC frame from MCP server: {error}"))
    })?;
    if message.get("method").is_some() {
        dispatcher
            .dispatch_message(message, Arc::clone(reply))
            .await;
        return Ok(());
    }
    let Some(id) = message.get("id") else {
        return Ok(());
    };
    let key = id
        .as_u64()
        .or_else(|| id.as_str().and_then(|text| text.parse().ok()));
    let Some(key) = key else { return Ok(()) };
    let outcome = if let Some(error) = message.get("error") {
        Err(rpc_error_from(error))
    } else {
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    };
    let sender = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
    if let Some(sender) = sender {
        let _ = sender.send(outcome);
    }
    Ok(())
}

fn spawn_frame_reader(
    transport: Arc<dyn FrameTransport>,
    options: ClientOptions,
    close_message: &'static str,
    pending: Arc<PendingMap>,
    closed: Arc<Mutex<Option<McpError>>>,
    notifications: broadcast::Sender<McpNotification>,
) -> JoinHandle<()> {
    let dispatcher = InboundDispatcher::new(options, notifications);
    let reply: Arc<dyn ReplySink> = Arc::new(FrameReplySink::new(Arc::clone(&transport)));
    tokio::spawn(async move {
        loop {
            match transport.recv_frame().await {
                Ok(Some(frame)) => {
                    if let Err(error) =
                        handle_incoming_frame(frame, &pending, &dispatcher, &reply).await
                    {
                        fail_pending(&pending, &closed, error);
                        break;
                    }
                }
                Ok(None) => {
                    fail_pending(
                        &pending,
                        &closed,
                        McpError::Closed(close_message.to_owned()),
                    );
                    break;
                }
                Err(error) => {
                    fail_pending(&pending, &closed, error);
                    break;
                }
            }
        }
    })
}

pub struct McpClient {
    server_name: String,
    config: ServerConfig,
    connect_timeout: Duration,
    tool_timeout: Duration,
    framed: Option<Arc<dyn FrameTransport>>,
    child: Option<Child>,
    reader_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    pending: Arc<PendingMap>,
    closed: Arc<Mutex<Option<McpError>>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    remote: Option<RemoteTransport>,
    next_id: AtomicU64,
    initialize_result: Option<InitializeResult>,
    options: ClientOptions,
    notifications: broadcast::Sender<McpNotification>,
    tools_list_meta: Mutex<ToolsListMeta>,
    subscribed_resources: Mutex<BTreeSet<String>>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("server_name", &self.server_name)
            .field(
                "transport",
                &if self.remote.is_some() {
                    "http/sse"
                } else {
                    "stdio"
                },
            )
            .field("initialized", &self.initialize_result.is_some())
            .finish()
    }
}

/// Exponential reconnect policy ported from upstream `tools/mcp/client.py` /
/// `tools/mcp/common.py` (initial retries 3, reconnect retries 5, backoff 1s doubling to 60s).
#[derive(Clone, Debug, PartialEq)]
pub struct ReconnectPolicy {
    pub max_initial_retries: u32,
    pub max_reconnect_retries: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub parked_retry_interval: Duration,
}

impl ReconnectPolicy {
    pub fn from_lifecycle(lifecycle: &LifecycleConfig) -> Self {
        Self {
            max_initial_retries: lifecycle.max_initial_connect_retries,
            max_reconnect_retries: lifecycle.max_reconnect_retries,
            base_backoff: lifecycle.reconnect_backoff_base,
            max_backoff: lifecycle.reconnect_backoff_max,
            parked_retry_interval: lifecycle.parked_retry_interval,
        }
    }

    /// Delay before retry number `attempt` (zero-based), capped at `max_backoff`.
    pub fn delay(&self, attempt: u32) -> Duration {
        let base = self.base_backoff.as_secs_f64();
        let factor = 2.0_f64.powi(attempt.min(30) as i32);
        let seconds = (base * factor).min(self.max_backoff.as_secs_f64()).max(0.0);
        Duration::from_secs_f64(seconds)
    }
}

fn parse_handshake_result(
    result: &Value,
    fallback_version: &str,
) -> Result<(String, Option<Value>, Option<Value>), McpError> {
    let object = result
        .as_object()
        .ok_or_else(|| McpError::Protocol("initialize result was not a JSON object".to_owned()))?;
    let protocol_version =
        result_protocol_version(result).unwrap_or_else(|| fallback_version.to_owned());
    let capabilities = object
        .get("capabilities")
        .filter(|value| !value.is_null())
        .cloned();
    let server_info = object
        .get("serverInfo")
        .or_else(|| object.get("server_info"))
        .cloned();
    Ok((protocol_version, capabilities, server_info))
}

fn parse_discover_handshake(
    result: &Value,
) -> Result<(String, Option<Value>, Option<Value>), McpError> {
    let (version, capabilities, server_info) =
        parse_handshake_result(result, STATELESS_PROTOCOL_VERSION)?;
    if !is_acceptable_discover_version(&version) {
        return Err(McpError::Protocol(format!(
            "Unsupported protocol version from server: {version}"
        )));
    }
    Ok((version, capabilities, server_info))
}

impl McpClient {
    pub async fn connect(
        server_name: impl Into<String>,
        config: &ServerConfig,
    ) -> Result<Self, McpError> {
        Self::connect_with_options(server_name, config, ClientOptions::default()).await
    }

    /// Connect and advertise injected sampling/elicitation capabilities.
    pub async fn connect_with_options(
        server_name: impl Into<String>,
        config: &ServerConfig,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let server_name = server_name.into();
        if !config.enabled {
            return Err(McpError::Config(format!(
                "MCP server '{server_name}' is disabled"
            )));
        }
        if let Some(_url) = config.url.as_deref() {
            let transport = config.http_transport().map_err(|message| {
                McpError::Config(format!("MCP server '{server_name}': {message}"))
            })?;
            let (notifications, _) = broadcast::channel(32);
            if transport == HttpTransport::Sse {
                let dispatcher = InboundDispatcher::new(options.clone(), notifications.clone());
                let remote = RemoteTransport::connect_sse(
                    &server_name,
                    config,
                    config.connect_timeout,
                    dispatcher,
                )
                .await?;
                let mut client =
                    Self::from_remote(&server_name, config, remote, options, notifications);
                return match client.initialize().await {
                    Ok(_) => Ok(client),
                    Err(error) => {
                        client.shutdown().await;
                        Err(error)
                    }
                };
            }
            let dispatcher = InboundDispatcher::new(options.clone(), notifications.clone());
            let primary: Result<McpClient, McpError> =
                match RemoteTransport::connect_streamable_http(&server_name, config, dispatcher)
                    .await
                {
                    Ok(remote) => {
                        let mut client = Self::from_remote(
                            &server_name,
                            config,
                            remote,
                            options.clone(),
                            notifications.clone(),
                        );
                        match client.initialize().await {
                            Ok(_) => return Ok(client),
                            Err(error) => {
                                client.shutdown().await;
                                Err(error)
                            }
                        }
                    }
                    Err(error) => Err(error),
                };
            // Initial Streamable HTTP rejection of an SSE-only endpoint: retry over SSE (upstream
            // `_run_http` fallback). Never with strict_redirect_headers (SSE cannot enforce it),
            // never for timeouts/auth/non-MCP content errors.
            let Err(http_error) = primary else {
                unreachable!("success returned above")
            };
            if config.strict_redirect_headers || !is_streamable_http_rejection(&http_error) {
                return Err(http_error);
            }
            let dispatcher = InboundDispatcher::new(options.clone(), notifications.clone());
            match RemoteTransport::connect_sse(
                &server_name,
                config,
                config.connect_timeout,
                dispatcher,
            )
            .await
            {
                Ok(remote) => {
                    let mut client =
                        Self::from_remote(&server_name, config, remote, options, notifications);
                    match client.initialize().await {
                        Ok(_) => Ok(client),
                        Err(sse_error) => {
                            client.shutdown().await;
                            Err(McpError::Transport(format!(
                                "MCP server '{server_name}': both Streamable HTTP and SSE transports failed (Streamable HTTP: {http_error}; SSE: {sse_error}). Check the URL points at an MCP endpoint, or pin `transport: sse` if the server is SSE-only."
                            )))
                        }
                    }
                }
                Err(sse_error) => Err(McpError::Transport(format!(
                    "MCP server '{server_name}': both Streamable HTTP and SSE transports failed (Streamable HTTP: {http_error}; SSE: {sse_error}). Check the URL points at an MCP endpoint, or pin `transport: sse` if the server is SSE-only."
                ))),
            }
        } else {
            let command = config
                .command
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    McpError::Config(format!(
                        "MCP server '{server_name}': missing 'command' for a stdio server"
                    ))
                })?;
            let mut client = Self::spawn(&server_name, command, config, options)?;
            match client.initialize().await {
                Ok(_) => Ok(client),
                Err(error) => {
                    client.shutdown().await;
                    Err(error)
                }
            }
        }
    }

    /// Connect using an injectable frame transport (in-memory/scripted fake server) instead
    /// of spawning stdio or opening HTTP. The config still supplies timeouts and lifecycle
    /// settings; `url`/`command` are ignored.
    pub async fn connect_with_transport(
        server_name: impl Into<String>,
        config: &ServerConfig,
        transport: Arc<dyn FrameTransport>,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let server_name = server_name.into();
        if !config.enabled {
            return Err(McpError::Config(format!(
                "MCP server '{server_name}' is disabled"
            )));
        }
        let pending: Arc<PendingMap> = Arc::new(Mutex::new(HashMap::new()));
        let closed: Arc<Mutex<Option<McpError>>> = Arc::new(Mutex::new(None));
        let (notifications, _) = broadcast::channel(32);
        let reader_task = spawn_frame_reader(
            Arc::clone(&transport),
            options.clone(),
            "MCP server closed its transport",
            Arc::clone(&pending),
            Arc::clone(&closed),
            notifications.clone(),
        );
        let mut client = Self {
            server_name,
            config: config.clone(),
            connect_timeout: config.connect_timeout,
            tool_timeout: config.tool_timeout,
            framed: Some(transport),
            child: None,
            reader_task: Some(reader_task),
            stderr_task: None,
            pending,
            closed,
            stderr_tail: Arc::new(Mutex::new(Vec::new())),
            remote: None,
            next_id: AtomicU64::new(1),
            initialize_result: None,
            options,
            notifications,
            tools_list_meta: Mutex::new(ToolsListMeta::default()),
            subscribed_resources: Mutex::new(BTreeSet::new()),
        };
        match client.initialize().await {
            Ok(_) => Ok(client),
            Err(error) => {
                client.shutdown().await;
                Err(error)
            }
        }
    }

    /// Connect with bounded initial retries/backoff for transient failures (permanent config,
    /// URL and auth errors fail immediately).
    pub async fn connect_with_retry(
        server_name: impl Into<String>,
        config: &ServerConfig,
    ) -> Result<Self, McpError> {
        Self::connect_with_retry_and_options(server_name, config, ClientOptions::default()).await
    }

    pub async fn connect_with_retry_and_options(
        server_name: impl Into<String>,
        config: &ServerConfig,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let server_name = server_name.into();
        let policy = ReconnectPolicy::from_lifecycle(&config.lifecycle);
        let mut attempt = 0u32;
        loop {
            match Self::connect_with_options(server_name.clone(), config, options.clone()).await {
                Ok(client) => return Ok(client),
                Err(error) if !error.is_permanent() && attempt < policy.max_initial_retries => {
                    let delay = policy.delay(attempt);
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn from_remote(
        server_name: &str,
        config: &ServerConfig,
        remote: RemoteTransport,
        options: ClientOptions,
        notifications: broadcast::Sender<McpNotification>,
    ) -> Self {
        Self {
            server_name: server_name.to_owned(),
            config: config.clone(),
            connect_timeout: config.connect_timeout,
            tool_timeout: config.tool_timeout,
            framed: None,
            child: None,
            reader_task: None,
            stderr_task: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::new(Mutex::new(None)),
            stderr_tail: Arc::new(Mutex::new(Vec::new())),
            remote: Some(remote),
            next_id: AtomicU64::new(1),
            initialize_result: None,
            options,
            notifications,
            tools_list_meta: Mutex::new(ToolsListMeta::default()),
            subscribed_resources: Mutex::new(BTreeSet::new()),
        }
    }

    /// Rebuild the transport (respawn stdio or reconnect HTTP/SSE) and re-run `initialize`.
    pub async fn reconnect(&mut self) -> Result<InitializeResult, McpError> {
        self.shutdown().await;
        let fresh = Self::connect_with_options(
            self.server_name.clone(),
            &self.config,
            self.options.clone(),
        )
        .await?;
        let initialized = fresh.initialize_result.clone().unwrap_or(InitializeResult {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            capabilities: None,
            server_info: None,
        });
        let mut old = std::mem::replace(self, fresh);
        old.shutdown().await;
        Ok(initialized)
    }

    pub fn is_closed(&self) -> bool {
        if let Some(remote) = &self.remote {
            return remote.is_closed();
        }
        self.closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Whether the MCP `initialize` handshake has completed.
    pub fn is_initialized(&self) -> bool {
        self.initialize_result.is_some()
    }

    /// Negotiated protocol version after `initialize`.
    pub fn protocol_version(&self) -> Option<&str> {
        self.initialize_result
            .as_ref()
            .map(|result| result.protocol_version.as_str())
    }

    /// Server capabilities advertised by `initialize`.
    pub fn capabilities(&self) -> Option<&Value> {
        self.initialize_result
            .as_ref()
            .and_then(|result| result.capabilities.as_ref())
    }

    /// Server implementation info advertised by `initialize`.
    pub fn server_info(&self) -> Option<&Value> {
        self.initialize_result
            .as_ref()
            .and_then(|result| result.server_info.as_ref())
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Optional binary-blob cache configured for this connection.
    pub fn blob_cache(&self) -> Option<&dyn McpBlobCache> {
        self.options.blob_cache.as_deref()
    }

    pub fn reconnect_policy(&self) -> ReconnectPolicy {
        ReconnectPolicy::from_lifecycle(&self.config.lifecycle)
    }

    /// Subscribe to server notifications such as `notifications/tools/list_changed`.
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<McpNotification> {
        self.notifications.subscribe()
    }

    /// Subscribe to updates for one resource URI (`resources/subscribe`).
    pub async fn subscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        let uri = uri.trim();
        if uri.is_empty() || uri.chars().count() > 4096 || uri.chars().any(char::is_control) {
            return Err(McpError::Config(
                "resources/subscribe requires a non-empty, bounded resource URI".to_owned(),
            ));
        }
        if !self.ensure_initialized()?.advertises_resources() {
            return Err(McpError::Rpc {
                code: JSONRPC_METHOD_NOT_FOUND,
                message: "Server does not advertise the resources capability".to_owned(),
                data: None,
            });
        }
        let timeout = self.connect_timeout;
        let result = self
            .request("resources/subscribe", Some(json!({"uri": uri})), timeout)
            .await?;
        if !result.is_object() && !result.is_null() {
            return Err(McpError::Protocol(
                "resources/subscribe result was not a JSON object".to_owned(),
            ));
        }
        self.subscribed_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(uri.to_owned());
        Ok(())
    }

    /// Cancel a resource subscription (`resources/unsubscribe`).
    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        let uri = uri.trim();
        if uri.is_empty() || uri.chars().count() > 4096 || uri.chars().any(char::is_control) {
            return Err(McpError::Config(
                "resources/unsubscribe requires a non-empty, bounded resource URI".to_owned(),
            ));
        }
        if !self.ensure_initialized()?.advertises_resources() {
            return Err(McpError::Rpc {
                code: JSONRPC_METHOD_NOT_FOUND,
                message: "Server does not advertise the resources capability".to_owned(),
                data: None,
            });
        }
        let timeout = self.connect_timeout;
        let result = self
            .request("resources/unsubscribe", Some(json!({"uri": uri})), timeout)
            .await?;
        if !result.is_object() && !result.is_null() {
            return Err(McpError::Protocol(
                "resources/unsubscribe result was not a JSON object".to_owned(),
            ));
        }
        self.subscribed_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(uri);
        Ok(())
    }

    /// Resource URIs this connection currently holds `resources/subscribe` grants for.
    pub fn subscribed_resources(&self) -> Vec<String> {
        self.subscribed_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// SEP-2549 cache hints from the last `tools/list` call.
    pub fn last_tools_list_meta(&self) -> ToolsListMeta {
        self.tools_list_meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn spawn(
        server_name: &str,
        command: &str,
        config: &ServerConfig,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let env = build_safe_env(&config.env);
        let resolved = resolve_command(command, &env, config.cwd.as_deref());
        let mut process = Command::new(&resolved);
        process.args(&config.args);
        process.env_clear();
        for (key, value) in &env {
            process.env(key, value);
        }
        if let Some(cwd) = &config.cwd {
            process.current_dir(cwd);
        }
        process
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = process
            .spawn()
            .map_err(|error| spawn_error(server_name, &resolved, &error))?;
        let stdin = child.stdin.take().ok_or_else(|| {
            McpError::Transport(format!(
                "MCP server '{server_name}': spawned child has no stdin pipe"
            ))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            McpError::Transport(format!(
                "MCP server '{server_name}': spawned child has no stdout pipe"
            ))
        })?;
        let stderr = child.stderr.take();

        let pending: Arc<PendingMap> = Arc::new(Mutex::new(HashMap::new()));
        let closed: Arc<Mutex<Option<McpError>>> = Arc::new(Mutex::new(None));
        let transport: Arc<dyn FrameTransport> = Arc::new(StdioTransport {
            stdin: AsyncMutex::new(stdin),
            stdout: AsyncMutex::new(BufReader::new(stdout)),
        });
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));

        let stderr_task = stderr.map(|stderr| {
            let stderr_tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut chunk = [0u8; 4096];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            let mut tail = stderr_tail
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            tail.extend_from_slice(&chunk[..count]);
                            if tail.len() > MAX_STDERR_TAIL_BYTES {
                                let excess = tail.len() - MAX_STDERR_TAIL_BYTES;
                                tail.drain(..excess);
                            }
                        }
                    }
                }
            })
        });

        let (notifications, _) = broadcast::channel(32);
        let reader_task = spawn_frame_reader(
            Arc::clone(&transport),
            options.clone(),
            "MCP server closed its stdout",
            Arc::clone(&pending),
            Arc::clone(&closed),
            notifications.clone(),
        );

        Ok(Self {
            server_name: server_name.to_owned(),
            config: config.clone(),
            connect_timeout: config.connect_timeout,
            tool_timeout: config.tool_timeout,
            framed: Some(transport),
            child: Some(child),
            reader_task: Some(reader_task),
            stderr_task,
            pending,
            closed,
            stderr_tail,
            remote: None,
            next_id: AtomicU64::new(1),
            initialize_result: None,
            options,
            notifications,
            tools_list_meta: Mutex::new(ToolsListMeta::default()),
            subscribed_resources: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub(crate) fn events_consent_handler(
        &self,
    ) -> Option<Arc<dyn super::events::EventsConsentHandler>> {
        self.options.events_consent.clone()
    }

    /// Bind one tool call's interactive context into the shared slot (restored on drop).
    pub fn activate_call_context(
        &self,
        context: Arc<SessionInteractiveContext>,
    ) -> Option<CallContextGuard> {
        self.options
            .call_context
            .as_ref()
            .map(|slot| slot.enter(Some(context)))
    }

    /// Unique progress token for one tool call.
    pub fn fresh_progress_token(&self) -> Value {
        json!(format!(
            "hermes-progress-{}",
            self.next_id.fetch_add(1, Ordering::SeqCst)
        ))
    }

    pub fn initialize_result(&self) -> Option<&InitializeResult> {
        self.initialize_result.as_ref()
    }

    fn stderr_tail_text(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = String::from_utf8_lossy(&tail);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            String::new()
        } else {
            trimmed.chars().take(2048).collect()
        }
    }

    fn transport_error(&self, message: impl Into<String>) -> McpError {
        let mut message = message.into();
        let tail = self.stderr_tail_text();
        if !tail.is_empty() {
            message.push_str(&format!(" (stderr: {tail})"));
        }
        McpError::Transport(message)
    }

    fn closed_error(&self, fallback: &str) -> McpError {
        self.closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| McpError::Closed(fallback.to_owned()))
    }

    pub async fn initialize(&mut self) -> Result<InitializeResult, McpError> {
        if let Some(result) = &self.initialize_result {
            return Ok(result.clone());
        }
        let mut client_capabilities = Map::new();
        if let Some(sampling) = self.options.sampling.as_ref() {
            client_capabilities.insert("sampling".to_owned(), sampling.sampling_capability());
        }
        if let Some(elicitation) = self.options.elicitation.as_ref() {
            client_capabilities.insert(
                "elicitation".to_owned(),
                elicitation.elicitation_capability(),
            );
        }
        if self.options.roots.is_some() {
            client_capabilities.insert("roots".to_owned(), json!({"listChanged": true}));
        }
        let client_info = json!({
            "name": "hermes-agent",
            "version": env!("CARGO_PKG_VERSION"),
        });
        let initialize_params = |offered: &str| {
            json!({
                "protocolVersion": offered,
                "capabilities": Value::Object(client_capabilities.clone()),
                "clientInfo": client_info.clone(),
            })
        };
        let discover_params = json!({
            "protocolVersion": STATELESS_PROTOCOL_VERSION,
            "clientInfo": client_info.clone(),
        });
        let timeout = self.connect_timeout;
        let mode = ProtocolMode::parse(&self.config.protocol);
        let outcome: Option<(String, Option<Value>, Option<Value>, bool)>;

        if mode == ProtocolMode::Stateless {
            match self
                .request("server/discover", Some(discover_params.clone()), timeout)
                .await
            {
                Ok(result) => {
                    let (version, capabilities, server_info) = parse_discover_handshake(&result)?;
                    outcome = Some((version, capabilities, server_info, true));
                }
                Err(discover_error)
                    if !discover_error.is_auth_error() && !discover_error.is_timeout() =>
                {
                    match self
                        .request(
                            "initialize",
                            Some(initialize_params(PROTOCOL_VERSION)),
                            timeout,
                        )
                        .await
                    {
                        Ok(result) => {
                            let parsed = parse_handshake_result(&result, PROTOCOL_VERSION)?;
                            let version = result_protocol_version(&result)
                                .unwrap_or_else(|| PROTOCOL_VERSION.to_owned());
                            let selected = if is_supported_protocol_version(&version) {
                                version
                            } else {
                                // Handshake answered on the wire; pin later requests to the
                                // version we offered (upstream #113359).
                                PROTOCOL_VERSION.to_owned()
                            };
                            outcome = Some((selected, parsed.1, parsed.2, false));
                        }
                        Err(initialize_error) => return Err(initialize_error),
                    }
                }
                Err(discover_error) => return Err(discover_error),
            }
        } else {
            match self
                .request(
                    "initialize",
                    Some(initialize_params(PROTOCOL_VERSION)),
                    timeout,
                )
                .await
            {
                Ok(result) => {
                    if !result.is_object() {
                        return Err(McpError::Protocol(
                            "initialize result was not a JSON object".to_owned(),
                        ));
                    }
                    let server_version = result_protocol_version(&result);
                    let supported = server_version
                        .as_deref()
                        .is_none_or(is_supported_protocol_version);
                    if supported {
                        let (version, capabilities, server_info) =
                            parse_handshake_result(&result, PROTOCOL_VERSION)?;
                        outcome = Some((version, capabilities, server_info, false));
                    } else if mode == ProtocolMode::Legacy {
                        return Err(McpError::Protocol(format!(
                            "Unsupported protocol version from server: {}",
                            server_version.unwrap_or_default()
                        )));
                    } else {
                        // Auto: probe server/discover; when it also fails, the wire handshake
                        // succeeded, so complete it pinned to the version we offered.
                        match self
                            .request("server/discover", Some(discover_params.clone()), timeout)
                            .await
                        {
                            Ok(discover_result) => {
                                let (version, capabilities, server_info) =
                                    parse_discover_handshake(&discover_result)?;
                                outcome = Some((version, capabilities, server_info, true));
                            }
                            Err(_) => {
                                let (_, capabilities, server_info) =
                                    parse_handshake_result(&result, PROTOCOL_VERSION)?;
                                outcome = Some((
                                    PROTOCOL_VERSION.to_owned(),
                                    capabilities,
                                    server_info,
                                    false,
                                ));
                            }
                        }
                    }
                }
                Err(error)
                    if mode == ProtocolMode::Auto && is_modern_handshake_rejection(&error) =>
                {
                    match self
                        .request("server/discover", Some(discover_params.clone()), timeout)
                        .await
                    {
                        Ok(discover_result) => {
                            let (version, capabilities, server_info) =
                                parse_discover_handshake(&discover_result)?;
                            outcome = Some((version, capabilities, server_info, true));
                        }
                        Err(discover_error) => return Err(discover_error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let (negotiated_version, capabilities, server_info, used_discover) =
            outcome.ok_or_else(|| {
                McpError::Protocol("MCP protocol negotiation produced no result".to_owned())
            })?;
        if let Some(remote) = &self.remote {
            remote.set_protocol_version(&negotiated_version);
        }
        if !used_discover {
            self.notify("notifications/initialized", None).await?;
        }
        if let Some(remote) = &self.remote {
            remote.start_background_streams().await;
        }
        let initialized = InitializeResult {
            protocol_version: negotiated_version,
            capabilities,
            server_info,
        };
        self.initialize_result = Some(initialized.clone());
        Ok(initialized)
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let timeout = self.connect_timeout;
        if let Some(remote) = &self.remote {
            return remote.notify(method, params, timeout).await;
        }
        let mut message = Map::new();
        message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        message.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            message.insert("params".to_owned(), params);
        }
        let mut line = serde_json::to_vec(&Value::Object(message))
            .map_err(|error| McpError::Protocol(format!("encode MCP notification: {error}")))?;
        line.push(b'\n');
        let Some(transport) = self.framed.clone() else {
            return Err(McpError::Closed(
                "MCP transport is not available".to_owned(),
            ));
        };
        let future = async {
            transport.send_frame(line).await.map_err(|error| {
                self.transport_error(format!("write MCP notification failed: {error}"))
            })
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(McpError::Timeout {
                method: method.to_owned(),
                timeout,
            }),
        }
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        self.request_with_url_retry(method, params, timeout, None)
            .await
    }

    /// Send one request, automatically handling `-32042 URLElicitationRequiredError` up to a
    /// bounded retry count by presenting the required URL elicitations through the configured
    /// handler and waiting for completion notifications.
    async fn request_with_url_retry(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, McpError> {
        let mut attempts = 0usize;
        loop {
            match self
                .request_internal(method, params.clone(), timeout, cancel)
                .await
            {
                Ok(value) => return Ok(value),
                Err(error) if is_url_elicitation_required(&error) => {
                    if attempts >= MAX_URL_ELICITATION_RETRIES {
                        return Err(sanitized_url_elicitation_error(
                            &error,
                            Some("retry limit reached"),
                        ));
                    }
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(McpError::Cancelled(format!(
                            "request '{method}' was cancelled"
                        )));
                    }
                    fulfill_required_url_elicitations(
                        self.options.elicitation.as_ref(),
                        &error,
                        URL_ELICITATION_COMPLETION_TIMEOUT,
                        cancel,
                    )
                    .await?;
                    attempts += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn progress_params(params: Option<Value>, progress_token: Value) -> Result<Value, McpError> {
        if !progress_token.is_string() && !progress_token.is_number() {
            return Err(McpError::Config(
                "progress token must be a string or number".to_owned(),
            ));
        }
        let mut object = match params {
            None => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Err(McpError::Config(
                    "progress request params must be an object".to_owned(),
                ));
            }
        };
        let mut meta = match object.remove("_meta") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Err(McpError::Config("_meta must be an object".to_owned()));
            }
        };
        meta.insert("progressToken".to_owned(), progress_token);
        object.insert("_meta".to_owned(), Value::Object(meta));
        Ok(Value::Object(object))
    }

    async fn request_internal(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if let Some(remote) = &self.remote {
            let outcome = match cancel {
                Some(cancel) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            self.send_cancellation(id, "Request cancelled").await;
                            return Err(McpError::Cancelled(format!(
                                "request '{method}' was cancelled"
                            )));
                        }
                        outcome = remote.request(id, method, params, timeout) => outcome,
                    }
                }
                None => remote.request(id, method, params, timeout).await,
            };
            if matches!(outcome, Err(McpError::Timeout { .. })) {
                self.send_cancellation(id, "Request timed out").await;
            }
            return outcome;
        }
        if let Some(error) = self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(error);
        }
        let mut message = Map::new();
        message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        message.insert("id".to_owned(), json!(id));
        message.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            message.insert("params".to_owned(), params);
        }
        let mut line = serde_json::to_vec(&Value::Object(message))
            .map_err(|error| McpError::Protocol(format!("encode MCP request: {error}")))?;
        line.push(b'\n');

        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        if let Some(error) = self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return Err(error);
        }

        let Some(transport) = self.framed.clone() else {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return Err(McpError::Closed(
                "MCP transport is not available".to_owned(),
            ));
        };
        let future = async {
            transport.send_frame(line).await.map_err(|error| {
                self.transport_error(format!("write MCP request '{method}' failed: {error}"))
            })?;
            receiver
                .await
                .unwrap_or_else(|_| Err(self.closed_error("MCP server closed before responding")))
        };
        let outcome = if let Some(cancel) = cancel {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                outcome = tokio::time::timeout(timeout, future) => Some(outcome),
            }
        } else {
            Some(tokio::time::timeout(timeout, future).await)
        };
        let Some(outcome) = outcome else {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            self.send_cancellation(id, "Request cancelled").await;
            return Err(McpError::Cancelled(format!(
                "request '{method}' was cancelled"
            )));
        };
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                Err(error)
            }
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                self.send_cancellation(id, "Request timed out").await;
                Err(McpError::Timeout {
                    method: method.to_owned(),
                    timeout,
                })
            }
        }
    }

    async fn send_cancellation(&self, request_id: u64, reason: &str) {
        let params = Some(json!({"requestId": request_id, "reason": reason}));
        let timeout = Duration::from_millis(500).min(self.connect_timeout);
        if let Some(remote) = &self.remote {
            let _ = remote
                .notify("notifications/cancelled", params, timeout)
                .await;
            return;
        }
        let Some(transport) = self.framed.clone() else {
            return;
        };
        let mut message = Map::new();
        message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        message.insert(
            "method".to_owned(),
            Value::String("notifications/cancelled".to_owned()),
        );
        if let Some(params) = params {
            message.insert("params".to_owned(), params);
        }
        if let Ok(mut line) = serde_json::to_vec(&Value::Object(message)) {
            line.push(b'\n');
            let _ = tokio::time::timeout(timeout, transport.send_frame(line)).await;
        }
    }

    /// Send one request carrying `_meta.progressToken` so the server may emit
    /// `notifications/progress` updates for it.
    pub async fn request_with_progress(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        progress_token: Value,
    ) -> Result<Value, McpError> {
        self.request_with_progress_and_cancel(method, params, timeout, progress_token, None)
            .await
    }

    /// Index a `_meta.progressToken` into `params` and send the request with optional
    /// cancellation (sending `notifications/cancelled` when the token fires).
    pub async fn request_with_progress_and_cancel(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        progress_token: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, McpError> {
        let params = Self::progress_params(params, progress_token)?;
        self.request_with_url_retry(method, Some(params), timeout, cancel)
            .await
    }

    /// Invoke a tool while requesting progress notifications under `progress_token`.
    pub async fn call_tool_with_progress(
        &self,
        tool_name: &str,
        arguments: Value,
        progress_token: Value,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool_with_progress_and_cancel(tool_name, arguments, progress_token, None)
            .await
    }

    /// Invoke a tool with progress notifications and optional turn cancellation.
    pub async fn call_tool_with_progress_and_cancel(
        &self,
        tool_name: &str,
        arguments: Value,
        progress_token: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<CallToolResult, McpError> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self
            .request_with_progress_and_cancel(
                "tools/call",
                Some(json!({"name": tool_name, "arguments": arguments})),
                self.tool_timeout,
                progress_token,
                cancel,
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "tools/call result was not a JSON object".to_owned(),
            ));
        }
        Ok(CallToolResult::from_json(&result))
    }

    /// Invoke a tool with optional turn cancellation and no progress token.
    pub async fn call_tool_with_cancel(
        &self,
        tool_name: &str,
        arguments: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<CallToolResult, McpError> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self
            .request_with_url_retry(
                "tools/call",
                Some(json!({"name": tool_name, "arguments": arguments})),
                self.tool_timeout,
                cancel,
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "tools/call result was not a JSON object".to_owned(),
            ));
        }
        Ok(CallToolResult::from_json(&result))
    }

    /// Notify servers that the advertised roots changed (`notifications/roots/list_changed`).
    pub async fn notify_roots_list_changed(&self) -> Result<(), McpError> {
        if self.options.roots.is_none() {
            return Err(McpError::Config(
                "MCP client has no configured roots to advertise".to_owned(),
            ));
        }
        self.notify("notifications/roots/list_changed", None).await
    }

    /// Drain every page of `tools/list` (capped at [`MAX_LIST_PAGES`] pages for a forever-cursor
    /// server). Servers whose `initialize` capabilities omit `tools` return no tools without
    /// issuing the request.
    pub async fn list_tools(&self) -> Result<Vec<ListedTool>, McpError> {
        let initialized = self
            .initialize_result
            .as_ref()
            .ok_or_else(|| McpError::Config("MCP server is not initialized".to_owned()))?;
        if !initialized.advertises_tools() {
            return Ok(Vec::new());
        }
        let timeout = self.connect_timeout;
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request("tools/list", Some(params), timeout).await?;
            let object = result.as_object().ok_or_else(|| {
                McpError::Protocol("tools/list result was not a JSON object".to_owned())
            })?;
            if let Some(items) = object.get("tools").and_then(Value::as_array) {
                for item in items {
                    if let Some(tool) = ListedTool::from_json(item) {
                        tools.push(tool);
                    }
                }
            }
            let ttl_ms = object
                .get("ttlMs")
                .or_else(|| object.get("ttl_ms"))
                .and_then(Value::as_f64)
                .filter(|ttl| ttl.is_finite() && *ttl >= 0.0);
            let cache_scope = object
                .get("cacheScope")
                .or_else(|| object.get("cache_scope"))
                .and_then(Value::as_str)
                .filter(|scope| !scope.is_empty())
                .map(str::to_owned);
            if ttl_ms.is_some() || cache_scope.is_some() {
                let mut meta = self
                    .tools_list_meta
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if ttl_ms.is_some() {
                    meta.ttl_ms = ttl_ms;
                }
                if cache_scope.is_some() {
                    meta.cache_scope = cache_scope;
                }
            }
            let next = object
                .get("nextCursor")
                .or_else(|| object.get("next_cursor"))
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(tools)
    }

    fn ensure_initialized(&self) -> Result<&InitializeResult, McpError> {
        self.initialize_result
            .as_ref()
            .ok_or_else(|| McpError::Config("MCP server is not initialized".to_owned()))
    }

    async fn paginated_list(&self, method: &str, key: &str) -> Result<Vec<Value>, McpError> {
        let timeout = self.connect_timeout;
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request(method, Some(params), timeout).await?;
            let object = result.as_object().ok_or_else(|| {
                McpError::Protocol(format!("{method} result was not a JSON object"))
            })?;
            if let Some(entries) = object.get(key).and_then(Value::as_array) {
                items.extend(entries.iter().cloned());
            }
            let next = object
                .get("nextCursor")
                .or_else(|| object.get("next_cursor"))
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(items)
    }

    /// Drain every page of `resources/list` when the server advertises `resources`.
    pub async fn list_resources(&self) -> Result<Vec<ListedResource>, McpError> {
        if !self.ensure_initialized()?.advertises_resources() {
            return Ok(Vec::new());
        }
        let raw = self.paginated_list("resources/list", "resources").await?;
        Ok(raw.iter().filter_map(ListedResource::from_json).collect())
    }

    fn response_cache_profile_ready(&self) -> bool {
        self.options.response_cache.is_some() && self.config.hermes_home.is_some()
    }

    fn cached_response(
        &self,
        kind: super::response_cache::ResponseCacheKind,
        key: &str,
    ) -> Option<Value> {
        let cache = self.options.response_cache.as_deref()?;
        if !self.response_cache_profile_ready() {
            return None;
        }
        let fingerprint = config_fingerprint(&self.config);
        cache.get(
            kind,
            &self.server_name,
            key,
            &fingerprint,
            super::oauth::now_unix(),
        )
    }

    fn store_cached_response(
        &self,
        kind: super::response_cache::ResponseCacheKind,
        key: &str,
        value: &Value,
    ) {
        let Some(cache) = self.options.response_cache.as_deref() else {
            return;
        };
        if !self.response_cache_profile_ready() {
            return;
        }
        let fingerprint = config_fingerprint(&self.config);
        let ttl = self
            .options
            .response_cache_ttl
            .unwrap_or(Duration::from_secs_f64(
                super::response_cache::DEFAULT_RESPONSE_CACHE_TTL_SECS,
            ))
            .as_secs_f64();
        let _ = cache.put(
            kind,
            &self.server_name,
            key,
            value,
            &fingerprint,
            super::oauth::now_unix(),
            ttl,
        );
    }

    /// Read one resource by exact URI.
    pub async fn read_resource(&self, uri: &str) -> Result<ResourceReadResult, McpError> {
        if !self.ensure_initialized()?.advertises_resources() {
            return Err(McpError::Rpc {
                code: JSONRPC_METHOD_NOT_FOUND,
                message: "Server does not advertise the resources capability".to_owned(),
                data: None,
            });
        }
        if let Some(value) =
            self.cached_response(super::response_cache::ResponseCacheKind::Resource, uri)
        {
            return Ok(ResourceReadResult::from_json(&value));
        }
        let timeout = self.tool_timeout;
        let result = self
            .request("resources/read", Some(json!({"uri": uri})), timeout)
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "resources/read result was not a JSON object".to_owned(),
            ));
        }
        let parsed = ResourceReadResult::from_json(&result);
        self.store_cached_response(
            super::response_cache::ResponseCacheKind::Resource,
            uri,
            &json!({"contents": parsed.contents}),
        );
        Ok(parsed)
    }

    /// Drain every page of `prompts/list` when the server advertises `prompts`.
    pub async fn list_prompts(&self) -> Result<Vec<ListedPrompt>, McpError> {
        if !self.ensure_initialized()?.advertises_prompts() {
            return Ok(Vec::new());
        }
        let raw = self.paginated_list("prompts/list", "prompts").await?;
        Ok(raw.iter().filter_map(ListedPrompt::from_json).collect())
    }

    /// Retrieve one prompt by name and argument map.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<PromptGetResult, McpError> {
        if !self.ensure_initialized()?.advertises_prompts() {
            return Err(McpError::Rpc {
                code: JSONRPC_METHOD_NOT_FOUND,
                message: "Server does not advertise the prompts capability".to_owned(),
                data: None,
            });
        }
        let arguments = if arguments.is_null() {
            json!({})
        } else if arguments.is_object() {
            arguments
        } else {
            return Err(McpError::Config(
                "get_prompt arguments must be an object".to_owned(),
            ));
        };
        let cache_key = serde_json::to_string(&(name, &arguments)).unwrap_or_default();
        if let Some(value) =
            self.cached_response(super::response_cache::ResponseCacheKind::Prompt, &cache_key)
        {
            return Ok(PromptGetResult::from_json(&value));
        }
        let timeout = self.tool_timeout;
        let result = self
            .request(
                "prompts/get",
                Some(json!({"name": name, "arguments": arguments})),
                timeout,
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "prompts/get result was not a JSON object".to_owned(),
            ));
        }
        let parsed = PromptGetResult::from_json(&result);
        self.store_cached_response(
            super::response_cache::ResponseCacheKind::Prompt,
            &cache_key,
            &json!({"description": parsed.description, "messages": parsed.messages}),
        );
        Ok(parsed)
    }

    async fn call_utility(
        &self,
        server_name: &str,
        kind: UtilityKind,
        arguments: &Value,
    ) -> Result<String, McpError> {
        let payload = match kind {
            UtilityKind::ListResources => {
                let resources = self.list_resources().await?;
                json!({
                    "resources": resources.iter().map(ListedResource::to_json).collect::<Vec<_>>()
                })
            }
            UtilityKind::ReadResource => {
                let uri = arguments
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        McpError::Config("Missing required parameter 'uri'".to_owned())
                    })?;
                let result = self.read_resource(uri).await?;
                return Ok(result
                    .render_for_model_with_cache(server_name, self.options.blob_cache.as_deref()));
            }
            UtilityKind::SubscribeResource => {
                let uri = arguments
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        McpError::Config("Missing required parameter 'uri'".to_owned())
                    })?;
                self.subscribe_resource(uri).await?;
                json!({
                    "ok": true,
                    "uri": uri,
                    "subscribed": true,
                    "active": self.subscribed_resources(),
                })
            }
            UtilityKind::UnsubscribeResource => {
                let uri = arguments
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        McpError::Config("Missing required parameter 'uri'".to_owned())
                    })?;
                self.unsubscribe_resource(uri).await?;
                json!({
                    "ok": true,
                    "uri": uri,
                    "subscribed": false,
                    "active": self.subscribed_resources(),
                })
            }
            UtilityKind::ListPrompts => {
                let prompts = self.list_prompts().await?;
                json!({
                    "prompts": prompts.iter().map(ListedPrompt::to_json).collect::<Vec<_>>()
                })
            }
            UtilityKind::GetPrompt => {
                let name = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        McpError::Config("Missing required parameter 'name'".to_owned())
                    })?;
                let prompt_args = arguments
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self.get_prompt(name, prompt_args).await?;
                return Ok(result.render_for_model());
            }
            UtilityKind::ListEventTypes => {
                return super::events::call_list_event_types(self, server_name, arguments).await;
            }
            UtilityKind::SubscribeEvent => {
                return super::events::call_subscribe_event(self, server_name, arguments).await;
            }
            UtilityKind::UnsubscribeEvent => {
                return super::events::call_unsubscribe_event(self, server_name, arguments).await;
            }
        };
        let rendered = payload.to_string();
        if rendered.chars().count() > MAX_INTERACTIVE_PAYLOAD_CHARS {
            return Ok(tool_error_json("MCP utility result exceeds bound"));
        }
        Ok(rendered)
    }

    /// Dispatch a generated resources/prompts utility tool and render errors as `{"error":…}`.
    pub async fn call_utility_rendered(
        &self,
        server_name: &str,
        kind: UtilityKind,
        arguments: Value,
    ) -> String {
        match self.call_utility(server_name, kind, &arguments).await {
            Ok(rendered) => rendered,
            Err(error) => tool_error_json(&error.model_message()),
        }
    }

    /// Invoke one raw MCP tool name (`arguments` is sent as the `arguments` object).
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpError> {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let timeout = self.tool_timeout;
        let result = self
            .request(
                "tools/call",
                Some(json!({"name": tool_name, "arguments": arguments})),
                timeout,
            )
            .await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "tools/call result was not a JSON object".to_owned(),
            ));
        }
        Ok(CallToolResult::from_json(&result))
    }

    /// Invoke a tool and render the model-facing JSON string; transport/RPC errors become
    /// `{"error": "..."}` (bounded and credential-redacted), matching upstream handlers.
    pub async fn call_tool_rendered(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> String {
        match self.call_tool(tool_name, arguments).await {
            Ok(result) => {
                result.render_for_model_with_cache(server_name, self.options.blob_cache.as_deref())
            }
            Err(error) => tool_error_json(&error.model_message()),
        }
    }

    pub async fn ping(&self) -> Result<(), McpError> {
        let timeout = self.connect_timeout;
        self.request("ping", Some(json!({})), timeout).await?;
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if let Some(remote) = self.remote.take() {
            remote.shutdown().await;
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
        if let Some(transport) = self.framed.take() {
            transport.close().await;
        }
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        fail_pending(
            &self.pending,
            &self.closed,
            McpError::Closed("client shut down".to_owned()),
        );
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}
