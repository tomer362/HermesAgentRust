//! Native turn-loop hook payloads and directive parsers.
//!
//! Mirrors the bounded observer surfaces of upstream `agent/turn_api_request.py`,
//! `agent/turn_response_intake.py`, `agent/api_request_hooks.py`,
//! `approval/context.py` and `agent/compaction_events.py` for the native Rust turn loop.
//! Payloads are JSON-safe, bounded in size and never carry raw provider credentials.

use std::time::{SystemTime, UNIX_EPOCH};

use hermes_contracts::{Message, ModelReply, TokenUsage, ToolCall};
use serde_json::{Value, json};

use crate::pricing::BillingRoute;

/// Default bound on consecutive `pre_verify` continue directives per turn
/// (`agent.max_verify_nudges`, upstream default 3).
pub const DEFAULT_MAX_VERIFY_NUDGES: usize = 3;
/// Longest provider error text included in an `api_request_error` payload.
pub const ERROR_MESSAGE_LIMIT: usize = 2000;
/// Longest individual string in an API request hook payload's message content.
const MAX_HOOK_STRING_CHARS: usize = 8000;

/// Wall-clock seconds since the Unix epoch, matching upstream hook `started_at`/`ended_at`.
pub fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Truncate `text` to at most `limit` chars with an explicit suffix.
pub fn bounded_text(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(limit).collect();
    format!(
        "{prefix}...[truncated {} chars]",
        count.saturating_sub(limit)
    )
}

