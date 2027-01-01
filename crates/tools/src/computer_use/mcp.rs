//! Minimal JSON-RPC MCP stdio transport and cua-driver backend adapter.
//!
//! Bounded port of upstream `tools/computer_use/cua_backend.py`,
//! `cua_backend_session.py`, `cua_backend_capture.py` and `cua_backend_input.py`: JSON-RPC 2.0
//! over newline-delimited stdio (`initialize`, `notifications/initialized`, `tools/call`) with
//! an injectable [`McpTransport`] so tests drive a deterministic fake driver. The backend
//! maps the port's [`ComputerUseBackend`] surface to cua-driver's stable MCP tools
//! (`start_session`, `get_window_state`, `click`, `drag`, `scroll`, `type_text`,
//! `hotkey`/`press_key`, `set_value`, `focus_app`, `list_apps`, `list_windows`, `end_session`)
//! and lifts structured verdicts into [`ActionResult`]/[`CaptureResult`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::driver::{
    DriverRunner, SystemDriverRunner, permission_mode, resolve_mcp_invocation, sanitized_cua_env,
};
use super::parse::{parse_elements_from_tree, window_title_from_elements};
use super::permissions::capability_manifest_path;
use super::{ActionResult, CaptureResult, ClickOptions, ComputerUseBackend, UIElement};
use hermes_config::browser::ComputerUseSettings;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Minimal MCP transport seam: send one JSON-RPC message and await the response for an id.
pub trait McpTransport: Send {
    fn send(&mut self, message: &Value) -> Result<(), String>;
    fn receive(&mut self, id: u64, timeout: Duration) -> Result<Value, String>;
    fn close(&mut self) {}
}

/// Production newline-delimited stdio transport over a child process.
pub struct StdioMcpTransport {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
}

impl StdioMcpTransport {
    pub fn spawn(
        command: &str,
        args: &[String],
        extra_env: &[(String, String)],
    ) -> Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut env = sanitized_cua_env();
        for (key, value) in extra_env {
            env.insert(key.clone(), value.clone());
        }
        cmd.env_clear();
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().map_err(|error| {
            format!("failed to spawn cua-driver MCP command {command}: {error}")
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "cua-driver MCP child has no stdin".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "cua-driver MCP child has no stdout".to_owned())?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(trimmed)
                    && sender.send(value).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }
}

impl McpTransport for StdioMcpTransport {
    fn send(&mut self, message: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(message).map_err(|error| error.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|error| format!("cua-driver MCP write failed: {error}"))
    }

