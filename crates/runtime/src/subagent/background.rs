//! Background subagent registry, live control plane and completion delivery seam.
//!
//! Bounded port of upstream `agent/subagents/{background,registry,continuation,live_log,redaction}.py`:
//! an injectable [`BackgroundSubagentRunner`] executes each child, while this registry owns
//! live records, cancellation/steer/stop/continue/list actions, grouped or joined completion
//! events and an injectable notification/journal seam. Synchronous `run_delegation` remains the
//! default for callers that do not opt into background dispatch.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::SteerQueue;
use crate::clock::{Clock, SystemClock};
use crate::completion_notices::{
    NoticeLifecycle, drain_notifications as drain_notice_events, format_process_notification,
};
use crate::monitoring::redaction::redact_for_export;
use crate::subagent::auto_resume::{AUTO_RESUME_MESSAGE, AutoResumePolicy, AutoResumeReport};
use crate::subagent::delivery::{
    DELEGATION_MAX_DELIVERY_ATTEMPTS, DELEGATION_REPLAY_MAX_AGE_SECONDS, DELIVERY_DROPPED,
    DeliveryOutcome, SubagentCompletionRecord,
};
use crate::subagent::live_log::{LiveTranscriptWriter, read_tail_path};
use crate::subagent::stall::{StallConfig, StallContext, StallSweepReport};
use crate::subagent::{
    DelegationLimits, SubagentHost, SubagentRole, SubagentTask, TaskRunOptions, run_delegation_task,
};

const RECENT_SUBAGENTS_CAP: usize = 200;
const TRANSCRIPT_TAIL_BYTES: usize = 16_384;
const SUMMARY_PREVIEW_CHARS: usize = 4_000;
const DEFAULT_TAIL_BYTES: usize = 16_384;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn round2(seconds: f64) -> f64 {
    (seconds * 100.0).round() / 100.0
}

fn round1(seconds: f64) -> f64 {
    (seconds * 10.0).round() / 10.0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackgroundResumeSpec {
    pub subagent_id: String,
    pub child_session_id: String,
    pub task_index: usize,
    pub goal: String,
    pub context: Option<String>,
    pub model: Option<String>,
    pub output_schema: Option<Value>,
    pub images: Vec<String>,
}

/// Durable per-subagent status/tail record persisted through the injected journal.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubagentStatusRecord {
    pub subagent_id: String,
    pub delegation_id: String,
    pub task_index: usize,
    pub parent_session_id: Option<String>,
    pub child_session_id: Option<String>,
    pub goal: String,
    pub model: Option<String>,
    #[serde(default)]
    pub depth: u32,
    pub status: String,
    pub exit_reason: Option<String>,
    pub started_at: f64,
    pub updated_at: f64,
    pub completed_at: Option<f64>,
    pub live_transcript: Option<String>,
    pub transcript_tail: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub resume: Option<BackgroundResumeSpec>,
    pub missed_steer: Option<String>,
    pub root: Option<String>,
    /// Persisted automatic-resume bookkeeping (`delegation.auto_resume`).
    #[serde(default)]
    pub resumable: bool,
    #[serde(default)]
    pub auto_attempts: u32,
    #[serde(default)]
    pub first_stopped_at: Option<f64>,
}

/// Persistence seam for durable status/transcript-tail and completion-delivery records.
pub trait SubagentJournal: Send + Sync {
    fn record(&self, record: &SubagentStatusRecord);

    /// Load the newest durable record for `subagent_id`, when the journal supports reads
    /// (SQLite does). Used by `action='continue'` after a restart dropped the in-process
    /// retained resume record.
    fn load(&self, _subagent_id: &str) -> Option<SubagentStatusRecord> {
        None
    }

    /// All durable records, for restart listing/recovery.
    fn list(&self) -> Vec<SubagentStatusRecord> {
        Vec::new()
    }

    /// Persist one durable completion-delivery row (event + claim/ack state).
    fn record_completion(&self, _record: &SubagentCompletionRecord) {}

    /// Load one durable completion-delivery row.
    fn load_completion(&self, _delegation_id: &str) -> Option<SubagentCompletionRecord> {
        None
    }

    /// All durable completion-delivery rows, for restart replay.
    fn list_completions(&self) -> Vec<SubagentCompletionRecord> {
        Vec::new()
    }
}

/// Upstream `set_spawn_paused` refusal text for new spawns/continues.
pub const SPAWN_PAUSED_ERROR: &str = "Delegation spawning is paused. Clear the pause via the TUI (`p` in /agents) or the `delegation.pause` RPC before retrying.";

/// Completion/notification delivery seam. The default implementation enqueues events on the
/// shared [`NoticeLifecycle`] completion queue used by process notices and rendered by
/// `format_process_notification`.
pub trait CompletionDelivery: Send + Sync {
    fn deliver(&self, event: Value);

    /// Deliver one terminal event and report whether the consumer accepted it. The default
    /// preserves the legacy infallible seam; durable delivery tests/hosts override it.
    fn deliver_event(&self, event: Value) -> DeliveryOutcome {
        self.deliver(event);
        DeliveryOutcome::Accepted
    }
}

/// Default delivery into a [`NoticeLifecycle`] queue.
pub struct NoticeLifecycleDelivery {
    notices: Arc<NoticeLifecycle>,
}

impl NoticeLifecycleDelivery {
    pub fn new(notices: Arc<NoticeLifecycle>) -> Self {
        Self { notices }
    }
}

impl CompletionDelivery for NoticeLifecycleDelivery {
    fn deliver(&self, event: Value) {
        self.notices.enqueue(event);
    }
}

/// Test/embedding delivery that records every event deterministically.
#[derive(Default)]
pub struct RecordingDelivery {
    events: Mutex<Vec<Value>>,
}

impl RecordingDelivery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<Value> {
        lock(&self.events).clone()
    }

    pub fn last(&self) -> Option<Value> {
        lock(&self.events).last().cloned()
    }
}

impl CompletionDelivery for RecordingDelivery {
    fn deliver(&self, event: Value) {
        lock(&self.events).push(event);
    }
}

/// Live activity state shared between a running child task and the registry.
pub struct BackgroundChildActivity {
    child_session_id: Mutex<Option<String>>,
    tool_count: AtomicUsize,
    last_tool: Mutex<Option<String>>,
    progress_seq: AtomicU64,
    in_tool_count: AtomicUsize,
    last_progress_at: Mutex<f64>,
    clock: Arc<dyn Clock>,
}

impl Default for BackgroundChildActivity {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock))
    }
}

impl BackgroundChildActivity {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        Self {
            child_session_id: Mutex::new(None),
            tool_count: AtomicUsize::new(0),
            last_tool: Mutex::new(None),
            progress_seq: AtomicU64::new(0),
            in_tool_count: AtomicUsize::new(0),
            last_progress_at: Mutex::new(now),
            clock,
        }
    }

    pub fn set_child_session_id(&self, session_id: &str) {
        if !session_id.trim().is_empty() {
            *lock(&self.child_session_id) = Some(session_id.to_owned());
        }
    }

    pub fn child_session_id(&self) -> Option<String> {
        lock(&self.child_session_id).clone()
    }

    pub fn touch(&self) {
        self.progress_seq.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last_progress_at) = self.clock.now();
    }

    pub fn progress_token(&self) -> u64 {
        self.progress_seq.load(Ordering::Relaxed)
    }

    pub fn last_progress_at(&self) -> f64 {
        *lock(&self.last_progress_at)
    }

    pub fn tool_started(&self, name: &str) {
        self.tool_count.fetch_add(1, Ordering::Relaxed);
        self.in_tool_count.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last_tool) = Some(name.to_owned());
        self.touch();
    }

    pub fn tool_finished(&self) {
        loop {
            let current = self.in_tool_count.load(Ordering::Relaxed);
            let next = current.saturating_sub(1);
            if self
                .in_tool_count
                .compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
        self.touch();
    }

    pub fn tool_count(&self) -> usize {
        self.tool_count.load(Ordering::Relaxed)
    }

    pub fn last_tool(&self) -> Option<String> {
        lock(&self.last_tool).clone()
    }

    pub fn in_tool(&self) -> bool {
        self.in_tool_count.load(Ordering::Relaxed) > 0
    }
}

/// Everything a background runner needs to execute one child.
pub struct BackgroundRunRequest {
    pub delegation_id: String,
    pub subagent_id: String,
    pub task_index: usize,
    pub depth: u32,
    pub role: SubagentRole,
    pub parent_session_id: Option<String>,
    pub parent_model: Option<String>,
    pub goal: String,
    pub context: Option<String>,
    pub output_schema: Option<Value>,
    pub images: Vec<String>,
    pub model: Option<String>,
    pub resume: Option<BackgroundResumeSpec>,
    pub steer: SteerQueue,
    pub activity: Arc<BackgroundChildActivity>,
    pub live_transcript: Option<LiveTranscriptWriter>,
    pub cancel: CancellationToken,
}

/// Injectable execution strategy for background subagents (real host, fake test runner, ...).
#[async_trait]
pub trait BackgroundSubagentRunner: Send + Sync {
    fn limits(&self) -> DelegationLimits {
        DelegationLimits::default()
    }

    fn depth(&self) -> u32 {
        0
    }

    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String>;
}

/// Default runner: executes children through a [`SubagentHost`] (the same host synchronous
/// `run_delegation` uses), with steer delivery and existing-session resume support.
pub struct HostBackgroundRunner {
    host: Mutex<Option<Arc<dyn SubagentHost>>>,
}

impl HostBackgroundRunner {
    pub fn new(host: Arc<dyn SubagentHost>) -> Self {
        Self {
            host: Mutex::new(Some(host)),
        }
    }

    /// Runner without a host yet; hosts call [`Self::set_host`] before dispatching.
    pub fn unbound() -> Self {
        Self {
            host: Mutex::new(None),
        }
    }

    pub fn set_host(&self, host: Arc<dyn SubagentHost>) {
        *lock(&self.host) = Some(host);
    }

    fn host(&self) -> Option<Arc<dyn SubagentHost>> {
        lock(&self.host).clone()
    }
}

