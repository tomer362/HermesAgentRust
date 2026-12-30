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

/// ACP `usage_update` for context-window indicators.
pub fn usage_update(size: u64, used: u64) -> Value {
    json!({
        "sessionUpdate": "usage_update",
        "size": size,
        "used": used,
    })
}

/// ACP `session_info_update` for title/provenance changes.
pub fn session_info_update(
    title: Option<&str>,
    updated_at: Option<&str>,
    meta: Option<Value>,
) -> Value {
    let mut update = json!({
        "sessionUpdate": "session_info_update",
        "title": title.filter(|title| !title.trim().is_empty()),
    });
    if let Some(updated_at) = updated_at {
        update["updatedAt"] = json!(updated_at);
    }
    if let Some(meta) = meta {
        update["_meta"] = meta;
    }
    update
}

/// ACP `plan` update from a Hermes todo result (`{"todos":[{"content","status"}]}`).
///
/// Mirrors upstream `_build_plan_update_from_todo_result`: cancelled tasks stay as terminal
/// `completed` entries with a `[cancelled]` prefix so clients that replace the plan never drop
/// them.
pub fn plan_update_from_todo_result(result: &str) -> Option<Value> {
    let trimmed = result.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        let start = trimmed.find('{')?;
        serde_json::from_str::<Value>(&trimmed[start..]).ok()
    })?;
    let todos = parsed.get("todos")?.as_array()?;
    let mut entries = Vec::new();
    for item in todos {
        let Some(object) = item.as_object() else {
            continue;
        };
        let content = object
            .get("content")
            .or_else(|| object.get("id"))
            .and_then(|value| {
                if let Some(text) = value.as_str() {
                    Some(text.trim().to_owned())
                } else if value.is_number() {
                    Some(value.to_string())
                } else {
                    None
                }
            })
            .filter(|content| !content.is_empty())?;
        let raw_status = object
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .trim();
        let (content, status) = match raw_status {
            "cancelled" => (format!("[cancelled] {content}"), "completed"),
            "completed" => (content, "completed"),
            "in_progress" => (content, "in_progress"),
            _ => (content, "pending"),
        };
        entries.push(json!({
            "content": content,
            "priority": "medium",
            "status": status,
        }));
    }
    Some(json!({
        "sessionUpdate": "plan",
        "entries": entries,
    }))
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
                    if name == "todo"
                        && let Some(plan) = plan_update_from_todo_result(content)
                    {
                        updates.push(plan);
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_history_shapes_and_usage_info_updates_are_stable() {
        let plan = plan_update_from_todo_result(
            r#"{"todos":[
                {"content":"write tests","status":"in_progress"},
                {"content":"ship","status":"cancelled"},
                {"content":"done","status":"completed"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(plan["sessionUpdate"], "plan");
        let entries = plan["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["status"], "in_progress");
        assert_eq!(entries[1]["content"], "[cancelled] ship");
        assert_eq!(entries[1]["status"], "completed");
        assert_eq!(entries[2]["priority"], "medium");
        assert!(plan_update_from_todo_result("not json").is_none());
        assert!(plan_update_from_todo_result(r#"{"todos": []}"#).is_some());

        let usage = usage_update(2048, 512);
        assert_eq!(usage["sessionUpdate"], "usage_update");
        assert_eq!(usage["size"], 2048);
        assert_eq!(usage["used"], 512);

        let info = session_info_update(Some("Title"), Some("2026-01-01T00:00:00Z"), None);
        assert_eq!(info["sessionUpdate"], "session_info_update");
        assert_eq!(info["title"], "Title");
        assert_eq!(info["updatedAt"], "2026-01-01T00:00:00Z");
        let blank = session_info_update(Some("  "), None, None);
        assert!(blank["title"].is_null());
    }
}