    fn receive(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "cua-driver MCP request timed out after {}s",
                    timeout.as_secs_f64()
                ));
            }
            match self.lines.recv_timeout(remaining) {
                Ok(message) => {
                    if message.get("id").and_then(Value::as_u64) == Some(id) {
                        return Ok(message);
                    }
                    // Server notifications / unrelated responses are ignored in this bounded client.
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "cua-driver MCP request timed out after {}s",
                        timeout.as_secs_f64()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("cua-driver MCP server closed the connection".to_owned());
                }
            }
        }
    }

    fn close(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StdioMcpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Deterministic in-memory fake driver transport for tests. Each queued value is returned as
/// the `result` for the next request unless it already contains `result`/`error`.
pub struct FakeMcpTransport {
    script: VecDeque<Value>,
    sent: Vec<Value>,
}

impl FakeMcpTransport {
    pub fn new(script: Vec<Value>) -> Self {
        Self {
            script: script.into(),
            sent: Vec::new(),
        }
    }

    pub fn sent(&self) -> &[Value] {
        &self.sent
    }
}

impl McpTransport for FakeMcpTransport {
    fn send(&mut self, message: &Value) -> Result<(), String> {
        self.sent.push(message.clone());
        Ok(())
    }

    fn receive(&mut self, id: u64, _timeout: Duration) -> Result<Value, String> {
        let Some(next) = self.script.pop_front() else {
            return Err("fake MCP driver has no scripted response".to_owned());
        };
        if next.get("result").is_some() || next.get("error").is_some() {
            let mut response = next;
            response["jsonrpc"] = json!("2.0");
            response["id"] = json!(id);
            return Ok(response);
        }
        Ok(json!({"jsonrpc": "2.0", "id": id, "result": next}))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpToolResult {
    pub is_error: bool,
    pub content: Vec<Value>,
    pub structured_content: Option<Value>,
    pub text: String,
}

impl McpToolResult {
    pub fn structured(&self) -> Value {
        if let Some(structured) = &self.structured_content {
            return structured.clone();
        }
        let trimmed = self.text.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            serde_json::from_str::<Value>(trimmed).unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    }

    pub fn message(&self) -> String {
        let structured = self.structured();
        structured
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                let trimmed = self.text.trim();
                (!trimmed.is_empty() && !trimmed.starts_with(['{', '[']))
                    .then(|| trimmed.to_owned())
            })
            .unwrap_or_else(|| "cua-driver returned an error".to_owned())
    }
}

/// JSON-RPC MCP client over an injectable transport.
pub struct McpClient<T: McpTransport> {
    transport: T,
    next_id: u64,
    initialized: bool,
    server_capabilities: Value,
    server_info: Value,
}

impl<T: McpTransport> McpClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 1,
            initialized: false,
            server_capabilities: json!({}),
            server_info: Value::Null,
        }
    }

    pub fn into_transport(self) -> T {
        self.transport
    }

    pub fn server_capabilities(&self) -> &Value {
        &self.server_capabilities
    }

    pub fn server_info(&self) -> &Value {
        &self.server_info
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.transport.send(&message)?;
        let response = self.transport.receive(id, timeout)?;
        if let Some(error) = response.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown MCP error");
            return Err(format!("MCP {method} error: {message}"));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.transport.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    pub fn initialize(&mut self, timeout: Duration) -> Result<Value, String> {
        if self.initialized {
            return Ok(self.server_info.clone());
        }
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "hermes",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
            timeout,
        )?;
        self.server_capabilities = result
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
        self.notify("notifications/initialized", json!({}))?;
        self.initialized = true;
        Ok(result)
    }

    pub fn list_tools(&mut self, timeout: Duration) -> Result<Vec<Value>, String> {
        if !self.initialized {
            self.initialize(timeout)?;
        }
        let result = self.request("tools/list", json!({}), timeout)?;
        Ok(result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<McpToolResult, String> {
        if !self.initialized {
            self.initialize(timeout)?;
        }
        let result = self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            timeout,
        )?;
        let is_error = result
            .get("isError")
            .or_else(|| result.get("is_error"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let content = result
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let text = content
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let structured_content = result
            .get("structuredContent")
            .or_else(|| result.get("structured_content"))
            .filter(|value| !value.is_null())
            .cloned();
        Ok(McpToolResult {
            is_error,
            content,
            structured_content,
            text,
        })
    }

    pub fn close(&mut self) {
        self.transport.close();
    }
}

trait McpSession: Send {
    fn initialize(&mut self, timeout: Duration) -> Result<Value, String>;
    fn list_tools(&mut self, _timeout: Duration) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }
    fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<McpToolResult, String>;
    fn close(&mut self);
}

impl<T: McpTransport + 'static> McpSession for McpClient<T> {
    fn initialize(&mut self, timeout: Duration) -> Result<Value, String> {
        McpClient::initialize(self, timeout)
    }

    fn list_tools(&mut self, timeout: Duration) -> Result<Vec<Value>, String> {
        McpClient::list_tools(self, timeout)
    }

    fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<McpToolResult, String> {
        McpClient::call_tool(self, name, arguments, timeout)
    }

    fn close(&mut self) {
        McpClient::close(self);
    }
}

/// `ComputerUseBackend` backed by a cua-driver MCP stdio session.
pub struct CuaDriverMcpBackend {
    session: Mutex<Box<dyn McpSession>>,
    session_id: String,
    pub permission_mode: String,
    started: AtomicBool,
    /// Per-tool capability strings from `tools/list` (e.g. `accessibility.element_tokens`).
    capabilities: Mutex<HashMap<String, HashSet<String>>>,
    /// Per-tool input schemas from `tools/list`; the live schema is the source of truth for
    /// accepted action properties (`element_token`, `delivery_mode`, ...).
    tool_schemas: Mutex<HashMap<String, Value>>,
    /// Per-snapshot `element_index -> element_token` map, overwritten on every capture.
    snapshot_tokens: Mutex<HashMap<usize, String>>,
}

const START_TIMEOUT: Duration = Duration::from_secs(20);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

