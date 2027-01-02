//! Bounded delegated subagent runtime: child turns, depth/concurrency/budget limits,
//! cancellation, output-schema validation, result aggregation and summary budgeting.
//!
//! This is the runtime half of upstream `agent/subagents/` at
//! `403e21026342e4fb5856fee10926213e10b9e678`, scoped to joined (synchronous)
//! delegations. Host concerns (building the child model/tools/session on the parent's
//! route and persisting lineage) sit behind [`SubagentHost`] and are implemented by the
//! tools crate so the CLI and gateway share one host.

mod auto_resume;
mod background;
mod delivery;
mod live_log;
mod stall;

pub use auto_resume::{
    AUTO_RESUME_MESSAGE, AutoResumePolicy, AutoResumeReport, DEFAULT_DEADLINE_MINUTES,
    MAX_AUTO_ATTEMPTS,
};
pub use background::{
    BackgroundChildActivity, BackgroundDispatchOptions, BackgroundResumeSpec, BackgroundRunRequest,
    BackgroundSubagentRegistry, BackgroundSubagentRunner, CompletionDelivery, HostBackgroundRunner,
    NoticeLifecycleDelivery, RecordingDelivery, SPAWN_PAUSED_ERROR, SubagentJournal,
    SubagentStatusRecord,
};
pub use delivery::{
    DELEGATION_CLAIM_STALE_SECONDS, DELEGATION_MAX_DELIVERY_ATTEMPTS,
    DELEGATION_ORPHAN_STALE_SECONDS, DELEGATION_REPLAY_MAX_AGE_SECONDS, DELIVERY_DELIVERED,
    DELIVERY_DROPPED, DELIVERY_PENDING, DeliveryOutcome, SubagentCompletionRecord,
    is_interim_delegation_event,
};
pub use live_log::{LiveTranscriptWriter, live_transcript_root, read_tail_path};
pub use stall::{
    STALE_IDLE_SECONDS, STALE_IN_TOOL_SECONDS, STALL_GRACE_SECONDS, StallConfig, StallContext,
    StallSweepReport,
};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::compaction::CompactionPolicy;
use crate::pricing;
use crate::{
    AdapterError, Model, Session, SteerQueue, ToolDispatcher, TurnError, TurnInput, TurnLimits,
    run_turn_steered,
};

pub const DEFAULT_MAX_ITERATIONS: usize = 250;
pub const DEFAULT_MAX_CONCURRENT_CHILDREN: usize = 10;
pub const DEFAULT_MAX_SPAWN_DEPTH: u32 = 1;
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 24_000;
pub const MAX_TASK_IMAGES: usize = 8;

/// Delegation limits and policy knobs (`delegation.*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationLimits {
    pub max_iterations: usize,
    pub max_concurrent_children: usize,
    pub max_spawn_depth: u32,
    pub orchestrator_enabled: bool,
    /// Total wall-clock budget for a child turn (`None` keeps only parent cancellation).
    pub child_timeout: Option<Duration>,
    /// Per-summary character ceiling; `0` disables trimming.
    pub max_summary_chars: usize,
    pub independent_completions: bool,
}

impl Default for DelegationLimits {
    fn default() -> Self {
        Self {
            max_iterations: DEFAULT_MAX_ITERATIONS,
            max_concurrent_children: DEFAULT_MAX_CONCURRENT_CHILDREN,
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            orchestrator_enabled: true,
            child_timeout: None,
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            independent_completions: false,
        }
    }
}

/// A child's depth-derived role (`orchestrator` only while depth remains).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentRole {
    Leaf,
    Orchestrator,
}

impl SubagentRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leaf => "leaf",
            Self::Orchestrator => "orchestrator",
        }
    }
}

/// One normalized task from a `delegate_task` call.
#[derive(Clone, Debug)]
pub struct SubagentTask {
    pub goal: String,
    pub context: Option<String>,
    pub output_schema: Option<Value>,
    pub images: Vec<String>,
    pub group: Option<String>,
}

/// Everything the host needs to construct one child agent.
pub struct ChildRequest {
    pub task_index: usize,
    pub depth: u32,
    pub role: SubagentRole,
    pub subagent_id: String,
    pub parent_session_id: Option<String>,
    pub parent_model: Option<String>,
    pub goal: String,
    pub context: Option<String>,
    pub output_schema: Option<Value>,
    pub images: Vec<String>,
    pub system_prompt: String,
    pub max_iterations: usize,
    /// `Some(child_session_id)` when `action='continue'` rebuilds a finished child on its
    /// existing session; `None` spawns a fresh child session.
    pub resume_session_id: Option<String>,
}

/// Per-task execution options for the shared child runner.
#[derive(Clone, Copy, Default)]
pub struct TaskRunOptions<'a> {
    /// Override for the generated `sa-<index>-...` id (background/continue reuse it).
    pub subagent_id: Option<&'a str>,
    /// Existing child session to resume (`action='continue'`).
    pub resume_session_id: Option<&'a str>,
    /// Live steering queue drained by the child turn after each tool batch.
    pub steer: Option<&'a SteerQueue>,
    /// Live activity counters exposed to a registry snapshot.
    pub activity: Option<&'a BackgroundChildActivity>,
    /// Append-only live transcript writer.
    pub transcript: Option<&'a LiveTranscriptWriter>,
}

