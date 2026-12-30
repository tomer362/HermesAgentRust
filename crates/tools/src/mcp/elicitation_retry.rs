//! Automatic handling of MCP `-32042 URLElicitationRequiredError` responses.
//!
//! Modern MCP servers can reject a request (typically `tools/call`) with code `-32042` and a
//! bounded `data.elicitations` list of URL-mode elicitation requests. The client asks the
//! injected [`ElicitationHandler`] to present each URL (consent stays with the handler), waits
//! for the matching `notifications/elicitation/complete` when the handler tracks completion, and
//! retries the original request a bounded number of times. Malformed payloads, missing handlers,
//! declined consent, cancellation and completion timeouts all fail closed without retrying.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::client::McpError;
use super::content::sanitize_error;
use super::interactive::{ElicitationAction, ElicitationHandler, ElicitationRequest};
use super::url_elicitation::{UrlCompletionOutcome, validate_elicitation_url};

/// JSON-RPC error code for `URLElicitationRequiredError` (MCP 2025-11-25).
pub const URL_ELICITATION_REQUIRED: i64 = -32042;
/// Maximum automatic retries of one request after completing required URL elicitations.
pub const MAX_URL_ELICITATION_RETRIES: usize = 3;
/// Maximum URL elicitations accepted in one `-32042` error payload.
pub const MAX_REQUIRED_URL_ELICITATIONS: usize = 8;
/// Timeout for one handler elicitation step during automatic retry.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(300);
/// Default bound for waiting on `notifications/elicitation/complete`.
pub const URL_ELICITATION_COMPLETION_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ID_CHARS: usize = 256;
const MAX_MESSAGE_CHARS: usize = 2_000;

/// Result of inspecting an MCP error for `-32042` required URL elicitations.
#[derive(Clone, Debug, PartialEq)]
pub enum UrlElicitationRequirement {
    NotRequired,
    Valid(Vec<ElicitationRequest>),
    Invalid(String),
}

/// True when `error` is the JSON-RPC `-32042 URLElicitationRequiredError` code.
pub fn is_url_elicitation_required(error: &McpError) -> bool {
    matches!(
        error,
        McpError::Rpc { code, .. } if *code == URL_ELICITATION_REQUIRED
    )
}

/// Parse and validate the required URL elicitations carried by a `-32042` error.
pub fn parse_url_elicitation_required(error: &McpError) -> UrlElicitationRequirement {
    let McpError::Rpc { code, data, .. } = error else {
        return UrlElicitationRequirement::NotRequired;
    };
    if *code != URL_ELICITATION_REQUIRED {
        return UrlElicitationRequirement::NotRequired;
    }
    let Some(data) = data else {
        return UrlElicitationRequirement::Invalid("error data is missing".to_owned());
    };
    let items = data
        .get("elicitations")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(items) = items else {
        return UrlElicitationRequirement::Invalid(
            "error data must include an elicitations array".to_owned(),
        );
    };
    if items.is_empty() {
        return UrlElicitationRequirement::Invalid("elicitations array is empty".to_owned());
    }
    if items.len() > MAX_REQUIRED_URL_ELICITATIONS {
        return UrlElicitationRequirement::Invalid(format!(
            "elicitations array exceeds {MAX_REQUIRED_URL_ELICITATIONS} entries"
        ));
    }
    let mut seen = HashSet::new();
    let mut requests = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return UrlElicitationRequirement::Invalid(format!(
                "elicitation #{index} must be an object"
            ));
        };
        if let Some(mode) = object.get("mode").and_then(Value::as_str)
            && mode != "url"
        {
            return UrlElicitationRequirement::Invalid(format!(
                "elicitation #{index} mode must be 'url'"
            ));
        }
        if object.get("mode").is_some() && !object.get("mode").is_some_and(Value::is_string) {
            return UrlElicitationRequirement::Invalid(format!(
                "elicitation #{index} mode must be a string"
            ));
        }
        let id = object
            .get("elicitationId")
            .or_else(|| object.get("elicitation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || id.chars().count() > MAX_ID_CHARS || id.chars().any(char::is_control) {
            return UrlElicitationRequirement::Invalid(format!(
                "elicitation #{index} has an invalid elicitationId"
            ));
        }
        if !seen.insert(id.to_owned()) {
            return UrlElicitationRequirement::Invalid(format!(
                "elicitation #{index} repeats elicitationId '{id}'"
            ));
        }
        let raw_url = object.get("url").and_then(Value::as_str).unwrap_or("");
        let url = match validate_elicitation_url(raw_url) {
            Ok(url) => url,
            Err(_) => {
                return UrlElicitationRequirement::Invalid(format!(
                    "elicitation #{index} has an invalid url"
                ));
            }
        };
        let raw_message = object
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP server requested browser authorization");
        let message: String = sanitize_error(raw_message)
            .chars()
            .take(MAX_MESSAGE_CHARS)
            .collect();
        requests.push(ElicitationRequest {
            mode: "url".to_owned(),
            message,
            requested_schema: json!({}),
            url: Some(url),
            elicitation_id: Some(id.to_owned()),
        });
    }
    UrlElicitationRequirement::Valid(requests)
}