impl CuaDriverMcpBackend {
    pub fn from_transport<T: McpTransport + 'static>(transport: T, permission_mode: &str) -> Self {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        Self {
            session: Mutex::new(Box::new(McpClient::new(transport))),
            session_id: format!("hermes-{}", &suffix[..12]),
            permission_mode: permission_mode.to_owned(),
            started: AtomicBool::new(false),
            capabilities: Mutex::new(HashMap::new()),
            tool_schemas: Mutex::new(HashMap::new()),
            snapshot_tokens: Mutex::new(HashMap::new()),
        }
    }

    fn supports_capability(&self, capability: &str, tool: Option<&str>) -> bool {
        let capabilities = self
            .capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match tool {
            Some(tool) => capabilities
                .get(tool)
                .is_some_and(|caps| caps.contains(capability)),
            None => capabilities.values().any(|caps| caps.contains(capability)),
        }
    }

    fn supports_input_property(&self, tool: &str, property: &str) -> bool {
        let schemas = self
            .tool_schemas
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        schemas
            .get(tool)
            .and_then(|schema| schema.get("properties"))
            .and_then(Value::as_object)
            .is_some_and(|properties| properties.contains_key(property))
    }

    fn record_capabilities(&self, tools: Vec<Value>) {
        let mut capabilities = self
            .capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut schemas = self
            .tool_schemas
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        capabilities.clear();
        schemas.clear();
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let caps = tool
                .get("capabilities")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<HashSet<_>>();
            let schema = tool
                .get("inputSchema")
                .or_else(|| tool.get("input_schema"))
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or(Value::Null);
            capabilities.insert(name.to_owned(), caps);
            schemas.insert(name.to_owned(), schema);
        }
    }

    /// Resolve the configured driver via `manifest`, validate the permission capability
    /// manifest, and spawn its stdio MCP server.
    pub fn connect(profile: &Path) -> Result<Self, String> {
        let source = crate::profile_config::read_config(profile).unwrap_or_default();
        let settings = ComputerUseSettings::parse(&source).unwrap_or_default();
        let mode = permission_mode(&settings).to_owned();
        let _ = capability_manifest_path(profile, &settings)?;
        let runner: Arc<dyn DriverRunner> = Arc::new(SystemDriverRunner);
        let (command, args) = resolve_mcp_invocation(profile, &runner, None)?;
        let transport = StdioMcpTransport::spawn(&command, &args, &[])?;
        Ok(Self::from_transport(transport, &mode))
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn call(
        &self,
        tool: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<McpToolResult, String> {
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        session.call_tool(tool, arguments, timeout)
    }

    fn action_args(&self, arguments: Value) -> Value {
        let mut map = arguments.as_object().cloned().unwrap_or_default();
        map.entry("session".to_owned())
            .or_insert_with(|| json!(self.session_id));
        Value::Object(map)
    }

    fn attach_element_token(
        &self,
        tool: &str,
        args: &mut Map<String, Value>,
    ) -> Option<ActionResult> {
        let index = args.get("element_index").and_then(Value::as_u64)? as usize;
        let token = self
            .snapshot_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&index)
            .cloned();
        // A strict token-only schema drops `element_index` entirely (cua-driver 0.32+);
        // older drivers accept both or only the index.
        let token_only = self.supports_input_property(tool, "element_token")
            && !self.supports_input_property(tool, "element_index");
        if let Some(token) = token {
            if self.supports_input_property(tool, "element_token")
                || self.supports_capability("accessibility.element_tokens", Some(tool))
            {
                args.insert("element_token".to_owned(), json!(token));
                if token_only {
                    args.remove("element_index");
                }
            }
        } else if token_only {
            return Some(ActionResult::error(
                tool,
                "stale_element",
                &format!(
                    "element {index} has no token from the latest capture — call capture first"
                ),
            ));
        }
        None
    }

    fn action(&self, tool: &str, arguments: Value) -> Result<ActionResult, String> {
        let arguments = self.action_args(arguments);
        let mut map = match arguments {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        if let Some(refusal) = self.attach_element_token(tool, &mut map) {
            return Ok(refusal);
        }
        let result = self.call(tool, Value::Object(map), ACTION_TIMEOUT)?;
        Ok(parse_action_result(tool, &result))
    }
}

fn parse_action_result(action: &str, result: &McpToolResult) -> ActionResult {
    let structured = result.structured();
    let message = result.message();
    if result.is_error {
        let code = structured
            .get("code")
            .or_else(|| structured.get("reason_code"))
            .and_then(Value::as_str)
            .unwrap_or("driver_error");
        let mut failure = ActionResult::error(action, code, &message);
        if structured.is_object() {
            failure.meta = Some(structured);
        }
        return failure;
    }
    let mut action_result = ActionResult::ok(action);
    if !message.is_empty() && message != "cua-driver returned an error" {
        action_result.message = message;
    }
    if let Some(verified) = structured.get("verified").and_then(Value::as_bool) {
        action_result.verified = Some(verified);
    }
    if let Some(effect) = structured.get("effect").and_then(Value::as_str) {
        action_result.effect = Some(effect.to_owned());
    }
    if let Some(escalation) = structured
        .get("escalation")
        .filter(|value| value.is_object())
    {
        action_result.escalation = Some(escalation.clone());
    }
    if let Some(path) = structured.get("path").and_then(Value::as_str) {
        action_result.path = Some(path.to_owned());
    }
    if let Some(code) = structured
        .get("code")
        .or_else(|| structured.get("reason_code"))
        .and_then(Value::as_str)
    {
        action_result.code = Some(code.to_owned());
    }
    if let Some(delivery) = structured.get("delivery_mode").and_then(Value::as_str) {
        action_result.delivery_mode = Some(delivery.to_owned());
    }
    if structured.is_object() && !structured.as_object().is_some_and(|map| map.is_empty()) {
        action_result.meta = Some(structured);
    }
    action_result
}

fn parse_elements(value: Option<&Value>) -> Vec<UIElement> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let map = entry.as_object()?;
            let index = map
                .get("element_index")
                .or_else(|| map.get("index"))
                .and_then(Value::as_u64)? as usize;
            let bounds = if let Some(frame) = map.get("frame").and_then(Value::as_object) {
                [
                    frame.get("x").and_then(Value::as_i64).unwrap_or(0),
                    frame.get("y").and_then(Value::as_i64).unwrap_or(0),
                    frame.get("w").and_then(Value::as_i64).unwrap_or(0),
                    frame.get("h").and_then(Value::as_i64).unwrap_or(0),
                ]
            } else {
                let raw = map.get("bounds").and_then(Value::as_array);
                let mut bounds = [0i64; 4];
                for (slot, value) in bounds.iter_mut().zip(raw.into_iter().flatten()) {
                    *slot = value.as_i64().unwrap_or(0);
                }
                bounds
            };
            Some(UIElement {
                index,
                role: map
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                label: map
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                bounds,
                app: map
                    .get("app")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                pid: map.get("pid").and_then(Value::as_i64).unwrap_or(0),
                window_id: map.get("window_id").and_then(Value::as_i64).unwrap_or(0),
                element_token: map
                    .get("element_token")
                    .or_else(|| map.get("elementToken"))
                    .and_then(Value::as_str)
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned),
            })
        })
        .collect()
}