#[async_trait]
impl BackgroundSubagentRunner for HostBackgroundRunner {
    fn limits(&self) -> DelegationLimits {
        self.host().map(|host| host.limits()).unwrap_or_default()
    }

    fn depth(&self) -> u32 {
        self.host().map(|host| host.depth()).unwrap_or(0)
    }

    async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
        let host = self
            .host()
            .ok_or_else(|| "delegation host is not installed".to_owned())?;
        let limits = host.limits();
        let task = if request.resume.is_some() {
            SubagentTask {
                goal: request.goal.clone(),
                context: None,
                output_schema: None,
                images: Vec::new(),
                group: None,
            }
        } else {
            SubagentTask {
                goal: request.goal.clone(),
                context: request.context.clone(),
                output_schema: request.output_schema.clone(),
                images: request.images.clone(),
                group: None,
            }
        };
        let options = TaskRunOptions {
            subagent_id: Some(&request.subagent_id),
            resume_session_id: request
                .resume
                .as_ref()
                .map(|resume| resume.child_session_id.as_str()),
            steer: Some(&request.steer),
            activity: Some(&request.activity),
            transcript: request.live_transcript.as_ref(),
        };
        let entry = run_delegation_task(
            host,
            request.task_index,
            task,
            limits,
            request.cancel,
            options,
        )
        .await;
        Ok(entry)
    }
}

/// Options carried on one background dispatch (routing/origin metadata for completion events).
#[derive(Clone, Debug, Default)]
pub struct BackgroundDispatchOptions {
    pub session_key: Option<String>,
    pub origin_session_id: Option<String>,
    pub origin_ui_session_id: Option<String>,
    /// Gateway-shutdown/restart automatic resume bookkeeping carried onto the resumed run.
    pub resumable: bool,
    pub auto_attempts: u32,
    pub first_stopped_at: Option<f64>,
}

#[derive(Clone)]
struct ActiveChild {
    subagent_id: String,
    delegation_id: String,
    task_index: usize,
    depth: u32,
    role: SubagentRole,
    parent_session_id: Option<String>,
    goal: String,
    context: Option<String>,
    group: Option<String>,
    original_task: SubagentTask,
    model: Option<String>,
    started_at: f64,
    status: String,
    cancel: CancellationToken,
    steer: SteerQueue,
    accepting_steer: bool,
    live_transcript: Option<LiveTranscriptWriter>,
    activity: Arc<BackgroundChildActivity>,
    resume: Option<BackgroundResumeSpec>,
    last_progress_at: f64,
    progress_token: u64,
    stalled_at: Option<f64>,
    stall_context: Option<StallContext>,
    resumable: bool,
    auto_attempts: u32,
    first_stopped_at: Option<f64>,
}

#[derive(Clone)]
struct RecentChild {
    subagent_id: String,
    parent_session_id: Option<String>,
    delegation_id: String,
    task_index: usize,
    depth: u32,
    goal: String,
    model: Option<String>,
    started_at: f64,
    completed_at: f64,
    status: String,
    entry: Value,
    live_transcript: Option<String>,
    resume: Option<BackgroundResumeSpec>,
}

struct UnitState {
    delegation_id: String,
    parent_session_id: Option<String>,
    session_key: String,
    origin_session_id: Option<String>,
    origin_ui_session_id: String,
    context: Option<String>,
    role: String,
    dispatched_at: f64,
    goals: Vec<String>,
    group_mode: bool,
    groups: BTreeMap<String, Vec<usize>>,
    emitted_groups: HashSet<String>,
    results: BTreeMap<usize, Value>,
    pending: usize,
}

impl UnitState {
    fn group_key_for(task: &SubagentTask, index: usize) -> String {
        task.group
            .clone()
            .filter(|group| !group.trim().is_empty())
            .unwrap_or_else(|| format!("__task_{index}"))
    }

    fn combined_goal(&self) -> String {
        if self.goals.len() == 1 {
            self.goals.first().cloned().unwrap_or_default()
        } else {
            format!(
                "{} parallel subagents: {}",
                self.goals.len(),
                self.goals
                    .iter()
                    .map(|goal| goal.chars().take(40).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        }
    }

    fn base_event(&self, status: &str, completed_at: f64) -> Map<String, Value> {
        let mut event = Map::new();
        event.insert("type".to_owned(), json!("async_delegation"));
        event.insert("delegation_id".to_owned(), json!(self.delegation_id));
        event.insert("session_key".to_owned(), json!(self.session_key));
        event.insert(
            "origin_ui_session_id".to_owned(),
            json!(self.origin_ui_session_id),
        );
        event.insert(
            "origin_session_id".to_owned(),
            json!(self.origin_session_id.clone().unwrap_or_default()),
        );
        event.insert(
            "parent_session_id".to_owned(),
            json!(self.parent_session_id),
        );
        event.insert(
            "goal".to_owned(),
            json!(self.goals.first().cloned().unwrap_or_default()),
        );
        event.insert("goals".to_owned(), json!(self.goals));
        event.insert("context".to_owned(), json!(self.context));
        event.insert("role".to_owned(), json!(self.role));
        event.insert("status".to_owned(), json!(status));
        event.insert("dispatched_at".to_owned(), json!(self.dispatched_at));
        event.insert("completed_at".to_owned(), json!(completed_at));
        event
    }

    fn build_failure_notice(&self, entry: &Value, completed_at: f64) -> Value {
        let mut event = self.base_event("running", completed_at);
        event.insert("task_failure_notice".to_owned(), json!(true));
        event.insert("is_batch".to_owned(), json!(true));
        event.insert("n_tasks".to_owned(), json!(self.goals.len()));
        event.insert("goal".to_owned(), json!(self.combined_goal()));
        event.insert("results".to_owned(), Value::Array(vec![entry.clone()]));
        if let Some(model) = entry.get("model") {
            event.insert("model".to_owned(), model.clone());
        }
        Value::Object(event)
    }

    fn build_event(&self, indices: &[usize], completed_at: f64) -> Value {
        let mut results: Vec<Value> = indices
            .iter()
            .filter_map(|index| self.results.get(index).cloned())
            .collect();
        results.sort_by_key(|entry| entry.get("task_index").and_then(Value::as_u64).unwrap_or(0));
        let is_batch = self.goals.len() > 1 || self.group_mode;
        if !is_batch {
            let result = results.first().cloned().unwrap_or_else(|| json!({}));
            let status = result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let mut event = Map::new();
            event.insert("type".to_owned(), json!("async_delegation"));
            event.insert("delegation_id".to_owned(), json!(self.delegation_id));
            event.insert("session_key".to_owned(), json!(self.session_key));
            event.insert(
                "origin_ui_session_id".to_owned(),
                json!(self.origin_ui_session_id),
            );
            event.insert(
                "origin_session_id".to_owned(),
                json!(self.origin_session_id.clone().unwrap_or_default()),
            );
            event.insert(
                "parent_session_id".to_owned(),
                json!(self.parent_session_id),
            );
            event.insert(
                "goal".to_owned(),
                json!(self.goals.first().cloned().unwrap_or_default()),
            );
            event.insert("context".to_owned(), json!(self.context));
            event.insert("role".to_owned(), json!(self.role));
            event.insert(
                "model".to_owned(),
                json!(
                    result
                        .get("model")
                        .cloned()
                        .unwrap_or(Value::Null)
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| self.results.values().find_map(|entry| {
                            entry
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        }))
                ),
            );
            event.insert("status".to_owned(), json!(status));
            for key in [
                "summary",
                "error",
                "api_calls",
                "duration_seconds",
                "exit_reason",
                "model",
                "subagent_id",
                "task_index",
                "truncated",
                "tokens",
                "tool_trace",
                "cost_usd",
                "cost_status",
                "schema_valid",
                "schema_retries",
                "schema_errors",
                "schema_note",
                "live_transcript",
                "missed_steer",
            ] {
                if let Some(value) = result.get(key) {
                    event.insert(key.to_owned(), value.clone());
                }
            }
            if !event.contains_key("duration_seconds") {
                event.insert(
                    "duration_seconds".to_owned(),
                    json!(round2(completed_at - self.dispatched_at)),
                );
            }
            event.insert("dispatched_at".to_owned(), json!(self.dispatched_at));
            event.insert("completed_at".to_owned(), json!(completed_at));
            return Value::Object(event);
        }
        let all_failed = !results.is_empty()
            && results.iter().all(|result| {
                result
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status != "completed")
            });
        let all_stalled = !results.is_empty()
            && results.iter().all(|result| {
                result
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status == "stalled")
            });
        let status = if all_stalled {
            "stalled"
        } else if all_failed {
            "error"
        } else {
            "completed"
        };
        let group = if self.group_mode {
            indices
                .first()
                .and_then(|index| self.groups.iter().find(|(_, group)| group.contains(index)))
                .map(|(name, _)| name.clone())
                .filter(|name| !name.starts_with("__task_"))
        } else {
            None
        };
        let combined_goal = self.combined_goal();
        let mut event = Map::new();
        event.insert("type".to_owned(), json!("async_delegation"));
        event.insert("delegation_id".to_owned(), json!(self.delegation_id));
        event.insert("is_batch".to_owned(), json!(true));
        event.insert("session_key".to_owned(), json!(self.session_key));
        event.insert(
            "origin_ui_session_id".to_owned(),
            json!(self.origin_ui_session_id),
        );
        event.insert(
            "origin_session_id".to_owned(),
            json!(self.origin_session_id.clone().unwrap_or_default()),
        );
        event.insert(
            "parent_session_id".to_owned(),
            json!(self.parent_session_id),
        );
        event.insert("goal".to_owned(), json!(combined_goal));
        event.insert("goals".to_owned(), json!(self.goals));
        event.insert("context".to_owned(), json!(self.context));
        event.insert("role".to_owned(), json!(self.role));
        event.insert("status".to_owned(), json!(status));
        event.insert("results".to_owned(), Value::Array(results));
        event.insert(
            "total_duration_seconds".to_owned(),
            json!(round2(completed_at - self.dispatched_at)),
        );
        if let Some(group) = group {
            event.insert("group".to_owned(), json!(group));
        }
        event.insert("dispatched_at".to_owned(), json!(self.dispatched_at));
        event.insert("completed_at".to_owned(), json!(completed_at));
        Value::Object(event)
    }
}

