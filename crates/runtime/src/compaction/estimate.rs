//! Request-size token estimates (`agent/model_metadata.py:estimate_request_tokens_rough`).
//!
//! Transcript-only estimates understate real request pressure: the system prompt and tool
//! schemas are an incompressible floor (50+ tools add 20-30K tokens on their own). Tool schema
//! pricing mirrors `_estimate_tools_tokens_rough`: names, descriptions and compact JSON
//! parameters summed as characters, then divided by four with ceiling.

use hermes_contracts::Message;
use serde_json::{Value, json};

/// `_estimate_tools_tokens_rough`: sum name, description and compact parameters JSON of each
/// tool schema, then divide by four rounding up.
pub fn estimate_tools_tokens(tools: &[Value]) -> u64 {
    let mut total_chars = 0u64;
    for tool in tools {
        let function = tool.get("function").filter(|value| value.is_object());
        let source = function.unwrap_or(tool);
        if let Some(name) = source.get("name").and_then(Value::as_str) {
            total_chars += name.chars().count() as u64;
        }
        if let Some(description) = source.get("description").and_then(Value::as_str) {
            total_chars += description.chars().count() as u64;
        }
        let parameters = source
            .get("parameters")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let serialized = serde_json::to_string(&parameters).unwrap_or_default();
        total_chars += serialized.chars().count() as u64;
    }
    total_chars.div_ceil(4)
}

/// `estimate_request_tokens_rough`: system prompt + messages + tool schemas.
pub fn estimate_request_tokens(
    messages: &[Message],
    system_prompt: &str,
    tools: &[Value],
) -> u64 {
    let mut total = if system_prompt.is_empty() {
        0
    } else {
        super::estimate_tokens_rough(system_prompt)
    };
    if !messages.is_empty() {
        total += super::estimate_messages_tokens(messages);
    }
    if !tools.is_empty() {
        total += estimate_tools_tokens(tools);
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_schema_cost_sums_name_description_and_compact_parameters() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "terminal",
                "description": "run a command",
                "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
            }
        })];
        // "terminal" (8) + "run a command" (13) + compact params JSON (65) = 86 chars -> 22 tokens.
        let params = serde_json::to_string(&json!({
            "type": "object",
            "properties": {"command": {"type": "string"}}
        }))
        .unwrap()
        .chars()
        .count() as u64;
        let expected = (8 + 13 + params).div_ceil(4);
        assert_eq!(estimate_tools_tokens(&tools), expected);
        assert_eq!(estimate_tools_tokens(&[]), 0);
        // A missing parameters object still counts the compact "{}" placeholder.
        let bare = vec![json!({"type": "function", "function": {"name": "x", "description": ""}})];
        assert_eq!(estimate_tools_tokens(&bare), 3u64.div_ceil(4));
        // Flat Responses-style tools read name/description/parameters off the root.
        let flat = vec![json!({"type": "function", "name": "y", "description": "d", "parameters": {}})];
        assert_eq!(estimate_tools_tokens(&flat), 4u64.div_ceil(4));
    }

    #[test]
    fn request_estimate_adds_system_prompt_and_tools_to_messages() {
        let messages = vec![Message::User {
            content: "hello world".into(),
        }];
        let tools = vec![json!({
            "type": "function",
            "function": {"name": "lookup", "description": "find", "parameters": {"type": "object"}}
        })];
        let base = super::super::estimate_messages_tokens(&messages);
        assert_eq!(estimate_request_tokens(&messages, "", &[]), base);
        let with_prompt = estimate_request_tokens(&messages, "abcd", &[]);
        assert_eq!(with_prompt, base + 1);
        assert!(estimate_request_tokens(&messages, "abcd", &tools) > with_prompt);
        // Empty transcript still prices the prompt and tool schemas.
        assert_eq!(estimate_request_tokens(&[], "", &[]), 0);
        assert_eq!(estimate_request_tokens(&[], "abcdefgh", &[]), 2);
    }
}