/// A constructed child: its model, scoped tool dispatcher and own durable session.
pub struct ChildAgent {
    pub model: Box<dyn Model>,
    pub tools: Box<dyn ToolDispatcher>,
    pub session: Box<dyn Session>,
    pub model_name: Option<String>,
    pub provider: Option<String>,
}

/// Host facade implemented by the tools crate: builds children on the inherited or
/// pinned route, scopes their toolsets/workspace, persists lineage and spills summaries.
#[async_trait]
pub trait SubagentHost: Send + Sync {
    fn limits(&self) -> DelegationLimits;
    fn depth(&self) -> u32;
    fn parent_session_id(&self) -> Option<String>;
    fn parent_model(&self) -> Option<String>;
    fn workspace_path(&self) -> Option<String>;
    fn child_compaction(&self) -> Option<CompactionPolicy> {
        None
    }
    fn set_parent_session_id(&self, _session_id: &str) {}
    /// Update the parent owner/session key used for background-process handoff targets.
    fn set_process_parent(&self, _parent_owner: &str, _parent_session_key: &str) {}
    /// Routing key for background-delegation completion events (gateway route key or session id).
    fn background_session_key(&self) -> Option<String> {
        self.parent_session_id()
    }
    /// Whether children of this host may dispatch background delegation (set by hosts that
    /// install a registry; used by nested orchestrators).
    fn set_background_enabled(&self, _enabled: bool) {}
    fn background_enabled(&self) -> bool {
        false
    }
    /// Optional isolated-worktree result payload (and teardown), keyed by subagent id.
    fn child_worktree_report(&self, _subagent_id: &str) -> Value {
        Value::Object(Default::default())
    }
    fn release_child_worktree(&self, _subagent_id: &str) {}
    /// Background-process accounting attached to a finished child result before teardown.
    fn child_process_report(&self, _subagent_id: &str) -> Value {
        Value::Object(Default::default())
    }
    /// Kill processes the child still owns after its result was recorded.
    fn release_child_processes(&self, _subagent_id: &str) {}
    fn spill_summary(&self, _task_index: usize, _summary: &str) -> Option<String> {
        None
    }
    /// Invoke one lifecycle hook (`subagent_start` / `subagent_stop`) across the host's hook
    /// chain; default hosts without hooks return no results.
    async fn invoke_hook(&self, _name: &str, _payload: Value) -> Vec<Value> {
        Vec::new()
    }
    /// Current parent turn id reported to `subagent_start` / `subagent_stop` (empty when unknown).
    fn parent_turn_id(&self) -> String {
        String::new()
    }
    /// Parent subagent id for nested orchestrators (empty for a root parent).
    fn parent_subagent_id(&self) -> String {
        String::new()
    }
    async fn spawn(&self, request: ChildRequest) -> Result<ChildAgent, AdapterError>;
}

/// Run a validated batch of tasks and return the combined model-facing JSON object.
pub async fn run_delegation(
    host: Arc<dyn SubagentHost>,
    tasks: Vec<SubagentTask>,
    cancel: CancellationToken,
) -> Result<Value, String> {
    if tasks.is_empty() {
        return Err("No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...] — one entry per subagent (a single task is a one-entry array).".to_owned());
    }
    let limits = host.limits();
    let depth = host.depth();
    if depth >= limits.max_spawn_depth {
        return Err(format!(
            "Delegation depth limit reached (depth={depth}, max_spawn_depth={}). Raise delegation.max_spawn_depth in config.yaml if deeper nesting is required (no hard ceiling, but each level multiplies API cost).",
            limits.max_spawn_depth
        ));
    }
    if tasks.len() > limits.max_concurrent_children {
        return Err(format!(
            "Too many tasks: {} provided, but max_concurrent_children is {}. Either reduce the task count, split into multiple delegate_task calls, or increase delegation.max_concurrent_children in config.yaml.",
            tasks.len(),
            limits.max_concurrent_children
        ));
    }
    let started = Instant::now();
    let mut set: JoinSet<(usize, Value)> = JoinSet::new();
    let total = tasks.len();
    for (task_index, task) in tasks.into_iter().enumerate() {
        let host = Arc::clone(&host);
        let cancel = cancel.clone();
        let limits = limits.clone();
        set.spawn(async move {
            let entry = run_one_task(
                host,
                task_index,
                task,
                limits,
                cancel,
                TaskRunOptions::default(),
            )
            .await;
            (task_index, entry)
        });
    }
    let mut results: Vec<(usize, Value)> = Vec::with_capacity(total);
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((index, entry)) => results.push((index, entry)),
            Err(error) => {
                let index = results.len();
                results.push((
                    index,
                    json!({
                        "task_index": index,
                        "status": "error",
                        "summary": null,
                        "error": format!("Subagent task failed: {error}"),
                        "api_calls": 0,
                        "duration_seconds": 0.0,
                        "exit_reason": "error",
                        "truncated": false,
                        "tokens": {"input": 0, "output": 0},
                        "tool_trace": [],
                        "cost_usd": 0.0,
                        "cost_status": "unknown",
                    }),
                ));
            }
        }
    }
    results.sort_by_key(|(index, _)| *index);
    let total_duration = round2(started.elapsed().as_secs_f64());
    Ok(json!({
        "results": results.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        "total_duration_seconds": total_duration,
    }))
}