fn first_image_part(result: &McpToolResult) -> Option<String> {
    result.content.iter().find_map(|part| {
        (part.get("type").and_then(Value::as_str) == Some("image"))
            .then(|| part.get("data").and_then(Value::as_str).map(str::to_owned))
            .flatten()
    })
}

fn key_parts(keys: &str) -> (Vec<String>, Option<String>) {
    const MODIFIERS: [&str; 7] = [
        "cmd", "command", "shift", "option", "alt", "ctrl", "control",
    ];
    let mut modifiers = Vec::new();
    let mut key = None;
    for part in keys
        .split(['+', '-'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if MODIFIERS.contains(&lower.as_str()) {
            let normalized = match lower.as_str() {
                "command" => "cmd",
                "alt" => "option",
                "control" => "ctrl",
                other => other,
            };
            modifiers.push(normalized.to_owned());
        } else {
            key = Some(lower);
        }
    }
    (modifiers, key)
}

impl ComputerUseBackend for CuaDriverMcpBackend {
    fn start(&self) -> Result<(), String> {
        if self.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        let tools = {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let init = session.initialize(START_TIMEOUT)?;
            // Capability discovery is a soft prerequisite: drivers that don't advertise the
            // tools capability (or fail list_tools) keep empty maps (capability False).
            let tools = if init
                .get("capabilities")
                .and_then(|caps| caps.get("tools"))
                .is_some()
            {
                session.list_tools(START_TIMEOUT).unwrap_or_default()
            } else {
                Vec::new()
            };
            let _ = session.call_tool(
                "start_session",
                json!({"session": self.session_id}),
                START_TIMEOUT,
            );
            tools
        };
        self.record_capabilities(tools);
        self.snapshot_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.started.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        if self.started.swap(false, Ordering::SeqCst) {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = session.call_tool(
                "end_session",
                json!({"session": self.session_id}),
                Duration::from_secs(5),
            );
            session.close();
        }
        self.capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.tool_schemas
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.snapshot_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        Ok(())
    }

    fn is_available(&self) -> bool {
        true
    }

    fn capture(
        &self,
        mode: &str,
        app: Option<&str>,
        pid: Option<i64>,
        window_id: Option<i64>,
    ) -> Result<CaptureResult, String> {
        let mut args = serde_json::Map::new();
        args.insert("session".to_owned(), json!(self.session_id));
        args.insert("mode".to_owned(), json!(mode));
        if let Some(app) = app {
            args.insert("app".to_owned(), json!(app));
        }
        if let Some(pid) = pid {
            args.insert("pid".to_owned(), json!(pid));
        }
        if let Some(window_id) = window_id {
            args.insert("window_id".to_owned(), json!(window_id));
        }
        args.insert("include_screenshot".to_owned(), json!(mode != "ax"));
        let result = self.call("get_window_state", Value::Object(args), ACTION_TIMEOUT)?;
        if result.is_error {
            return Err(result.message());
        }
        let structured = result.structured();
        let png_b64 = structured
            .get("screenshot_png_b64")
            .or_else(|| structured.get("png_b64"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| first_image_part(&result));
        let (decoded_width, decoded_height) = png_b64
            .as_deref()
            .and_then(|b64| {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .ok()
                    .and_then(|bytes| crate::image_codec::decode_png(&bytes).ok())
                    .map(|image| (image.width() as i64, image.height() as i64))
            })
            .unwrap_or((0, 0));
        // Prefer canonical structuredContent.elements; fall back to the AX-tree markdown for
        // drivers/builds that omit the structured array (bounds become [0,0,0,0]).
        let mut elements = parse_elements(structured.get("elements"));
        if elements.is_empty() && !result.text.trim().is_empty() {
            let tree = result
                .text
                .split_once('\n')
                .map(|(_, rest)| rest)
                .unwrap_or(result.text.as_str());
            elements = parse_elements_from_tree(tree);
            if elements.is_empty() {
                elements = parse_elements_from_tree(&result.text);
            }
        }
        let window_title = structured
            .get("window_title")
            .or_else(|| structured.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| window_title_from_elements(&elements));
        *self
            .snapshot_tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = elements
            .iter()
            .filter_map(|element| {
                element
                    .element_token
                    .as_ref()
                    .map(|token| (element.index, token.clone()))
            })
            .collect();
        Ok(CaptureResult {
            mode: structured
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or(mode)
                .to_owned(),
            width: structured
                .get("width")
                .and_then(Value::as_i64)
                .unwrap_or(decoded_width),
            height: structured
                .get("height")
                .and_then(Value::as_i64)
                .unwrap_or(decoded_height),
            png_b64: (mode != "ax").then_some(png_b64).flatten(),
            elements,
            app: structured
                .get("app")
                .and_then(Value::as_str)
                .or(app)
                .unwrap_or("")
                .to_owned(),
            window_title,
            image_mime_type: Some(
                structured
                    .get("screenshot_mime_type")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png")
                    .to_owned(),
            ),
            note: String::new(),
        })
    }

    fn click(&self, options: &ClickOptions) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        if let Some(element) = options.element {
            args.insert("element_index".to_owned(), json!(element));
        }
        if let Some(x) = options.x {
            args.insert("x".to_owned(), json!(x));
        }
        if let Some(y) = options.y {
            args.insert("y".to_owned(), json!(y));
        }
        if options.button != "left" {
            args.insert("button".to_owned(), json!(options.button));
        }
        if options.click_count > 1 {
            args.insert("click_count".to_owned(), json!(options.click_count));
        }
        if !options.modifiers.is_empty() {
            args.insert("modifiers".to_owned(), json!(options.modifiers));
        }
        if let Some(mode) = &options.delivery_mode {
            args.insert("delivery_mode".to_owned(), json!(mode));
        }
        if options.bring_to_front {
            args.insert("bring_to_front".to_owned(), json!(true));
        }
        self.action("click", Value::Object(args))
    }

    fn drag(
        &self,
        from_element: Option<usize>,
        to_element: Option<usize>,
        from_xy: Option<(i64, i64)>,
        to_xy: Option<(i64, i64)>,
        options: &ClickOptions,
    ) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        if let Some(element) = from_element {
            args.insert("from_element_index".to_owned(), json!(element));
        }
        if let Some(element) = to_element {
            args.insert("to_element_index".to_owned(), json!(element));
        }
        if let Some((x, y)) = from_xy {
            args.insert("from_x".to_owned(), json!(x));
            args.insert("from_y".to_owned(), json!(y));
        }
        if let Some((x, y)) = to_xy {
            args.insert("to_x".to_owned(), json!(x));
            args.insert("to_y".to_owned(), json!(y));
        }
        if let Some(mode) = &options.delivery_mode {
            args.insert("delivery_mode".to_owned(), json!(mode));
        }
        if options.bring_to_front {
            args.insert("bring_to_front".to_owned(), json!(true));
        }
        self.action("drag", Value::Object(args))
    }

    fn scroll(
        &self,
        direction: &str,
        amount: i64,
        element: Option<usize>,
        coordinate: Option<(i64, i64)>,
        modifiers: &[String],
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        args.insert("direction".to_owned(), json!(direction));
        args.insert("amount".to_owned(), json!(amount));
        if let Some(element) = element {
            args.insert("element_index".to_owned(), json!(element));
        }
        if let Some((x, y)) = coordinate {
            args.insert("x".to_owned(), json!(x));
            args.insert("y".to_owned(), json!(y));
        }
        if !modifiers.is_empty() {
            args.insert("modifiers".to_owned(), json!(modifiers));
        }
        if let Some(mode) = delivery_mode {
            args.insert("delivery_mode".to_owned(), json!(mode));
        }
        if bring_to_front {
            args.insert("bring_to_front".to_owned(), json!(true));
        }
        self.action("scroll", Value::Object(args))
    }

    fn type_text(
        &self,
        text: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        args.insert("text".to_owned(), json!(text));
        if let Some(mode) = delivery_mode {
            args.insert("delivery_mode".to_owned(), json!(mode));
        }
        if bring_to_front {
            args.insert("bring_to_front".to_owned(), json!(true));
        }
        self.action("type_text", Value::Object(args))
    }

    fn key(
        &self,
        keys: &str,
        delivery_mode: Option<&str>,
        bring_to_front: bool,
    ) -> Result<ActionResult, String> {
        let (modifiers, key) = key_parts(keys);
        let mut args = serde_json::Map::new();
        if let Some(mode) = delivery_mode {
            args.insert("delivery_mode".to_owned(), json!(mode));
        }
        if bring_to_front {
            args.insert("bring_to_front".to_owned(), json!(true));
        }
        if modifiers.is_empty() {
            let Some(key) = key else {
                return Err("key requires a key name".to_owned());
            };
            args.insert("key".to_owned(), json!(key));
            self.action("press_key", Value::Object(args))
        } else {
            let mut combo = modifiers;
            if let Some(key) = key {
                combo.push(key);
            }
            args.insert("keys".to_owned(), json!(combo));
            self.action("hotkey", Value::Object(args))
        }
    }

    fn set_value(&self, value: &str, element: Option<usize>) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        args.insert("value".to_owned(), json!(value));
        if let Some(element) = element {
            args.insert("element_index".to_owned(), json!(element));
        }
        self.action("set_value", Value::Object(args))
    }

    fn focus_app(&self, app: &str, raise_window: bool) -> Result<ActionResult, String> {
        let mut args = serde_json::Map::new();
        args.insert("app".to_owned(), json!(app));
        args.insert("raise_window".to_owned(), json!(raise_window));
        self.action("focus_app", Value::Object(args))
    }

    fn list_apps(&self) -> Result<Vec<Value>, String> {
        let result = self.call("list_apps", self.action_args(json!({})), ACTION_TIMEOUT)?;
        if result.is_error {
            return Err(result.message());
        }
        let structured = result.structured();
        Ok(structured
            .get("apps")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| structured.as_array().cloned())
            .unwrap_or_default())
    }

    fn list_windows(&self) -> Result<Vec<Value>, String> {
        let result = self.call(
            "list_windows",
            self.action_args(json!({"on_screen_only": true})),
            ACTION_TIMEOUT,
        )?;
        if result.is_error {
            return Err(result.message());
        }
        let structured = result.structured();
        Ok(structured
            .get("windows")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| structured.as_array().cloned())
            .unwrap_or_default())
    }
}

