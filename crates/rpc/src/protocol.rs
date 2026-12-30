//! JSON-RPC 2.0 wire primitives shared with upstream `tui_gateway`.
//!
//! Requests are validated with the same error codes and wording as
//! `tui_gateway/rpc_dispatch.py` and `tui_gateway/contracts/registry.py` so an
//! existing TUI/dashboard/desktop client sees the same envelopes over stdio and
//! WebSocket.

use std::fmt;

use serde_json::{Map, Value, json};

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;
pub const HANDLER_ERROR: i32 = -32000;

/// Upstream's client-bug code for an unknown params key.
pub const UNKNOWN_PARAMS_KEY: i32 = 4000;
/// Upstream's client-bug code for an operation against a runtime ID this process does not hold.
pub const SESSION_NOT_LIVE: i32 = 4001;
/// A required prompt/correction text was missing.
pub const TEXT_REQUIRED: i32 = 4002;
/// An empty slash command reached the worker.
pub const EMPTY_COMMAND: i32 = 4004;
/// A requested session id/lookup key was missing.
pub const SESSION_KEY_REQUIRED: i32 = 4006;
/// A slash command name is not in the command registry.
pub const UNKNOWN_COMMAND: i32 = 4011;
/// A required `cwd` parameter was missing.
pub const CWD_REQUIRED: i32 = 4016;
/// A required title/hidden flag was missing.
pub const TITLE_REQUIRED: i32 = 4021;
/// A title is already held by another session.
pub const TITLE_CONFLICT: i32 = 4022;
/// A required `session_id` (or stored lookup key) was missing.
pub const SESSION_ID_REQUIRED: i32 = 4006;
/// A stored session lookup found nothing.
pub const SESSION_NOT_FOUND: i32 = 4007;
/// A session already owns a turn.
pub const SESSION_BUSY: i32 = 4009;
/// A requested workspace path does not exist.
pub const INVALID_CWD: i32 = 4017;
/// Deleting a session that is live in this process is refused.
pub const SESSION_ACTIVE: i32 = 4023;
/// A session operation failed inside the runtime/store.
pub const SESSION_OPERATION_FAILED: i32 = 5000;
pub const SESSION_LIST_FAILED: i32 = 5006;
pub const SESSION_DELETE_FAILED: i32 = 5036;

/// Upstream canonical `AuthorityRefusal` wire code.
pub const REFUSAL_CODE: i32 = 4001;

/// Upstream canonical refusal frame (`code: 4001`, message = reason, data carries reason/field/detail).
pub fn refusal(reason: &str) -> RpcError {
    refusal_detail(reason, reason, None, None)
}

pub fn refusal_detail(
    reason: &str,
    message: impl Into<String>,
    field: Option<&str>,
    detail: Option<&str>,
) -> RpcError {
    let mut data = Map::new();
    data.insert("reason".to_owned(), json!(reason));
    if let Some(field) = field.filter(|field| !field.is_empty()) {
        data.insert("field".to_owned(), json!(field));
    }
    if let Some(detail) = detail.filter(|detail| !detail.is_empty()) {
        data.insert("detail".to_owned(), json!(detail));
    }
    RpcError::new(REFUSAL_CODE, message).with_data(Value::Object(data))
}

#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn to_error_object(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".to_owned(), json!(self.code));
        error.insert("message".to_owned(), json!(self.message));
        if let Some(data) = &self.data {
            error.insert("data".to_owned(), data.clone());
        }
        Value::Object(error)
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// A validated JSON-RPC request. `notification` is true only when the request
/// omitted the `id` member; an explicit `"id": null` is still a request.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    pub id: Value,
    pub method: String,
    pub params: Map<String, Value>,
    pub notification: bool,
}

pub fn success_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_response(id: Value, error: &RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error.to_error_object(),
    })
}

pub fn error_frame(id: Value, code: i32, message: impl Into<String>) -> Value {
    error_response(id, &RpcError::new(code, message))
}

pub fn parse_error_frame(message: impl Into<String>) -> Value {
    error_frame(Value::Null, PARSE_ERROR, message)
}