/// Upstream `get_pre_verify_continue_message` directive parser: the first non-empty
/// `{"action": "continue" | "block", "message" | "reason": ...}` (or Claude-Code Stop
/// `decision`/`reason`) keeps the turn going; anything else lets it finish.
pub fn pre_verify_continue_message(results: &[Value]) -> Option<String> {
    for result in results {
        let Some(object) = result.as_object() else {
            continue;
        };
        let action = object
            .get("action")
            .or_else(|| object.get("decision"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !matches!(action.as_str(), "continue" | "block") {
            continue;
        }
        let message = object
            .get("message")
            .or_else(|| object.get("reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty());
        if let Some(message) = message {
            return Some(message.to_owned());
        }
    }
    None
}

/// Base fields shared by `pre_api_request` / `post_api_request` / `api_request_error`.
#[derive(Clone, Debug)]
pub struct ApiAttemptContext {
    pub session_id: String,
    pub platform: String,
    pub model: String,
    pub provider: String,
    pub base_url: String,
    pub api_call_count: u32,
    pub retry_count: u32,
    pub started_at: f64,
    pub message_count: usize,
}

impl ApiAttemptContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: &str,
        platform: &str,
        route: Option<&BillingRoute>,
        api_call_count: u32,
        retry_count: u32,
        started_at: f64,
        message_count: usize,
    ) -> Self {
        let (model, provider, base_url) = match route {
            Some(route) => (
                route.model.clone(),
                if route.provider.is_empty() {
                    route.base_url.clone()
                } else {
                    route.provider.clone()
                },
                route.base_url.clone(),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        Self {
            session_id: session_id.to_owned(),
            platform: platform.to_owned(),
            model,
            provider,
            base_url,
            api_call_count,
            retry_count,
            started_at,
            message_count,
        }
    }

    fn base_fields(&self) -> Value {
        json!({
            "task_id": "",
            "turn_id": "",
            "api_request_id": format!("{}-{}", self.api_call_count, self.retry_count),
            "session_id": self.session_id,
            "platform": self.platform,
            "model": self.model,
            "provider": self.provider,
            "base_url": self.base_url,
            "api_mode": "",
            "api_call_count": self.api_call_count,
            "retry_count": self.retry_count,
        })
    }
}

fn message_char_count(message: &Message) -> usize {
    match message {
        Message::User { content } | Message::Assistant { content, .. } => content.chars().count(),
        Message::AssistantToolCalls { content, .. } => {
            content.as_deref().map_or(0, |text| text.chars().count())
        }
        Message::Tool { content, .. } => content.chars().count(),
    }
}

fn messages_value(messages: &[Message]) -> Value {
    serde_json::to_value(messages).unwrap_or_else(|_| json!([]))
}

/// Build the `pre_api_request` observer payload.
pub fn build_pre_api_request_payload(
    context: &ApiAttemptContext,
    request_messages: &[Message],
    max_tokens: Option<u64>,
) -> Value {
    let mut payload = context.base_fields();
    let total_chars: usize = request_messages.iter().map(message_char_count).sum();
    let messages = messages_value(request_messages);
    payload["request_messages"] = messages.clone();
    payload["conversation_history"] = messages.clone();
    payload["message_count"] = json!(context.message_count);
    payload["approx_input_tokens"] = json!(total_chars / 4);
    payload["request_char_count"] = json!(total_chars);
    payload["max_tokens"] = match max_tokens {
        Some(tokens) => json!(tokens),
        None => Value::Null,
    };
    payload["started_at"] = json!(context.started_at);
    payload["request"] = json!({
        "method": "POST",
        "body": { "messages": messages },
    });
    payload
}

pub(crate) fn reply_content_and_calls(
    reply: &ModelReply,
    streamed_text: &str,
) -> (String, Vec<Value>, &'static str) {
    match reply {
        ModelReply::Text { chunks, .. } => {
            let chunk_text = chunks.concat();
            let visible = if streamed_text.is_empty() {
                chunk_text
            } else if chunk_text.is_empty() {
                streamed_text.to_owned()
            } else {
                format!("{streamed_text}{chunk_text}")
            };
            (
                bounded_text(&visible, MAX_HOOK_STRING_CHARS),
                Vec::new(),
                "stop",
            )
        }
        ModelReply::ToolCalls { calls, content, .. } => {
            let text = if !streamed_text.trim().is_empty() {
                streamed_text.to_owned()
            } else {
                content.clone().unwrap_or_default()
            };
            let calls = serde_json::to_value(calls).unwrap_or_else(|_| json!([]));
            (
                bounded_text(&text, MAX_HOOK_STRING_CHARS),
                calls.as_array().cloned().unwrap_or_default(),
                "tool_calls",
            )
        }
        ModelReply::Truncated { text, .. } => {
            let visible = if !streamed_text.trim().is_empty() {
                format!("{streamed_text}{text}")
            } else {
                text.clone()
            };
            (
                bounded_text(&visible, MAX_HOOK_STRING_CHARS),
                Vec::new(),
                "length",
            )
        }
    }
}

fn usage_value(usage: Option<TokenUsage>) -> Value {
    let Some(usage) = usage else {
        return Value::Null;
    };
    let mut value = serde_json::to_value(usage).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        let prompt = usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens);
        object.insert("prompt_tokens".to_owned(), json!(prompt));
        object.insert("completion_tokens".to_owned(), json!(usage.output_tokens));
        object.insert(
            "total_tokens".to_owned(),
            json!(prompt.saturating_add(usage.output_tokens)),
        );
    }
    value
}

/// Build the `post_api_request` observer payload for one successful provider attempt.
pub fn build_post_api_request_payload(
    context: &ApiAttemptContext,
    reply: &ModelReply,
    streamed_text: &str,
    usage: Option<TokenUsage>,
    ended_at: f64,
) -> Value {
    let (content, tool_calls, finish_reason) = reply_content_and_calls(reply, streamed_text);
    let usage = usage_value(usage);
    let assistant_message = json!({
        "role": "assistant",
        "content": content,
        "tool_calls": tool_calls,
    });
    let response = json!({
        "model": context.model,
        "finish_reason": finish_reason,
        "assistant_message": assistant_message,
        "usage": usage,
    });
    let mut payload = context.base_fields();
    payload["started_at"] = json!(context.started_at);
    payload["ended_at"] = json!(ended_at);
    payload["api_duration"] = json!((ended_at - context.started_at).max(0.0));
    payload["first_chunk_at"] = Value::Null;
    payload["finish_reason"] = json!(finish_reason);
    payload["message_count"] = json!(context.message_count);
    payload["response_model"] = json!(context.model);
    payload["response"] = response;
    payload["usage"] = usage;
    payload["assistant_message"] = assistant_message;
    payload["assistant_content_chars"] = json!(content.chars().count());
    payload["assistant_tool_call_count"] = json!(tool_calls.len());
    payload
}

/// Build the `api_request_error` observer payload for one failed provider attempt.
pub fn build_api_request_error_payload(
    context: &ApiAttemptContext,
    error_message: &str,
    ended_at: f64,
) -> Value {
    let message = bounded_text(error_message, ERROR_MESSAGE_LIMIT);
    let mut payload = context.base_fields();
    payload["started_at"] = json!(context.started_at);
    payload["ended_at"] = json!(ended_at);
    payload["api_duration"] = json!((ended_at - context.started_at).max(0.0));
    payload["status_code"] = Value::Null;
    payload["retryable"] = Value::Null;
    payload["reason"] = Value::Null;
    payload["error"] = json!({
        "type": "adapter_error",
        "message": message,
    });
    payload
}

/// Description of the approval request a tool call raises, for the approval observer hooks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalHookDetails {
    pub tool: String,
    pub description: String,
    pub pattern_key: String,
}

/// Build the base `pre_approval_request` payload (also used as the base for
/// `post_approval_response` with `choice`/`decided_by` appended).
pub fn build_approval_request_payload(
    session_id: &str,
    call: &ToolCall,
    details: Option<&ApprovalHookDetails>,
    surface: &str,
) -> Value {
    let pattern_key = details
        .map(|details| details.pattern_key.clone())
        .unwrap_or_else(|| format!("tool:{}", call.name));
    let description = details
        .map(|details| details.description.clone())
        .unwrap_or_else(|| format!("Run tool {}", call.name));
    let command = call
        .arguments
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| details.map(|details| details.tool.as_str()))
        .unwrap_or(call.name.as_str());
    json!({
        "command": bounded_text(command, MAX_HOOK_STRING_CHARS),
        "description": bounded_text(&description, MAX_HOOK_STRING_CHARS),
        "pattern_key": pattern_key,
        "pattern_keys": [pattern_key],
        "session_id": session_id,
        "session_key": session_id,
        "turn_id": "",
        "tool_call_id": call.id,
        "tool_name": call.name,
        "surface": surface,
    })
}

