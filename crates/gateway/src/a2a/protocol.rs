//! A2A protocol helpers, ported from upstream `plugins/platforms/a2a/protocol.py`.
//! v1.0 Agent Cards, JSON-RPC framing, task lifecycle helpers, SSE event framing and an
//! in-memory scoped task store. Conversation JSONL persistence and the outbound client tools
//! are not ported in this slice.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

pub const PROTOCOL_VERSION: &str = "1.0";
pub const STATE_SUBMITTED: &str = "TASK_STATE_SUBMITTED";
pub const STATE_WORKING: &str = "TASK_STATE_WORKING";
pub const STATE_INPUT_REQUIRED: &str = "TASK_STATE_INPUT_REQUIRED";
pub const STATE_COMPLETED: &str = "TASK_STATE_COMPLETED";
pub const STATE_FAILED: &str = "TASK_STATE_FAILED";
pub const STATE_CANCELED: &str = "TASK_STATE_CANCELED";
pub const STATE_REJECTED: &str = "TASK_STATE_REJECTED";
pub const ROLE_USER: &str = "ROLE_USER";
pub const ROLE_AGENT: &str = "ROLE_AGENT";
pub const INPUT_REQUIRED_MARKER: &str = "[INPUT_REQUIRED]";
pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_TASK_NOT_FOUND: i64 = -32001;
pub const ERR_TASK_NOT_CANCELABLE: i64 = -32002;
pub const ERR_UNAUTHORIZED: i64 = -32050;
pub const ERR_RATE_LIMITED: i64 = -32051;
pub const ERR_UNTRUSTED_PEER: i64 = -32052;
pub const DEFAULT_MAX_PINGPONG: usize = 5;
pub const HARD_MAX_PINGPONG: usize = 20;
pub const RATE_LIMIT_DEFAULT: usize = 60;
pub const RATE_WINDOW_SECONDS: f64 = 60.0;
pub const MAX_TERMINAL_TASKS: usize = 500;

pub fn is_terminal(state: &str) -> bool {
    matches!(
        state,
        STATE_COMPLETED | STATE_FAILED | STATE_CANCELED | STATE_REJECTED
    )
}

/// ISO 8601 UTC timestamp with millisecond precision (v1.0).
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn build_agent_card(
    name: &str,
    url: &str,
    description: &str,
    skills: &[Value],
    streaming: bool,
    push_notifications: bool,
    auth_required: bool,
    tenant: &str,
) -> Value {
    let mut interface = json!({
        "url": url,
        "protocolBinding": "JSONRPC",
        "protocolVersion": PROTOCOL_VERSION,
    });
    if !tenant.is_empty() {
        interface["tenant"] = json!(tenant);
    }
    let mut card = json!({
        "name": name,
        "description": description,
        "url": url,
        "version": "1.0.0",
        "provider": {
            "organization": std::env::var("A2A_PROVIDER_ORG").unwrap_or_else(|_| "Hermes Agent".to_owned()),
            "url": std::env::var("A2A_PROVIDER_URL").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| url.to_owned()),
        },
        "supportedInterfaces": [interface],
        "capabilities": {
            "streaming": streaming,
            "pushNotifications": push_notifications,
            "stateTransitionHistory": false,
            "extendedAgentCard": false,
        },
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": skills,
    });
    if auth_required {
        card["securitySchemes"] = json!({"bearer": {"type": "http", "scheme": "bearer"}});
        card["security"] = json!([{"bearer": []}]);
    }
    card
}

pub fn skills_from_toolsets(toolsets: &[String]) -> Vec<Value> {
    let mut names: Vec<&String> = toolsets.iter().filter(|name| !name.trim().is_empty()).collect();
    names.sort();
    names.dedup();
    let skills: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let name = name.trim();
            json!({
                "id": format!("toolset.{name}"),
                "name": name,
                "description": format!("Hermes '{name}' capabilities"),
                "tags": [name],
            })
        })
        .collect();
    if skills.is_empty() {
        vec![json!({
            "id": "general",
            "name": "general",
            "description": "General-purpose conversational agent",
            "tags": ["general"],
        })]
    } else {
        skills
    }
}

pub fn jsonrpc_result(req_id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": req_id, "result": result})
}

pub fn jsonrpc_error(req_id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": code, "message": message},
    })
}

pub fn send_message_response(payload: &Value) -> Value {
    if payload.get("status").is_some() && payload.get("id").is_some() {
        json!({"task": payload})
    } else {
        json!({"message": payload})
    }
}

