//! Claude Code JSONL trace export (`sessions export --format trace`).
//!
//! Ports `agent/trace_upload.py::build_trace_jsonl`: one line per non-system message, `user`/
//! `tool` as user turns (tool results carry `tool_result` blocks), assistant text plus `tool_use`
//! blocks, and turns linked by `parentUuid`. Text bodies are redacted by default.

use hermes_contracts::Message;
use serde_json::{Value, json};

use crate::save_transcript::redact_value;

fn redact_text(text: &str, redact: bool) -> String {
    if !redact {
        return text.to_owned();
    }
    text.lines()
        .map(|line| hermes_tools::redact::file_line(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_value_if(value: &Value, redact: bool) -> Value {
    let mut value = value.clone();
    if redact {
        redact_value(&mut value);
    }
    value
}

fn text_block(text: &str, redact: bool) -> Value {
    json!({"type": "text", "text": redact_text(text, redact)})
}

/// Render messages as Claude Code JSONL. Returns an empty string for an empty conversation.
pub fn render(
    messages: &[Message],
    session_id: &str,
    redact: bool,
    model: &str,
    git_branch: &str,
    cwd: &str,
) -> String {
    let mut lines = Vec::new();
    let mut parent: Option<String> = None;
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for message in messages {
        let (line_type, body) = match message {
            Message::User { content } => (
                "user",
                json!({"role": "user", "content": redact_text(content, redact)}),
            ),
            Message::Assistant { content, .. } => (
                "assistant",
                json!({
                    "role": "assistant",
                    "model": model,
                    "content": [text_block(content, redact)],
                }),
            ),
            Message::AssistantToolCalls { calls, content, .. } => {
                let mut blocks = content
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .map(|text| text_block(text, redact))
                    .into_iter()
                    .collect::<Vec<_>>();
                for call in calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": redact_value_if(&call.arguments, redact),
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(text_block("", redact));
                }
                (
                    "assistant",
                    json!({"role": "assistant", "model": model, "content": blocks}),
                )
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => (
                "user",
                json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": redact_text(content, redact),
                    }],
                }),
            ),
        };
        let uuid = uuid::Uuid::new_v4().to_string();
        let entry = json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "cwd": cwd,
            "sessionId": session_id,
            "version": "hermes-agent",
            "gitBranch": git_branch,
            "uuid": uuid,
            "timestamp": timestamp,
            "type": line_type,
            "message": body,
        });
        lines.push(serde_json::to_string(&entry).expect("trace line serializes"));
        parent = Some(uuid);
    }
    if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    }
}