/// Append the approval outcome (`choice` / `decided_by`) to a base approval payload.
pub fn build_approval_response_payload(base: &Value, choice: &str, decided_by: &str) -> Value {
    let mut payload = base.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("choice".to_owned(), json!(choice));
        object.insert("decided_by".to_owned(), json!(decided_by));
    }
    payload
}

/// Observer-facing choice label for an [`crate::ApprovalDecision`].
pub fn approval_decision_choice(decision: &crate::ApprovalDecision) -> &'static str {
    match decision {
        crate::ApprovalDecision::Approved => "approved",
        crate::ApprovalDecision::Denied => "denied",
        crate::ApprovalDecision::EditDenied => "edit_denied",
        crate::ApprovalDecision::Unavailable => "unavailable",
        crate::ApprovalDecision::TimedOut => "timeout",
        crate::ApprovalDecision::StorageUnavailable => "storage_unavailable",
    }
}

/// Shared identity fields for streaming observer payloads (`on_stream_start`,
/// `on_stream_delta`, `on_stream_end`, `on_interim_message`). Mirrors upstream
/// `agent/stream_delivery.py::_stream_hook_base_payload`.
#[derive(Clone, Debug)]
pub struct StreamHookBase {
    pub turn_id: String,
    pub iteration: u32,
    pub session_id: String,
    pub model: String,
    pub provider: String,
    pub surface: String,
}