struct RegistryState {
    active: HashMap<String, ActiveChild>,
    recent: HashMap<String, RecentChild>,
    recent_order: VecDeque<String>,
    units: HashMap<String, UnitState>,
    completions: HashMap<String, SubagentCompletionRecord>,
}

fn active_snapshot_json(child: &ActiveChild, now: f64) -> Value {
    let last_progress = child
        .last_progress_at
        .max(child.activity.last_progress_at());
    let mut value = json!({
        "subagent_id": child.subagent_id,
        "parent_id": Value::Null,
        "depth": child.depth,
        "task_index": child.task_index,
        "goal": child.goal,
        "delegation_id": child.delegation_id,
        "model": child.model,
        "started_at": child.started_at,
        "status": child.status,
        "running_seconds": round1((now - child.started_at).max(0.0)),
        "seconds_since_progress": round1((now - last_progress).max(0.0)),
        "accepting_steer": child.accepting_steer,
        "live_transcript": child.live_transcript.as_ref().map(LiveTranscriptWriter::path_string),
        "child_session_id": child.activity.child_session_id(),
        "tool_count": child.activity.tool_count(),
        "last_tool": child.activity.last_tool(),
        "in_tool": child.activity.in_tool(),
    });
    if let Some(context) = &child.stall_context
        && let (Some(object), Some(meta)) = (value.as_object_mut(), context.meta().as_object())
    {
        for (key, item) in meta {
            object.insert(key.clone(), item.clone());
        }
        object.insert("stall_in_tool".to_owned(), json!(context.in_tool));
    }
    value
}

/// Live background subagent registry and control plane.
pub struct BackgroundSubagentRegistry {
    runner: Arc<dyn BackgroundSubagentRunner>,
    clock: Arc<dyn Clock>,
    profile_root: PathBuf,
    notices: Arc<NoticeLifecycle>,
    delivery: Arc<dyn CompletionDelivery>,
    journal: Option<Arc<dyn SubagentJournal>>,
    journal_lock: Mutex<()>,
    state: Mutex<RegistryState>,
    changed_tx: watch::Sender<u64>,
    spawn_paused: Arc<AtomicBool>,
    stall_config: StallConfig,
    auto_resume: AutoResumePolicy,
}

impl BackgroundSubagentRegistry {
    pub fn new(
        runner: Arc<dyn BackgroundSubagentRunner>,
        clock: Arc<dyn Clock>,
        profile_root: PathBuf,
    ) -> Self {
        let notices = Arc::new(NoticeLifecycle::new());
        let delivery: Arc<dyn CompletionDelivery> =
            Arc::new(NoticeLifecycleDelivery::new(Arc::clone(&notices)));
        let (changed_tx, _) = watch::channel(0_u64);
        Self {
            runner,
            clock,
            profile_root,
            notices,
            delivery,
            journal: None,
            journal_lock: Mutex::new(()),
            state: Mutex::new(RegistryState {
                active: HashMap::new(),
                recent: HashMap::new(),
                recent_order: VecDeque::new(),
                units: HashMap::new(),
                completions: HashMap::new(),
            }),
            changed_tx,
            spawn_paused: Arc::new(AtomicBool::new(false)),
            stall_config: StallConfig::default(),
            auto_resume: AutoResumePolicy::default(),
        }
    }

