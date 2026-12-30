//! Bounded ACP client seams used by OpenAI facade/provider hosts.
//!
//! Mirrors the safety invariants of upstream `agent/acp_client.py`: a server's permission request
//! is answered cancelled (never granted without a human channel), `fs/*` requests are confined to
//! the session cwd and redacted, optional `terminal/*` requests run only through an explicitly
//! provided [`TerminalBridge`], and unsupported server requests get a typed JSON-RPC `-32601`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::fs::handle_fs_request;
use crate::protocol::{
    ERROR_KIND_TERMINAL_UNAVAILABLE, RpcError, acp_client_method_not_found, acp_typed_error,
};
use crate::terminal::{
    TERMINAL_CREATE_METHOD, TERMINAL_KILL_METHOD, TERMINAL_OUTPUT_METHOD, TERMINAL_RELEASE_METHOD,
    TERMINAL_WAIT_FOR_EXIT_METHOD, TerminalBridge,
};

pub const FS_READ_METHOD: &str = "fs/read_text_file";
pub const FS_WRITE_METHOD: &str = "fs/write_text_file";
pub const REQUEST_PERMISSION_METHOD: &str = "session/request_permission";

/// Capabilities a Hermes ACP client advertises in `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub fs_read: bool,
    pub fs_write: bool,
    pub terminal: bool,
}

impl ClientCapabilities {
    pub fn fs_only() -> Self {
        Self {
            fs_read: true,
            fs_write: true,
            terminal: false,
        }
    }

    pub fn all() -> Self {
        Self {
            fs_read: true,
            fs_write: true,
            terminal: true,
        }
    }

    /// Build `initialize` params carrying these capabilities and `clientInfo`.
    pub fn initialize_params(&self, client_name: &str, version: &str) -> Value {
        let mut capabilities = Map::new();
        if self.fs_read || self.fs_write {
            capabilities.insert(
                "fs".to_owned(),
                json!({
                    "readTextFile": self.fs_read,
                    "writeTextFile": self.fs_write,
                }),
            );
        }
        if self.terminal {
            capabilities.insert("terminal".to_owned(), json!(true));
        }
        json!({
            "protocolVersion": crate::protocol::PROTOCOL_VERSION,
            "clientCapabilities": Value::Object(capabilities),
            "clientInfo": {
                "name": client_name,
                "title": "Hermes Agent",
                "version": version,
            },
        })
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct StreamedReply {
    pub text: String,
    pub reasoning: String,
}

/// One projected ACP tool call from `tool_call` / `tool_call_update` updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCallProjection {
    pub id: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub content_text: String,
}

/// Rich client-side projection of `session/update` notifications (streamed text, thought chunks,
/// tool call progress, command catalog, mode/config/title/usage updates) without retaining the
/// raw wire frames.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionUpdateProjection {
    pub text: String,
    pub reasoning: String,
    pub user_text: String,
    pub last_message_id: Option<String>,
    pub tool_calls: BTreeMap<String, ToolCallProjection>,
    pub available_commands: Vec<Value>,
    pub current_mode_id: Option<String>,
    pub config_options: Vec<Value>,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub plan_entries: Vec<Value>,
    pub usage: Option<Value>,
    pub update_kinds: Vec<String>,
}

