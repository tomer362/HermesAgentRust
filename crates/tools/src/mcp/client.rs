//! Bounded stdio MCP client: newline-delimited JSON-RPC 2.0 framing, request/response matching,
//! connect/initialize, paginated `tools/list`, `tools/call`, timeouts and safe child env.
//!
//! Ports the core transport/discovery contract of upstream `tools/mcp/{client,transport,
//! config,handlers}.py` without the Python `mcp` SDK; HTTP/SSE, OAuth, sampling/elicitation and
//! long-lived background reconnects stay out of this bounded core.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use super::config::ServerConfig;
use super::content::{CallToolResult, sanitize_error, tool_error_json};

pub const PROTOCOL_VERSION: &str = "2025-03-26";
pub const MAX_LIST_PAGES: usize = 50;
/// Upper bound for a single stdout JSON-RPC frame (bytes).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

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
        }
    }
}

impl std::error::Error for McpError {}

impl McpError {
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
    /// False only when the server explicitly advertised capabilities without `tools`
    /// (prompt-/resource-only servers); missing capability info keeps the legacy fallback.
    pub fn advertises_tools(&self) -> bool {
        match &self.capabilities {
            None => true,
            Some(Value::Object(capabilities)) => capabilities
                .get("tools")
                .is_some_and(|tools| !tools.is_null()),
            Some(_) => true,
        }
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

fn rpc_error_from(error: &Value) -> McpError {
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

pub struct McpClient {
    server_name: String,
    connect_timeout: Duration,
    tool_timeout: Duration,
    stdin: Arc<AsyncMutex<ChildStdin>>,
    child: Option<Child>,
    reader_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    pending: Arc<PendingMap>,
    closed: Arc<Mutex<Option<McpError>>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    next_id: AtomicU64,
    initialize_result: Option<InitializeResult>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("server_name", &self.server_name)
            .field("initialized", &self.initialize_result.is_some())
            .finish()
    }
}

impl McpClient {
    pub async fn connect(
        server_name: impl Into<String>,
        config: &ServerConfig,
    ) -> Result<Self, McpError> {
        let server_name = server_name.into();
        if !config.enabled {
            return Err(McpError::Config(format!(
                "MCP server '{server_name}' is disabled"
            )));
        }
        if config.url.is_some() {
            return Err(McpError::Config(format!(
                "MCP server '{server_name}': HTTP/SSE transports are not supported by the stdio MCP client core"
            )));
        }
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
        let mut client = Self::spawn(&server_name, command, config)?;
        match client.initialize().await {
            Ok(_) => Ok(client),
            Err(error) => {
                client.shutdown().await;
                Err(error)
            }
        }
    }

    fn spawn(server_name: &str, command: &str, config: &ServerConfig) -> Result<Self, McpError> {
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
        let stdin = Arc::new(AsyncMutex::new(stdin));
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

        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let writer = Arc::clone(&stdin);
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_frame(&mut reader, MAX_FRAME_BYTES).await {
                    Ok(None) => {
                        fail_pending(
                            &reader_pending,
                            &reader_closed,
                            McpError::Closed("MCP server closed its stdout".to_owned()),
                        );
                        break;
                    }
                    Ok(Some(frame)) => {
                        if frame.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        let text = String::from_utf8_lossy(&frame);
                        let message: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(error) => {
                                fail_pending(
                                    &reader_pending,
                                    &reader_closed,
                                    McpError::Protocol(format!(
                                        "invalid JSON-RPC frame from MCP server: {error}"
                                    )),
                                );
                                break;
                            }
                        };
                        let id = message.get("id").cloned();
                        let method = message.get("method").and_then(Value::as_str);
                        if let Some(method) = method {
                            if let Some(id) = id
                                && !id.is_null()
                            {
                                // Server-initiated request: this client only serves tools, so
                                // answer method-not-found rather than leaving the server waiting.
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {
                                        "code": JSONRPC_METHOD_NOT_FOUND,
                                        "message": format!("Method not found: {method}")
                                    }
                                });
                                let writer = Arc::clone(&writer);
                                tokio::spawn(async move {
                                    if let Ok(mut line) = serde_json::to_vec(&reply) {
                                        line.push(b'\n');
                                        let mut stdin = writer.lock().await;
                                        let _ = stdin.write_all(&line).await;
                                        let _ = stdin.flush().await;
                                    }
                                });
                            }
                            // Notifications (tools/list_changed, progress, logs) are ignored.
                            continue;
                        }
                        let Some(id) = id else { continue };
                        let key = id
                            .as_u64()
                            .or_else(|| id.as_str().and_then(|text| text.parse().ok()));
                        let Some(key) = key else { continue };
                        let outcome = if let Some(error) = message.get("error") {
                            Err(rpc_error_from(error))
                        } else {
                            Ok(message.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let sender = reader_pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&key);
                        if let Some(sender) = sender {
                            let _ = sender.send(outcome);
                        }
                    }
                    Err(message) => {
                        fail_pending(&reader_pending, &reader_closed, McpError::Protocol(message));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            server_name: server_name.to_owned(),
            connect_timeout: config.connect_timeout,
            tool_timeout: config.tool_timeout,
            stdin,
            child: Some(child),
            reader_task: Some(reader_task),
            stderr_task,
            pending,
            closed,
            stderr_tail,
            next_id: AtomicU64::new(1),
            initialize_result: None,
        })
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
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
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "hermes-agent",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let timeout = self.connect_timeout;
        let result = self.request("initialize", Some(params), timeout).await?;
        let object = result.as_object().ok_or_else(|| {
            McpError::Protocol("initialize result was not a JSON object".to_owned())
        })?;
        let protocol_version = object
            .get("protocolVersion")
            .or_else(|| object.get("protocol_version"))
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_owned();
        let capabilities = object
            .get("capabilities")
            .filter(|value| !value.is_null())
            .cloned();
        let server_info = object
            .get("serverInfo")
            .or_else(|| object.get("server_info"))
            .cloned();
        self.notify("notifications/initialized", None).await?;
        let initialized = InitializeResult {
            protocol_version,
            capabilities,
            server_info,
        };
        self.initialize_result = Some(initialized.clone());
        Ok(initialized)
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let timeout = self.connect_timeout;
        let mut message = Map::new();
        message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        message.insert("method".to_owned(), Value::String(method.to_owned()));
        if let Some(params) = params {
            message.insert("params".to_owned(), params);
        }
        let mut line = serde_json::to_vec(&Value::Object(message))
            .map_err(|error| McpError::Protocol(format!("encode MCP notification: {error}")))?;
        line.push(b'\n');
        let future = async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(&line).await.map_err(|error| {
                self.transport_error(format!("write MCP notification failed: {error}"))
            })?;
            stdin
                .flush()
                .await
                .map_err(|error| self.transport_error(format!("flush MCP stdin failed: {error}")))
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(McpError::Timeout {
                method: method.to_owned(),
                timeout,
            }),
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        if let Some(error) = self
            .closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(error);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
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

        let future = async {
            {
                let mut stdin = self.stdin.lock().await;
                stdin.write_all(&line).await.map_err(|error| {
                    self.transport_error(format!("write MCP request '{method}' failed: {error}"))
                })?;
                stdin.flush().await.map_err(|error| {
                    self.transport_error(format!("flush MCP request '{method}' failed: {error}"))
                })?;
            }
            receiver
                .await
                .unwrap_or_else(|_| Err(self.closed_error("MCP server closed before responding")))
        };
        match tokio::time::timeout(timeout, future).await {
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
                Err(McpError::Timeout {
                    method: method.to_owned(),
                    timeout,
                })
            }
        }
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
            Ok(result) => result.render_for_model(server_name),
            Err(error) => tool_error_json(&error.model_message()),
        }
    }

    pub async fn ping(&self) -> Result<(), McpError> {
        let timeout = self.connect_timeout;
        self.request("ping", Some(json!({})), timeout).await?;
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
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