    /// Share the operator spawn-pause flag with a host (e.g. the RPC `delegation.pause`
    /// control) so a pause also blocks new spawns/continues.
    #[must_use]
    pub fn with_spawn_pause_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.spawn_paused = flag;
        self
    }

    pub fn set_spawn_paused(&self, paused: bool) -> bool {
        self.spawn_paused.store(paused, Ordering::Relaxed);
        paused
    }

    pub fn is_spawn_paused(&self) -> bool {
        self.spawn_paused.load(Ordering::Relaxed)
    }

    /// Shared operator spawn-pause flag for nested registries.
    pub fn spawn_pause_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.spawn_paused)
    }

    #[must_use]
    pub fn with_stall_config(mut self, config: StallConfig) -> Self {
        self.stall_config = config;
        self
    }

    #[must_use]
    pub fn with_auto_resume_policy(mut self, policy: AutoResumePolicy) -> Self {
        self.auto_resume = policy;
        self
    }

    /// Use a system clock (convenience for CLI/RPC wiring).
    pub fn with_system_clock(
        runner: Arc<dyn BackgroundSubagentRunner>,
        profile_root: PathBuf,
    ) -> Self {
        Self::new(runner, Arc::new(SystemClock), profile_root)
    }

    pub fn with_notices(mut self, notices: Arc<NoticeLifecycle>) -> Self {
        self.delivery = Arc::new(NoticeLifecycleDelivery::new(Arc::clone(&notices)));
        self.notices = notices;
        self
    }

    pub fn with_delivery(mut self, delivery: Arc<dyn CompletionDelivery>) -> Self {
        self.delivery = delivery;
        self
    }

    pub fn with_journal(mut self, journal: Arc<dyn SubagentJournal>) -> Self {
        self.journal = Some(journal);
        self
    }

    pub fn notices(&self) -> Arc<NoticeLifecycle> {
        Arc::clone(&self.notices)
    }

    /// Drain formatted completion notices for `session_key` through the shared renderer.
    pub fn drain_notifications(
        &self,
        session_key: &str,
        owns_event: Option<&dyn Fn(&Value) -> bool>,
        surface_child: bool,
    ) -> Vec<(Value, String)> {
        drain_notice_events(&self.notices, session_key, owns_event, surface_child)
    }

    /// Drain a session's pending completion notices and render them for the model/CLI.
    pub fn drain_session_notices(&self, session_key: &str) -> Vec<(Value, String)> {
        let owns = |event: &Value| {
            if session_key.is_empty() {
                return true;
            }
            event
                .get("session_key")
                .and_then(Value::as_str)
                .is_some_and(|key| key == session_key)
                || event
                    .get("parent_session_id")
                    .and_then(Value::as_str)
                    .is_some_and(|parent| parent == session_key)
        };
        self.drain_notifications(session_key, Some(&owns), false)
    }

    fn bump_changed(&self) {
        self.changed_tx
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn new_delegation_id() -> String {
        format!("deleg_{}", &Uuid::new_v4().simple().to_string()[..8])
    }

    fn new_subagent_id(task_index: usize) -> String {
        format!(
            "sa-{task_index}-{}",
            &Uuid::new_v4().simple().to_string()[..8]
        )
    }

    fn journal_record(&self, record: SubagentStatusRecord) {
        if let Some(journal) = &self.journal {
            let _guard = lock(&self.journal_lock);
            journal.record(&record);
        }
    }

    fn journal_completion(&self, record: &SubagentCompletionRecord) {
        if let Some(journal) = &self.journal {
            let _guard = lock(&self.journal_lock);
            journal.record_completion(record);
        }
    }

    fn status_record(
        active: &ActiveChild,
        status: &str,
        now: f64,
        entry: Option<&Value>,
        completed: bool,
    ) -> SubagentStatusRecord {
        let child_session_id = active.activity.child_session_id().or_else(|| {
            active
                .resume
                .as_ref()
                .map(|resume| resume.child_session_id.clone())
        });
        let transcript_tail = active
            .live_transcript
            .as_ref()
            .and_then(|writer| writer.read_tail(TRANSCRIPT_TAIL_BYTES))
            .map(|(text, _)| text);
        let summary = entry
            .and_then(|entry| entry.get("summary"))
            .and_then(Value::as_str)
            .map(|text| text.chars().take(SUMMARY_PREVIEW_CHARS).collect());
        let error = entry
            .and_then(|entry| entry.get("error"))
            .and_then(Value::as_str)
            .map(|text| text.chars().take(SUMMARY_PREVIEW_CHARS).collect());
        let exit_reason = entry
            .and_then(|entry| entry.get("exit_reason"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let missed_steer = entry
            .and_then(|entry| entry.get("missed_steer"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let model = entry
            .and_then(|entry| entry.get("model"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| active.model.clone());
        SubagentStatusRecord {
            subagent_id: active.subagent_id.clone(),
            delegation_id: active.delegation_id.clone(),
            task_index: active.task_index,
            parent_session_id: active.parent_session_id.clone(),
            child_session_id,
            goal: active.goal.clone(),
            model,
            depth: active.depth,
            status: status.to_owned(),
            exit_reason,
            started_at: active.started_at,
            updated_at: now,
            completed_at: completed.then_some(now),
            live_transcript: active
                .live_transcript
                .as_ref()
                .map(LiveTranscriptWriter::path_string),
            transcript_tail,
            summary,
            error,
            resume: if completed {
                active
                    .activity
                    .child_session_id()
                    .or_else(|| {
                        active
                            .resume
                            .as_ref()
                            .map(|resume| resume.child_session_id.clone())
                    })
                    .map(|child_session_id| BackgroundResumeSpec {
                        subagent_id: active.subagent_id.clone(),
                        child_session_id,
                        task_index: active.task_index,
                        goal: active
                            .resume
                            .as_ref()
                            .map(|resume| resume.goal.clone())
                            .unwrap_or_else(|| active.goal.clone()),
                        context: active
                            .resume
                            .as_ref()
                            .and_then(|resume| resume.context.clone())
                            .or_else(|| active.context.clone()),
                        model: active
                            .resume
                            .as_ref()
                            .and_then(|resume| resume.model.clone())
                            .or_else(|| active.model.clone()),
                        output_schema: active
                            .resume
                            .as_ref()
                            .and_then(|resume| resume.output_schema.clone())
                            .or_else(|| active.original_task.output_schema.clone()),
                        images: active
                            .resume
                            .as_ref()
                            .map(|resume| resume.images.clone())
                            .unwrap_or_else(|| active.original_task.images.clone()),
                    })
            } else {
                active.resume.clone()
            },
            missed_steer,
            root: None,
            resumable: active.resumable && status != "completed",
            auto_attempts: active.auto_attempts,
            first_stopped_at: active.first_stopped_at,
        }
    }

    /// Dispatch a batch of tasks as background children. Returns the upstream-shaped handle.
    pub fn dispatch(
        self: &Arc<Self>,
        parent_session_id: Option<String>,
        tasks: Vec<SubagentTask>,
        options: BackgroundDispatchOptions,
    ) -> Result<Value, String> {
        if tasks.is_empty() {
            return Err("No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...] — one entry per subagent (a single task is a one-entry array).".to_owned());
        }
        if self.is_spawn_paused() {
            return Err(SPAWN_PAUSED_ERROR.to_owned());
        }
        let limits = self.runner.limits();
        let depth = self.runner.depth();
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
        {
            let state = lock(&self.state);
            let active_for_parent = state
                .active
                .values()
                .filter(|child| {
                    parent_session_id
                        .as_deref()
                        .is_none_or(|parent| child.parent_session_id.as_deref() == Some(parent))
                })
                .count();
            if active_for_parent + tasks.len() > limits.max_concurrent_children {
                return Err(format!(
                    "Async delegation capacity reached ({} running). Wait for one to finish (its result will re-enter the chat), or run this task synchronously (background=false). Raise delegation.max_concurrent_children in config.yaml to allow more concurrent background subagents.",
                    active_for_parent
                ));
            }
        }
        let delegation_id = Self::new_delegation_id();
        let now = self.clock.now();
        let child_depth = depth + 1;
        let role = if limits.orchestrator_enabled && child_depth < limits.max_spawn_depth {
            SubagentRole::Orchestrator
        } else {
            SubagentRole::Leaf
        };
        let session_key = options
            .session_key
            .clone()
            .or_else(|| parent_session_id.clone())
            .unwrap_or_default();
        let context = tasks.iter().find_map(|task| task.context.clone());
        let independent = limits.independent_completions;
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut subagent_ids = Vec::with_capacity(tasks.len());
        let mut live_transcripts = Vec::new();
        let mut unit = UnitState {
            delegation_id: delegation_id.clone(),
            parent_session_id: parent_session_id.clone(),
            session_key,
            origin_session_id: options.origin_session_id.clone(),
            origin_ui_session_id: options.origin_ui_session_id.clone().unwrap_or_default(),
            context,
            role: role.as_str().to_owned(),
            dispatched_at: now,
            goals: tasks.iter().map(|task| task.goal.clone()).collect(),
            group_mode: independent,
            groups: BTreeMap::new(),
            emitted_groups: HashSet::new(),
            results: BTreeMap::new(),
            pending: tasks.len(),
        };
        // Build per-child records and spawn; unit map is inserted once all records are built.
        let mut records = Vec::with_capacity(tasks.len());
        for (task_index, task) in tasks.into_iter().enumerate() {
            let subagent_id = Self::new_subagent_id(task_index);
            let group = task.group.clone().filter(|group| !group.trim().is_empty());
            if independent {
                let key = UnitState::group_key_for(&task, task_index);
                groups.entry(key).or_default().push(task_index);
            }
            let writer = LiveTranscriptWriter::create(
                &self.profile_root,
                &delegation_id,
                task_index,
                &task.goal,
                task.context.as_deref(),
                now,
            )
            .ok();
            if let Some(writer) = &writer {
                live_transcripts.push(writer.path_string());
            }
            let active = ActiveChild {
                subagent_id: subagent_id.clone(),
                delegation_id: delegation_id.clone(),
                task_index,
                depth: child_depth,
                role,
                parent_session_id: parent_session_id.clone(),
                goal: task.goal.clone(),
                context: task.context.clone(),
                group,
                original_task: task.clone(),
                model: None,
                started_at: now,
                status: "running".to_owned(),
                cancel: CancellationToken::new(),
                steer: SteerQueue::default(),
                accepting_steer: true,
                live_transcript: writer,
                activity: Arc::new(BackgroundChildActivity::new(Arc::clone(&self.clock))),
                resume: None,
                last_progress_at: now,
                progress_token: 0,
                stalled_at: None,
                stall_context: None,
                resumable: false,
                auto_attempts: 0,
                first_stopped_at: None,
            };
            subagent_ids.push(subagent_id);
            records.push(active);
        }
        unit.groups = groups;
        {
            let mut state = lock(&self.state);
            state.units.insert(delegation_id.clone(), unit);
            for active in &records {
                state
                    .active
                    .insert(active.subagent_id.clone(), active.clone());
            }
        }
        for active in records {
            let record = Self::status_record(&active, "running", now, None, false);
            self.journal_record(record);
            let request = BackgroundRunRequest {
                delegation_id: active.delegation_id.clone(),
                subagent_id: active.subagent_id.clone(),
                task_index: active.task_index,
                depth: active.depth,
                role: active.role,
                parent_session_id: active.parent_session_id.clone(),
                parent_model: active.model.clone(),
                goal: active.original_task.goal.clone(),
                context: active.original_task.context.clone(),
                output_schema: active.original_task.output_schema.clone(),
                images: active.original_task.images.clone(),
                model: active.model.clone(),
                resume: None,
                steer: active.steer.clone(),
                activity: Arc::clone(&active.activity),
                live_transcript: active.live_transcript.clone(),
                cancel: active.cancel.clone(),
            };
            self.spawn_child(request);
        }
        self.bump_changed();
        Ok(json!({
            "status": "dispatched",
            "delegation_id": delegation_id,
            "subagent_ids": subagent_ids,
            "live_transcripts": live_transcripts,
        }))
    }

    /// `action='continue'`: resume a finished child on its saved session with a follow-up message.
    pub fn continue_subagent(
        self: &Arc<Self>,
        parent_session_id: Option<&str>,
        subagent_id: &str,
        message: &str,
        options: BackgroundDispatchOptions,
    ) -> Result<Value, String> {
        let sid = subagent_id.trim();
        let text = message.trim();
        if sid.is_empty() || text.is_empty() {
            return Err("action='continue' requires subagent_id (a finished child of yours) and a non-empty 'message' (its next instruction).".to_owned());
        }
        if self.is_spawn_paused() {
            return Err(SPAWN_PAUSED_ERROR.to_owned());
        }
        let limits = self.runner.limits();
        let depth = self.runner.depth();
        if depth >= limits.max_spawn_depth {
            return Err(format!(
                "Delegation depth limit reached (depth={depth}, max_spawn_depth={}). Raise delegation.max_spawn_depth in config.yaml if deeper nesting is required (no hard ceiling, but each level multiplies API cost).",
                limits.max_spawn_depth
            ));
        }
        let now = self.clock.now();
        let not_found = || {
            format!(
                "No finished subagent '{sid}' in this conversation's spawn tree can be continued (unknown id, not yours, or no longer retained). Spawn a new task instead."
            )
        };
        let no_resume = || {
            format!(
                "No finished subagent '{sid}' in this conversation's spawn tree can be continued (no retained resume session). Spawn a new task instead."
            )
        };
        let still_running = || {
            format!(
                "Subagent '{sid}' is still running: use action='steer' to send it this message."
            )
        };
        // Prefer the retained in-process record; after a restart the durable journal record is
        // the source (`resumable_subagents` parity), still owner-scoped and resume-spec checked.
        let (parent_session_id, child_depth, task_index, resume) = {
            let mut state = lock(&self.state);
            if state.active.contains_key(sid) {
                return Err(still_running());
            }
            if let Some(record) = state.recent.get(sid).cloned() {
                if !parent_session_id
                    .is_none_or(|parent| record.parent_session_id.as_deref() == Some(parent))
                {
                    return Err(not_found());
                }
                let Some(resume) = record.resume.clone() else {
                    return Err(no_resume());
                };
                state.recent.remove(sid);
                state.recent_order.retain(|existing| existing != sid);
                (
                    record.parent_session_id,
                    record.depth,
                    record.task_index,
                    resume,
                )
            } else {
                drop(state);
                let Some(record) = self.journal.as_ref().and_then(|journal| journal.load(sid))
                else {
                    return Err(not_found());
                };
                if !parent_session_id
                    .is_none_or(|parent| record.parent_session_id.as_deref() == Some(parent))
                {
                    return Err(not_found());
                }
                let Some(resume) = record.resume.clone() else {
                    return Err(no_resume());
                };
                let child_depth = if record.depth > 0 { record.depth } else { 1 };
                let task_index = resume.task_index;
                let mut state = lock(&self.state);
                if state.active.contains_key(sid) {
                    return Err(still_running());
                }
                state.recent.remove(sid);
                state.recent_order.retain(|existing| existing != sid);
                (record.parent_session_id, child_depth, task_index, resume)
            }
        };
        let (active, resume) = {
            let delegation_id = Self::new_delegation_id();
            let writer = LiveTranscriptWriter::create(
                &self.profile_root,
                &delegation_id,
                task_index,
                text,
                None,
                now,
            )
            .ok();
            let original_task = SubagentTask {
                goal: resume.goal.clone(),
                context: resume.context.clone(),
                output_schema: resume.output_schema.clone(),
                images: resume.images.clone(),
                group: None,
            };
            let active = ActiveChild {
                subagent_id: sid.to_owned(),
                delegation_id: delegation_id.clone(),
                task_index,
                depth: child_depth,
                role: if limits.orchestrator_enabled && child_depth < limits.max_spawn_depth {
                    SubagentRole::Orchestrator
                } else {
                    SubagentRole::Leaf
                },
                parent_session_id: parent_session_id.clone(),
                goal: text.to_owned(),
                context: None,
                group: None,
                original_task,
                model: resume.model.clone(),
                started_at: now,
                status: "running".to_owned(),
                cancel: CancellationToken::new(),
                steer: SteerQueue::default(),
                accepting_steer: true,
                live_transcript: writer,
                activity: Arc::new(BackgroundChildActivity::new(Arc::clone(&self.clock))),
                resume: Some(resume.clone()),
                last_progress_at: now,
                progress_token: 0,
                stalled_at: None,
                stall_context: None,
                resumable: options.resumable,
                auto_attempts: options.auto_attempts,
                first_stopped_at: options.first_stopped_at,
            };
            let session_key = options
                .session_key
                .clone()
                .or_else(|| parent_session_id.clone())
                .unwrap_or_default();
            let unit = UnitState {
                delegation_id: delegation_id.clone(),
                parent_session_id: parent_session_id.clone(),
                session_key,
                origin_session_id: options.origin_session_id.clone(),
                origin_ui_session_id: options.origin_ui_session_id.clone().unwrap_or_default(),
                context: resume.context.clone(),
                role: active.role.as_str().to_owned(),
                dispatched_at: now,
                goals: vec![text.to_owned()],
                group_mode: false,
                groups: BTreeMap::new(),
                emitted_groups: HashSet::new(),
                results: BTreeMap::new(),
                pending: 1,
            };
            let mut state = lock(&self.state);
            state.units.insert(delegation_id.clone(), unit);
            state.active.insert(sid.to_owned(), active.clone());
            (active, resume)
        };
        let record = Self::status_record(&active, "running", now, None, false);
        self.journal_record(record);
        let request = BackgroundRunRequest {
            delegation_id: active.delegation_id.clone(),
            subagent_id: active.subagent_id.clone(),
            task_index: active.task_index,
            depth: active.depth,
            role: active.role,
            parent_session_id: active.parent_session_id.clone(),
            parent_model: active.model.clone(),
            goal: text.to_owned(),
            context: None,
            output_schema: None,
            images: Vec::new(),
            model: resume.model.clone(),
            resume: Some(resume),
            steer: active.steer.clone(),
            activity: Arc::clone(&active.activity),
            live_transcript: active.live_transcript.clone(),
            cancel: active.cancel.clone(),
        };
        let live_transcript = active
            .live_transcript
            .as_ref()
            .map(LiveTranscriptWriter::path_string)
            .into_iter()
            .collect::<Vec<_>>();
        let delegation_id = active.delegation_id.clone();
        self.spawn_child(request);
        self.bump_changed();
        Ok(json!({
            "status": "dispatched",
            "delegation_id": delegation_id,
            "subagent_ids": [sid],
            "live_transcripts": live_transcript,
            "resumed": true,
        }))
    }

    fn spawn_child(self: &Arc<Self>, request: BackgroundRunRequest) {
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let runner = Arc::clone(&registry.runner);
            let child_id = request.subagent_id.clone();
            let joined = tokio::spawn(async move { runner.run_child(request).await }).await;
            let result = match joined {
                Ok(result) => result,
                Err(error) => Err(format!("Subagent task failed: {error}")),
            };
            registry.finish_child(&child_id, result);
        });
    }

    fn finish_child(self: &Arc<Self>, subagent_id: &str, result: Result<Value, String>) {
        let active = {
            let mut state = lock(&self.state);
            let Some(active) = state.active.remove(subagent_id) else {
                return;
            };
            active
        };
        let mut entry = match result {
            Ok(value) => value,
            Err(error) => json!({
                "task_index": active.task_index,
                "status": "error",
                "summary": null,
                "error": error,
                "api_calls": 0,
                "duration_seconds": round2(self.clock.now() - active.started_at),
                "exit_reason": "error",
                "truncated": false,
                "tokens": {"input": 0, "output": 0},
                "tool_trace": [],
                "cost_usd": 0.0,
                "cost_status": "unknown",
                "subagent_id": active.subagent_id,
            }),
        };
        if let Some(object) = entry.as_object_mut() {
            object
                .entry("task_index".to_owned())
                .or_insert_with(|| json!(active.task_index));
            object
                .entry("subagent_id".to_owned())
                .or_insert_with(|| json!(active.subagent_id));
            object
                .entry("status".to_owned())
                .or_insert_with(|| json!("completed"));
            if let Some(writer) = &active.live_transcript {
                let path = writer.path_string();
                object
                    .entry("live_transcript".to_owned())
                    .or_insert_with(|| json!(path));
            }
        }
        if active.cancel.is_cancelled() {
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            if !matches!(
                status,
                "interrupted" | "timeout" | "error" | "failed" | "stalled"
            ) && let Some(object) = entry.as_object_mut()
            {
                object.insert("status".to_owned(), json!("interrupted"));
                object.insert("exit_reason".to_owned(), json!("interrupted"));
                object.insert("error".to_owned(), json!("Operation interrupted."));
            }
        }
        if let Some(missed) = active.steer.drain()
            && !missed.trim().is_empty()
            && let Some(object) = entry.as_object_mut()
        {
            object.insert("missed_steer".to_owned(), json!(missed));
        }
        if let Some(writer) = &active.live_transcript {
            writer.finalize(&entry);
        }
        redact_entry(&mut entry);
        let now = self.clock.now();
        let status = entry
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_owned();
        let resume = active
            .activity
            .child_session_id()
            .or_else(|| {
                active
                    .resume
                    .as_ref()
                    .map(|resume| resume.child_session_id.clone())
            })
            .map(|child_session_id| BackgroundResumeSpec {
                subagent_id: active.subagent_id.clone(),
                child_session_id,
                task_index: active.task_index,
                goal: active
                    .resume
                    .as_ref()
                    .map(|resume| resume.goal.clone())
                    .unwrap_or_else(|| active.goal.clone()),
                context: active
                    .resume
                    .as_ref()
                    .and_then(|resume| resume.context.clone())
                    .or_else(|| active.context.clone()),
                model: active
                    .resume
                    .as_ref()
                    .and_then(|resume| resume.model.clone())
                    .or_else(|| active.model.clone())
                    .or_else(|| {
                        entry
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }),
                output_schema: active
                    .resume
                    .as_ref()
                    .and_then(|resume| resume.output_schema.clone())
                    .or_else(|| active.original_task.output_schema.clone()),
                images: active
                    .resume
                    .as_ref()
                    .map(|resume| resume.images.clone())
                    .unwrap_or_else(|| active.original_task.images.clone()),
            });
        let journal_record = Self::status_record(&active, &status, now, Some(&entry), true);
        let recent = RecentChild {
            subagent_id: active.subagent_id.clone(),
            parent_session_id: active.parent_session_id.clone(),
            delegation_id: active.delegation_id.clone(),
            task_index: active.task_index,
            depth: active.depth,
            goal: active.goal.clone(),
            model: journal_record.model.clone(),
            started_at: active.started_at,
            completed_at: now,
            status: status.clone(),
            entry: entry.clone(),
            live_transcript: active
                .live_transcript
                .as_ref()
                .map(LiveTranscriptWriter::path_string),
            resume: resume.clone(),
        };
        let mut event_to_deliver: Option<Value> = None;
        let mut interim_failure_notice: Option<Value> = None;
        {
            let mut state = lock(&self.state);
            if let Some(unit) = state.units.get_mut(&active.delegation_id) {
                unit.results.insert(active.task_index, entry.clone());
                unit.pending = unit.pending.saturating_sub(1);
                let mut emit: Option<Vec<usize>> = None;
                if unit.group_mode {
                    let key = active
                        .group
                        .clone()
                        .filter(|group| !group.trim().is_empty())
                        .unwrap_or_else(|| format!("__task_{}", active.task_index));
                    let indices = unit.groups.get(&key).cloned().unwrap_or_default();
                    let ready = !indices.is_empty()
                        && indices.iter().all(|index| unit.results.contains_key(index));
                    if ready && !unit.emitted_groups.contains(&key) {
                        unit.emitted_groups.insert(key);
                        emit = Some(indices);
                    }
                } else if unit.results.len() == unit.goals.len() {
                    emit = Some((0..unit.goals.len()).collect());
                }
                if let Some(indices) = emit {
                    let event = unit.build_event(&indices, now);
                    event_to_deliver = Some(event);
                } else if status != "completed"
                    && (unit.goals.len() > 1 || unit.group_mode)
                    && unit.results.len() < unit.goals.len()
                {
                    // Early per-task notice: surface a failed child of a still-running batch now
                    // instead of waiting for the slowest sibling (never persisted/claimed).
                    interim_failure_notice = Some(unit.build_failure_notice(&entry, now));
                }
                let complete = unit.results.len() == unit.goals.len();
                if complete {
                    state.units.remove(&active.delegation_id);
                }
            }
        }
        self.journal_record(journal_record);
        if let Some(mut event) = event_to_deliver {
            redact_event(&mut event);
            self.persist_and_deliver_completion(event);
        }
        if let Some(mut notice) = interim_failure_notice {
            redact_event(&mut notice);
            // Interim notices are in-process only: they never claim, acknowledge or dedup the
            // durable batch completion row.
            let _ = self.delivery.deliver_event(notice);
        }
        {
            let mut state = lock(&self.state);
            state.recent.insert(active.subagent_id.clone(), recent);
            if !state.recent_order.contains(&active.subagent_id) {
                state.recent_order.push_back(active.subagent_id.clone());
            }
            while state.recent_order.len() > RECENT_SUBAGENTS_CAP {
                if let Some(evicted) = state.recent_order.pop_front() {
                    state.recent.remove(&evicted);
                }
            }
        }
        self.bump_changed();
    }

    fn persist_and_deliver_completion(&self, event: Value) {
        let Some(delegation_id) = event
            .get("delegation_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            self.delivery.deliver(event);
            return;
        };
        let now = self.clock.now();
        let record = SubagentCompletionRecord::pending(delegation_id.clone(), event, now);
        {
            let mut state = lock(&self.state);
            state
                .completions
                .insert(delegation_id.clone(), record.clone());
        }
        self.journal_completion(&record);
        self.deliver_durable_event(&delegation_id);
    }

    /// Claim and deliver one pending durable completion event; returns whether it was accepted.
    pub fn deliver_durable_event(&self, delegation_id: &str) -> bool {
        let now = self.clock.now();
        let claim_id = format!(
            "registry:{}:{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..12]
        );
        let (snapshot, claimed) = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            let claimed = record.claim(&claim_id, now);
            (record.clone(), claimed)
        };
        self.journal_completion(&snapshot);
        if !claimed {
            return false;
        }
        let outcome = self.delivery.deliver_event(snapshot.event.clone());
        let updated = {
            let now = self.clock.now();
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return outcome == DeliveryOutcome::Accepted;
            };
            match outcome {
                DeliveryOutcome::Accepted => {
                    record.acknowledge(&claim_id, now);
                }
                DeliveryOutcome::Retry => {
                    record.release(&claim_id, now);
                }
                DeliveryOutcome::Deferred => {
                    record.defer(&claim_id, now);
                }
                DeliveryOutcome::Dropped => {
                    record.drop_claim(&claim_id, now);
                }
            }
            record.clone()
        };
        self.journal_completion(&updated);
        outcome == DeliveryOutcome::Accepted
    }

    /// Claim one pending completion delivery row (manual seam for RPC/CLI consumers).
    pub fn claim_completion_delivery(&self, delegation_id: &str, claim_id: &str) -> bool {
        let now = self.clock.now();
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            record.claim(claim_id, now);
            record.clone()
        };
        self.journal_completion(&snapshot);
        snapshot.claim_id.as_deref() == Some(claim_id)
    }

    pub fn complete_completion_delivery(&self, delegation_id: &str, claim_id: &str) -> bool {
        let now = self.clock.now();
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            if !record.acknowledge(claim_id, now) {
                return false;
            }
            record.clone()
        };
        self.journal_completion(&snapshot);
        true
    }

    pub fn release_completion_delivery(&self, delegation_id: &str, claim_id: &str) -> bool {
        let now = self.clock.now();
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            if !record.release(claim_id, now) {
                return false;
            }
            record.clone()
        };
        self.journal_completion(&snapshot);
        true
    }

    pub fn defer_completion_delivery(&self, delegation_id: &str, claim_id: &str) -> bool {
        let now = self.clock.now();
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            if !record.defer(claim_id, now) {
                return false;
            }
            record.clone()
        };
        self.journal_completion(&snapshot);
        true
    }

    pub fn drop_completion_delivery(&self, delegation_id: &str, claim_id: &str) -> bool {
        let now = self.clock.now();
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(record) = state.completions.get_mut(delegation_id) else {
                return false;
            };
            if !record.drop_claim(claim_id, now) {
                return false;
            }
            record.clone()
        };
        self.journal_completion(&snapshot);
        true
    }

    /// Durable completion row for one delegation id (for status/tests).
    pub fn completion_record(&self, delegation_id: &str) -> Option<SubagentCompletionRecord> {
        {
            let state = lock(&self.state);
            if let Some(record) = state.completions.get(delegation_id) {
                return Some(record.clone());
            }
        }
        let record = self.journal.as_ref()?.load_completion(delegation_id)?;
        let mut state = lock(&self.state);
        state
            .completions
            .entry(delegation_id.to_owned())
            .or_insert_with(|| record.clone());
        Some(record)
    }

    /// Restart replay: import persisted pending completions and offer every pending, unclaimed
    /// row whose age is within the replay window; older rows converge to terminal `dropped`.
    pub fn replay_pending_completions(&self) -> Vec<String> {
        let now = self.clock.now();
        if let Some(journal) = &self.journal {
            let persisted = journal.list_completions();
            let mut state = lock(&self.state);
            for record in persisted {
                let replace = state
                    .completions
                    .get(&record.delegation_id)
                    .is_none_or(|existing| record.updated_at > existing.updated_at);
                if replace {
                    state
                        .completions
                        .insert(record.delegation_id.clone(), record);
                }
            }
        }
        let mut expired = Vec::new();
        {
            let mut state = lock(&self.state);
            for record in state.completions.values_mut() {
                if record.is_pending()
                    && now - record.created_at > DELEGATION_REPLAY_MAX_AGE_SECONDS
                {
                    record.delivery_state = DELIVERY_DROPPED.to_owned();
                    record.claim_id = None;
                    record.claimed_at = None;
                    record.updated_at = now;
                    expired.push(record.clone());
                }
            }
        }
        // Persist expired transitions outside the state lock.
        for record in expired {
            self.journal_completion(&record);
        }
        let mut pending: Vec<(f64, String)> = {
            let state = lock(&self.state);
            let mut pending = state
                .completions
                .iter()
                .filter(|(_, record)| {
                    record.is_pending()
                        && record.delivery_attempts < DELEGATION_MAX_DELIVERY_ATTEMPTS
                        && !record.claim_is_live(now)
                })
                .map(|(id, record)| (record.created_at, id.clone()))
                .collect::<Vec<_>>();
            pending.sort_by(|left, right| {
                left.0
                    .total_cmp(&right.0)
                    .then_with(|| left.1.cmp(&right.1))
            });
            pending
        };
        let mut delivered = Vec::new();
        for (_, id) in pending.drain(..) {
            if self.deliver_durable_event(&id) {
                delivered.push(id);
            }
        }
        delivered
    }

    /// Persist the current resumable state of active children and cancel them for a gateway
    /// shutdown/restart (upstream `interrupt_all(resumable=True)`).
    pub fn mark_resumable_shutdown(&self) -> usize {
        let now = self.clock.now();
        let (count, records) = {
            let mut state = lock(&self.state);
            let mut records = Vec::new();
            let mut count = 0;
            for active in state.active.values_mut() {
                if active.status == "stopping" && active.cancel.is_cancelled() {
                    continue;
                }
                active.resumable = true;
                active.first_stopped_at = Some(active.first_stopped_at.unwrap_or(now));
                active.cancel.cancel();
                active.accepting_steer = false;
                active.status = "stopping".to_owned();
                let record = Self::status_record(active, "interrupted", now, None, true);
                records.push(record);
                count += 1;
            }
            (count, records)
        };
        for record in records {
            self.journal_record(record);
        }
        if count > 0 {
            self.bump_changed();
        }
        count
    }

    /// Advance stale-runner detection by one deterministic pass (driven by an idle poller or
    /// tests with a fake clock; no internal sleeps).
    pub fn sweep_stalled(self: &Arc<Self>) -> StallSweepReport {
        let now = self.clock.now();
        let mut report = StallSweepReport::default();
        let mut stalling_records = Vec::new();
        let mut expired: Vec<(String, ActiveChild)> = Vec::new();
        {
            let mut state = lock(&self.state);
            for active in state.active.values_mut() {
                if active.status == "stalling" {
                    let expired_grace = active.stalled_at.is_some_and(|stalled_at| {
                        now - stalled_at >= self.stall_config.grace_seconds
                    });
                    if expired_grace {
                        expired.push((active.subagent_id.clone(), active.clone()));
                    }
                    continue;
                }
                if active.status != "running" {
                    continue;
                }
                let token = active.activity.progress_token();
                if token != active.progress_token {
                    active.progress_token = token;
                    active.last_progress_at = now;
                }
                let in_tool = active.activity.in_tool();
                let quiet = (now - active.last_progress_at).max(0.0);
                let limit = self.stall_config.limit_for(in_tool);
                if quiet >= limit {
                    active.status = "stalling".to_owned();
                    active.stalled_at = Some(now);
                    active.stall_context = Some(StallContext {
                        quiet_seconds: quiet,
                        threshold_seconds: limit,
                        in_tool,
                        grace_seconds: self.stall_config.grace_seconds,
                    });
                    active.cancel.cancel();
                    report.newly_stalling.push(active.subagent_id.clone());
                    stalling_records
                        .push(Self::status_record(active, "stalling", now, None, false));
                }
            }
        }
        for record in stalling_records {
            self.journal_record(record);
        }
        for (id, active) in expired {
            let context = active.stall_context.clone().unwrap_or(StallContext {
                quiet_seconds: 0.0,
                threshold_seconds: self.stall_config.idle_seconds,
                in_tool: false,
                grace_seconds: self.stall_config.grace_seconds,
            });
            let mut entry = json!({
                "task_index": active.task_index,
                "status": "stalled",
                "summary": null,
                "error": format!(
                    "{} (after {}s with no progress)",
                    StallContext::error_text(&active.goal),
                    context.quiet_seconds.round()
                ),
                "api_calls": 0,
                "duration_seconds": round2((now - active.started_at).max(0.0)),
                "exit_reason": "stalled",
                "truncated": false,
                "tokens": {"input": 0, "output": 0},
                "tool_trace": [],
                "cost_usd": 0.0,
                "cost_status": "unknown",
                "subagent_id": active.subagent_id,
                "model": active.model,
            });
            if let Some(object) = entry.as_object_mut()
                && let Some(meta) = context.meta().as_object()
            {
                for (key, value) in meta {
                    object.insert(key.clone(), value.clone());
                }
                object.insert("stall_in_tool".to_owned(), json!(context.in_tool));
            }
            report.force_finalized.push(id.clone());
            self.finish_child(&id, Ok(entry));
        }
        if !report.newly_stalling.is_empty() || !report.force_finalized.is_empty() {
            self.bump_changed();
        }
        report
    }

    /// Advance the persisted-resumable auto-resume scheduler by one bounded pass.
    pub fn auto_resume_tick(self: &Arc<Self>) -> AutoResumeReport {
        let mut report = AutoResumeReport::default();
        if !self.auto_resume.enabled || self.is_spawn_paused() {
            return report;
        }
        let now = self.clock.now();
        let Some(journal) = self.journal.as_ref() else {
            return report;
        };
        let mut records: HashMap<String, SubagentStatusRecord> = HashMap::new();
        for record in journal.list() {
            let replace = records
                .get(&record.subagent_id)
                .is_none_or(|existing| record.updated_at >= existing.updated_at);
            if replace {
                records.insert(record.subagent_id.clone(), record);
            }
        }
        let mut candidates: Vec<SubagentStatusRecord> = records
            .into_values()
            .filter(|record| {
                record.resumable
                    && record.resume.is_some()
                    && matches!(
                        record.status.as_str(),
                        "running"
                            | "interrupted"
                            | "stalled"
                            | "failed"
                            | "error"
                            | "timeout"
                            | "stopping"
                    )
            })
            .collect();
        candidates.sort_by(|left, right| {
            left.updated_at
                .total_cmp(&right.updated_at)
                .then_with(|| left.subagent_id.cmp(&right.subagent_id))
        });
        let capacity = self.runner.limits().max_concurrent_children.max(1);
        let mut started = 0usize;
        for mut record in candidates {
            if started >= capacity {
                break;
            }
            {
                let state = lock(&self.state);
                if state.active.contains_key(&record.subagent_id) {
                    continue;
                }
            }
            let first_stopped_at = record.first_stopped_at.unwrap_or(now);
            if let Some(reason) =
                self.auto_resume
                    .give_up_reason(record.auto_attempts, first_stopped_at, now)
            {
                record.resumable = false;
                record.status = "failed".to_owned();
                record.error = Some(format!("automatic resume {reason}"));
                record.updated_at = now;
                record.completed_at = Some(now);
                self.journal_record(record.clone());
                let event = self.gave_up_event(&record, &reason, now);
                self.persist_and_deliver_completion(event);
                report.gave_up.push(record.subagent_id);
                continue;
            }
            let Some(parent) = record.parent_session_id.clone() else {
                continue;
            };
            let options = BackgroundDispatchOptions {
                resumable: true,
                auto_attempts: record.auto_attempts.saturating_add(1),
                first_stopped_at: Some(first_stopped_at),
                ..BackgroundDispatchOptions::default()
            };
            match self.continue_subagent(
                Some(&parent),
                &record.subagent_id,
                AUTO_RESUME_MESSAGE,
                options,
            ) {
                Ok(_) => {
                    started += 1;
                    report.resumed.push(record.subagent_id.clone());
                }
                Err(error)
                    if error.contains("still running")
                        || error.contains("paused")
                        || error.contains("capacity") => {}
                Err(error) => {
                    record.resumable = false;
                    record.updated_at = now;
                    record.error = Some(format!("automatic continue refused: {error}"));
                    self.journal_record(record);
                }
            }
        }
        report
    }

    fn gave_up_event(&self, record: &SubagentStatusRecord, reason: &str, now: f64) -> Value {
        let mut event = json!({
            "type": "async_delegation",
            "delegation_id": record.delegation_id,
            "session_key": record.parent_session_id.clone().unwrap_or_default(),
            "parent_session_id": record.parent_session_id,
            "goal": record.goal,
            "status": "failed",
            "error": format!("automatic resume {reason}"),
            "exit_reason": "error",
            "subagent_id": record.subagent_id,
            "task_index": record.task_index,
            "dispatched_at": record.started_at,
            "completed_at": now,
            "auto_gave_up": reason,
        });
        redact_value(&mut event);
        event
    }

    fn owns(state: &RegistryState, parent_session_id: Option<&str>, subagent_id: &str) -> bool {
        if let Some(active) = state.active.get(subagent_id) {
            return parent_session_id
                .is_none_or(|parent| active.parent_session_id.as_deref() == Some(parent));
        }
        state.recent.get(subagent_id).is_some_and(|record| {
            parent_session_id
                .is_none_or(|parent| record.parent_session_id.as_deref() == Some(parent))
        })
    }

    /// `action='list'`: live children owned by `parent_session_id`.
    pub fn list(&self, parent_session_id: Option<&str>) -> Value {
        let now = self.clock.now();
        let entries: Vec<Value> = {
            let state = lock(&self.state);
            let mut entries: Vec<&ActiveChild> = state
                .active
                .values()
                .filter(|child| {
                    parent_session_id
                        .is_none_or(|parent| child.parent_session_id.as_deref() == Some(parent))
                })
                .collect();
            entries.sort_by(|left, right| {
                left.started_at
                    .total_cmp(&right.started_at)
                    .then_with(|| left.subagent_id.cmp(&right.subagent_id))
            });
            entries
                .into_iter()
                .map(|child| active_snapshot_json(child, now))
                .collect()
        };
        let mut payload = Map::new();
        payload.insert("action".to_owned(), json!("list"));
        payload.insert("count".to_owned(), json!(entries.len()));
        payload.insert("subagents".to_owned(), Value::Array(entries));
        if payload
            .get("subagents")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            payload.insert(
                "note".to_owned(),
                json!("No live subagents right now. Children that already finished have delivered (or will deliver) their results as normal completion messages — there is nothing to steer or stop."),
            );
        }
        Value::Object(payload)
    }

    /// RPC list snapshot including finished durable-looking recent entries (owned only).
    pub fn list_snapshot(&self, parent_session_id: &str) -> Vec<Value> {
        let now = self.clock.now();
        let mut entries: Vec<Value> = {
            let state = lock(&self.state);
            let mut active: Vec<&ActiveChild> = state
                .active
                .values()
                .filter(|child| child.parent_session_id.as_deref() == Some(parent_session_id))
                .collect();
            active.sort_by(|left, right| left.started_at.total_cmp(&right.started_at));
            active
                .into_iter()
                .map(|child| active_snapshot_json(child, now))
                .collect()
        };
        let recent: Vec<Value> = {
            let state = lock(&self.state);
            let mut records: Vec<&RecentChild> = state
                .recent
                .values()
                .filter(|record| record.parent_session_id.as_deref() == Some(parent_session_id))
                .collect();
            records.sort_by(|left, right| right.completed_at.total_cmp(&left.completed_at));
            records
                .into_iter()
                .map(|record| {
                    json!({
                        "subagent_id": record.subagent_id,
                        "parent_id": Value::Null,
                        "depth": record.depth,
                        "task_index": record.task_index,
                        "goal": record.goal,
                        "delegation_id": record.delegation_id,
                        "model": record.model,
                        "started_at": record.started_at,
                        "status": record.status,
                        "accepting_steer": false,
                        "live_transcript": record.live_transcript,
                        "child_session_id": record.resume.as_ref().map(|resume| resume.child_session_id.clone()),
                        "finished": true,
                    })
                })
                .collect()
        };
        let live_ids: HashSet<String> = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .get("subagent_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        for record in recent {
            if let Some(id) = record.get("subagent_id").and_then(Value::as_str)
                && live_ids.contains(id)
            {
                continue;
            }
            entries.push(record);
        }
        entries
    }

    /// All live children across every parent session (`delegation.status`).
    pub fn list_active_snapshot(&self) -> Vec<Value> {
        let now = self.clock.now();
        let state = lock(&self.state);
        let mut active: Vec<&ActiveChild> = state.active.values().collect();
        active.sort_by(|left, right| {
            left.started_at
                .total_cmp(&right.started_at)
                .then_with(|| left.subagent_id.cmp(&right.subagent_id))
        });
        active
            .into_iter()
            .map(|child| {
                let mut value = active_snapshot_json(child, now);
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "owner_agent_session_id".to_owned(),
                        json!(child.parent_session_id),
                    );
                }
                value
            })
            .collect()
    }

    /// Active child counts keyed by parent session id (`subagent.roster`).
    pub fn roster_counts(&self) -> Vec<(String, usize)> {
        let state = lock(&self.state);
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for child in state.active.values() {
            if let Some(parent) = &child.parent_session_id {
                *counts.entry(parent.clone()).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    }

    pub fn active_count(&self) -> usize {
        lock(&self.state).active.len()
    }

    pub fn active_count_for(&self, parent_session_id: &str) -> usize {
        lock(&self.state)
            .active
            .values()
            .filter(|child| child.parent_session_id.as_deref() == Some(parent_session_id))
            .count()
    }

    /// `action='steer'`: queue course correction into a live owned child.
    pub fn steer(
        &self,
        parent_session_id: Option<&str>,
        subagent_id: &str,
        message: &str,
    ) -> Result<Value, String> {
        let sid = subagent_id.trim();
        if sid.is_empty() {
            return Err("action='steer' requires subagent_id (from the spawn dispatch response or action='list').".to_owned());
        }
        if message.trim().is_empty() {
            return Err(
                "action='steer' requires a non-empty 'message' describing the course correction."
                    .to_owned(),
            );
        }
        let state = lock(&self.state);
        if let Some(active) = state.active.get(sid) {
            if !Self::owns(&state, parent_session_id, sid) {
                return Err(format!(
                    "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
                ));
            }
            if !active.accepting_steer {
                return Err(format!(
                    "Subagent '{sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up."
                ));
            }
            if !active.steer.push(message.trim()) {
                return Err(format!(
                    "Subagent '{sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up."
                ));
            }
            return Ok(json!({
                "action": "steer",
                "subagent_id": sid,
                "status": "queued",
                "note": "Steering text queued. The subagent sees it as a user message after its current tool calls, which are never cut. If the child finishes before a delivery boundary remains, the text is reported back as missed_steer in its completion entry.",
            }));
        }
        if !Self::owns(&state, parent_session_id, sid) {
            return Err(format!(
                "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
            ));
        }
        Err(format!(
            "Subagent '{sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up."
        ))
    }

    /// `action='stop'`: request cooperative cancellation of one live owned child.
    pub fn stop(
        &self,
        parent_session_id: Option<&str>,
        subagent_id: &str,
    ) -> Result<Value, String> {
        let sid = subagent_id.trim();
        if sid.is_empty() {
            return Err("action='stop' requires subagent_id (from the spawn dispatch response or action='list').".to_owned());
        }
        let (active_snapshot, record) = {
            let mut state = lock(&self.state);
            if !Self::owns(&state, parent_session_id, sid) {
                return Err(format!(
                    "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
                ));
            }
            if let Some(active) = state.active.get_mut(sid) {
                active.cancel.cancel();
                active.accepting_steer = false;
                active.status = "stopping".to_owned();
                let snapshot = active.clone();
                let record =
                    Self::status_record(&snapshot, "stopping", self.clock.now(), None, false);
                (snapshot, Some(record))
            } else {
                return Err(format!(
                    "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children."
                ));
            }
        };
        let _ = active_snapshot;
        if let Some(record) = record {
            self.journal_record(record);
        }
        self.bump_changed();
        Ok(json!({
            "action": "stop",
            "subagent_id": sid,
            "status": "interrupt_requested",
            "note": "The subagent stops at its next iteration boundary (in-flight tool calls are asked to cancel). Its partial result still re-enters the conversation as a completion message — do not wait or poll.",
        }))
    }

    /// Stop every live child owned by `parent_session_id` (used by `/stop`, `/new`, exit).
    pub fn stop_all_for_session(&self, parent_session_id: &str) -> usize {
        let mut cancelled = 0;
        {
            let mut state = lock(&self.state);
            for active in state.active.values_mut() {
                if active.parent_session_id.as_deref() == Some(parent_session_id)
                    && active.status != "stopping"
                {
                    active.cancel.cancel();
                    active.accepting_steer = false;
                    active.status = "stopping".to_owned();
                    cancelled += 1;
                }
            }
        }
        if cancelled > 0 {
            self.bump_changed();
        }
        cancelled
    }

    /// Cancel every active child regardless of owner (process shutdown/reset).
    pub fn cancel_all(&self) -> usize {
        let mut cancelled = 0;
        {
            let mut state = lock(&self.state);
            for active in state.active.values_mut() {
                if !active.cancel.is_cancelled() {
                    active.cancel.cancel();
                    active.accepting_steer = false;
                    active.status = "stopping".to_owned();
                    cancelled += 1;
                }
            }
        }
        if cancelled > 0 {
            self.bump_changed();
        }
        cancelled
    }

    /// Bounded live transcript tail for an owned active or retained child.
    pub fn tail(
        &self,
        parent_session_id: Option<&str>,
        subagent_id: &str,
        max_bytes: usize,
    ) -> Value {
        let max_bytes = if max_bytes == 0 {
            DEFAULT_TAIL_BYTES
        } else {
            max_bytes
        };
        let path: Option<PathBuf> = {
            let state = lock(&self.state);
            if let Some(active) = state.active.get(subagent_id) {
                if !Self::owns(&state, parent_session_id, subagent_id) {
                    None
                } else {
                    active
                        .live_transcript
                        .as_ref()
                        .map(|writer| writer.path().to_path_buf())
                }
            } else if let Some(record) = state.recent.get(subagent_id) {
                if !Self::owns(&state, parent_session_id, subagent_id) {
                    None
                } else {
                    record.live_transcript.as_ref().map(PathBuf::from)
                }
            } else {
                None
            }
        };
        let Some(path) = path else {
            return json!({
                "subagent_id": subagent_id,
                "available": false,
                "text": "",
                "truncated": false,
            });
        };
        let Some((text, truncated)) = read_tail_path(&path, max_bytes) else {
            return json!({
                "subagent_id": subagent_id,
                "available": false,
                "text": "",
                "truncated": false,
            });
        };
        json!({
            "subagent_id": subagent_id,
            "available": true,
            "text": text,
            "truncated": truncated,
        })
    }

    /// Wait until a child reaches a terminal state and return its settled entry.
    /// Uses a watch channel; no sleeps or polling.
    pub async fn wait_for_terminal(&self, subagent_id: &str) -> Value {
        let mut receiver = self.changed_tx.subscribe();
        loop {
            {
                let state = lock(&self.state);
                if let Some(record) = state.recent.get(subagent_id) {
                    return record.entry.clone();
                }
            }
            if receiver.changed().await.is_err() {
                return json!({"status": "unknown"});
            }
        }
    }

    /// Render one queued async delegation event exactly as CLI/RPC surfaces consume it.
    pub fn render_notice(event: &Value) -> Option<String> {
        format_process_notification(event)
    }
}

fn redact_string(text: &str) -> String {
    redact_for_export(Some(text)).unwrap_or_else(|| "[redaction-unavailable]".to_owned())
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            let cleaned = redact_string(text);
            if cleaned != *text {
                *text = cleaned;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                let cleaned_key = redact_string(key);
                if matches!(item, Value::String(_)) && is_secret_key(&cleaned_key) {
                    *item = json!(redact_string(&item.to_string()));
                } else {
                    redact_value(item);
                }
            }
        }
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("credential")
        || lower.contains("authorization")
        || lower.contains("cookie")
}