impl StreamHookBase {
    pub fn new(
        session_id: &str,
        platform: &str,
        route: Option<&BillingRoute>,
        iteration: u32,
    ) -> Self {
        let (model, provider) = match route {
            Some(route) => (
                route.model.clone(),
                if route.provider.is_empty() {
                    route.base_url.clone()
                } else {
                    route.provider.clone()
                },
            ),
            None => (String::new(), String::new()),
        };
        Self {
            turn_id: String::new(),
            iteration,
            session_id: session_id.to_owned(),
            model,
            provider,
            surface: platform.to_owned(),
        }
    }

    fn fields(&self) -> Value {
        json!({
            "turn_id": self.turn_id,
            "iteration": self.iteration,
            "session_id": self.session_id,
            "model": self.model,
            "provider": self.provider,
            "surface": self.surface,
        })
    }
}

/// Build the `on_stream_start` observer payload.
pub fn build_stream_start_payload(base: &StreamHookBase) -> Value {
    base.fields()
}

/// Build one `on_stream_delta` observer payload (`kind` is `text` or `reasoning`).
pub fn build_stream_delta_payload(base: &StreamHookBase, delta: &str, kind: &str) -> Value {
    let mut payload = base.fields();
    payload["delta"] = json!(bounded_text(delta, MAX_HOOK_STRING_CHARS));
    payload["kind"] = json!(kind);
    payload
}

/// Build the `on_stream_end` observer payload.
pub fn build_stream_end_payload(
    base: &StreamHookBase,
    final_text: &str,
    finished: bool,
    error: Option<&str>,
) -> Value {
    let mut payload = base.fields();
    payload["final_text"] = json!(bounded_text(final_text, MAX_HOOK_STRING_CHARS));
    payload["finished"] = json!(finished);
    payload["error"] = match error {
        Some(error) => json!(bounded_text(error, ERROR_MESSAGE_LIMIT)),
        None => Value::Null,
    };
    payload
}

/// Build the `on_interim_message` observer payload.
pub fn build_interim_message_payload(
    base: &StreamHookBase,
    text: &str,
    already_streamed: bool,
) -> Value {
    let mut payload = base.fields();
    payload["text"] = json!(bounded_text(text, MAX_HOOK_STRING_CHARS));
    payload["already_streamed"] = json!(already_streamed);
    payload
}

/// Build the `transform_api_error_classification` payload.
#[allow(clippy::too_many_arguments)]
pub fn build_error_classification_payload(
    provider: &str,
    model: &str,
    status_code: Option<u16>,
    error_type: &str,
    error_code: &str,
    error_message: &str,
    error_body: Option<&Value>,
    approx_tokens: u64,
    context_length: u64,
    num_messages: usize,
) -> Value {
    json!({
        "provider": provider,
        "model": model,
        "status_code": status_code,
        "error_type": error_type,
        "error_code": error_code,
        "error_message": bounded_text(error_message, MAX_HOOK_STRING_CHARS),
        "error_body": error_body
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
        "error": Value::Null,
        "approx_tokens": approx_tokens,
        "context_length": context_length,
        "num_messages": num_messages,
    })
}

/// Valid `FailoverReason` names accepted from a `transform_api_error_classification` result.
pub const FAILOVER_REASONS: &[&str] = &[
    "auth",
    "auth_permanent",
    "billing",
    "rate_limit",
    "upstream_rate_limit",
    "upstream_blocked",
    "region_blocked",
    "overloaded",
    "server_error",
    "timeout",
    "ssl_cert_verification",
    "context_overflow",
    "payload_too_large",
    "image_too_large",
    "image_corrupt",
    "model_not_found",
    "provider_policy_blocked",
    "data_policy_denied",
    "content_policy_blocked",
    "guardrail_blocked",
    "model_entitlement",
    "incomplete_response",
    "format_error",
    "role_alternation",
    "invalid_encrypted_content",
    "multimodal_tool_content_unsupported",
    "reasoning_mandatory",
    "reasoning_configuration",
    "thinking_signature",
    "long_context_tier",
    "oauth_long_context_beta_forbidden",
    "llama_cpp_grammar_pattern",
    "unknown",
];

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