impl SessionUpdateProjection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume one `session/update` notification; returns false for unrelated methods.
    pub fn observe(&mut self, method: &str, params: &Value) -> bool {
        if method != "session/update" {
            return false;
        }
        let Some(update) = params.get("update") else {
            return true;
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if kind.is_empty() {
            return true;
        }
        self.update_kinds.push(kind.clone());
        match kind.as_str() {
            "agent_message_chunk" => {
                let text = content_text(update.get("content"));
                if !text.is_empty() {
                    self.text.push_str(&text);
                }
                if let Some(message_id) = update.get("messageId").and_then(Value::as_str) {
                    self.last_message_id = Some(message_id.to_owned());
                }
            }
            "agent_thought_chunk" => {
                let text = content_text(update.get("content"));
                if !text.is_empty() {
                    self.reasoning.push_str(&text);
                }
                if let Some(message_id) = update.get("messageId").and_then(Value::as_str) {
                    self.last_message_id = Some(message_id.to_owned());
                }
            }
            "user_message_chunk" => {
                let text = content_text(update.get("content"));
                if !text.is_empty() {
                    self.user_text.push_str(&text);
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return true;
                };
                let projection = self
                    .tool_calls
                    .entry(tool_call_id.to_owned())
                    .or_insert_with(|| ToolCallProjection {
                        id: tool_call_id.to_owned(),
                        ..ToolCallProjection::default()
                    });
                if let Some(title) = update.get("title").and_then(Value::as_str) {
                    projection.title = Some(title.to_owned());
                }
                if let Some(kind) = update.get("kind").and_then(Value::as_str) {
                    projection.kind = Some(kind.to_owned());
                }
                if let Some(status) = update.get("status").and_then(Value::as_str) {
                    projection.status = Some(status.to_owned());
                }
                let content = update_content_text(update);
                if !content.is_empty() {
                    if !projection.content_text.is_empty() {
                        projection.content_text.push('\n');
                    }
                    projection.content_text.push_str(&content);
                }
            }
            "available_commands_update" => {
                if let Some(commands) = update.get("availableCommands").and_then(Value::as_array) {
                    self.available_commands = commands.clone();
                }
            }
            "current_mode_update" => {
                self.current_mode_id = update
                    .get("currentModeId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            "config_option_update" => {
                if let Some(options) = update.get("configOptions").and_then(Value::as_array) {
                    self.config_options = options.clone();
                }
            }
            "session_info_update" => {
                if update.get("title").is_some() {
                    self.title = update
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|title| !title.trim().is_empty())
                        .map(str::to_owned);
                }
                if let Some(updated_at) = update.get("updatedAt").and_then(Value::as_str) {
                    self.updated_at = Some(updated_at.to_owned());
                }
            }
            "plan" => {
                if let Some(entries) = update.get("entries").and_then(Value::as_array) {
                    self.plan_entries = entries.clone();
                }
            }
            "usage_update" => {
                self.usage = Some(json!({
                    "size": update.get("size").cloned().unwrap_or(Value::Null),
                    "used": update.get("used").cloned().unwrap_or(Value::Null),
                }));
            }
            _ => {}
        }
        true
    }

    /// Consume any server notification (including relay replay-gap/session-end markers).
    pub fn observe_notification(&mut self, method: &str, params: &Value) -> bool {
        match method {
            "session/update" => self.observe(method, params),
            "session/replay_gap" | "session/ended" => {
                let kind = if method == "session/replay_gap" {
                    "session/replay_gap"
                } else {
                    "session/ended"
                };
                self.update_kinds.push(kind.to_owned());
                true
            }
            _ => false,
        }
    }
}

fn content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    let Some(items) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| item.pointer("/content/text").and_then(Value::as_str));
        if let Some(text) = text {
            out.push_str(text);
        }
    }
    out
}

fn update_content_text(update: &Value) -> String {
    let Some(content) = update.get("content") else {
        return String::new();
    };
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    let Some(items) = content.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        let text = item
            .pointer("/content/text")
            .and_then(Value::as_str)
            .or_else(|| item.get("text").and_then(Value::as_str));
        if let Some(text) = text
            && !text.is_empty()
        {
            parts.push(text);
        }
    }
    parts.join("\n")
}

/// Consume a server notification (`session/update`), appending streamed reply chunks.
pub fn observe_session_update(method: &str, params: &Value, reply: &mut StreamedReply) -> bool {
    if method != "session/update" {
        return false;
    }
    let Some(update) = params.get("update") else {
        return true;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = content_text(update.get("content"));
    if text.is_empty() {
        return true;
    }
    match kind {
        "agent_message_chunk" => reply.text.push_str(&text),
        "agent_thought_chunk" => reply.reasoning.push_str(&text),
        _ => {}
    }
    true
}

/// Answer one agent -> client JSON-RPC request from a client without a terminal capability
/// (preserves the original bounded fs-only client contract).
pub fn handle_server_request(
    method: &str,
    params: &Value,
    cwd: &Path,
    allow_file_requests: bool,
) -> Result<Value, RpcError> {
    handle_server_request_with_capabilities(method, params, cwd, allow_file_requests, None)
}

/// Answer one agent -> client JSON-RPC request with optional terminal capability routing.
///
/// `fs/*` requests outside model discovery use the confined [`FsBridge`](crate::fs::FsBridge).
/// `terminal/*` requests are served only when a [`TerminalBridge`] is explicitly provided;
/// otherwise they fail closed with a typed `terminal_unavailable` error.
pub fn handle_server_request_with_capabilities(
    method: &str,
    params: &Value,
    cwd: &Path,
    allow_file_requests: bool,
    terminal: Option<&TerminalBridge>,
) -> Result<Value, RpcError> {
    match method {
        REQUEST_PERMISSION_METHOD => Ok(json!({
            "outcome": { "outcome": "cancelled" }
        })),
        FS_READ_METHOD | FS_WRITE_METHOD => {
            handle_fs_request(method, params, cwd, allow_file_requests)
        }
        TERMINAL_CREATE_METHOD
        | TERMINAL_OUTPUT_METHOD
        | TERMINAL_WAIT_FOR_EXIT_METHOD
        | TERMINAL_KILL_METHOD
        | TERMINAL_RELEASE_METHOD => match terminal {
            Some(terminal) => terminal.handle_request(method, params),
            None => Err(acp_typed_error(
                -32601,
                ERROR_KIND_TERMINAL_UNAVAILABLE,
                format!(
                    "method not found: {method} (client did not advertise or enable the terminal capability)"
                ),
            )),
        },
        other => Err(acp_client_method_not_found(other)),
    }
}