fn redact_entry(entry: &mut Value) {
    let Some(object) = entry.as_object_mut() else {
        redact_value(entry);
        return;
    };
    let original_summary = object
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_owned);
    for (key, value) in object.iter_mut() {
        if matches!(
            key.as_str(),
            "task_index"
                | "model"
                | "group"
                | "_child_role"
                | "status"
                | "exit_reason"
                | "subagent_id"
                | "live_transcript"
                | "truncated"
                | "api_calls"
                | "duration_seconds"
                | "tokens"
                | "cost_usd"
                | "cost_status"
                | "schema_valid"
                | "schema_retries"
                | "stalled_after_quiet_seconds"
                | "stall_threshold_seconds"
                | "stall_phase"
                | "stall_grace_seconds"
                | "stall_in_tool"
                | "auto_gave_up"
        ) {
            continue;
        }
        if matches!(
            key.as_str(),
            "summary" | "error" | "schema_note" | "missed_steer"
        ) {
            if let Some(text) = value.as_str() {
                let cleaned = redact_string(text);
                if cleaned != text {
                    *value = json!(cleaned);
                }
            }
        } else {
            redact_value(value);
        }
    }
    let changed = original_summary.as_deref() != object.get("summary").and_then(Value::as_str);
    if changed && object.get("schema_valid") == Some(&json!(true)) {
        object.insert("schema_valid".to_owned(), json!(false));
        object.insert(
            "schema_errors".to_owned(),
            json!([
                "The redacted summary has not been validated against the original output_schema."
            ]),
        );
        object.insert(
            "schema_note".to_owned(),
            json!("Secret redaction changed the delivered summary; do not treat it as validated output."),
        );
    } else if changed {
        object.remove("schema_errors");
    }
}

