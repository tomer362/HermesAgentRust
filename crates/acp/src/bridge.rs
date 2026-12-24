//! OpenAI-shape bridge shared by ACP clients/providers (upstream `agent/acp_openai_bridge.py`).
//!
//! ACP has no OpenAI `tools`/`tool_calls` channel, so tool schemas travel into the prompt as text
//! and `<tool_call>{...}</tool_call>` blocks are parsed back out of the response text.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

pub const TOOL_CALL_CONTRACT: &str = "Available tools (OpenAI function schema). When using a tool, emit ONLY <tool_call>{...}</tool_call> with one JSON object containing id/type/function{name,arguments}. arguments must be a JSON string.";

pub const PROMPT_PREAMBLE: &[&str] = &[
    "You are being used as the active ACP agent backend for Hermes.",
    "Use ACP capabilities to complete tasks.",
    "IMPORTANT: If you take an action with a tool, you MUST output tool calls using <tool_call>{...}</tool_call> blocks with JSON exactly in OpenAI function-call shape.",
    "If no tool is needed, answer normally.",
];

static TOOL_CALL_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<tool_call>\s*(\{.*?\})\s*</tool_call>"#).expect("regex"));
static TOOL_CALL_JSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)\{\s*"id"\s*:\s*"[^"]+"\s*,\s*"type"\s*:\s*"function"\s*,\s*"function"\s*:\s*\{.*?\}\s*\}"#,
    )
    .expect("regex")
});

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAiToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl OpenAiToolCall {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": "function",
            "function": { "name": self.name, "arguments": self.arguments },
        })
    }

    pub fn arguments_value(&self) -> Value {
        serde_json::from_str(&self.arguments).unwrap_or(Value::Null)
    }
}

fn named_function(container: &Value) -> Option<(&Value, String)> {
    let function = container.get("function")?;
    if !function.is_object() {
        return None;
    }
    let name = function.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| (function, name.to_owned()))
}

/// Flatten OpenAI `tools` into `{name, description, parameters}` specs; malformed entries skipped.
pub fn tool_specs_from_openai_tools(
    tools: Option<&Value>,
    allowlist: Option<&HashSet<String>>,
) -> Vec<ToolSpec> {
    let Some(tools) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    for tool in tools {
        let Some((function, name)) = named_function(tool) else {
            continue;
        };
        if allowlist.is_some_and(|allowed| !allowed.contains(&name)) {
            continue;
        }
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({}));
        specs.push(ToolSpec {
            name,
            description,
            parameters,
        });
    }
    specs
}

/// Prompt sections carrying tool schemas + choice hint (empty when neither applies).
pub fn render_tool_bridge_sections(
    tools: Option<&Value>,
    tool_choice: Option<&Value>,
    allowlist: Option<&HashSet<String>>,
) -> Vec<String> {
    let specs = tool_specs_from_openai_tools(tools, allowlist);
    let mut sections = Vec::new();
    if !specs.is_empty() {
        let payload: Vec<Value> = specs.iter().map(ToolSpec::to_json).collect();
        sections.push(format!(
            "{TOOL_CALL_CONTRACT}\n{}",
            serde_json::to_string(&payload).unwrap_or_else(|_| "[]".to_owned())
        ));
    }
    if let Some(choice) = tool_choice.filter(|choice| !choice.is_null()) {
        sections.push(format!(
            "Tool choice hint: {}",
            serde_json::to_string(choice).unwrap_or_else(|_| "null".to_owned())
        ));
    }
    sections
}

fn parse_tool_call(raw_json: &str, ordinal: usize) -> Option<OpenAiToolCall> {
    let object: Value = serde_json::from_str(raw_json).ok()?;
    let (function, name) = named_function(&object)?;
    let arguments = match function.get("arguments") {
        Some(Value::String(arguments)) => arguments.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
        None => "{}".to_owned(),
    };
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("acp_call_{ordinal}"));
    Some(OpenAiToolCall {
        id,
        name,
        arguments,
    })
}

/// Pull `<tool_call>` blocks out of response text -> `(calls, cleaned_text)`.
pub fn extract_tool_calls_from_text(text: &str) -> (Vec<OpenAiToolCall>, String) {
    if text.trim().is_empty() {
        return (Vec::new(), String::new());
    }
    let mut calls = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (pattern, group) in [
        (&*TOOL_CALL_BLOCK_RE, 1usize),
        (&*TOOL_CALL_JSON_RE, 0usize),
    ] {
        for capture in pattern.captures_iter(text) {
            if let Some(matched) = capture.get(group)
                && let Some(call) = parse_tool_call(matched.as_str(), calls.len() + 1)
            {
                calls.push(call);
            }
            if let Some(whole) = capture.get(0) {
                spans.push((whole.start(), whole.end()));
            }
        }
        if !calls.is_empty() {
            break;
        }
    }
    if spans.is_empty() {
        return (calls, text.trim().to_owned());
    }
    spans.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        if merged.last().is_none_or(|(_, last_end)| start > *last_end) {
            merged.push((start, end));
        } else if let Some((_, last_end)) = merged.last_mut() {
            *last_end = (*last_end).max(end);
        }
    }
    let mut parts = Vec::new();
    let mut cursor = 0usize;
    for (start, end) in merged {
        if cursor < start {
            parts.push(&text[cursor..start]);
        }
        cursor = cursor.max(end);
    }
    if cursor < text.len() {
        parts.push(&text[cursor..]);
    }
    let cleaned = parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (calls, cleaned)
}

fn render_message_content(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Object(object)) => {
            if let Some(text) = object.get("text") {
                return text.as_str().unwrap_or_default().trim().to_owned();
            }
            object
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
                .unwrap_or_else(|| serde_json::to_string(object).unwrap_or_default())
        }
        Some(Value::Array(items)) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.trim().to_owned()),
                    Value::Object(object) => object
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned),
                    _ => None,
                })
                .filter(|text| !text.is_empty())
                .collect();
            parts.join("\n")
        }
        Some(other) => other.to_string(),
    }
}

/// Format an OpenAI-style message transcript as one ACP prompt.
pub fn format_messages_as_prompt(
    messages: &[Value],
    tools: Option<&Value>,
    tool_choice: Option<&Value>,
    allowlist: Option<&HashSet<String>>,
) -> String {
    let mut sections: Vec<String> = PROMPT_PREAMBLE
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
    sections.extend(render_tool_bridge_sections(tools, tool_choice, allowlist));
    let mut transcript = Vec::new();
    for message in messages {
        let Some(message) = message.as_object() else {
            continue;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .trim()
            .to_ascii_lowercase();
        let label = match role.as_str() {
            "system" => "System",
            "user" => "User",
            "assistant" => "Assistant",
            "tool" => "Tool",
            _ => "Context",
        };
        let rendered = render_message_content(message.get("content"));
        if !rendered.is_empty() {
            transcript.push(format!("{label}:\n{rendered}"));
        }
    }
    if !transcript.is_empty() {
        sections.push(format!(
            "Conversation transcript:\n\n{}",
            transcript.join("\n\n")
        ));
    }
    sections.push("Continue the conversation from the latest user request.".to_owned());
    sections
        .into_iter()
        .filter(|section| !section.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}