fn round2(seconds: f64) -> f64 {
    (seconds * 100.0).round() / 100.0
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

/// Execute one validated task (used by background dispatch/continue as well as the joined path).
#[allow(clippy::too_many_arguments)]
pub async fn run_delegation_task(
    host: Arc<dyn SubagentHost>,
    task_index: usize,
    task: SubagentTask,
    limits: DelegationLimits,
    cancel: CancellationToken,
    options: TaskRunOptions<'_>,
) -> Value {
    run_one_task(host, task_index, task, limits, cancel, options).await
}

async fn run_one_task(
    host: Arc<dyn SubagentHost>,
    task_index: usize,
    task: SubagentTask,
    limits: DelegationLimits,
    cancel: CancellationToken,
    options: TaskRunOptions<'_>,
) -> Value {
    let started = Instant::now();
    let child_depth = host.depth() + 1;
    let role = if limits.orchestrator_enabled && child_depth < limits.max_spawn_depth {
        SubagentRole::Orchestrator
    } else {
        SubagentRole::Leaf
    };
    let subagent_id = options.subagent_id.map(str::to_owned).unwrap_or_else(|| {
        format!(
            "sa-{task_index}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        )
    });
    let system_prompt = build_child_system_prompt(
        host.workspace_path().as_deref(),
        role,
        limits.max_spawn_depth,
        child_depth,
    );
    let context = match &task.output_schema {
        Some(schema) => Some(append_output_contract(task.context.as_deref(), schema)),
        None => task.context.clone(),
    };
    let request = ChildRequest {
        task_index,
        depth: child_depth,
        role,
        subagent_id: subagent_id.clone(),
        parent_session_id: host.parent_session_id(),
        parent_model: host.parent_model(),
        goal: task.goal.clone(),
        context: context.clone(),
        output_schema: task.output_schema.clone(),
        images: task.images.clone(),
        system_prompt: system_prompt.clone(),
        max_iterations: limits.max_iterations.max(1),
        resume_session_id: options.resume_session_id.map(str::to_owned),
    };
    let spawn_started = Instant::now();
    let mut agent = match host.spawn(request).await {
        Ok(agent) => agent,
        Err(error) => {
            return json!({
                "task_index": task_index,
                "status": "error",
                "summary": null,
                "error": error.to_string(),
                "api_calls": 0,
                "duration_seconds": round2(spawn_started.elapsed().as_secs_f64()),
                "exit_reason": "error",
                "truncated": false,
                "tokens": {"input": 0, "output": 0},
                "tool_trace": [],
                "cost_usd": 0.0,
                "cost_status": "unknown",
                "subagent_id": subagent_id,
            });
        }
    };

    let child_session_id = agent.session.id().as_str().to_owned();
    let parent_session_id = host.parent_session_id();
    let parent_turn_id = host.parent_turn_id();
    let parent_subagent_id = host.parent_subagent_id();
    let child_role = role.as_str();
    let _ = host
        .invoke_hook(
            "subagent_start",
            json!({
                "parent_session_id": parent_session_id,
                "parent_turn_id": parent_turn_id,
                "parent_subagent_id": parent_subagent_id,
                "child_session_id": child_session_id,
                "child_subagent_id": subagent_id,
                "child_role": child_role,
                "child_goal": task.goal,
            }),
        )
        .await;
    let model_name = agent.model_name.clone();
    if let Some(activity) = options.activity {
        activity.set_child_session_id(&child_session_id);
    }
    let billing = agent.model.billing_route();
    let mut usage = TokenUsage::default();
    let mut message = child_task_message(&task.goal, context.as_deref());
    if !task.images.is_empty() {
        let mut hints = String::new();
        for image in &task.images {
            if image.starts_with("http://")
                || image.starts_with("https://")
                || image.starts_with("data:image/")
            {
                hints.push_str(&format!("\n[Image attached: {image}]"));
            } else {
                hints.push_str(&format!("\n[Image attached at: {image}]"));
            }
        }
        hints.push_str("\nUse vision_analyze to inspect these images.");
        message.push_str(&hints);
    }
    let child_cancel = cancel.child_token();
    let turn = run_child_turn(
        &mut *agent.session,
        &mut *agent.model,
        &*agent.tools,
        message,
        child_cancel.clone(),
        &limits,
        host.child_compaction(),
        &mut usage,
        options.steer,
        options.activity,
        options.transcript,
    )
    .await;

    let mut messages = agent.session.load().await.unwrap_or_default();
    let mut schema_outcome: Option<SchemaOutcome> = None;
    let mut status;
    let mut exit_reason;
    let mut summary;
    let mut error: Option<String> = None;
    match turn {
        Ok(response) => {
            status = "completed";
            exit_reason = "completed";
            summary = response;
        }
        Err(TurnError::Budget) => {
            exit_reason = "max_iterations";
            let partial = last_assistant_text(&messages);
            if usable_summary(&partial) {
                status = "completed";
                summary = partial;
            } else {
                status = "failed";
                summary = partial;
                error = Some("Subagent did not produce a response.".to_owned());
            }
        }
        Err(TurnError::Cancelled) => {
            status = "interrupted";
            exit_reason = "interrupted";
            let partial = last_assistant_text(&messages);
            summary = if partial.is_empty() {
                "Operation interrupted.".to_owned()
            } else {
                partial
            };
            error = Some("Operation interrupted.".to_owned());
        }
        Err(TurnError::Deadline) => {
            status = "timeout";
            exit_reason = "timeout";
            summary = last_assistant_text(&messages);
            let seconds = limits
                .child_timeout
                .map(|timeout| timeout.as_secs_f64())
                .unwrap_or_default();
            error = Some(format!(
                "Subagent timed out after {seconds}s (delegation.child_timeout_seconds)."
            ));
        }
        Err(other) => {
            status = "failed";
            exit_reason = "error";
            summary = last_assistant_text(&messages);
            error = Some(other.to_string());
        }
    }

    if let Some(schema) = &task.output_schema
        && !matches!(status, "interrupted" | "timeout" | "error")
    {
        let mut outcome = validate_output(&summary, schema);
        if !outcome.valid && !summary.trim().is_empty() {
            let retry = append_output_contract(Some(&build_retry_message(&outcome.errors)), schema);
            let retry_turn = run_child_turn(
                &mut *agent.session,
                &mut *agent.model,
                &*agent.tools,
                retry,
                child_cancel,
                &limits,
                host.child_compaction(),
                &mut usage,
                options.steer,
                options.activity,
                options.transcript,
            )
            .await;
            outcome.retries = 1;
            if let Ok(text) = retry_turn {
                if !text.trim().is_empty() {
                    summary = text;
                    status = "completed";
                    exit_reason = "completed";
                    error = None;
                }
                outcome = validate_output(&summary, schema);
                outcome.retries = 1;
            }
            messages = agent.session.load().await.unwrap_or_default();
        }
        schema_outcome = Some(outcome);
    }

    let api_calls = messages
        .iter()
        .filter(|message| {
            matches!(
                message,
                Message::Assistant { .. } | Message::AssistantToolCalls { .. }
            )
        })
        .count();
    let tool_trace = build_tool_trace(&messages);
    let record = pricing::usage_record(billing.as_ref(), usage);
    let cost_usd = record.estimated_cost_usd.unwrap_or(0.0);
    let mut entry = Map::new();
    entry.insert("task_index".to_owned(), json!(task_index));
    entry.insert("status".to_owned(), json!(status));
    entry.insert("summary".to_owned(), json!(summary));
    entry.insert("api_calls".to_owned(), json!(api_calls));
    entry.insert(
        "duration_seconds".to_owned(),
        json!(round2(started.elapsed().as_secs_f64())),
    );
    entry.insert("model".to_owned(), json!(model_name));
    entry.insert("exit_reason".to_owned(), json!(exit_reason));
    entry.insert(
        "truncated".to_owned(),
        json!(exit_reason == "max_iterations"),
    );
    entry.insert(
        "tokens".to_owned(),
        json!({
            "input": usage
                .input_tokens
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens),
            "output": usage.output_tokens,
        }),
    );
    entry.insert("tool_trace".to_owned(), Value::Array(tool_trace));
    entry.insert("cost_usd".to_owned(), json!(round6(cost_usd)));
    entry.insert(
        "cost_status".to_owned(),
        json!(record.cost_status.as_deref().unwrap_or("unknown")),
    );
    entry.insert("subagent_id".to_owned(), json!(subagent_id));
    if let Some(error) = error {
        entry.insert("error".to_owned(), json!(error));
    }
    if let Some(outcome) = schema_outcome {
        entry.insert("schema_valid".to_owned(), json!(outcome.valid));
        if outcome.retries > 0 {
            entry.insert("schema_retries".to_owned(), json!(outcome.retries));
        }
        if !outcome.valid && !outcome.errors.is_empty() {
            entry.insert("schema_errors".to_owned(), json!(outcome.errors));
        }
        if !outcome.valid && usable_summary(&summary) {
            entry.insert(
                "schema_note".to_owned(),
                json!(format!(
                    "Final answer does not satisfy the declared output_schema{}; `summary` is the child's raw, UNVALIDATED final text — extract what you need from it yourself (see schema_errors) rather than re-running the task.",
                    if outcome.retries > 0 { " (after 1 retry)" } else { "" }
                )),
            );
        }
    }
    let mut entry = Value::Object(entry);
    trim_summary(
        &mut entry,
        task_index,
        host.as_ref(),
        limits.max_summary_chars,
    );
    // Name handed-off, leftover and unread background processes on the result before teardown:
    // handed-off processes now belong to the parent; anything else still running is killed.
    if let Some(report) = host.child_process_report(&subagent_id).as_object()
        && let Some(map) = entry.as_object_mut()
    {
        for (key, value) in report {
            map.insert(key.clone(), value.clone());
        }
    }
    // Drop the child agent before finalizing the worktree: its workspace handle keeps the
    // directory open, which prevents `git worktree remove` on Windows while the handle is live.
    drop(agent);
    if let Some(report) = host.child_worktree_report(&subagent_id).as_object()
        && let Some(map) = entry.as_object_mut()
    {
        for (key, value) in report {
            map.insert(key.clone(), value.clone());
        }
    }
    let tool_call_history = subagent_stop_tool_call_history(
        entry
            .get("tool_trace")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    );
    let child_summary = entry.get("summary").cloned().unwrap_or(Value::Null);
    let child_status = entry.get("status").cloned().unwrap_or(Value::Null);
    let duration_ms = entry
        .get("duration_seconds")
        .and_then(Value::as_f64)
        .map(|seconds| (seconds.max(0.0) * 1000.0) as u64)
        .unwrap_or(0);
    let _ = host
        .invoke_hook(
            "subagent_stop",
            json!({
                "parent_session_id": parent_session_id,
                "parent_turn_id": parent_turn_id,
                "child_session_id": child_session_id,
                "child_role": child_role,
                "child_summary": child_summary,
                "child_status": child_status,
                "tool_call_history": tool_call_history,
                "duration_ms": duration_ms,
            }),
        )
        .await;
    host.release_child_processes(&subagent_id);
    host.release_child_worktree(&subagent_id);
    entry
}

/// Detached metadata-only tool history for `subagent_stop` (`_subagent_stop_tool_call_history`).
fn subagent_stop_tool_call_history(tool_trace: &[Value]) -> Vec<Value> {
    let mut history = Vec::new();
    for item in tool_trace {
        let Some(object) = item.as_object() else {
            continue;
        };
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .map(|status| status.trim().to_ascii_lowercase())
            .filter(|status| matches!(status.as_str(), "ok" | "error"))
            .unwrap_or_else(|| "unknown".to_owned());
        let input_summary = object
            .get("input_summary")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let keys = input_summary
            .get("argument_keys")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .take(64)
                    .map(|key| json!(key.chars().take(128).collect::<String>()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let targets = input_summary
            .get("targets")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let byte_count =
            |key: &str| -> u64 { object.get(key).and_then(Value::as_u64).unwrap_or_default() };
        history.push(json!({
            "tool_name": object
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .chars()
                .take(256)
                .collect::<String>(),
            "tool_input": {
                "argument_keys": keys,
                "targets": targets,
            },
            "input_bytes": byte_count("args_bytes"),
            "output_bytes": byte_count("result_bytes"),
            "status": status,
        }));
    }
    history
}

fn usable_summary(summary: &str) -> bool {
    !summary.is_empty() && summary.trim() != "(empty)"
}

#[allow(clippy::too_many_arguments)]
async fn run_child_turn(
    session: &mut dyn Session,
    model: &mut dyn Model,
    tools: &dyn ToolDispatcher,
    message: String,
    cancel: CancellationToken,
    limits: &DelegationLimits,
    compaction: Option<CompactionPolicy>,
    total_usage: &mut TokenUsage,
    steer: Option<&SteerQueue>,
    activity: Option<&BackgroundChildActivity>,
    transcript: Option<&LiveTranscriptWriter>,
) -> Result<String, TurnError> {
    let (sender, mut receiver) = mpsc::channel(64);
    let drain = async move {
        let mut usage = TokenUsage::default();
        while let Some(event) = receiver.recv().await {
            match event {
                TurnEvent::Usage { counts } => {
                    usage = usage.merge(counts);
                    if let Some(activity) = activity {
                        activity.touch();
                    }
                }
                TurnEvent::ToolStarted { name, .. } => {
                    if let Some(activity) = activity {
                        activity.tool_started(&name);
                    }
                    if let Some(transcript) = transcript {
                        transcript.tool_start(&name, None);
                    }
                }
                TurnEvent::Text { delta } => {
                    if let Some(activity) = activity {
                        activity.touch();
                    }
                    if let Some(transcript) = transcript {
                        transcript.add_stream_delta(&delta);
                    }
                }
                TurnEvent::Reasoning { .. } => {
                    if let Some(activity) = activity {
                        activity.touch();
                    }
                }
                TurnEvent::ToolFinished { .. } | TurnEvent::ToolBlocked { .. } => {
                    if let Some(activity) = activity {
                        activity.tool_finished();
                    }
                }
                TurnEvent::Committed { .. } => {}
            }
        }
        usage
    };
    let timeout = limits
        .child_timeout
        .unwrap_or_else(|| Duration::from_secs(365 * 24 * 60 * 60));
    let turn = run_turn_steered(
        session,
        model,
        tools,
        TurnInput::New(message),
        sender,
        cancel,
        TurnLimits {
            max_model_calls: limits.max_iterations.max(1),
            timeout,
            compaction,
            max_input_tokens: None,
        },
        steer,
    );
    let (result, usage) = tokio::join!(turn, drain);
    if let Some(transcript) = transcript {
        transcript.flush_stream();
    }
    *total_usage = total_usage.merge(usage);
    result.map(|committed| committed.response)
}

fn last_assistant_text(messages: &[Message]) -> String {
    for message in messages.iter().rev() {
        match message {
            Message::Assistant { content, .. } if !content.trim().is_empty() => {
                return content.clone();
            }
            Message::AssistantToolCalls {
                content: Some(content),
                ..
            } if !content.trim().is_empty() => {
                return content.clone();
            }
            _ => {}
        }
    }
    String::new()
}

fn child_task_message(goal: &str, context: Option<&str>) -> String {
    match context.map(str::trim).filter(|context| !context.is_empty()) {
        Some(context) => format!("CONTEXT:\n{context}\n\nTASK:\n{goal}"),
        None => goal.to_owned(),
    }
}

/// Focused child system prompt, matching upstream `_build_child_system_prompt`.
pub fn build_child_system_prompt(
    workspace_path: Option<&str>,
    role: SubagentRole,
    max_spawn_depth: u32,
    child_depth: u32,
) -> String {
    let mut parts =
        vec!["You are a focused subagent working on a specific delegated task.".to_owned()];
    if let Some(workspace) = workspace_path
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        parts.push(format!(
            "\nWORKSPACE PATH:\n{workspace}\nUse this exact path for local repository/workdir operations unless the task explicitly says otherwise."
        ));
    }
    parts.push(
        "\nComplete this task using the tools available to you. When finished, provide a clear, concise summary of:\n- What you did\n- What you found or accomplished\n- Any files you created or modified\n- Any issues encountered\n\nImportant workspace rule: Never assume a repository lives at /workspace/... or any other container-style path unless the task/context explicitly gives that path. If no exact local path is provided, discover it first before issuing git/workdir-specific commands.\n\nKeep your final summary tight: lead with outcomes, prefer bullet points over paragraphs, and don't replay your whole process. Your response is returned to the parent agent as a summary, and overlong summaries crowd out the parent's context window.".to_owned(),
    );
    if role == SubagentRole::Orchestrator {
        let note = if child_depth + 1 >= max_spawn_depth {
            "Your own children MUST be leaves (cannot delegate further) because they will reach the maximum nesting depth. The system manages this automatically; no parameter override is available."
        } else {
            "Your own children can themselves delegate because depth remains. The system determines this automatically from the nesting depth; children at the maximum depth cannot delegate further. No parameter override is available."
        };
        parts.push(format!(
            "\n## Subagent Spawning (Orchestrator Role)\nYou have access to the `delegate_task` tool and CAN spawn your own subagents to parallelize independent work.\n\nWHEN to delegate:\n- The goal decomposes into 2+ independent subtasks that can run in parallel (e.g. research A and B simultaneously).\n- A subtask is reasoning-heavy and would flood your context with intermediate data.\n\nWHEN NOT to delegate:\n- Single-step mechanical work — do it directly.\n- Trivial tasks you can execute in one or two tool calls.\n- Re-delegating your entire assigned goal to one worker (that's just pass-through with no value added).\n\nCoordinate your workers' results and synthesize them before reporting back to your parent. You are responsible for the final summary, not your workers.\n\nNOTE: You are at depth {child_depth}. The delegation tree is capped at max_spawn_depth={max_spawn_depth}. {note}"
        ));
    }
    parts.join("\n")
}

/// Append the explicit output-contract block to a child's context.
pub fn append_output_contract(context: Option<&str>, schema: &Value) -> String {
    let schema_text = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    let block = format!(
        "OUTPUT CONTRACT (machine-validated):\nYour FINAL response must be ONLY the JSON value that validates against this JSON Schema — no prose before or after it, no code fence, no explanation. Anything else costs a correction turn and, if it fails again, is handed to the caller unvalidated.\n{schema_text}"
    );
    let base = context.unwrap_or("").trim_end();
    if base.is_empty() {
        block
    } else {
        format!("{base}\n\n{block}")
    }
}

fn build_retry_message(errors: &[String]) -> String {
    let error_block = errors
        .iter()
        .map(|error| format!("- {error}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Your previous final response was rejected by the output contract validator. Validation errors:\n{error_block}\n\nReply with ONLY the corrected JSON object matching the OUTPUT CONTRACT schema from your task context. No prose, no explanations."
    )
}

struct SchemaOutcome {
    valid: bool,
    errors: Vec<String>,
    retries: usize,
}

fn extract_json_candidate(text: &str) -> String {
    let mut raw = text.trim().to_owned();
    if raw.starts_with("```") {
        raw = raw
            .split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_owned());
        if raw.trim_end().ends_with("```") {
            let trimmed = raw.trim_end();
            raw = trimmed[..trimmed.len() - 3].to_owned();
        }
        raw = raw.trim().to_owned();
        if raw.to_ascii_lowercase().starts_with("json\n") {
            raw = raw
                .split_once('\n')
                .map_or(String::new(), |(_, rest)| rest.to_owned());
        }
    }
    let mut spans = Vec::new();
    for (opener, closer) in [('{', '}'), ('[', ']')] {
        if let (Some(start), Some(end)) = (raw.find(opener), raw.rfind(closer))
            && end > start
        {
            spans.push((start, raw[start..=end].to_owned()));
        }
    }
    spans.sort_by_key(|(start, _)| *start);
    for (_, candidate) in &spans {
        if serde_json::from_str::<Value>(candidate).is_ok() {
            return candidate.clone();
        }
    }
    spans
        .into_iter()
        .next()
        .map_or(raw.clone(), |(_, candidate)| candidate)
}

fn validate_output(text: &str, schema: &Value) -> SchemaOutcome {
    let candidate = extract_json_candidate(text);
    if candidate.trim().is_empty() {
        return SchemaOutcome {
            valid: false,
            errors: vec![
                "Response was empty — expected a JSON object matching the schema.".to_owned(),
            ],
            retries: 0,
        };
    }
    let parsed: Value = match serde_json::from_str(&candidate) {
        Ok(value) => value,
        Err(error) => {
            return SchemaOutcome {
                valid: false,
                errors: vec![format!("Response is not valid JSON: {error}")],
                retries: 0,
            };
        }
    };
    let mut errors = Vec::new();
    validate_schema_value(&parsed, schema, "$", &mut errors);
    errors.truncate(10);
    SchemaOutcome {
        valid: errors.is_empty(),
        errors,
        retries: 0,
    }
}

fn schema_types(schema: &Value) -> Option<Vec<&str>> {
    match schema.get("type")? {
        Value::String(value) => Some(vec![value.as_str()]),
        Value::Array(values) => Some(values.iter().filter_map(Value::as_str).collect()),
        _ => None,
    }
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn validate_schema_value(value: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(schema_obj) = schema.as_object() else {
        return;
    };
    if let Some(types) = schema_types(schema)
        && !types.is_empty()
        && !types.iter().any(|expected| matches_type(value, expected))
    {
        errors.push(format!("{path}: is not of type {}", types.join(" or ")));
        return;
    }
    if let Some(options) = schema_obj.get("enum").and_then(Value::as_array)
        && !options.iter().any(|option| option == value)
    {
        errors.push(format!(
            "{path}: {value} is not one of {}",
            Value::Array(options.clone())
        ));
    }
    if let Some(expected) = schema_obj.get("const")
        && value != expected
    {
        errors.push(format!("{path}: {value} was expected to be {expected}"));
    }
    if let Some(value) = value.as_object() {
        if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !value.contains_key(key) {
                    errors.push(format!("{path}: '{key}' is a required property"));
                }
            }
        }
        if let Some(properties) = schema_obj.get("properties").and_then(Value::as_object) {
            for (key, child_schema) in properties {
                if let Some(child) = value.get(key) {
                    validate_schema_value(child, child_schema, &format!("{path}.{key}"), errors);
                }
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            let known = schema_obj
                .get("properties")
                .and_then(Value::as_object)
                .map(|properties| {
                    properties
                        .keys()
                        .cloned()
                        .collect::<std::collections::HashSet<_>>()
                })
                .unwrap_or_default();
            for key in value.keys() {
                if !known.contains(key) {
                    errors.push(format!(
                        "{path}: additional property '{key}' is not allowed"
                    ));
                }
            }
        }
        if let Some(min) = schema_obj.get("minProperties").and_then(Value::as_u64)
            && (value.len() as u64) < min
        {
            errors.push(format!("{path}: must have at least {min} properties"));
        }
        if let Some(max) = schema_obj.get("maxProperties").and_then(Value::as_u64)
            && (value.len() as u64) > max
        {
            errors.push(format!("{path}: must have at most {max} properties"));
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(min) = schema_obj.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < min
        {
            errors.push(format!("{path}: must have at least {min} items"));
        }
        if let Some(max) = schema_obj.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > max
        {
            errors.push(format!("{path}: must have at most {max} items"));
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (index, item) in items.iter().enumerate() {
                validate_schema_value(item, item_schema, &format!("{path}[{index}]"), errors);
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if let Some(min) = schema_obj.get("minLength").and_then(Value::as_u64)
            && length < min
        {
            errors.push(format!(
                "{path}: '{text}' is too short (minimum length {min})"
            ));
        }
        if let Some(max) = schema_obj.get("maxLength").and_then(Value::as_u64)
            && length > max
        {
            errors.push(format!(
                "{path}: '{text}' is too long (maximum length {max})"
            ));
        }
        if let Some(pattern) = schema_obj.get("pattern").and_then(Value::as_str)
            && let Ok(regex) = regex::Regex::new(pattern)
            && !regex.is_match(text)
        {
            errors.push(format!(
                "{path}: '{text}' does not match pattern '{pattern}'"
            ));
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(min) = schema_obj.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            errors.push(format!(
                "{path}: {number} is less than the minimum of {min}"
            ));
        }
        if let Some(max) = schema_obj.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            errors.push(format!(
                "{path}: {number} is greater than the maximum of {max}"
            ));
        }
    }
    if let Some(all_of) = schema_obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_schema_value(value, sub, path, errors);
        }
    }
    if let Some(any_of) = schema_obj.get("anyOf").and_then(Value::as_array) {
        let valid = any_of.iter().any(|sub| {
            let mut probe = Vec::new();
            validate_schema_value(value, sub, path, &mut probe);
            probe.is_empty()
        });
        if !valid {
            errors.push(format!(
                "{path}: is not valid under any of the anyOf schemas"
            ));
        }
    }
    if let Some(one_of) = schema_obj.get("oneOf").and_then(Value::as_array) {
        let count = one_of
            .iter()
            .filter(|sub| {
                let mut probe = Vec::new();
                validate_schema_value(value, sub, path, &mut probe);
                probe.is_empty()
            })
            .count();
        if count != 1 {
            errors.push(format!(
                "{path}: is valid under {count} oneOf schemas, expected exactly one"
            ));
        }
    }
}

const TOOL_INPUT_TARGET_KEYS: [&str; 14] = [
    "cwd",
    "destination_path",
    "directory",
    "dst",
    "endpoint",
    "file_path",
    "new_path",
    "old_path",
    "path",
    "source_path",
    "src",
    "target_path",
    "url",
    "urls",
];

fn redact_preview(text: &str) -> String {
    crate::monitoring::redaction::redact_for_export(Some(text))
        .unwrap_or_else(|| "[redaction-unavailable]".to_owned())
}

fn summarize_arguments(arguments: &Value) -> Value {
    let Some(map) = arguments.as_object() else {
        return json!({"argument_keys": [], "targets": {}});
    };
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    let mut targets = Map::new();
    for (key, value) in map {
        if !TOOL_INPUT_TARGET_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
            continue;
        }
        match value {
            Value::String(text) => {
                let bounded: String = text.chars().take(1024).collect();
                targets.insert(key.clone(), json!(redact_preview(&bounded)));
            }
            Value::Array(items) => {
                let cleaned: Vec<Value> = items
                    .iter()
                    .take(16)
                    .filter_map(Value::as_str)
                    .map(|text| json!(redact_preview(&text.chars().take(1024).collect::<String>())))
                    .collect();
                if !cleaned.is_empty() {
                    targets.insert(key.clone(), Value::Array(cleaned));
                }
            }
            _ => {}
        }
    }
    json!({"argument_keys": keys, "targets": targets})
}

fn looks_like_error_output(content: &str) -> bool {
    if content.is_empty() {
        return false;
    }
    if content.trim_start().starts_with('{')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(content)
    {
        if map
            .get("error")
            .is_some_and(|value| !value.is_null() && value != "")
        {
            return true;
        }
        if map
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| {
                matches!(
                    status.trim().to_ascii_lowercase().as_str(),
                    "error" | "failed" | "failure" | "timeout"
                )
            })
        {
            return true;
        }
    }
    let first = content
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    first.starts_with("error:")
        || first.starts_with("failed:")
        || first.starts_with("traceback ")
        || first.starts_with("exception:")
}

