use std::collections::{HashMap, HashSet};

use hermes_contracts::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_ITEMS: usize = 256;
const MAX_CONTENT_CHARS: usize = 4_000;
const MAX_RESULT_CHARS: usize = 512_000;
const TRUNCATED: &str = "… [truncated]";

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    #[default]
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl Status {
    fn parse(value: Option<&Value>) -> Option<Self> {
        match value
            .and_then(Value::as_str)?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Item {
    id: String,
    content: String,
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
}

#[derive(Default, Deserialize)]
struct Snapshot {
    todos: Vec<Item>,
    revision: u64,
}

impl Snapshot {
    fn from_history(history: &[Message]) -> Self {
        // Accept only results paired with a todo call in the adjacent assistant batch.
        let mut results = Vec::new();
        let mut current_turn = true;
        for message in history.iter().rev() {
            match message {
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } => {
                    results.push((tool_call_id, content));
                }
                Message::AssistantToolCalls { calls, .. } => {
                    for (id, content) in results.drain(..) {
                        if calls.iter().any(|call| {
                            call.id == *id && matches!(call.name.as_str(), "todo_list" | "todo")
                        }) && (current_turn
                            || content.len() <= MAX_RESULT_CHARS
                            || content.chars().take(MAX_RESULT_CHARS + 1).count()
                                <= MAX_RESULT_CHARS)
                            && let Ok(snapshot) = serde_json::from_str::<Self>(content)
                        {
                            return snapshot;
                        }
                    }
                }
                Message::User { .. } => {
                    results.clear();
                    current_turn = false;
                }
                Message::Assistant { .. } => results.clear(),
            }
        }
        Self::default()
    }

    fn update(&mut self, input: &[Value], merge: bool) -> Result<(), String> {
        let mut updated = if merge {
            self.todos.clone()
        } else {
            Vec::new()
        };
        let mut positions = index_items(&updated);
        let mut seen = HashSet::new();
        let mut deduplicated = input
            .iter()
            .enumerate()
            .rev()
            .filter(|(index, raw)| {
                let id = if raw.is_object() {
                    item_id(raw).to_owned()
                } else {
                    format!("__invalid_{index}")
                };
                seen.insert(id)
            })
            .map(|(_, raw)| raw)
            .collect::<Vec<_>>();
        deduplicated.reverse();

        for raw in deduplicated {
            let id = item_id(raw);
            if merge
                && raw
                    .get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
            {
                continue;
            }
            if merge && let Some(index) = positions.get(id).copied() {
                let item = &mut updated[index];
                if let Some(content) = raw
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    item.content = capped(content.trim());
                }
                if let Some(status) = Status::parse(raw.get("status")) {
                    item.status = status;
                }
                if let Some(parent) = raw.get("parent") {
                    item.parent = parent_id(parent);
                }
                continue;
            }
            let item = parse_item(raw)?;
            positions.insert(item.id.clone(), updated.len());
            updated.push(item);
        }
        if updated.iter().all(|item| item.parent.is_none())
            && let Some(active) = updated
                .iter()
                .position(|item| item.status == Status::InProgress)
            && let Some(first_pending) = updated[..active]
                .iter()
                .position(|item| item.status == Status::Pending)
        {
            let item = updated.remove(active);
            updated.insert(first_pending, item);
        }
        updated.truncate(MAX_ITEMS);
        sanitize_parents(&mut updated);
        if self.todos != updated {
            self.todos = updated;
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    fn result(&self) -> String {
        let mut counts = [0; 4];
        for item in &self.todos {
            counts[item.status as usize] += 1;
        }
        json!({
            "todos": self.todos,
            "revision": self.revision,
            "summary": {
                "total": self.todos.len(),
                "pending": counts[Status::Pending as usize],
                "in_progress": counts[Status::InProgress as usize],
                "completed": counts[Status::Completed as usize],
                "cancelled": counts[Status::Cancelled as usize]
            }
        })
        .to_string()
    }
}

fn item_id(raw: &Value) -> &str {
    raw.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("?")
}

fn parent_id(raw: &Value) -> Option<String> {
    raw.as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn capped(content: &str) -> String {
    if let Some((index, _)) = content.char_indices().nth(MAX_CONTENT_CHARS) {
        let head_chars = MAX_CONTENT_CHARS - TRUNCATED.chars().count();
        let mut result = String::with_capacity(index);
        result.extend(content.chars().take(head_chars));
        result.push_str(TRUNCATED);
        result
    } else {
        content.to_owned()
    }
}

fn parse_item(raw: &Value) -> Result<Item, String> {
    let id = item_id(raw);
    let content = if raw.is_object() {
        raw.get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
    } else {
        "(invalid item)"
    };
    if content.is_empty() {
        return Err(format!(
            "Todo item '{id}' has empty or missing content. Each item must have a non-empty description."
        ));
    }
    Ok(Item {
        id: id.to_owned(),
        content: capped(content),
        status: Status::parse(raw.get("status")).unwrap_or_default(),
        parent: raw
            .get("parent")
            .and_then(parent_id)
            .filter(|parent| parent != id),
    })
}

fn index_items(items: &[Item]) -> HashMap<String, usize> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.id.clone(), index))
        .collect()
}

fn sanitize_parents(items: &mut [Item]) {
    let positions = index_items(items);
    for item in &mut *items {
        if item
            .parent
            .as_ref()
            .is_some_and(|parent| !positions.contains_key(parent))
        {
            item.parent = None;
        }
    }
    for start in 0..items.len() {
        let mut ancestry = HashSet::from([start]);
        let mut index = start;
        while let Some(parent) = items[index].parent.as_ref() {
            let parent_index = positions[parent];
            if !ancestry.insert(parent_index) {
                items[parent_index].parent = None;
                break;
            }
            index = parent_index;
        }
    }
}

/// Authoritative client-safe todo snapshot derived from stored/current
/// history (upstream `tool_progress._normalize_todo_state` +
/// `_todo_state_from_history`). `None` when there is no snapshot yet.
pub fn snapshot_from_history(history: &[Message]) -> Option<Value> {
    let snapshot = Snapshot::from_history(history);
    if snapshot.todos.is_empty() && snapshot.revision == 0 {
        return None;
    }
    Some(json!({
        "todos": snapshot.todos,
        "revision": snapshot.revision,
    }))
}

pub fn invoke(arguments: &Value, history: &[Message]) -> String {
    let mut snapshot = Snapshot::from_history(history);
    match arguments.get("todos") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            let merge = arguments
                .get("merge")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Err(error) = snapshot.update(items, merge) {
                return json!({"error": error}).to_string();
            }
        }
        Some(value) => {
            let kind = match value {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_f64() => "float",
                Value::Number(_) => "int",
                Value::String(_) => "str",
                _ => "dict",
            };
            return json!({"error": format!("todos must be a list, got {kind}")}).to_string();
        }
    }
    snapshot.result()
}