fn redact_event(event: &mut Value) {
    let Some(object) = event.as_object_mut() else {
        redact_value(event);
        return;
    };
    if let Some(Value::Array(results)) = object.get_mut("results") {
        for entry in results {
            redact_entry(entry);
        }
    }
    let keys: Vec<String> = object.keys().cloned().collect();
    for key in keys {
        if matches!(
            key.as_str(),
            "type"
                | "delegation_id"
                | "session_key"
                | "origin_ui_session_id"
                | "origin_session_id"
                | "parent_session_id"
                | "goal"
                | "goals"
                | "context"
                | "toolsets"
                | "role"
                | "model"
                | "group"
                | "dispatched_at"
                | "completed_at"
                | "is_batch"
                | "task_failure_notice"
                | "n_tasks"
                | "status"
                | "results"
                | "total_duration_seconds"
                | "subagent_id"
                | "task_index"
                | "api_calls"
                | "duration_seconds"
                | "exit_reason"
                | "truncated"
                | "tokens"
                | "cost_usd"
                | "cost_status"
                | "schema_valid"
                | "schema_retries"
                | "live_transcript"
                | "stalled_after_quiet_seconds"
                | "stall_threshold_seconds"
                | "stall_phase"
                | "stall_grace_seconds"
                | "stall_in_tool"
                | "auto_gave_up"
        ) {
            continue;
        }
        if matches!(
            key.as_str(),
            "summary" | "error" | "schema_note" | "missed_steer"
        ) {
            if let Some(Value::String(text)) = object.get_mut(&key) {
                let cleaned = redact_string(text);
                if cleaned != *text {
                    *text = cleaned;
                }
            }
        } else if let Some(value) = object.get_mut(&key) {
            redact_value(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ImmediateRunner;

    #[async_trait]
    impl BackgroundSubagentRunner for ImmediateRunner {
        async fn run_child(&self, request: BackgroundRunRequest) -> Result<Value, String> {
            request.activity.set_child_session_id("child-session-1");
            Ok(json!({
                "task_index": request.task_index,
                "status": "completed",
                "summary": "sk-proj-secretvalue1234567890 done",
                "api_calls": 1,
                "duration_seconds": 0.1,
                "exit_reason": "completed",
                "model": "fake-model",
            }))
        }
    }

    #[tokio::test]
    async fn dispatch_delivers_redacted_event_and_journals_tail() {
        struct Journal(Mutex<Vec<SubagentStatusRecord>>);
        impl SubagentJournal for Journal {
            fn record(&self, record: &SubagentStatusRecord) {
                lock(&self.0).push(record.clone());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let delivery = Arc::new(RecordingDelivery::new());
        let journal = Arc::new(Journal(Mutex::new(Vec::new())));
        let registry = Arc::new(
            BackgroundSubagentRegistry::new(
                Arc::new(ImmediateRunner),
                Arc::new(crate::clock::FakeClock::new(100.0)),
                dir.path().to_path_buf(),
            )
            .with_delivery(Arc::clone(&delivery) as Arc<dyn CompletionDelivery>)
            .with_journal(Arc::clone(&journal) as Arc<dyn SubagentJournal>),
        );
        let handle = registry
            .dispatch(
                Some("parent-1".to_owned()),
                vec![SubagentTask {
                    goal: "inspect a module".to_owned(),
                    context: None,
                    output_schema: None,
                    images: Vec::new(),
                    group: None,
                }],
                BackgroundDispatchOptions::default(),
            )
            .unwrap();
        assert_eq!(handle["status"], json!("dispatched"));
        let subagent_id = handle["subagent_ids"][0].as_str().unwrap().to_owned();
        let entry = registry.wait_for_terminal(&subagent_id).await;
        assert_eq!(entry["status"], json!("completed"));
        assert!(
            !entry["summary"]
                .as_str()
                .unwrap()
                .contains("secretvalue1234567890")
        );
        let event = delivery.last().unwrap();
        assert_eq!(event["type"], json!("async_delegation"));
        assert_eq!(event["subagent_id"], json!(subagent_id));
        assert!(
            !event["summary"]
                .as_str()
                .unwrap()
                .contains("secretvalue1234567890")
        );
        let events = journal.0.lock().unwrap();
        assert_eq!(events.first().unwrap().status, "running");
        let completed = events.last().unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(
            completed.child_session_id.as_deref(),
            Some("child-session-1")
        );
        assert!(
            completed
                .transcript_tail
                .as_deref()
                .unwrap_or("")
                .contains("kickoff")
        );
        assert!(std::path::Path::new(handle["live_transcripts"][0].as_str().unwrap()).is_file());
    }
}
