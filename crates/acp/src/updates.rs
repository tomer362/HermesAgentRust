//! ACP `session/update` projection helpers: message ids, chunks, tool calls and history replay.

use hermes_contracts::Message;
use serde_json::{Value, json};
use uuid::Uuid;

/// Allocates UUID message ids for contiguous assistant/thought chunks in one reply.
#[derive(Default)]
pub struct AssistantMessageIdAllocator {
    active: Option<String>,
    last: Option<String>,
}

impl AssistantMessageIdAllocator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&mut self) -> String {
        if self.active.is_none() {
            let id = Uuid::new_v4().to_string();
            self.active = Some(id.clone());
            self.last = Some(id.clone());
        }
        self.active.clone().expect("active message id is set")
    }

    pub fn last(&self) -> Option<&str> {
        self.last.as_deref()
    }

    pub fn close(&mut self) {
        self.active = None;
    }
}

pub fn text_content(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

pub fn agent_message_update(text: &str, message_id: Option<&str>) -> Value {
    let mut update = json!({
        "sessionUpdate": "agent_message_chunk",
        "content": text_content(text),
    });
    if let Some(message_id) = message_id {
        update["messageId"] = json!(message_id);
    }
    update
}

pub fn user_message_update(text: &str) -> Value {
    json!({
        "sessionUpdate": "user_message_chunk",
        "content": text_content(text),
    })
}

pub fn thought_update(text: &str, message_id: Option<&str>) -> Value {
    let mut update = json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": text_content(text),
    });
    if let Some(message_id) = message_id {
        update["messageId"] = json!(message_id);
    }
    update
}

/// Map a Hermes tool name to its ACP `ToolKind`.
pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "read_file" | "skill_view" | "skills_list" | "browser_snapshot" | "browser_vision"
        | "browser_get_images" | "vision_analyze" | "search_files" => "read",
        "write_file" | "patch" | "skill_manage" => "edit",
        "terminal" | "process" | "execute_code" | "browser_click" | "browser_type"
        | "browser_scroll" | "browser_press" | "browser_back" | "delegate_task"
        | "image_generate" | "text_to_speech" => "execute",
        "web_search" | "web_extract" | "browser_navigate" => "fetch",
        "_thinking" => "think",
        _ => "other",
    }
}

pub fn tool_start_update(tool_call_id: &str, name: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": tool_call_id,
        "title": name,
        "kind": tool_kind(name),
        "status": "in_progress",
    })
}

pub fn tool_complete_update(tool_call_id: &str, name: &str, status: &str) -> Value {
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "kind": tool_kind(name),
        "status": status,
    });
    if status == "failed" {
        update["content"] = json!([{
            "type": "content",
            "content": text_content(
                "This tool call ended without a result (blocked, denied, or interrupted)."
            ),
        }]);
    }
    update
}

/// Replay persisted transcript messages as ACP `sessionUpdate` objects (in order).
pub fn history_updates(history: &[Message]) -> Vec<Value> {
    let mut updates = Vec::new();
    let mut open_tools: Vec<(String, String)> = Vec::new();
    for message in history {
        match message {
            Message::User { content } => {
                if !content.trim().is_empty() {
                    updates.push(user_message_update(content));
                }
            }
            Message::Assistant { content, reasoning } => {
                emit_reasoning(&mut updates, reasoning);
                if !content.trim().is_empty() {
                    updates.push(agent_message_update(content, None));
                }
            }
            Message::AssistantToolCalls {
                calls,
                content,
                reasoning,
            } => {
                emit_reasoning(&mut updates, reasoning);
                if let Some(content) = content
                    && !content.trim().is_empty()
                {
                    updates.push(agent_message_update(content, None));
                }
                for call in calls {
                    open_tools.push((call.id.clone(), call.name.clone()));
                    updates.push(tool_start_update(&call.id, &call.name));
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                if let Some((index, _)) = open_tools
                    .iter()
                    .enumerate()
                    .find(|(_, (id, _))| id == tool_call_id)
                {
                    let (_, name) = open_tools.remove(index);
                    let status = if content.trim_start().starts_with("Error executing tool")
                        || content.trim_start().starts_with("{\"error\"")
                    {
                        "failed"
                    } else {
                        "completed"
                    };
                    updates.push(tool_complete_update(tool_call_id, &name, status));
                }
            }
        }
    }
    for (id, name) in open_tools {
        updates.push(tool_complete_update(&id, &name, "failed"));
    }
    updates
}

fn emit_reasoning(updates: &mut Vec<Value>, reasoning: &[Value]) {
    for item in reasoning {
        let text = match item {
            Value::String(text) => Some(text.as_str()),
            Value::Object(object) => object
                .get("text")
                .or_else(|| object.get("thinking"))
                .and_then(Value::as_str),
            _ => None,
        };
        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
            updates.push(thought_update(text, None));
        }
    }
}