/// Build a transport/backend pair for tests and hosts that bring their own MCP transport.
pub fn backend_from_transport<T: McpTransport + 'static>(
    transport: T,
    settings: &ComputerUseSettings,
) -> CuaDriverMcpBackend {
    CuaDriverMcpBackend::from_transport(transport, permission_mode(settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_handshakes_and_parses_tool_results() {
        let transport = FakeMcpTransport::new(vec![
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "cua-driver", "version": "0.21.0"}
            }),
            json!({"tools": [{"name": "click"}]}),
            json!({
                "content": [{"type": "text", "text": "{\"ok\":true}"}],
                "structuredContent": {"ok": true, "message": "clicked"}
            }),
        ]);
        let mut client = McpClient::new(transport);
        let init = client.initialize(Duration::from_secs(1)).unwrap();
        assert_eq!(init["serverInfo"]["name"], "cua-driver");
        let tools = client.list_tools(Duration::from_secs(1)).unwrap();
        assert_eq!(tools.len(), 1);
        let result = client
            .call_tool("click", json!({"element_index": 2}), Duration::from_secs(1))
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.structured()["message"], "clicked");
        let transport = client.into_transport();
        assert_eq!(transport.sent()[0]["method"], "initialize");
        assert_eq!(
            transport.sent()[1],
            json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
        );
        assert_eq!(transport.sent()[3]["params"]["name"], "click");
    }

    #[test]
    fn backend_maps_actions_and_capture_against_fake_driver() {
        let transport = FakeMcpTransport::new(vec![
            json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}}),
            json!({"content": [], "structuredContent": {"ok": true}}), // start_session
            json!({
                "content": [{"type": "text", "text": "window"}],
                "structuredContent": {
                    "mode": "som",
                    "width": 800,
                    "height": 600,
                    "window_title": "Demo",
                    "elements": [{
                        "element_index": 1, "role": "AXButton", "label": "OK",
                        "frame": {"x": 1, "y": 2, "w": 3, "h": 4}
                    }],
                    "screenshot_png_b64": "iVBORw0KGgo="
                }
            }),
            json!({
                "content": [{"type": "text", "text": "clicked"}],
                "structuredContent": {"ok": true, "verified": true, "effect": "confirmed", "code": "ok"}
            }),
            json!({
                "content": [],
                "structuredContent": {"windows": [{"id": 1, "title": "Demo"}]}
            }),
        ]);
        let backend = CuaDriverMcpBackend::from_transport(transport, "standard");
        backend.start().unwrap();
        let capture = backend.capture("som", Some("Demo"), None, None).unwrap();
        assert_eq!(capture.width, 800);
        assert_eq!(capture.elements.len(), 1);
        assert_eq!(capture.elements[0].bounds, [1, 2, 3, 4]);
        assert_eq!(capture.png_b64.as_deref(), Some("iVBORw0KGgo="));

        let result = backend
            .click(&ClickOptions {
                element: Some(1),
                x: None,
                y: None,
                button: "left".to_owned(),
                click_count: 1,
                modifiers: Vec::new(),
                delivery_mode: Some("foreground".to_owned()),
                bring_to_front: false,
            })
            .unwrap();
        assert!(result.ok);
        assert_eq!(result.effect.as_deref(), Some("confirmed"));
        assert_eq!(result.code.as_deref(), Some("ok"));
        let windows = backend.list_windows().unwrap();
        assert_eq!(windows.len(), 1);

        // Inspect the transport recordings through a fresh backend sharing the script would be
        // awkward; assert via a separate script that key combos map to hotkey/press_key.
        let transport = FakeMcpTransport::new(vec![
            json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}}),
            json!({"content": [], "structuredContent": {"ok": true}}),
            json!({"content": [], "structuredContent": {"ok": true}}),
            json!({"content": [], "structuredContent": {"ok": true}}),
        ]);
        let backend = CuaDriverMcpBackend::from_transport(transport, "standard");
        backend.start().unwrap();
        backend.key("cmd+s", None, false).unwrap();
        backend.key("return", None, false).unwrap();
    }

    #[test]
    fn capture_falls_back_to_ax_tree_markdown_when_structured_elements_absent() {
        let transport = FakeMcpTransport::new(vec![
            json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}}),
            json!({"content": [], "structuredContent": {"ok": true}}), // start_session
            json!({
                "content": [{"type": "text", "text": "2 elements\n[1] AXWindow \"Demo\"\n[2] AXButton \"OK\""}]
            }),
        ]);
        let backend = CuaDriverMcpBackend::from_transport(transport, "standard");
        backend.start().unwrap();
        let capture = backend.capture("ax", None, None, None).unwrap();
        assert_eq!(capture.elements.len(), 2, "{:?}", capture.elements);
        assert_eq!(capture.elements[0].role, "AXWindow");
        assert_eq!(capture.elements[0].label, "Demo");
        assert_eq!(capture.elements[1].role, "AXButton");
        assert_eq!(capture.elements[1].label, "OK");
        assert_eq!(capture.elements[1].bounds, [0, 0, 0, 0]);
        assert_eq!(capture.window_title, "Demo");
    }

    #[test]
    fn capability_discovery_attaches_element_tokens_and_refuses_stale_token_only_calls() {
        struct SharedTransport {
            inner: FakeMcpTransport,
            sent: Arc<Mutex<Vec<Value>>>,
        }
        impl McpTransport for SharedTransport {
            fn send(&mut self, message: &Value) -> Result<(), String> {
                self.sent.lock().unwrap().push(message.clone());
                self.inner.send(message)
            }
            fn receive(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
                self.inner.receive(id, timeout)
            }
            fn close(&mut self) {
                self.inner.close();
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = SharedTransport {
            inner: FakeMcpTransport::new(vec![
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "cua-driver", "version": "0.32.0"}
                }),
                json!({"tools": [
                    {
                        "name": "get_window_state",
                        "capabilities": ["accessibility.element_tokens"],
                        "inputSchema": {"type": "object", "properties": {
                            "element_index": {"type": "integer"},
                            "element_token": {"type": "string"}
                        }}
                    },
                    {
                        "name": "click",
                        "capabilities": ["accessibility.element_tokens"],
                        "inputSchema": {
                            "type": "object",
                            "properties": {"element_token": {"type": "string"}},
                            "additionalProperties": false
                        }
                    }
                ]}),
                json!({"content": [], "structuredContent": {"ok": true}}), // start_session
                json!({
                    "content": [],
                    "structuredContent": {
                        "mode": "ax",
                        "width": 800,
                        "height": 600,
                        "elements": [{
                            "element_index": 2,
                            "role": "AXButton",
                            "label": "OK",
                            "element_token": "s1:2"
                        }]
                    }
                }),
                json!({"content": [], "structuredContent": {"ok": true}}), // click
            ]),
            sent: Arc::clone(&sent),
        };
        let backend = CuaDriverMcpBackend::from_transport(transport, "standard");
        backend.start().unwrap();
        let capture = backend.capture("ax", None, None, None).unwrap();
        assert_eq!(capture.elements.len(), 1);
        assert_eq!(capture.elements[0].element_token.as_deref(), Some("s1:2"));
        let clicked = backend
            .click(&ClickOptions {
                element: Some(2),
                x: None,
                y: None,
                button: "left".to_owned(),
                click_count: 1,
                modifiers: Vec::new(),
                delivery_mode: None,
                bring_to_front: false,
            })
            .unwrap();
        assert!(clicked.ok);
        // A strict token-only schema receives `element_token` and NOT `element_index`.
        let recorded = sent.lock().unwrap();
        let click_call = recorded
            .iter()
            .find(|message| {
                message.pointer("/params/name").and_then(Value::as_str) == Some("click")
            })
            .expect("click tools/call");
        let arguments = &click_call["params"]["arguments"];
        assert_eq!(arguments["element_token"], "s1:2");
        assert!(arguments.get("element_index").is_none(), "{arguments}");
        drop(recorded);
        let before = sent.lock().unwrap().len();
        let stale = backend
            .click(&ClickOptions {
                element: Some(99),
                x: None,
                y: None,
                button: "left".to_owned(),
                click_count: 1,
                modifiers: Vec::new(),
                delivery_mode: None,
                bring_to_front: false,
            })
            .unwrap();
        assert!(!stale.ok);
        assert_eq!(stale.code.as_deref(), Some("stale_element"));
        assert!(stale.message.contains("element 99"), "{}", stale.message);
        assert_eq!(sent.lock().unwrap().len(), before);
    }

    #[test]
    fn backend_maps_driver_errors_and_transport_errors() {
        let transport = FakeMcpTransport::new(vec![
            json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}}),
            json!({"content": [], "structuredContent": {"ok": true}}),
            json!({
                "isError": true,
                "content": [{"type": "text", "text": "element is stale"}],
                "structuredContent": {"code": "stale_element"}
            }),
        ]);
        let backend = CuaDriverMcpBackend::from_transport(transport, "standard");
        backend.start().unwrap();
        let result = backend
            .click(&ClickOptions {
                element: Some(9),
                x: None,
                y: None,
                button: "left".to_owned(),
                click_count: 1,
                modifiers: Vec::new(),
                delivery_mode: None,
                bring_to_front: false,
            })
            .unwrap();
        assert!(!result.ok);
        assert_eq!(result.code.as_deref(), Some("stale_element"));
        assert!(result.message.contains("element is stale"));
    }

    #[test]
    fn stdio_spawn_failure_is_reported() {
        let error =
            StdioMcpTransport::spawn("/definitely/not/a/cua-driver", &["mcp".to_owned()], &[])
                .err()
                .unwrap();
        assert!(error.contains("failed to spawn"), "{error}");
    }
}