pub fn unwrap_send_message_response(result: &Value) -> Value {
    if let Some(task) = result.get("task").filter(|value| value.is_object()) {
        return task.clone();
    }
    if let Some(message) = result.get("message").filter(|value| value.is_object()) {
        return message.clone();
    }
    result.clone()
}

pub fn stream_task(task: &Value) -> Value {
    json!({"task": task})
}

pub fn new_task_id() -> String {
    format!("task-{}", &uuid::Uuid::new_v4().simple().to_string()[..16])
}

pub fn new_context_id() -> String {
    format!("ctx-{}", &uuid::Uuid::new_v4().simple().to_string()[..16])
}

pub fn message_context_id(scope: &str, message_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{scope}\0{message_id}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("ctx-{}", &hex[..16])
}

pub fn text_part(text: &str) -> Value {
    json!({"text": text, "mediaType": "text/plain"})
}

pub fn text_message(role: &str, text: &str, context_id: &str) -> Value {
    let mut message = json!({
        "role": role,
        "parts": [text_part(text)],
        "messageId": uuid::Uuid::new_v4().simple().to_string(),
    });
    if !context_id.is_empty() {
        message["contextId"] = json!(context_id);
    }
    message
}

fn file_note(name: &str, body: &str, media_type: &str) -> String {
    let label = if name.is_empty() {
        "[file]".to_owned()
    } else {
        format!("[file: {name}]")
    };
    format!(
        "{label} {body}{}",
        if media_type.is_empty() {
            String::new()
        } else {
            format!(" ({media_type})")
        }
    )
}

/// Concatenated text from A2A Message/Task/params parts (v1.0, v0.3 and legacy shapes).
pub fn extract_text(message_or_params: &Value) -> String {
    let message = message_or_params.get("message").unwrap_or(message_or_params);
    let Some(parts) = message.get("parts").and_then(Value::as_array) else {
        return String::new();
    };
    let mut chunks = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            continue;
        };
        let media = object
            .get("mediaType")
            .or_else(|| object.get("mimeType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            chunks.push(text.to_owned());
        } else if let Some(url) = object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        {
            let name = object
                .get("filename")
                .or_else(|| object.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            chunks.push(file_note(name, url, media));
        } else if let Some(file) = object.get("file").and_then(Value::as_object)
            && let Some(uri) = file.get("fileWithUri").and_then(Value::as_str)
        {
            let name = file.get("name").and_then(Value::as_str).unwrap_or("");
            let file_media = file
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or(media);
            chunks.push(file_note(name, uri, file_media));
        } else if let Some(raw) = object.get("raw").and_then(Value::as_str) {
            let name = object
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("");
            chunks.push(file_note(
                name,
                &format!("{} bytes base64-encoded", raw.len()),
                media,
            ));
        } else if let Some(data) = object.get("data") {
            let rendered = serde_json::to_string(data).unwrap_or_else(|_| "null".to_owned());
            chunks.push(format!(
                "[data ({})]\n{rendered}",
                if media.is_empty() {
                    "application/json"
                } else {
                    media
                }
            ));
        }
    }
    chunks.join("\n").trim().to_owned()
}