/// Upstream `get_plugin_error_classification` result selection: run-all-then-pick-first over
/// `transform_api_error_classification` callback results. A result must be an object carrying
/// a valid `FailoverReason` name; the first valid one wins and its boolean hint overrides,
/// bounded `message` and `error_context` object are copied. Returns `None` when no callback
/// produced a valid classification.
pub fn error_classification_override(results: &[Value]) -> Option<Value> {
    let (result, reason) = results.iter().find_map(|result| {
        let object = result.as_object()?;
        let reason = object
            .get("reason")
            .and_then(Value::as_str)
            .map(|reason| reason.trim().to_ascii_lowercase())?;
        FAILOVER_REASONS
            .contains(&reason.as_str())
            .then_some((object, reason))
    })?;
    let mut winner = serde_json::Map::new();
    winner.insert("reason".to_owned(), json!(reason));
    for key in [
        "retryable",
        "should_compress",
        "should_rotate_credential",
        "should_fallback",
    ] {
        if let Some(value) = result.get(key) {
            winner.insert(key.to_owned(), json!(truthy(value)));
        }
    }
    if let Some(message) = result
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        winner.insert(
            "message".to_owned(),
            json!(message.chars().take(500).collect::<String>()),
        );
    }
    if let Some(context) = result.get("error_context").and_then(Value::as_object) {
        winner.insert("error_context".to_owned(), Value::Object(context.clone()));
    }
    Some(Value::Object(winner))
}

