//! Bounded ACP client seams used by OpenAI facade/provider hosts.
//!
//! Mirrors the safety invariants of upstream `agent/acp_client.py`: a server's permission request
//! is answered cancelled (never granted without a human channel), `fs/*` requests are confined to
//! the session cwd and redacted, and unsupported server requests get JSON-RPC `-32601`.

use std::path::Path;

use serde_json::{Value, json};

use crate::fs::handle_fs_request;
use crate::protocol::RpcError;

pub const FS_READ_METHOD: &str = "fs/read_text_file";
pub const FS_WRITE_METHOD: &str = "fs/write_text_file";
pub const REQUEST_PERMISSION_METHOD: &str = "session/request_permission";

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct StreamedReply {
    pub text: String,
    pub reasoning: String,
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
    let text = update
        .get("content")
        .and_then(|content| content.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if text.is_empty() {
        return true;
    }
    match kind {
        "agent_message_chunk" => reply.text.push_str(text),
        "agent_thought_chunk" => reply.reasoning.push_str(text),
        _ => {}
    }
    true
}

/// Answer one agent -> client JSON-RPC request from a client without a human channel.
pub fn handle_server_request(
    method: &str,
    params: &Value,
    cwd: &Path,
    allow_file_requests: bool,
) -> Result<Value, RpcError> {
    match method {
        REQUEST_PERMISSION_METHOD => Ok(json!({
            "outcome": { "outcome": "cancelled" }
        })),
        FS_READ_METHOD | FS_WRITE_METHOD => {
            handle_fs_request(method, params, cwd, allow_file_requests)
        }
        other => Err(RpcError::new(
            -32601,
            format!("method not found: {other} (ACP client method is not supported by Hermes yet)"),
        )),
    }
}