fn build_tool_trace(messages: &[Message]) -> Vec<Value> {
    let mut trace: Vec<Map<String, Value>> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for message in messages {
        match message {
            Message::AssistantToolCalls { calls, .. } => {
                for call in calls {
                    let args_bytes =
                        serde_json::to_string(&call.arguments).map_or(0, |text| text.len());
                    let entry = Map::from_iter([
                        ("tool".to_owned(), json!(call.name)),
                        ("args_bytes".to_owned(), json!(args_bytes)),
                        (
                            "input_summary".to_owned(),
                            summarize_arguments(&call.arguments),
                        ),
                    ]);
                    let index = trace.len();
                    trace.push(entry);
                    by_id.insert(call.id.clone(), index);
                }
            }
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                let meta = Map::from_iter([
                    ("result_bytes".to_owned(), json!(content.len())),
                    (
                        "status".to_owned(),
                        json!(if looks_like_error_output(content) {
                            "error"
                        } else {
                            "ok"
                        }),
                    ),
                ]);
                if let Some(index) = by_id.get(tool_call_id) {
                    trace[*index].extend(meta);
                } else if let Some(last) = trace.last_mut() {
                    last.extend(meta);
                }
            }
            _ => {}
        }
    }
    trace.into_iter().map(Value::Object).collect()
}

