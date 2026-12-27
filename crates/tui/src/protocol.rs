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
    pub title: String,
    pub running: bool,
    pub version: String,
}

impl SessionInfo {
    pub fn from_value(value: &Value) -> Self {
        Self {
            model: string_field(value, "model"),
            provider: string_field(value, "provider"),
            cwd: string_field(value, "cwd"),
            title: string_field(value, "title"),
            running: value
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            version: string_field(value, "version"),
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
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionCreateResult {
    pub session_id: String,
    pub messages: Vec<TranscriptMessage>,
    pub info: SessionInfo,
    pub message_count: usize,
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
                .map(|row| SessionRow {
                    id: string_field(row, "id"),
                    title: string_field(row, "title"),
                    preview: string_field(row, "preview"),
                    started_at: row.get("started_at").and_then(Value::as_f64).unwrap_or(0.0),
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
                })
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
            "running now"
        } else if loop_state.deferred_by_goal {
            "deferred to the goal"
        } else {
            "scheduled"
        };
        Some(format!("↻ loop · {cadence} · {runs} · {when}"))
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
pub struct SubagentEntry {
    pub id: String,
    pub goal: String,
    pub status: String,
    pub model: String,
}

impl SubagentEntry {
    pub fn is_active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "running" | "queued" | "dispatched" | "finalizing"
        )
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
                    Some(SubagentEntry {
                        id,
                        goal: string_field(row, "goal"),
                        status: string_field(row, "status"),
                        model: string_field(row, "model"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolTrace {
    pub tool_id: String,
    pub name: String,
    pub status: ToolStatus,
    pub detail: Option<String>,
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
    },
    ToolComplete {
        session_id: Option<String>,
        seq: Option<u64>,
        tool_id: String,
        name: String,
        result_summary: Option<String>,
        blocked: bool,
    },
    MessageComplete {
        session_id: Option<String>,
        seq: Option<u64>,
        text: String,
        usage: Option<UsageSummary>,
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
            Self::Ready { .. } => None,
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
            | Self::StatusUpdate { session_id, .. }
            | Self::Unknown { session_id, .. } => session_id.as_deref(),
        }
    }

    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Ready { .. } => None,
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
        "tool.start" => GatewayEvent::ToolStart {
            session_id,
            seq,
            tool_id: string_field(payload, "tool_id"),
            name: string_field(payload, "name"),
        },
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
            }
        }
        "message.complete" => GatewayEvent::MessageComplete {
            session_id,
            seq,
            text: string_field(payload, "text"),
            usage: payload.get("usage").and_then(UsageSummary::from_value),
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
    /// Render one answer as the transcript shows it: multi-select JSON arrays
    /// become comma-joined choices and a blank answer is a skip.
    pub fn answer_text(question: &ClarifyQuestion, answer: Option<&String>) -> String {
        let Some(answer) = answer
            .map(|answer| answer.trim())
            .filter(|answer| !answer.is_empty())
        else {
            return "(skipped)".to_owned();
        };
        if question.multi_select
            && let Ok(Value::Array(values)) = serde_json::from_str::<Value>(answer)
        {
            let joined: Vec<String> = values
                .into_iter()
                .map(|value| match value {
                    Value::String(text) => text,
                    other => other.to_string(),
                })
                .collect();
            if !joined.is_empty() {
                return joined.join(", ");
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