pub fn extract_message_id(params: &Value) -> String {
    params
        .get("message")
        .and_then(|message| message.get("messageId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub fn extract_context_id(params: &Value) -> String {
    let from_message = params
        .get("message")
        .and_then(|message| message.get("contextId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !from_message.is_empty() {
        return from_message.to_owned();
    }
    params
        .get("contextId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub fn build_task(task_id: &str, context_id: &str, state: &str, agent_text: &str) -> Value {
    let mut task = json!({
        "id": task_id,
        "contextId": context_id,
        "status": {"state": state, "timestamp": now_iso()},
    });
    if !agent_text.is_empty() {
        task["status"]["message"] = text_message(ROLE_AGENT, agent_text, context_id);
        if state == STATE_COMPLETED {
            task["artifacts"] = json!([{
                "artifactId": uuid::Uuid::new_v4().simple().to_string(),
                "parts": [text_part(agent_text)],
            }]);
        }
    }
    task
}

pub fn status_update(task_id: &str, context_id: &str, state: &str, text: &str) -> Value {
    let mut status = json!({"state": state, "timestamp": now_iso()});
    if !text.is_empty() {
        status["message"] = text_message(ROLE_AGENT, text, context_id);
    }
    json!({
        "statusUpdate": {"taskId": task_id, "contextId": context_id, "status": status}
    })
}

pub fn artifact_update(task_id: &str, context_id: &str, text: &str) -> Value {
    let artifact = json!({
        "artifactId": uuid::Uuid::new_v4().simple().to_string(),
        "parts": [text_part(text)],
    });
    json!({
        "artifactUpdate": {"taskId": task_id, "contextId": context_id, "artifact": artifact}
    })
}

pub fn sse_data(payload: &Value, req_id: Option<&Value>) -> String {
    let envelope = match req_id {
        Some(id) => jsonrpc_result(id, payload.clone()),
        None => payload.clone(),
    };
    format!("data: {}\n\n", envelope)
}

pub fn sse_done() -> String {
    ": done\n\n".to_owned()
}

pub fn max_pingpong_turns(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_PINGPONG)
        .clamp(1, HARD_MAX_PINGPONG)
}

pub struct TurnTracker {
    turns: Mutex<HashMap<String, (usize, Instant)>>,
}

impl Default for TurnTracker {
    fn default() -> Self {
        Self {
            turns: Mutex::new(HashMap::new()),
        }
    }
}

impl TurnTracker {
    pub fn track(&self, context_id: &str) -> usize {
        let mut turns = self
            .turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        turns.retain(|_, (_, seen)| now.duration_since(*seen) <= Duration::from_secs(3600));
        let entry = turns.entry(context_id.to_owned()).or_insert((0, now));
        entry.0 += 1;
        entry.1 = now;
        entry.0
    }

    pub fn reset(&self, context_id: &str) {
        self.turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(context_id);
    }
}

pub struct RateLimiter {
    limit: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimiter {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            window: Duration::from_secs_f64(RATE_WINDOW_SECONDS),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn allow(&self, identity: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = buckets.entry(identity.to_owned()).or_default();
        while bucket
            .front()
            .is_some_and(|seen| now.duration_since(*seen) > self.window)
        {
            bucket.pop_front();
        }
        if bucket.len() >= self.limit {
            return false;
        }
        bucket.push_back(now);
        true
    }
}

#[derive(Default)]
pub struct Metrics {
    pub inbound_total: u64,
    pub outbound_total: u64,
    pub streams_started: u64,
    pub push_sent: u64,
    pub push_failed: u64,
    pub tasks_completed: u64,
    pub tasks_failed: u64,
    pub anti_loop_triggers: u64,
    pub rate_limit_triggers: u64,
    pub started: Option<Instant>,
}

impl Metrics {
    pub fn snapshot(&self) -> Value {
        let uptime = self.started.map_or(0.0, |start| start.elapsed().as_secs_f64());
        json!({
            "uptime_seconds": (uptime * 10.0).round() / 10.0,
            "inbound_total": self.inbound_total,
            "outbound_total": self.outbound_total,
            "streams_started": self.streams_started,
            "push_sent": self.push_sent,
            "push_failed": self.push_failed,
            "tasks_completed": self.tasks_completed,
            "tasks_failed": self.tasks_failed,
            "anti_loop_triggers": self.anti_loop_triggers,
            "rate_limit_triggers": self.rate_limit_triggers,
            "avg_latency_ms": 0.0,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TaskRecord {
    pub task_id: String,
    pub context_id: String,
    pub peer: String,
    pub agent_slug: String,
    pub tenant: String,
    pub input_id: String,
    pub state: String,
    pub reply: String,
    pub created_at: Instant,
    pub created_iso: String,
    pub push_url: String,
    pub push_config_id: String,
}

#[derive(Default)]
pub struct TaskStore {
    tasks: Mutex<VecDeque<TaskRecord>>,
}

impl TaskStore {
    fn in_scope(record: &TaskRecord, agent_slug: &str, tenant: &str) -> bool {
        !((!agent_slug.is_empty() && record.agent_slug != agent_slug)
            || (!tenant.is_empty() && record.tenant != tenant))
    }

    pub fn create(
        &self,
        task_id: &str,
        context_id: &str,
        peer: &str,
        agent_slug: &str,
        tenant: &str,
        input_id: &str,
    ) -> TaskRecord {
        let record = TaskRecord {
            task_id: task_id.to_owned(),
            context_id: context_id.to_owned(),
            peer: peer.to_owned(),
            agent_slug: agent_slug.to_owned(),
            tenant: tenant.to_owned(),
            input_id: input_id.to_owned(),
            state: STATE_SUBMITTED.to_owned(),
            reply: String::new(),
            created_at: Instant::now(),
            created_iso: now_iso(),
            push_url: String::new(),
            push_config_id: String::new(),
        };
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.push_back(record.clone());
        while tasks
            .iter()
            .filter(|task| is_terminal(&task.state))
            .count()
            > MAX_TERMINAL_TASKS
        {
            if let Some(position) = tasks.iter().position(|task| is_terminal(&task.state)) {
                tasks.remove(position);
            } else {
                break;
            }
        }
        record
    }

    pub fn set_state(&self, task_id: &str, state: &str) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = tasks.iter_mut().find(|record| record.task_id == task_id)
            && !is_terminal(&record.state)
        {
            record.state = state.to_owned();
        }
    }

    pub fn complete(&self, task_id: &str, state: &str, reply: &str) -> Option<TaskRecord> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = tasks
            .iter_mut()
            .find(|record| record.task_id == task_id)?;
        if is_terminal(&record.state) {
            return None;
        }
        record.state = state.to_owned();
        record.reply = reply.to_owned();
        Some(record.clone())
    }

    pub fn get(&self, task_id: &str, agent_slug: &str, tenant: &str) -> Option<TaskRecord> {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|record| record.task_id == task_id && Self::in_scope(record, agent_slug, tenant))
            .cloned()
    }

    pub fn list(
        &self,
        context_id: &str,
        state: &str,
        page_size: usize,
        offset: usize,
        agent_slug: &str,
        tenant: &str,
    ) -> (Vec<TaskRecord>, usize, usize) {
        let page_size = page_size.clamp(1, 100);
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let records: Vec<TaskRecord> = tasks
            .iter()
            .rev()
            .filter(|record| {
                Self::in_scope(record, agent_slug, tenant)
                    && (context_id.is_empty() || record.context_id == context_id)
                    && (state.is_empty() || record.state == state)
            })
            .cloned()
            .collect();
        let total = records.len();
        let page: Vec<TaskRecord> = records
            .into_iter()
            .skip(offset)
            .take(page_size)
            .collect();
        let next = if offset + page_size < total {
            offset + page_size
        } else {
            0
        };
        (page, next, total)
    }

    pub fn set_push_config(
        &self,
        task_id: &str,
        url: &str,
        agent_slug: &str,
        tenant: &str,
    ) -> Option<Value> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = tasks
            .iter_mut()
            .find(|record| record.task_id == task_id && Self::in_scope(record, agent_slug, tenant))?;
        record.push_url = url.to_owned();
        record.push_config_id = format!("cfg-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        Some(push_config_view(record))
    }

    pub fn get_push_config(
        &self,
        task_id: &str,
        config_id: &str,
        agent_slug: &str,
        tenant: &str,
    ) -> Option<Value> {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = tasks.iter().find(|record| {
            record.task_id == task_id
                && Self::in_scope(record, agent_slug, tenant)
                && !record.push_url.is_empty()
                && (config_id.is_empty() || record.push_config_id == config_id)
        })?;
        Some(push_config_view(record))
    }

    pub fn list_push_configs(&self, task_id: &str, agent_slug: &str, tenant: &str) -> Vec<Value> {
        self.get_push_config(task_id, "", agent_slug, tenant)
            .into_iter()
            .collect()
    }

    pub fn delete_push_config(
        &self,
        task_id: &str,
        config_id: &str,
        agent_slug: &str,
        tenant: &str,
    ) -> bool {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = tasks.iter_mut().find(|record| {
            record.task_id == task_id
                && Self::in_scope(record, agent_slug, tenant)
                && !record.push_url.is_empty()
                && (config_id.is_empty() || record.push_config_id == config_id)
        }) else {
            return false;
        };
        record.push_url.clear();
        record.push_config_id.clear();
        true
    }

    pub fn pop_push_url(&self, task_id: &str) -> String {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = tasks.iter_mut().find(|record| record.task_id == task_id) else {
            return String::new();
        };
        std::mem::take(&mut record.push_url)
    }

    pub fn to_task(record: &TaskRecord, include_artifacts: bool) -> Value {
        let mut task = build_task(
            &record.task_id,
            &record.context_id,
            &record.state,
            &record.reply,
        );
        if !include_artifacts && let Some(object) = task.as_object_mut() {
            object.remove("artifacts");
        }
        task
    }

    pub fn fail_orphans(&self, timeout_seconds: f64, exclude: &[String]) -> Vec<String> {
        let mut failed = Vec::new();
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in tasks.iter_mut() {
            if !is_terminal(&record.state)
                && !exclude.contains(&record.task_id)
                && record.created_at.elapsed().as_secs_f64() > timeout_seconds
            {
                record.state = STATE_FAILED.to_owned();
                record.reply = "[task orphaned — no reply produced]".to_owned();
                failed.push(record.task_id.clone());
            }
        }
        failed
    }
}

fn push_config_view(record: &TaskRecord) -> Value {
    json!({
        "configId": record.push_config_id,
        "taskId": record.task_id,
        "createdAt": record.created_iso,
        "pushNotificationConfig": {"url": record.push_url},
    })
}