fn trim_summary(entry: &mut Value, task_index: usize, host: &dyn SubagentHost, cap: usize) {
    if cap == 0 {
        return;
    }
    let Some(summary) = entry
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let length = summary.chars().count();
    if length <= cap {
        return;
    }
    let spill = host.spill_summary(task_index, &summary);
    let trimmed = head_tail_summary(&summary, cap, spill.as_deref());
    if let Some(object) = entry.as_object_mut() {
        object.insert("summary".to_owned(), json!(trimmed));
        object.insert("summary_truncated".to_owned(), json!(true));
        if let Some(path) = spill {
            object.insert("summary_full_path".to_owned(), json!(path));
        }
    }
}

fn head_tail_summary(summary: &str, cap: usize, spill: Option<&str>) -> String {
    let chars: Vec<char> = summary.chars().collect();
    let original_len = chars.len();
    let head_budget = cap * 3 / 4;
    let tail_budget = cap.saturating_sub(head_budget);
    let mut head: String = chars.iter().take(head_budget).collect();
    let mut tail: String = chars[chars.len().saturating_sub(tail_budget)..]
        .iter()
        .collect();
    if let Some(index) = head.rfind('\n')
        && index > head_budget / 2
    {
        head.truncate(index);
    }
    if let Some(index) = tail.find('\n')
        && index < tail_budget / 2
    {
        tail = tail[index + 1..].to_owned();
    }
    let mut footer = vec![
        String::new(),
        "──────── [SUMMARY TRUNCATED] ────────".to_owned(),
        format!(
            "Showing {} chars (head) + {} chars (tail) of {} total — trimmed to protect the parent's context window.",
            head.chars().count(),
            tail.chars().count(),
            original_len
        ),
    ];
    if let Some(path) = spill {
        footer.push(format!("Full subagent output saved to: {path}"));
        footer.push(format!(
            "To read the omitted middle: read_file path=\"{path}\" offset={} limit=200  (the file is the complete summary; raise/lower offset to page through it).",
            head.matches('\n').count() + 2
        ));
    } else {
        footer.push("Full output could not be stored to disk; the head+tail above is all that was preserved.".to_owned());
    }
    footer.push("─────────────────────────────────────".to_owned());
    format!(
        "{head}\n\n[... middle omitted — see footer ...]\n\n{tail}\n{}",
        footer.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_validation_reports_paths_and_retry_contract() {
        let schema = json!({
            "type": "object",
            "properties": {"city": {"type": "string"}, "zip": {"type": "string"}},
            "required": ["city"]
        });
        let valid = validate_output("{\"city\": \"Berlin\"}", &schema);
        assert!(valid.valid);
        let fenced = validate_output("```json\n{\"city\": \"Oslo\"}\n```", &schema);
        assert!(fenced.valid);
        let invalid = validate_output("{\"zip\": \"10115\"}", &schema);
        assert!(!invalid.valid);
        assert!(invalid.errors.iter().any(|error| error.contains("city")));
        assert!(build_retry_message(&invalid.errors).contains("city"));
    }

    #[test]
    fn prompt_marks_orchestrator_only_when_depth_remains() {
        let leaf = build_child_system_prompt(None, SubagentRole::Leaf, 2, 1);
        assert!(!leaf.contains("CAN spawn your own subagents"));
        let orchestrator =
            build_child_system_prompt(Some("/work"), SubagentRole::Orchestrator, 3, 1);
        assert!(orchestrator.contains("CAN spawn your own subagents"));
        assert!(orchestrator.contains("depth remains"));
        assert!(orchestrator.contains("/work"));
        let near_leaf = build_child_system_prompt(None, SubagentRole::Orchestrator, 2, 1);
        assert!(near_leaf.contains("children MUST be leaves"));
    }
}
