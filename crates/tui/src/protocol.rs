//! Wire payload parsing for the bounded TUI client.
//!
//! Shapes mirror `tui_gateway/contracts/` and the projections emitted by
//! `hermes-rpc` (`session.create`, `session.resume`, `session.list`,
//! `session.status`, `session.events.since`, chat events and server→client
//! request frames). Parsing is deliberately tolerant: unknown fields are
//! ignored so newer gateways still render what the port understands.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub model: String,
    pub provider: String,
    pub cwd: String,
    pub branch: String,
    pub title: String,
    pub running: bool,
    pub version: String,
    pub release_date: String,
    pub update_behind: Option<u64>,
    pub mcp_connected: usize,
}

impl SessionInfo {
    pub fn from_value(value: &Value) -> Self {
        let mcp_connected = value
            .get("mcp_servers")
            .and_then(Value::as_array)
            .map(|servers| {
                servers
                    .iter()
                    .filter(|server| {
                        server
                            .get("connected")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    })
                    .count()
            })
            .or_else(|| {
                value
                    .get("mcp_connected")
                    .and_then(Value::as_u64)
                    .map(|count| count as usize)
            })
            .unwrap_or(0);
        Self {
            model: string_field(value, "model"),
            provider: string_field(value, "provider"),
            cwd: string_field(value, "cwd"),
            branch: string_field(value, "branch"),
            title: string_field(value, "title"),
            running: value
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            version: string_field(value, "version"),
            release_date: string_field(value, "release_date"),
            update_behind: value.get("update_behind").and_then(Value::as_u64),
            mcp_connected,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageSummary {
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub total: u64,
    pub calls: u64,
}

impl UsageSummary {
    pub fn from_value(value: &Value) -> Option<Self> {
        value.as_object()?;
        Some(Self {
            model: string_field(value, "model"),
            input: u64_field(value, "input"),
            output: u64_field(value, "output"),
            total: u64_field(value, "total"),
            calls: u64_field(value, "calls"),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptMessage {
    pub role: String,
    pub text: String,
    /// Display-only stored reasoning projected from the session snapshot.
    pub reasoning: String,
    pub name: String,
    pub args: Option<Value>,
    pub content: Option<String>,
    pub tool_call_id: Option<String>,
}

impl TranscriptMessage {
    pub fn from_value(value: &Value) -> Option<Self> {
        let role = value.get("role").and_then(Value::as_str)?;
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let reasoning = value
            .get("reasoning")
            .and_then(Value::as_str)
            .or_else(|| value.get("reasoning_content").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let name = string_field(value, "name");
        let args = value.get("args").cloned().filter(|value| !value.is_null());
        let content = value
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let tool_call_id = value
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Self {
            role: role.to_owned(),
            text,
            reasoning,
            name,
            args,
            content,
            tool_call_id,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub messages: Vec<TranscriptMessage>,
    pub info: SessionInfo,
    pub running: bool,
    pub status: String,
    pub message_count: usize,
    pub resumed: Option<String>,
    pub messages_omitted: bool,
    pub todo_state: Option<TodoSnapshot>,
}

impl SessionSnapshot {
    pub fn from_value(value: &Value) -> Self {
        let messages: Vec<TranscriptMessage> = value
            .get("messages")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(TranscriptMessage::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let message_count = value
            .get("message_count")
            .and_then(Value::as_u64)
            .map_or(messages.len(), |count| count as usize);
        let info = value
            .get("info")
            .map(SessionInfo::from_value)
            .unwrap_or_default();
        let running = value
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(info.running);
        Self {
            session_id: string_field(value, "session_id"),
            messages,
            info,
            running,
            status: string_field(value, "status"),
            message_count,
            resumed: value
                .get("resumed")
                .and_then(Value::as_str)
                .map(str::to_owned),
            messages_omitted: value
                .get("messages_omitted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            todo_state: value.get("todo_state").and_then(TodoSnapshot::from_value),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionCreateResult {
    pub session_id: String,
    pub messages: Vec<TranscriptMessage>,
    pub info: SessionInfo,
    pub message_count: usize,
    pub todo_state: Option<TodoSnapshot>,
}

impl SessionCreateResult {
    pub fn from_value(value: &Value) -> Self {
        let messages: Vec<TranscriptMessage> = value
            .get("messages")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(TranscriptMessage::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let message_count = value
            .get("message_count")
            .and_then(Value::as_u64)
            .map_or(messages.len(), |count| count as usize);
        Self {
            session_id: string_field(value, "session_id"),
            messages,
            info: value
                .get("info")
                .map(SessionInfo::from_value)
                .unwrap_or_default(),
            message_count,
            todo_state: value.get("todo_state").and_then(TodoSnapshot::from_value),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub preview: String,
    pub started_at: f64,
    pub message_count: usize,
    pub source: String,
    pub pinned: bool,
    pub archived: bool,
    pub hidden: bool,
    pub parent_id: Option<String>,
    pub lineage_root: Option<String>,
    pub live: bool,
    pub status: String,
    pub model: String,
}

impl SessionRow {
    fn from_value(row: &Value, live: bool) -> Self {
        let status = string_field(row, "status");
        let running = row
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| status == "working" || status == "running");
        let status = if status.is_empty() && running {
            "working".to_owned()
        } else {
            status
        };
        let mut id = string_field(row, "id");
        if id.trim().is_empty() {
            id = string_field(row, "session_id");
        }
        Self {
            id,
            title: string_field(row, "title"),
            preview: string_field(row, "preview"),
            started_at: row
                .get("started_at")
                .or_else(|| row.get("last_active"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            message_count: row
                .get("message_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            source: string_field(row, "source"),
            pinned: row.get("pinned").and_then(Value::as_bool).unwrap_or(false),
            archived: row
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hidden: row.get("hidden").and_then(Value::as_bool).unwrap_or(false),
            parent_id: row
                .get("parent_session_id")
                .or_else(|| row.get("parent"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            lineage_root: row
                .get("_lineage_root_id")
                .or_else(|| row.get("lineage_root_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            live,
            status,
            model: string_field(row, "model"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionHistory {
    pub count: usize,
    pub messages: Vec<TranscriptMessage>,
}

impl SessionHistory {
    pub fn from_value(value: &Value) -> Self {
        let messages: Vec<TranscriptMessage> = value
            .get("messages")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(TranscriptMessage::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let count = value
            .get("count")
            .and_then(Value::as_u64)
            .map_or(messages.len(), |count| count as usize);
        Self { count, messages }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionUsage {
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub calls: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: Option<f64>,
}

impl SessionUsage {
    pub fn from_value(value: &Value) -> Self {
        Self {
            model: string_field(value, "model"),
            input: u64_field(value, "input"),
            output: u64_field(value, "output"),
            reasoning: u64_field(value, "reasoning"),
            prompt: u64_field(value, "prompt"),
            completion: u64_field(value, "completion"),
            total: u64_field(value, "total"),
            calls: u64_field(value, "calls"),
            cache_read: u64_field(value, "cache_read"),
            cache_write: u64_field(value, "cache_write"),
            cost_usd: value.get("cost_usd").and_then(Value::as_f64),
        }
    }
}

pub fn parse_session_create_result(value: &Value) -> SessionCreateResult {
    SessionCreateResult::from_value(value)
}

pub fn parse_session_snapshot(value: &Value) -> SessionSnapshot {
    SessionSnapshot::from_value(value)
}

pub fn parse_session_history(value: &Value) -> SessionHistory {
    SessionHistory::from_value(value)
}

pub fn parse_session_usage(value: &Value) -> SessionUsage {
    SessionUsage::from_value(value)
}

pub fn parse_session_list(value: &Value) -> Vec<SessionRow> {
    value
        .get("sessions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| SessionRow::from_value(row, false))
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_active_sessions(value: &Value) -> Vec<SessionRow> {
    value
        .get("sessions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| SessionRow::from_value(row, true))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaitBarrier {
    pub kind: String,
    pub target: Option<String>,
    pub until_at: Option<f64>,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoalSnapshot {
    pub title: String,
    pub status: String,
    pub turns_used: u64,
    pub max_turns: u64,
    pub subgoals: Vec<String>,
    pub gate_count: usize,
    pub paused_reason: Option<String>,
    pub wait_barrier: Option<WaitBarrier>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoopSnapshot {
    pub prompt: String,
    pub status: String,
    pub mode: String,
    pub interval_seconds: u64,
    pub times: Option<u64>,
    pub ticks_fired: u64,
    pub next_due_at: f64,
    pub awaiting_response: bool,
    pub deferred_by_goal: bool,
    pub paused_reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlSnapshot {
    pub goal: Option<GoalSnapshot>,
    pub loop_: Option<LoopSnapshot>,
    pub revision: String,
    pub updated_at: f64,
}

impl ControlSnapshot {
    pub fn goal_line(&self) -> Option<String> {
        let goal = self.goal.as_ref()?;
        if goal.status != "active" && goal.status != "paused" {
            return None;
        }
        let subgoal_count = goal.subgoals.len();
        let mut detail = format!("{}/{} turns", goal.turns_used, goal.max_turns);
        if subgoal_count > 0 {
            detail.push_str(&format!(
                " · {subgoal_count} subgoal{}",
                if subgoal_count == 1 { "" } else { "s" }
            ));
        }
        if goal.gate_count > 0 {
            detail.push_str(&format!(
                " · {} gate{}",
                goal.gate_count,
                if goal.gate_count == 1 { "" } else { "s" }
            ));
        }
        if goal.status == "active"
            && let Some(barrier) = &goal.wait_barrier
        {
            let until = match barrier.kind.as_str() {
                "until" => "until due".to_owned(),
                other => match barrier.target.as_deref() {
                    Some(target) if !target.is_empty() => format!("on {other} {target}"),
                    _ => format!("on {other}"),
                },
            };
            let mut text = format!("⏳ goal parked · {until}");
            if !barrier.reason.trim().is_empty() {
                text.push_str(&format!(" · {}", barrier.reason.trim()));
            }
            text.push_str(&format!(" · {detail}"));
            return Some(text);
        }
        if goal.status == "paused" {
            let reason = goal
                .paused_reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(|reason| format!("{reason} · "))
                .unwrap_or_default();
            return Some(format!("⏸ goal paused · {reason}{detail}"));
        }
        Some(format!("⊙ goal · {detail}"))
    }

    pub fn loop_line(&self) -> Option<String> {
        self.loop_line_at(None)
    }

    pub fn loop_line_at(&self, now_ms: Option<u64>) -> Option<String> {
        let loop_state = self.loop_.as_ref()?;
        if loop_state.status != "active" && loop_state.status != "paused" {
            return None;
        }
        let runs = match loop_state.times {
            Some(times) => format!("{}/{} runs", loop_state.ticks_fired, times),
            None => format!(
                "{} run{}",
                loop_state.ticks_fired,
                if loop_state.ticks_fired == 1 { "" } else { "s" }
            ),
        };
        if loop_state.status == "paused" {
            let reason = loop_state
                .paused_reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(|reason| format!("{reason} · "))
                .unwrap_or_default();
            return Some(format!("⏸ loop paused · {reason}{runs}"));
        }
        let cadence = if loop_state.mode == "self_paced" {
            "self-paced".to_owned()
        } else {
            let seconds = loop_state.interval_seconds;
            let every = if seconds > 0 && seconds % 3600 == 0 {
                format!("{}h", seconds / 3600)
            } else if seconds > 0 && seconds % 60 == 0 {
                format!("{}m", seconds / 60)
            } else {
                format!("{seconds}s")
            };
            format!("every {every}")
        };
        let when = if loop_state.awaiting_response {
            "running now".to_owned()
        } else if loop_state.deferred_by_goal {
            "deferred to the goal".to_owned()
        } else if let Some(now_ms) = now_ms {
            let remaining = loop_state.next_due_at - now_ms as f64 / 1000.0;
            if loop_state.next_due_at <= 0.0 {
                "scheduled".to_owned()
            } else if remaining > 0.0 {
                format!("next in {}", crate::dock::countdown(remaining))
            } else {
                "due, waiting for idle".to_owned()
            }
        } else {
            "scheduled".to_owned()
        };
        Some(format!("↻ loop · {cadence} · {runs} · {when}"))
    }

    /// One-row goal bar above the live-work dock: `⊙ goal · 3/20 turns · <title>`.
    pub fn goal_bar_line(&self, now_ms: u64) -> Option<String> {
        let goal = self.goal.as_ref()?;
        if goal.status != "active" && goal.status != "paused" {
            return None;
        }
        let mut line = self.goal_line()?;
        if !goal.title.trim().is_empty() {
            line.push_str(" · ");
            line.push_str(truncate_chars(goal.title.trim(), 80).as_str());
        }
        if goal.status == "active"
            && let Some(barrier) = &goal.wait_barrier
            && barrier.kind == "until"
            && let Some(until_at) = barrier.until_at.filter(|until| *until > 0.0)
        {
            let seconds = until_at - now_ms as f64 / 1000.0;
            if seconds > 0.0 {
                let (hours, minutes) = ((seconds as u64 / 3600), ((seconds as u64 % 3600) / 60));
                let clock = if hours > 0 {
                    format!("{hours}h{minutes:02}m")
                } else {
                    format!("{minutes}m")
                };
                line.push_str(&format!(" · until in {clock}"));
            }
        }
        Some(line)
    }

    /// One-row loop bar with a live countdown and the looping prompt.
    pub fn loop_bar_line(&self, now_ms: u64) -> Option<String> {
        let loop_state = self.loop_.as_ref()?;
        let mut line = self.loop_line_at(Some(now_ms))?;
        if !loop_state.prompt.trim().is_empty() && loop_state.status == "active" {
            line.push_str(" · ");
            line.push_str(truncate_chars(loop_state.prompt.trim(), 80).as_str());
        }
        Some(line)
    }
}

pub fn parse_control_snapshot(value: &Value) -> ControlSnapshot {
    let control = value.get("control").unwrap_or(value);
    let goal = control
        .get("goal")
        .filter(|goal| goal.is_object())
        .map(|goal| GoalSnapshot {
            title: string_field(goal, "title"),
            status: string_field(goal, "status"),
            turns_used: u64_field(goal, "turns_used"),
            max_turns: goal.get("max_turns").and_then(Value::as_u64).unwrap_or(20),
            subgoals: goal
                .get("subgoals")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(|row| match row {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            gate_count: goal
                .get("gates")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            paused_reason: goal
                .get("paused_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            wait_barrier: goal
                .get("wait_barrier")
                .filter(|barrier| barrier.is_object())
                .map(|barrier| WaitBarrier {
                    kind: string_field(barrier, "type"),
                    target: match barrier.get("target") {
                        Some(Value::String(text)) => Some(text.clone()),
                        Some(Value::Number(number)) => Some(number.to_string()),
                        _ => None,
                    },
                    until_at: barrier.get("until_at").and_then(Value::as_f64),
                    reason: string_field(barrier, "reason"),
                }),
        });
    let loop_ = control
        .get("loop")
        .filter(|loop_state| loop_state.is_object())
        .map(|loop_state| LoopSnapshot {
            prompt: string_field(loop_state, "prompt"),
            status: string_field(loop_state, "status"),
            mode: string_field(loop_state, "mode"),
            interval_seconds: u64_field(loop_state, "interval_seconds"),
            times: loop_state.get("times").and_then(Value::as_u64),
            ticks_fired: u64_field(loop_state, "ticks_fired"),
            next_due_at: loop_state
                .get("next_due_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            awaiting_response: loop_state
                .get("awaiting_response")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            deferred_by_goal: loop_state
                .get("deferred_by_goal")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            paused_reason: loop_state
                .get("paused_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    ControlSnapshot {
        goal,
        loop_,
        revision: string_field(control, "revision"),
        updated_at: control
            .get("updated_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
    pub parent: Option<String>,
}

impl TodoItem {
    pub fn glyph(&self) -> &'static str {
        match self.status.as_str() {
            "completed" => "[x]",
            "cancelled" => "[-]",
            "in_progress" => "[>]",
            _ => "[ ]",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoSnapshot {
    pub todos: Vec<TodoItem>,
    pub revision: u64,
}

impl TodoSnapshot {
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let rows = object.get("todos")?.as_array()?;
        let todos: Vec<TodoItem> = rows
            .iter()
            .filter_map(|row| {
                let id = string_field(row, "id");
                let content = string_field(row, "content");
                if id.trim().is_empty() && content.trim().is_empty() {
                    return None;
                }
                let parent = row
                    .get("parent")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|parent| !parent.is_empty())
                    .map(str::to_owned);
                Some(TodoItem {
                    id: if id.trim().is_empty() {
                        content.chars().take(16).collect()
                    } else {
                        id
                    },
                    content,
                    status: row
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending")
                        .trim()
                        .to_ascii_lowercase(),
                    parent,
                })
            })
            .collect();
        let revision = object.get("revision").and_then(Value::as_u64).unwrap_or(0);
        if todos.is_empty() && revision == 0 {
            return None;
        }
        Some(Self { todos, revision })
    }

    /// Parse `{todos, revision}` embedded at the root of a `tool.complete`
    /// payload (upstream tool-complete carries the snapshot fields directly).
    pub fn from_tool_payload(payload: &Value) -> Option<Self> {
        let object = payload.as_object()?;
        let todos = object.get("todos")?.as_array()?;
        let value = serde_json::json!({
            "todos": todos,
            "revision": object.get("revision").and_then(Value::as_u64).unwrap_or(0),
        });
        Self::from_value(&value)
    }

    pub fn done_count(&self) -> usize {
        self.todos
            .iter()
            .filter(|todo| todo.status == "completed")
            .count()
    }

    pub fn pending_count(&self) -> usize {
        self.todos
            .iter()
            .filter(|todo| todo.status == "pending" || todo.status == "in_progress")
            .count()
    }

    pub fn is_done(&self) -> bool {
        !self.todos.is_empty()
            && self
                .todos
                .iter()
                .all(|todo| todo.status == "completed" || todo.status == "cancelled")
    }

    /// DFS order of a possibly nested todo list: `(item, depth)` pairs with
    /// parents before children, dangling/cyclic parents flattened at depth 0.
    pub fn tree(&self) -> Vec<(&TodoItem, usize)> {
        use std::collections::{HashMap, HashSet};
        let ids: HashSet<&str> = self.todos.iter().map(|todo| todo.id.as_str()).collect();
        let mut children: HashMap<&str, Vec<&TodoItem>> = HashMap::new();
        let mut roots: Vec<&TodoItem> = Vec::new();
        for todo in &self.todos {
            match todo.parent.as_deref() {
                Some(parent) if parent != todo.id && ids.contains(parent) => {
                    children.entry(parent).or_default().push(todo);
                }
                _ => roots.push(todo),
            }
        }
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        fn walk<'a>(
            item: &'a TodoItem,
            depth: usize,
            children: &HashMap<&str, Vec<&'a TodoItem>>,
            seen: &mut HashSet<&'a str>,
            out: &mut Vec<(&'a TodoItem, usize)>,
        ) {
            if !seen.insert(item.id.as_str()) {
                return;
            }
            out.push((item, depth));
            if let Some(kids) = children.get(item.id.as_str()) {
                for kid in kids {
                    walk(kid, depth + 1, children, seen, out);
                }
            }
        }
        for root in roots {
            walk(root, 0, &children, &mut seen, &mut out);
        }
        for todo in &self.todos {
            if seen.insert(todo.id.as_str()) {
                out.push((todo, 0));
            }
        }
        out
    }
}

pub fn parse_todo_snapshot(value: &Value) -> Option<TodoSnapshot> {
    TodoSnapshot::from_value(value)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextUsage {
    pub present: bool,
    pub used: u64,
    pub max: u64,
    pub percent: Option<f64>,
    pub estimated: bool,
    pub total: u64,
    pub calls: u64,
}

impl ContextUsage {
    pub fn from_value(value: &Value) -> Option<Self> {
        value.as_object()?;
        let mut usage = Self::default();
        if usage.merge_value(value) {
            Some(usage)
        } else {
            None
        }
    }

    /// Merge whichever context/usage fields are present in `value` (upstream
    /// `mergeUsageStable` semantics: partial `session.usage` ticks preserve
    /// fields they omit). Returns whether anything was present.
    pub fn merge_value(&mut self, value: &Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };
        let mut changed = false;
        if let Some(nested) = object.get("usage").filter(|value| value.is_object())
            && [
                "context_used",
                "context_tokens",
                "context_percent",
                "context_length",
                "context_max",
            ]
            .iter()
            .any(|key| nested.get(*key).is_some())
        {
            changed |= self.merge_value(nested);
        }
        let read_u64 = |key: &str| -> Option<u64> {
            object.get(key).and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
            })
        };
        if let Some(used) = read_u64("context_used").or_else(|| read_u64("context_tokens")) {
            self.used = used;
            self.present = true;
            changed = true;
        }
        if let Some(max) = read_u64("context_length").or_else(|| read_u64("context_max"))
            && max > 0
        {
            self.max = max;
            self.present = true;
            changed = true;
        }
        if let Some(percent) = object
            .get("context_percent")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
        {
            self.percent = Some(percent.clamp(0.0, 100.0));
            self.present = true;
            changed = true;
        }
        if let Some(estimated) = object.get("context_estimated").and_then(Value::as_bool) {
            self.estimated = estimated;
            changed = true;
        }
        if let Some(total) = read_u64("total_tokens").or_else(|| read_u64("total")) {
            self.total = total;
            self.present = true;
            changed = true;
        }
        if let Some(calls) = read_u64("api_calls").or_else(|| read_u64("calls")) {
            self.calls = calls;
            changed = true;
        }
        changed
    }

    pub fn percent_or_computed(&self) -> Option<f64> {
        self.percent.or_else(|| {
            (self.max > 0).then(|| (self.used as f64 / self.max as f64 * 100.0).clamp(0.0, 100.0))
        })
    }

    /// Merge a possibly partial update (e.g. `session.usage` events) into this
    /// snapshot; zero/absent fields keep the existing values.
    pub fn merge_from(&mut self, other: Self) {
        if other.used > 0 {
            self.used = other.used;
        }
        if other.max > 0 {
            self.max = other.max;
        }
        if other.percent.is_some() {
            self.percent = other.percent;
        }
        if other.estimated {
            self.estimated = true;
        }
        if other.total > 0 {
            self.total = other.total;
        }
        if other.calls > 0 {
            self.calls = other.calls;
        }
        self.present |= other.present;
    }
}

pub fn parse_context_usage(value: &Value) -> Option<ContextUsage> {
    ContextUsage::from_value(value)
}

/// Host battery reading (`system.battery`) normalized like upstream
/// `useBatteryPoll.toBatteryInfo`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatteryInfo {
    pub available: bool,
    pub category: String,
    pub percent: Option<u8>,
    pub plugged: Option<bool>,
}

pub fn parse_battery_info(value: &Value) -> Option<BatteryInfo> {
    if value.is_null() {
        return None;
    }
    let object = value.as_object()?;
    let percent = object
        .get("percent")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(0.0, 100.0) as u8);
    let category = match object.get("category").and_then(Value::as_str) {
        Some(value) if matches!(value, "bad" | "critical" | "dim" | "good" | "warn") => {
            value.to_owned()
        }
        _ => "dim".to_owned(),
    };
    Some(BatteryInfo {
        available: object
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        category,
        percent,
        plugged: object.get("plugged").and_then(Value::as_bool),
    })
}

fn prompt_cache_update_from_object(object: &serde_json::Map<String, Value>) -> Option<Option<f64>> {
    if let Some(value) = object.get("prompt_cache_warm_until") {
        return Some(value.as_f64().filter(|number| number.is_finite()));
    }
    let cache = object.get("prompt_cache")?;
    if cache.is_null() {
        return Some(None);
    }
    let cache = cache.as_object()?;
    let confidence = cache
        .get("confidence")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if confidence == "unknown" {
        let reason = cache.get("reason").and_then(Value::as_str).unwrap_or("");
        return Some(
            matches!(reason, "compacted" | "route_changed" | "session_rotated").then_some(0.0),
        );
    }
    Some(
        cache
            .get("estimated_until")
            .and_then(Value::as_f64)
            .filter(|number| number.is_finite()),
    )
}

/// Extract a prompt-cache deadline update from a `session.stats` reply or
/// `session.usage` tick: `Some(Some(warm_until))` when a deadline is known,
/// `Some(None)` when the update explicitly clears it, and `None` when the
/// payload carried neither `prompt_cache_warm_until` nor `prompt_cache`.
pub fn parse_prompt_cache_update(value: &Value) -> Option<Option<f64>> {
    let object = value.as_object()?;
    if let Some(update) = prompt_cache_update_from_object(object) {
        return Some(update);
    }
    let nested = object.get("usage").and_then(Value::as_object)?;
    prompt_cache_update_from_object(nested)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubagentEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub depth: u32,
    pub goal: String,
    pub status: String,
    pub model: String,
    pub started_at: Option<f64>,
    pub delegation_id: String,
    pub tool_count: u64,
    pub last_tool: String,
    pub accepting_steer: bool,
    pub child_session_id: Option<String>,
    pub live_transcript: Option<String>,
    pub finished: bool,
    pub completed_at: Option<f64>,
    pub running_seconds: Option<f64>,
    pub summary: Option<String>,
}

impl SubagentEntry {
    pub fn is_active(&self) -> bool {
        !self.finished
            && matches!(
                self.status.as_str(),
                "running" | "queued" | "dispatched" | "finalizing"
            )
    }

    pub fn is_finished(&self) -> bool {
        self.finished
            || matches!(
                self.status.as_str(),
                "completed"
                    | "done"
                    | "failed"
                    | "error"
                    | "interrupted"
                    | "cancelled"
                    | "timeout"
                    | "rejected"
            )
    }

    pub fn elapsed_seconds(&self, now_ms: u64) -> Option<f64> {
        if let Some(seconds) = self.running_seconds.filter(|seconds| *seconds >= 0.0) {
            return Some(seconds);
        }
        if let Some(started_at) = self.started_at
            && self.is_active()
        {
            return Some((now_ms as f64 / 1000.0 - started_at).max(0.0));
        }
        None
    }

    pub fn detail(&self) -> String {
        if !self.last_tool.trim().is_empty() {
            return self.last_tool.clone();
        }
        if let Some(summary) = self
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|summary| !summary.is_empty())
        {
            return truncate_chars(summary, 80);
        }
        if self.status.is_empty() {
            "starting".to_owned()
        } else {
            self.status.clone()
        }
    }
}

pub fn parse_subagent_list(value: &Value) -> Vec<SubagentEntry> {
    value
        .get("subagents")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = string_field(row, "subagent_id");
                    if id.trim().is_empty() {
                        return None;
                    }
                    let status = string_field(row, "status");
                    let finished =
                        row.get("finished")
                            .and_then(Value::as_bool)
                            .unwrap_or(matches!(
                                status.as_str(),
                                "completed"
                                    | "done"
                                    | "failed"
                                    | "error"
                                    | "interrupted"
                                    | "cancelled"
                                    | "timeout"
                                    | "rejected"
                            ));
                    Some(SubagentEntry {
                        id,
                        parent_id: row
                            .get("parent_id")
                            .and_then(Value::as_str)
                            .filter(|parent| !parent.is_empty())
                            .map(str::to_owned),
                        depth: row.get("depth").and_then(Value::as_u64).unwrap_or(0) as u32,
                        goal: string_field(row, "goal"),
                        status,
                        model: string_field(row, "model"),
                        started_at: row.get("started_at").and_then(Value::as_f64),
                        delegation_id: string_field(row, "delegation_id"),
                        tool_count: row.get("tool_count").and_then(Value::as_u64).unwrap_or(0),
                        last_tool: string_field(row, "last_tool"),
                        accepting_steer: row
                            .get("accepting_steer")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        child_session_id: row
                            .get("child_session_id")
                            .and_then(Value::as_str)
                            .filter(|child| !child.is_empty())
                            .map(str::to_owned),
                        live_transcript: row
                            .get("live_transcript")
                            .and_then(Value::as_str)
                            .filter(|path| !path.is_empty())
                            .map(str::to_owned),
                        finished,
                        completed_at: row.get("completed_at").and_then(Value::as_f64),
                        running_seconds: row
                            .get("running_seconds")
                            .or_else(|| row.get("duration_seconds"))
                            .and_then(Value::as_f64),
                        summary: row
                            .get("summary")
                            .and_then(Value::as_str)
                            .filter(|summary| !summary.trim().is_empty())
                            .map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentTail {
    pub subagent_id: String,
    pub available: bool,
    pub text: String,
    pub truncated: bool,
}

pub fn parse_subagent_tail(value: &Value) -> SubagentTail {
    SubagentTail {
        subagent_id: string_field(value, "subagent_id"),
        available: value
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        text: string_field(value, "text"),
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

pub fn clarify_revisit_state(
    choices: &[String],
    answer: Option<&String>,
    multi_select: bool,
) -> (usize, String, Vec<String>) {
    let Some(answer) = answer
        .map(String::as_str)
        .filter(|answer| !answer.is_empty())
    else {
        return (0, String::new(), Vec::new());
    };
    if multi_select {
        let items = ClarifyPrompt::parse_multi_items(answer);
        let custom = items
            .iter()
            .filter(|item| !choices.contains(item))
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let picked = items
            .into_iter()
            .filter(|item| choices.contains(item))
            .collect::<Vec<_>>();
        if !custom.is_empty() {
            return (choices.len(), custom, picked);
        }
        return (0, String::new(), picked);
    }
    if let Some(index) = choices.iter().position(|choice| choice == answer) {
        return (index, String::new(), Vec::new());
    }
    let selected = if choices.is_empty() { 0 } else { choices.len() };
    (selected, answer.to_owned(), Vec::new())
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolTrace {
    pub tool_id: String,
    pub name: String,
    pub status: ToolStatus,
    pub detail: Option<String>,
    /// Sanitized tool-call arguments (`args_text` / serialized `args`) used
    /// for transcript search and previews.
    pub args: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Complete,
    Blocked,
}

impl ToolStatus {
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Running => "…",
            Self::Complete => "✓",
            Self::Blocked => "✕",
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum GatewayEvent {
    Ready {
        replay_epoch: Option<String>,
        heartbeat: bool,
        skin: Option<Value>,
    },
    SkinChanged {
        skin: Option<Value>,
    },
    MessageStart {
        session_id: Option<String>,
        seq: Option<u64>,
    },
    MessageDelta {
        session_id: Option<String>,
        seq: Option<u64>,
        text: String,
    },
    ReasoningDelta {
        session_id: Option<String>,
        seq: Option<u64>,
        text: String,
    },
    ToolStart {
        session_id: Option<String>,
        seq: Option<u64>,
        tool_id: String,
        name: String,
        args: Option<String>,
    },
    ToolComplete {
        session_id: Option<String>,
        seq: Option<u64>,
        tool_id: String,
        name: String,
        result_summary: Option<String>,
        blocked: bool,
        todo: Option<TodoSnapshot>,
    },
    MessageComplete {
        session_id: Option<String>,
        seq: Option<u64>,
        text: String,
        usage: Option<UsageSummary>,
        context: Option<ContextUsage>,
        status: String,
        error: Option<String>,
        recoverable: bool,
        response_previewed: bool,
    },
    RequestCancel {
        session_id: Option<String>,
        seq: Option<u64>,
        id: Value,
        method: String,
        reason: String,
    },
    McpProgress {
        session_id: Option<String>,
        seq: Option<u64>,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
    SessionInfo {
        session_id: Option<String>,
        seq: Option<u64>,
        info: SessionInfo,
    },
    ControlUpdate {
        session_id: Option<String>,
        seq: Option<u64>,
        control: ControlSnapshot,
    },
    TodoUpdated {
        session_id: Option<String>,
        seq: Option<u64>,
        todo: TodoSnapshot,
    },
    SessionUsage {
        session_id: Option<String>,
        seq: Option<u64>,
        usage: ContextUsage,
        prompt_cache: Option<Option<f64>>,
    },
    StatusUpdate {
        session_id: Option<String>,
        seq: Option<u64>,
        kind: String,
        text: String,
    },
    Unknown {
        session_id: Option<String>,
        seq: Option<u64>,
        kind: String,
    },
}

impl GatewayEvent {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Ready { .. } | Self::SkinChanged { .. } => None,
            Self::MessageStart { session_id, .. }
            | Self::MessageDelta { session_id, .. }
            | Self::ReasoningDelta { session_id, .. }
            | Self::ToolStart { session_id, .. }
            | Self::ToolComplete { session_id, .. }
            | Self::MessageComplete { session_id, .. }
            | Self::RequestCancel { session_id, .. }
            | Self::McpProgress { session_id, .. }
            | Self::SessionInfo { session_id, .. }
            | Self::ControlUpdate { session_id, .. }
            | Self::TodoUpdated { session_id, .. }
            | Self::SessionUsage { session_id, .. }
            | Self::StatusUpdate { session_id, .. }
            | Self::Unknown { session_id, .. } => session_id.as_deref(),
        }
    }

    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Ready { .. } | Self::SkinChanged { .. } => None,
            Self::MessageStart { seq, .. }
            | Self::MessageDelta { seq, .. }
            | Self::ReasoningDelta { seq, .. }
            | Self::ToolStart { seq, .. }
            | Self::ToolComplete { seq, .. }
            | Self::MessageComplete { seq, .. }
            | Self::RequestCancel { seq, .. }
            | Self::McpProgress { seq, .. }
            | Self::SessionInfo { seq, .. }
            | Self::ControlUpdate { seq, .. }
            | Self::TodoUpdated { seq, .. }
            | Self::SessionUsage { seq, .. }
            | Self::StatusUpdate { seq, .. }
            | Self::Unknown { seq, .. } => *seq,
        }
    }
}

/// Parse one `event` frame's `params` object (`type`, `session_id`, `payload`,
/// `seq`).
pub fn parse_event_params(params: &Value) -> Option<GatewayEvent> {
    let kind = params.get("type").and_then(Value::as_str)?;
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let seq = params.get("seq").and_then(Value::as_u64);
    let payload = params.get("payload").unwrap_or(&Value::Null);
    let event = match kind {
        "gateway.ready" => GatewayEvent::Ready {
            replay_epoch: payload
                .get("replay_epoch")
                .and_then(Value::as_str)
                .map(str::to_owned),
            heartbeat: payload
                .get("heartbeat")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            skin: payload.get("skin").cloned(),
        },
        "skin.changed" => GatewayEvent::SkinChanged {
            skin: Some(payload.clone()),
        },
        "message.start" => GatewayEvent::MessageStart { session_id, seq },
        "message.delta" => GatewayEvent::MessageDelta {
            session_id,
            seq,
            text: string_field(payload, "text"),
        },
        "reasoning.delta" => GatewayEvent::ReasoningDelta {
            session_id,
            seq,
            text: string_field(payload, "text"),
        },
        "tool.start" => {
            let args = payload
                .get("args_text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    payload
                        .get("args")
                        .filter(|value| !value.is_null())
                        .map(|value| match value {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        })
                })
                .map(|text| truncate_chars(&text, 400));
            GatewayEvent::ToolStart {
                session_id,
                seq,
                tool_id: string_field(payload, "tool_id"),
                name: string_field(payload, "name"),
                args,
            }
        }
        "tool.complete" => {
            let result = payload.get("result");
            let blocked = result
                .and_then(|result| result.get("blocked"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result_summary = result
                .filter(|value| !value.is_null())
                .map(|value| match value.as_str() {
                    Some(text) => text.to_owned(),
                    None => value.to_string(),
                })
                .map(|text| truncate_chars(&text, 120));
            GatewayEvent::ToolComplete {
                session_id,
                seq,
                tool_id: string_field(payload, "tool_id"),
                name: string_field(payload, "name"),
                result_summary,
                blocked,
                todo: TodoSnapshot::from_tool_payload(payload),
            }
        }
        "message.complete" => GatewayEvent::MessageComplete {
            session_id,
            seq,
            text: string_field(payload, "text"),
            usage: payload.get("usage").and_then(UsageSummary::from_value),
            context: ContextUsage::from_value(payload),
            status: payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("complete")
                .to_owned(),
            error: payload
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
            recoverable: payload
                .get("recoverable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            response_previewed: payload
                .get("response_previewed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "request.cancel" => GatewayEvent::RequestCancel {
            session_id,
            seq,
            id: payload.get("id").cloned().unwrap_or(Value::Null),
            method: string_field(payload, "method"),
            reason: string_field(payload, "reason"),
        },
        "mcp.progress" => GatewayEvent::McpProgress {
            session_id,
            seq,
            progress: payload
                .get("progress")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(0.0),
            total: payload
                .get("total")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite()),
            message: payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| truncate_chars(text, 160)),
        },
        "session.info" => {
            let info_value = payload.get("info").unwrap_or(payload);
            GatewayEvent::SessionInfo {
                session_id,
                seq,
                info: SessionInfo::from_value(info_value),
            }
        }
        "session.control.update" => GatewayEvent::ControlUpdate {
            session_id,
            seq,
            control: parse_control_snapshot(payload),
        },
        "todo.updated" => GatewayEvent::TodoUpdated {
            session_id,
            seq,
            todo: TodoSnapshot::from_value(payload).unwrap_or_default(),
        },
        "session.usage" => {
            let prompt_cache = parse_prompt_cache_update(payload);
            match ContextUsage::from_value(payload) {
                Some(usage) => GatewayEvent::SessionUsage {
                    session_id,
                    seq,
                    usage,
                    prompt_cache,
                },
                None if prompt_cache.is_some() => GatewayEvent::SessionUsage {
                    session_id,
                    seq,
                    usage: ContextUsage::default(),
                    prompt_cache,
                },
                None => GatewayEvent::Unknown {
                    session_id,
                    seq,
                    kind: kind.to_owned(),
                },
            }
        }
        "status.update" => GatewayEvent::StatusUpdate {
            session_id,
            seq,
            kind: string_field(payload, "kind"),
            text: string_field(payload, "text"),
        },
        other => GatewayEvent::Unknown {
            session_id,
            seq,
            kind: other.to_owned(),
        },
    };
    Some(event)
}

#[derive(Clone, Debug, PartialEq)]
pub struct EventsSinceResult {
    pub events: Vec<GatewayEvent>,
    pub latest_seq: u64,
    pub truncated: bool,
    pub epoch: Option<String>,
    pub open_requests: Vec<OpenRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

pub fn parse_open_requests(value: &Value) -> Vec<OpenRequest> {
    let Some(rows) = value.get("open_requests").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let method = row.get("method").and_then(Value::as_str)?.to_owned();
            Some(OpenRequest {
                id: row.get("id").cloned().unwrap_or(Value::Null),
                method,
                params: row.get("params").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

pub fn parse_events_since(value: &Value) -> EventsSinceResult {
    let events = value
        .get("events")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(parse_event_params).collect())
        .unwrap_or_default();
    EventsSinceResult {
        events,
        latest_seq: value.get("latest_seq").and_then(Value::as_u64).unwrap_or(0),
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        epoch: value
            .get("epoch")
            .and_then(Value::as_str)
            .map(str::to_owned),
        open_requests: parse_open_requests(value),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalPrompt {
    pub request_id: Value,
    pub session_id: Option<String>,
    pub command: String,
    pub description: String,
    pub kind: String,
    pub path: Option<String>,
    pub host: Option<String>,
    pub risk: Option<String>,
    pub tool_name: Option<String>,
    pub choices: Vec<String>,
    pub allow_permanent: bool,
    pub smart_denied: bool,
}

impl ApprovalPrompt {
    pub fn display_detail(&self) -> String {
        if !self.command.trim().is_empty() {
            return self.command.clone();
        }
        let mut parts = Vec::new();
        if let Some(path) = self.path.as_deref().filter(|path| !path.trim().is_empty()) {
            parts.push(format!("path: {path}"));
        }
        if let Some(host) = self.host.as_deref().filter(|host| !host.trim().is_empty()) {
            parts.push(format!("host: {host}"));
        }
        if let Some(risk) = self.risk.as_deref().filter(|risk| !risk.trim().is_empty()) {
            parts.push(format!("risk: {risk}"));
        }
        if parts.is_empty() {
            self.description.clone()
        } else {
            parts.join(" · ")
        }
    }

    pub fn choice_label(choice: &str) -> &str {
        match choice {
            "once" => "Allow once",
            "session" => "Allow for this session",
            "always" => "Always allow",
            "deny" => "Deny",
            other => other,
        }
    }
}

impl ClarifyPrompt {
    pub fn parse_multi_items(answer: &str) -> Vec<String> {
        let trimmed = answer.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(Value::Array(values)) = serde_json::from_str::<Value>(trimmed) {
            let items: Vec<String> = values
                .into_iter()
                .map(|value| match value {
                    Value::String(text) => text,
                    other => other.to_string(),
                })
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect();
            if !items.is_empty() {
                return items;
            }
        }
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Render one answer as the transcript shows it: multi-select JSON arrays
    /// become comma-joined choices and a blank answer is a skip.
    pub fn answer_text(question: &ClarifyQuestion, answer: Option<&String>) -> String {
        let Some(answer) = answer
            .map(|answer| answer.trim())
            .filter(|answer| !answer.is_empty())
        else {
            return "(skipped)".to_owned();
        };
        if question.multi_select {
            let items = Self::parse_multi_items(answer);
            if !items.is_empty() {
                return items.join(", ");
            }
        }
        answer.to_owned()
    }

    pub fn settled_text(&self, answers: &BTreeMap<String, String>) -> String {
        self.questions
            .iter()
            .map(|question| {
                format!(
                    "{} → {}",
                    question.question,
                    Self::answer_text(question, answers.get(&question.qid))
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn abandoned_text(&self, answers: &BTreeMap<String, String>, reason: &str) -> String {
        let rows: Vec<String> = self
            .questions
            .iter()
            .map(|question| {
                match answers
                    .get(&question.qid)
                    .map(|answer| answer.trim())
                    .filter(|answer| !answer.is_empty())
                {
                    Some(_) => format!(
                        "✓ {} → {}",
                        question.question,
                        Self::answer_text(question, answers.get(&question.qid))
                    ),
                    None => format!("· {} (no answer)", question.question),
                }
            })
            .collect();
        format!("{} ({reason})", rows.join(" · "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClarifyQuestion {
    pub qid: String,
    pub question: String,
    pub choices: Vec<String>,
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClarifyPrompt {
    pub request_id: Value,
    pub session_id: Option<String>,
    pub questions: Vec<ClarifyQuestion>,
    pub prefilled_answers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValuePrompt {
    pub request_id: Value,
    pub session_id: Option<String>,
    pub method: String,
    pub label: String,
    pub detail: Option<String>,
    pub env_var: Option<String>,
    pub masked: bool,
    pub save_login: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServerRequest {
    Approval(ApprovalPrompt),
    Clarify(ClarifyPrompt),
    Value(ValuePrompt),
    Unsupported { id: Value, method: String },
}

pub fn parse_server_request(id: Value, method: &str, params: &Value) -> ServerRequest {
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    match method {
        "approval" => {
            let allow_permanent = params
                .get("allow_permanent")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let allow_session = params
                .get("allow_session")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let smart_denied = params
                .get("smart_denied")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let explicit: Vec<String> = params
                .get("choices")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(Value::as_str)
                        .map(|choice| choice.trim().to_ascii_lowercase())
                        .filter(|choice| !choice.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let choices = if !explicit.is_empty() {
                explicit
            } else if smart_denied {
                vec!["once".to_owned(), "deny".to_owned()]
            } else {
                let mut choices = vec!["once".to_owned()];
                if allow_session {
                    choices.push("session".to_owned());
                }
                if allow_permanent {
                    choices.push("always".to_owned());
                }
                choices.push("deny".to_owned());
                choices
            };
            ServerRequest::Approval(ApprovalPrompt {
                request_id: id,
                session_id,
                command: string_field(params, "command"),
                description: string_field(params, "description"),
                kind: params
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("command")
                    .to_owned(),
                path: params
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                host: params
                    .get("host")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                risk: params
                    .get("risk")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                tool_name: params
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                choices,
                allow_permanent,
                smart_denied,
            })
        }
        "clarify" => {
            let questions = params
                .get("questions")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let qid = string_field(row, "qid");
                            let question = string_field(row, "question");
                            if qid.trim().is_empty() || question.trim().is_empty() {
                                return None;
                            }
                            let choices = row
                                .get("choices")
                                .and_then(Value::as_array)
                                .map(|choices| {
                                    choices
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            Some(ClarifyQuestion {
                                qid,
                                question: question.trim().to_owned(),
                                choices,
                                multi_select: row
                                    .get("multi_select")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let prefilled_answers = params
                .get("answers")
                .and_then(Value::as_object)
                .map(|answers| {
                    answers
                        .iter()
                        .filter_map(|(qid, answer)| {
                            answer.as_str().map(|text| (qid.clone(), text.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            ServerRequest::Clarify(ClarifyPrompt {
                request_id: id,
                session_id,
                questions,
                prefilled_answers,
            })
        }
        "sudo" => ServerRequest::Value(ValuePrompt {
            request_id: id,
            session_id,
            method: method.to_owned(),
            label: "sudo password".to_owned(),
            detail: params
                .get("command")
                .and_then(Value::as_str)
                .filter(|command| !command.trim().is_empty())
                .map(str::to_owned),
            env_var: None,
            masked: true,
            save_login: false,
        }),
        "secret" => {
            let env_var = string_field(params, "env_var");
            let prompt = string_field(params, "prompt");
            let label = if prompt.trim().is_empty() {
                if env_var.trim().is_empty() {
                    "secret value".to_owned()
                } else {
                    format!("secret value for {env_var}")
                }
            } else {
                prompt
            };
            ServerRequest::Value(ValuePrompt {
                request_id: id,
                session_id,
                method: method.to_owned(),
                label,
                detail: None,
                env_var: if env_var.trim().is_empty() {
                    None
                } else {
                    Some(env_var)
                },
                masked: true,
                save_login: false,
            })
        }
        "vault.unlock_prompt" => {
            let display_name = string_field(params, "display_name");
            ServerRequest::Value(ValuePrompt {
                request_id: id,
                session_id,
                method: method.to_owned(),
                label: if display_name.trim().is_empty() {
                    "vault master password".to_owned()
                } else {
                    format!("Unlock vault: {display_name}")
                },
                detail: None,
                env_var: None,
                masked: true,
                save_login: false,
            })
        }
        "vault.code" => {
            let site = string_field(params, "site");
            let hint = string_field(params, "hint");
            ServerRequest::Value(ValuePrompt {
                request_id: id,
                session_id,
                method: method.to_owned(),
                label: if site.trim().is_empty() {
                    "Verification code".to_owned()
                } else {
                    format!("Verification code for {site}")
                },
                detail: (!hint.trim().is_empty()).then_some(hint),
                env_var: None,
                masked: false,
                save_login: false,
            })
        }
        "vault.save_login" => {
            let site = string_field(params, "site");
            let origin = string_field(params, "origin");
            let target = if site.trim().is_empty() {
                origin.trim().to_owned()
            } else {
                site.trim().to_owned()
            };
            let detail = if !origin.trim().is_empty() && origin.trim() != target {
                Some(format!("origin: {}", origin.trim()))
            } else {
                None
            };
            ServerRequest::Value(ValuePrompt {
                request_id: id,
                session_id,
                method: method.to_owned(),
                label: if target.is_empty() {
                    "Save login".to_owned()
                } else {
                    format!("Save login for {target}")
                },
                detail,
                env_var: None,
                masked: false,
                save_login: true,
            })
        }
        _ => ServerRequest::Unsupported {
            id,
            method: method.to_owned(),
        },
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn u64_field(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

pub fn compact_args(args: &Option<Value>) -> String {
    let Some(args) = args else {
        return String::new();
    };
    let rendered = match args {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    truncate_chars(
        &rendered.split_whitespace().collect::<Vec<_>>().join(" "),
        100,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn battery_payload_normalizes_like_upstream_to_battery_info() {
        assert!(parse_battery_info(&Value::Null).is_none());
        let full = parse_battery_info(&json!({
            "available": true, "category": "warn", "percent": 44, "plugged": false
        }))
        .unwrap();
        assert_eq!(
            full,
            BatteryInfo {
                available: true,
                category: "warn".to_owned(),
                percent: Some(44),
                plugged: Some(false)
            }
        );
        let clamped = parse_battery_info(&json!({
            "available": true, "category": "purple", "percent": 142.7
        }))
        .unwrap();
        assert_eq!(clamped.percent, Some(100));
        assert_eq!(clamped.category, "dim");
        assert_eq!(clamped.plugged, None);
        let missing = parse_battery_info(&json!({"available": true, "category": "good"})).unwrap();
        assert_eq!(missing.percent, None);
    }

    #[test]
    fn prompt_cache_update_reads_top_level_nested_and_stored_window() {
        assert_eq!(
            parse_prompt_cache_update(&json!({"prompt_cache_warm_until": 120.5})),
            Some(Some(120.5))
        );
        assert_eq!(
            parse_prompt_cache_update(&json!({"usage": {"prompt_cache_warm_until": 60.0}})),
            Some(Some(60.0))
        );
        assert_eq!(
            parse_prompt_cache_update(&json!({"prompt_cache_warm_until": null})),
            Some(None)
        );
        assert_eq!(
            parse_prompt_cache_update(&json!({
                "prompt_cache": {"confidence": "proven", "estimated_until": 200.0}
            })),
            Some(Some(200.0))
        );
        assert_eq!(
            parse_prompt_cache_update(&json!({
                "prompt_cache": {"confidence": "unknown", "reason": "compacted"}
            })),
            Some(Some(0.0))
        );
        assert_eq!(
            parse_prompt_cache_update(&json!({
                "prompt_cache": {"confidence": "unknown", "reason": "unknown"}
            })),
            Some(None)
        );
        assert_eq!(parse_prompt_cache_update(&json!({"total": 3})), None);
        let parsed = parse_event_params(&json!({
            "type": "session.usage",
            "session_id": "s",
            "seq": 1,
            "payload": {"context_percent": 42, "prompt_cache_warm_until": 99.0}
        }))
        .unwrap();
        assert!(matches!(
            parsed,
            GatewayEvent::SessionUsage { prompt_cache: Some(Some(value)), .. } if value == 99.0
        ));
    }
}