/// Upstream `post_compaction` observer payload (`agent/compaction_events.py`).
#[allow(clippy::too_many_arguments)]
pub fn build_post_compaction_payload(
    session_id: &str,
    old_session_id: &str,
    kind: &str,
    reason: &str,
    before_tokens: Option<u64>,
    after_tokens: Option<u64>,
    messages_removed: Option<usize>,
) -> Value {
    json!({
        "session_id": session_id,
        "old_session_id": old_session_id,
        "kind": kind,
        "reason": reason,
        "before_tokens": before_tokens,
        "after_tokens": after_tokens,
        "messages_removed": messages_removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_verify_parser_accepts_action_and_decision_shapes() {
        assert_eq!(pre_verify_continue_message(&[]), None);
        assert_eq!(
            pre_verify_continue_message(&[json!({"action": "continue", "message": " run tests "})]),
            Some("run tests".to_owned())
        );
        assert_eq!(
            pre_verify_continue_message(&[json!({"decision": "block", "reason": "verify first"})]),
            Some("verify first".to_owned())
        );
        assert_eq!(
            pre_verify_continue_message(&[json!({"action": "continue", "message": "  "})]),
            None
        );
        assert_eq!(
            pre_verify_continue_message(&[json!({"action": "stop", "message": "no"})]),
            None
        );
    }

    #[test]
    fn api_payloads_are_bounded_and_carry_route_fields() {
        let route = BillingRoute {
            provider: "demo".to_owned(),
            model: "demo-model".to_owned(),
            base_url: "https://example.invalid/v1".to_owned(),
        };
        let context = ApiAttemptContext::new("sess-1", "cli", Some(&route), 2, 1, 10.0, 1);
        let messages = vec![Message::User {
            content: "hello".to_owned(),
        }];
        let pre = build_pre_api_request_payload(&context, &messages, Some(128));
        assert_eq!(pre["model"], "demo-model");
        assert_eq!(pre["provider"], "demo");
        assert_eq!(pre["api_call_count"], 2);
        assert_eq!(pre["retry_count"], 1);
        assert_eq!(pre["request_messages"].as_array().unwrap().len(), 1);
        assert_eq!(pre["max_tokens"], 128);

        let reply = ModelReply::Text {
            chunks: vec!["done".to_owned()],
            reasoning: Vec::new(),
        };
        let post = build_post_api_request_payload(&context, &reply, "", None, 12.5);
        assert_eq!(post["finish_reason"], "stop");
        assert_eq!(post["assistant_content_chars"], 4);
        assert_eq!(post["response"]["assistant_message"]["content"], "done");
        assert!((post["api_duration"].as_f64().unwrap() - 2.5).abs() < 1e-9);

        let long_error = "x".repeat(ERROR_MESSAGE_LIMIT + 10);
        let error = build_api_request_error_payload(&context, &long_error, 11.0);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("truncated 10 chars"), "{message}");
        assert_eq!(error["error"]["type"], "adapter_error");
    }

    #[test]
    fn stream_payloads_carry_identity_and_are_bounded() {
        let route = BillingRoute {
            provider: "demo".to_owned(),
            model: "demo-model".to_owned(),
            base_url: "https://example.invalid/v1".to_owned(),
        };
        let base = StreamHookBase::new("sess-1", "cli", Some(&route), 3);
        let start = build_stream_start_payload(&base);
        assert_eq!(start["session_id"], "sess-1");
        assert_eq!(start["model"], "demo-model");
        assert_eq!(start["provider"], "demo");
        assert_eq!(start["surface"], "cli");
        assert_eq!(start["iteration"], 3);

        let delta =
            build_stream_delta_payload(&base, &"x".repeat(MAX_HOOK_STRING_CHARS + 5), "text");
        assert_eq!(delta["kind"], "text");
        assert!(
            delta["delta"]
                .as_str()
                .unwrap()
                .contains("truncated 5 chars")
        );

        let end = build_stream_end_payload(
            &base,
            "done",
            false,
            Some(&"y".repeat(ERROR_MESSAGE_LIMIT + 2)),
        );
        assert_eq!(end["finished"], false);
        assert_eq!(end["final_text"], "done");
        assert!(end["error"].as_str().unwrap().contains("truncated 2 chars"));

        let interim = build_interim_message_payload(&base, "thinking", true);
        assert_eq!(interim["text"], "thinking");
        assert_eq!(interim["already_streamed"], true);
    }

    #[test]
    fn error_classification_override_picks_first_valid_and_sanitizes() {
        let results = vec![
            json!({"reason": "not-a-reason", "message": "ignored"}),
            json!({
                "reason": " Rate_Limit ",
                "retryable": false,
                "should_fallback": true,
                "should_compress": 0,
                "message": "  slow down  ",
                "error_context": {"billing_unverified": false},
            }),
            json!({"reason": "billing", "message": "loses"}),
        ];
        let winner = error_classification_override(&results).unwrap();
        assert_eq!(winner["reason"], "rate_limit");
        assert_eq!(winner["retryable"], false);
        assert_eq!(winner["should_fallback"], true);
        assert_eq!(winner["should_compress"], false);
        assert_eq!(winner["message"], "slow down");
        assert_eq!(winner["error_context"]["billing_unverified"], false);
        assert!(error_classification_override(&[json!({"reason": "bogus"})]).is_none());
        let payload = build_error_classification_payload(
            "demo",
            "m",
            Some(429),
            "RateLimit",
            "rate_limit",
            "slow",
            Some(&json!({"error": {"code": "x"}})),
            10,
            100,
            3,
        );
        assert_eq!(payload["status_code"], 429);
        assert_eq!(payload["error_body"]["error"]["code"], "x");
    }

    #[test]
    fn approval_payloads_use_details_and_outcome() {
        let call = ToolCall {
            id: "call-9".to_owned(),
            name: "write_file".to_owned(),
            arguments: json!({"path": "a.py"}),
        };
        let details = ApprovalHookDetails {
            tool: "write_file".to_owned(),
            description: "Write workspace file a.py".to_owned(),
            pattern_key: "path:a.py".to_owned(),
        };
        let base = build_approval_request_payload("sess-2", &call, Some(&details), "cli");
        assert_eq!(base["description"], "Write workspace file a.py");
        assert_eq!(base["pattern_key"], "path:a.py");
        assert_eq!(base["surface"], "cli");
        let response = build_approval_response_payload(&base, "approved", "native");
        assert_eq!(response["choice"], "approved");
        assert_eq!(response["decided_by"], "native");
    }
}
