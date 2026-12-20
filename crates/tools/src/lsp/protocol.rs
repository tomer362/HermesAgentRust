//! Minimal LSP JSON-RPC 2.0 framing over stdio, ported from
//! `agent/lsp/protocol.py`.

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

pub const ERROR_CONTENT_MODIFIED: i64 = -32801;
pub const ERROR_METHOD_NOT_FOUND: i64 = -32601;
const MAX_HEADER_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RpcError {
    Timeout,
    MethodNotFound(String),
    Lsp { code: i64, message: String },
    Protocol(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "LSP request timed out"),
            Self::MethodNotFound(method) => write!(f, "LSP method not found: {method}"),
            Self::Lsp { code, message } => write!(f, "LSP error {code}: {message}"),
            Self::Protocol(message) => write!(f, "LSP protocol error: {message}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<io::Error> for RpcError {
    fn from(error: io::Error) -> Self {
        Self::Protocol(error.to_string())
    }
}

pub fn encode_message(message: &Value) -> Result<Vec<u8>, RpcError> {
    let body = serde_json::to_vec(message)
        .map_err(|error| RpcError::Protocol(format!("invalid LSP message: {error}")))?;
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn write_message(writer: &mut impl Write, message: &Value) -> Result<(), RpcError> {
    let bytes = encode_message(message)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Read one framed message. `Ok(None)` is a clean EOF between messages.
pub fn read_message(reader: &mut impl BufRead) -> Result<Option<Value>, RpcError> {
    let mut headers = 0usize;
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    loop {
        let mut line = Vec::new();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if bytes == 0 {
            if !saw_header {
                return Ok(None);
            }
            return Err(RpcError::Protocol(
                "unexpected EOF while reading LSP headers".to_owned(),
            ));
        }
        headers += bytes;
        if headers > MAX_HEADER_BYTES {
            return Err(RpcError::Protocol(
                "LSP header block exceeded 8 KiB without terminator".to_owned(),
            ));
        }
        let line = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(&line);
        if line.is_empty() {
            if !saw_header {
                continue;
            }
            break;
        }
        saw_header = true;
        let line = std::str::from_utf8(line)
            .map_err(|_| RpcError::Protocol("non-ASCII LSP header".to_owned()))?;
        let Some((key, value)) = line.split_once(':') else {
            return Err(RpcError::Protocol(format!(
                "malformed LSP header line: {line:?}"
            )));
        };
        if key.trim().is_empty() {
            return Err(RpcError::Protocol(format!(
                "malformed LSP header line: {line:?}"
            )));
        }
        if key.trim().eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().map_err(|_| {
                RpcError::Protocol(format!("non-integer Content-Length: {:?}", value.trim()))
            })?;
            content_length = Some(length);
        }
    }
    let Some(length) = content_length else {
        return Err(RpcError::Protocol(
            "LSP message missing Content-Length".to_owned(),
        ));
    };
    if length > MAX_BODY_BYTES {
        return Err(RpcError::Protocol(format!(
            "unreasonable Content-Length: {length}"
        )));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            RpcError::Protocol(format!("truncated LSP body: expected {length} bytes"))
        } else {
            RpcError::from(error)
        }
    })?;
    let value = serde_json::from_slice(&body)
        .map_err(|error| RpcError::Protocol(format!("invalid JSON in LSP body: {error}")))?;
    Ok(Some(value))
}

pub fn make_notification(method: &str, params: Value) -> Value {
    if params.is_null() {
        json!({"jsonrpc": "2.0", "method": method})
    } else {
        json!({"jsonrpc": "2.0", "method": method, "params": params})
    }
}

pub fn make_request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn make_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn make_error_response(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Request,
    Response,
    Notification,
    Invalid,
}

pub fn classify_message(message: &Value) -> MessageKind {
    let Some(object) = message.as_object() else {
        return MessageKind::Invalid;
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return MessageKind::Invalid;
    }
    if object.contains_key("id") {
        if object.get("method").and_then(Value::as_str).is_some() {
            MessageKind::Request
        } else if object.contains_key("result") || object.contains_key("error") {
            MessageKind::Response
        } else {
            MessageKind::Invalid
        }
    } else if object.get("method").and_then(Value::as_str).is_some() {
        MessageKind::Notification
    } else {
        MessageKind::Invalid
    }
}