fn sanitize_elicitation_error(error: McpError) -> McpError {
    match error {
        McpError::Config(message) => McpError::Config(sanitize_error(&message)),
        McpError::Transport(message) => McpError::Transport(sanitize_error(&message)),
        McpError::Protocol(message) => McpError::Protocol(sanitize_error(&message)),
        McpError::Rpc { code, message, .. } => McpError::Rpc {
            code,
            message: sanitize_error(&message),
            data: None,
        },
        McpError::Closed(message) => McpError::Closed(sanitize_error(&message)),
        McpError::Cancelled(message) => McpError::Cancelled(sanitize_error(&message)),
        other @ McpError::Timeout { .. } => other,
    }
}

/// Sanitized `-32042` error preserving the code while dropping the raw data payload.
pub fn sanitized_url_elicitation_error(error: &McpError, note: Option<&str>) -> McpError {
    match error {
        McpError::Rpc { code, message, .. } => {
            let base = sanitize_error(message);
            let message = match note {
                Some(note) if !base.is_empty() => format!("{base} ({note})"),
                Some(note) => note.to_owned(),
                None if base.is_empty() => "MCP server requires URL elicitation".to_owned(),
                None => base,
            };
            McpError::Rpc {
                code: *code,
                message,
                data: None,
            }
        }
        other => McpError::Protocol(sanitize_error(&other.to_string())),
    }
}