/// Validate enough JSON-RPC structure for dispatch. Mirrors upstream
/// `_normalize_request`; malformed requests return the response frame to send.
pub fn normalize_request(value: &Value) -> Result<RpcRequest, Value> {
    let Some(object) = value.as_object() else {
        return Err(error_frame(
            Value::Null,
            INVALID_REQUEST,
            "invalid request: expected an object",
        ));
    };
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
    else {
        return Err(error_frame(
            id,
            INVALID_REQUEST,
            "invalid request: method must be a non-empty string",
        ));
    };
    let params = match object.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => {
            return Err(error_frame(
                id,
                INVALID_PARAMS,
                "invalid params: expected an object",
            ));
        }
    };
    Ok(RpcRequest {
        id,
        method: method.to_owned(),
        params,
        notification: !object.contains_key("id"),
    })
}

/// Upstream `contracts.registry.unknown_method_message`.
pub fn unknown_method_message(method: &str) -> String {
    format!("unknown method: {method} — not available on this Hermes backend")
}

/// Upstream `validate_params`: reject unknown keys with client-bug code `4000`.
/// Required fields and value types stay with handlers, which own upstream's
/// documented domain codes.
pub fn validate_unknown_params(
    method: &str,
    params: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), RpcError> {
    if let Some(key) = params.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::new(
            UNKNOWN_PARAMS_KEY,
            format!(
                "invalid params for {method}: {key}: Extra inputs are not permitted — the client and the Hermes backend are out of sync (different versions); run `hermes update` and restart both"
            ),
        ));
    }
    Ok(())
}

/// Build an upstream `event` notification frame.
pub fn event_frame(event_type: &str, session_id: Option<&str>, payload: Option<Value>) -> Value {
    let mut params = Map::new();
    params.insert("type".to_owned(), json!(event_type));
    if let Some(session_id) = session_id {
        params.insert("session_id".to_owned(), json!(session_id));
    }
    if let Some(payload) = payload {
        params.insert("payload".to_owned(), payload);
    }
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": Value::Object(params),
    })
}

pub fn is_event_frame(frame: &Value) -> bool {
    frame.get("method").and_then(Value::as_str) == Some("event")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_object_and_bad_method() {
        let resp = normalize_request(&json!([])).unwrap_err();
        assert_eq!(resp["error"]["code"], -32600);
        assert_eq!(
            resp["error"]["message"],
            "invalid request: expected an object"
        );

        let resp = normalize_request(&json!({"id": 7, "method": ""})).unwrap_err();
        assert_eq!(resp["error"]["code"], -32600);
        assert_eq!(resp["id"], 7);
        assert_eq!(
            resp["error"]["message"],
            "invalid request: method must be a non-empty string"
        );
    }

    #[test]
    fn rejects_non_object_params() {
        let resp =
            normalize_request(&json!({"id": "a", "method": "ping", "params": []})).unwrap_err();
        assert_eq!(resp["error"]["code"], -32602);
        assert_eq!(
            resp["error"]["message"],
            "invalid params: expected an object"
        );
    }

    #[test]
    fn distinguishes_notifications_from_null_id_requests() {
        let notification = normalize_request(&json!({"jsonrpc": "2.0", "method": "ping"})).unwrap();
        assert!(notification.notification);
        assert_eq!(notification.id, Value::Null);

        let request =
            normalize_request(&json!({"jsonrpc": "2.0", "id": null, "method": "ping"})).unwrap();
        assert!(!request.notification);
        assert_eq!(request.id, Value::Null);
    }

    #[test]
    fn unknown_method_text_matches_upstream() {
        assert_eq!(
            unknown_method_message("bogus"),
            "unknown method: bogus — not available on this Hermes backend"
        );
    }

    #[test]
    fn unknown_param_reports_method_key_and_code_4000() {
        let params = Map::from_iter([("extra".to_owned(), json!(true))]);
        let error =
            validate_unknown_params("session.status", &params, &["session_id"]).unwrap_err();
        assert_eq!(error.code, 4000);
        assert!(error.message.starts_with(
            "invalid params for session.status: extra: Extra inputs are not permitted — "
        ));
    }

    #[test]
    fn event_frame_omits_absent_payload_and_session() {
        let frame = event_frame("gateway.ready", None, Some(json!({"skin": {}})));
        assert_eq!(frame["method"], "event");
        assert_eq!(frame["params"]["type"], "gateway.ready");
        assert!(frame["params"].get("session_id").is_none());
        assert_eq!(frame["params"]["payload"]["skin"], json!({}));

        let frame = event_frame("message.start", Some("s1"), None);
        assert!(frame["params"].get("payload").is_none());
        assert_eq!(frame["params"]["session_id"], "s1");
    }
}
