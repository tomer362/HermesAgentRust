//! JSON-RPC 2.0 / ACP protocol constants and envelope helpers.

pub use hermes_rpc::protocol::{INTERNAL_ERROR, RpcError, RpcRequest};
use hermes_rpc::protocol::{
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, error_response,
    normalize_request, parse_error_frame, success_response,
};
use serde_json::{Value, json};

/// ACP protocol version implemented by this server (`agent-client-protocol` v1).
pub const PROTOCOL_VERSION: u64 = 1;

/// ACP client-bug error code for an invalid prompt/media payload.
pub const CONTENT_INVALID: i32 = -32602;

/// ACP authentication required error code (some clients special-case it).
pub const AUTH_REQUIRED: i32 = -32000;

/// Stable error `data.kind` discriminators. Clients can branch on these without parsing prose.
pub const ERROR_KIND_UNSUPPORTED_METHOD: &str = "unsupported_method";
pub const ERROR_KIND_SESSION_BUSY: &str = "session_busy";
pub const ERROR_KIND_SESSION_NOT_FOUND: &str = "session_not_found";
pub const ERROR_KIND_TERMINAL_UNAVAILABLE: &str = "terminal_unavailable";
pub const ERROR_KIND_TERMINAL_TIMEOUT: &str = "terminal_timeout";

/// Build an ACP JSON-RPC error carrying a stable typed `data.kind` discriminator.
pub fn acp_typed_error(code: i32, kind: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message).with_data(json!({ "kind": kind }))
}

pub fn acp_success(id: Value, result: Value) -> Value {
    success_response(id, result)
}

pub fn acp_error(id: Value, error: &RpcError) -> Value {
    error_response(id, error)
}

pub fn acp_parse_error(message: impl Into<String>) -> Value {
    parse_error_frame(message)
}

pub fn acp_invalid_params(message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, message)
}

pub fn acp_invalid_request(message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_REQUEST, message)
}

pub fn acp_method_not_found(method: &str) -> RpcError {
    RpcError::new(
        METHOD_NOT_FOUND,
        format!("method not found: {method} (ACP method is not supported by this server)"),
    )
    .with_data(json!({
        "kind": ERROR_KIND_UNSUPPORTED_METHOD,
        "method": method,
        "surface": "agent",
    }))
}

/// Typed client-side unsupported server request error (`-32601` + `data.kind`).
pub fn acp_client_method_not_found(method: &str) -> RpcError {
    RpcError::new(
        METHOD_NOT_FOUND,
        format!("method not found: {method} (ACP client method is not supported by Hermes yet)"),
    )
    .with_data(json!({
        "kind": ERROR_KIND_UNSUPPORTED_METHOD,
        "method": method,
        "surface": "client",
    }))
}

pub fn acp_session_busy(message: impl Into<String>) -> RpcError {
    acp_typed_error(-32000, ERROR_KIND_SESSION_BUSY, message)
}

pub fn normalize_acp_request(value: &Value) -> Result<RpcRequest, Value> {
    normalize_request(value)
}

pub fn error_frame(id: Value, code: i32, message: impl Into<String>) -> Value {
    acp_error(id, &RpcError::new(code, message))
}

pub fn parse_error_frame_for(message: impl Into<String>) -> Value {
    error_frame(Value::Null, PARSE_ERROR, message)
}

pub fn session_update_frame(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    })
}

/// Convert a `serde_json::Value` into a required non-empty string param.
pub fn required_string<'a>(
    params: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            acp_invalid_params(format!("invalid params: {key} must be a non-empty string"))
        })
}

pub fn optional_string(
    params: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(acp_invalid_params(format!(
            "invalid params: {key} must be a string"
        ))),
    }
}