/// Present every required URL elicitation through *handler*, waiting for completion when the
/// handler tracks it. Returns `Ok(())` only when all were accepted and completed; otherwise a
/// sanitized error that the caller returns instead of retrying.
pub async fn fulfill_required_url_elicitations(
    handler: Option<&Arc<dyn ElicitationHandler>>,
    error: &McpError,
    completion_timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<(), McpError> {
    let requests = match parse_url_elicitation_required(error) {
        UrlElicitationRequirement::NotRequired => return Err(error.clone()),
        UrlElicitationRequirement::Invalid(reason) => {
            return Err(McpError::Protocol(format!(
                "URLElicitationRequiredError data was invalid: {reason}"
            )));
        }
        UrlElicitationRequirement::Valid(requests) => requests,
    };
    let Some(handler) = handler else {
        return Err(sanitized_url_elicitation_error(
            error,
            Some("no elicitation handler is configured"),
        ));
    };
    let supports_url = handler
        .elicitation_capability()
        .get("url")
        .is_some_and(Value::is_object);
    if !supports_url {
        return Err(sanitized_url_elicitation_error(
            error,
            Some("URL elicitation is not supported by this client"),
        ));
    }
    for request in requests {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(McpError::Cancelled(
                "URL elicitation retry cancelled".to_owned(),
            ));
        }
        let outcome = match cancel {
            Some(cancel) => tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(McpError::Cancelled(
                        "URL elicitation retry cancelled".to_owned(),
                    ));
                }
                outcome = tokio::time::timeout(HANDLER_TIMEOUT, handler.elicit(request.clone())) => outcome,
            },
            None => tokio::time::timeout(HANDLER_TIMEOUT, handler.elicit(request.clone())).await,
        };
        let response = match outcome {
            Ok(Ok(response)) => response,
            Ok(Err(handler_error)) => return Err(sanitize_elicitation_error(handler_error)),
            Err(_) => {
                return Err(McpError::Timeout {
                    method: "elicitation/create".to_owned(),
                    timeout: HANDLER_TIMEOUT,
                });
            }
        };
        if response.action != ElicitationAction::Accept {
            return Err(sanitized_url_elicitation_error(
                error,
                Some("URL elicitation was not accepted"),
            ));
        }
        if let Some(id) = request.elicitation_id.as_deref() {
            let completion = match cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        return Err(McpError::Cancelled(
                            "URL elicitation retry cancelled".to_owned(),
                        ));
                    }
                    completion = handler.wait_for_url_completion(id, completion_timeout) => completion,
                },
                None => {
                    handler
                        .wait_for_url_completion(id, completion_timeout)
                        .await
                }
            };
            if completion == UrlCompletionOutcome::TimedOut {
                return Err(McpError::Timeout {
                    method: "notifications/elicitation/complete".to_owned(),
                    timeout: completion_timeout,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn required(data: Value) -> McpError {
        McpError::Rpc {
            code: URL_ELICITATION_REQUIRED,
            message: "URL elicitation required".to_owned(),
            data: Some(data),
        }
    }

    #[test]
    fn parses_valid_required_url_elicitations() {
        let error = required(json!({
            "elicitations": [{
                "mode": "url",
                "elicitationId": "e-1",
                "url": "https://example.test/connect?x=1",
                "message": "Authorize token=secret"
            }]
        }));
        let UrlElicitationRequirement::Valid(requests) = parse_url_elicitation_required(&error)
        else {
            panic!("expected valid required elicitations");
        };
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].mode, "url");
        assert_eq!(requests[0].elicitation_id.as_deref(), Some("e-1"));
        assert_eq!(
            requests[0].url.as_deref(),
            Some("https://example.test/connect?x=1")
        );
        assert!(!requests[0].message.contains("secret"));
    }

    #[test]
    fn rejects_malformed_required_url_elicitations() {
        for data in [
            json!({}),
            json!({"elicitations": []}),
            json!({"elicitations": "nope"}),
            json!({"elicitations": [{"mode": "form", "elicitationId": "e", "url": "https://example.test"}]}),
            json!({"elicitations": [{"mode": "url", "elicitationId": "", "url": "https://example.test"}]}),
            json!({"elicitations": [{"mode": "url", "elicitationId": "e", "url": "javascript:alert(1)"}]}),
            json!({"elicitations": [
                {"mode": "url", "elicitationId": "e", "url": "https://example.test/a"},
                {"mode": "url", "elicitationId": "e", "url": "https://example.test/b"}
            ]}),
            json!({"elicitations": [
                {"mode": "url", "elicitationId": "a", "url": "https://example.test/a"},
                {"mode": "url", "elicitationId": "b", "url": "https://example.test/b"},
                {"mode": "url", "elicitationId": "c", "url": "https://example.test/c"},
                {"mode": "url", "elicitationId": "d", "url": "https://example.test/d"},
                {"mode": "url", "elicitationId": "e", "url": "https://example.test/e"},
                {"mode": "url", "elicitationId": "f", "url": "https://example.test/f"},
                {"mode": "url", "elicitationId": "g", "url": "https://example.test/g"},
                {"mode": "url", "elicitationId": "h", "url": "https://example.test/h"},
                {"mode": "url", "elicitationId": "i", "url": "https://example.test/i"}
            ]}),
        ] {
            assert!(
                matches!(
                    parse_url_elicitation_required(&required(data.clone())),
                    UrlElicitationRequirement::Invalid(_)
                ),
                "{data} was accepted"
            );
        }
        assert_eq!(
            parse_url_elicitation_required(&McpError::Rpc {
                code: -32602,
                message: "bad".to_owned(),
                data: Some(json!({"elicitations": []}))
            }),
            UrlElicitationRequirement::NotRequired
        );
    }
}
