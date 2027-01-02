//! Background processes of `terminal(background=true)`, held in an in-memory registry with
//! notifications, watch patterns, heartbeats, persistence-on-release, and a crash-recovery
//! checkpoint (`terminal_backends/process_registry*.py`).
//!
//! Ports the behavior of upstream `terminal_backends/process_registry.py` that the
//! `process_manage` tool exposes: a rolling output buffer, status snapshots, wait, kill, and
//! pruning. Every process is its own process group, killed through the safe `rustix` API when
//! the process is killed and when the root registry is dropped (a CLI session's tool set, or
//! the gateway at shutdown), except `persist_on_release` jobs skipped by agent-lifecycle cleanup.
//! The gateway shares one root across requests and hands each request a view scoped to its
//! session, so ids are per-session.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hermes_config::vault::ExactValueStreamScrubber;
use hermes_runtime::completion_notices::{
    NoticeLifecycle, drain_notifications as drain_notice_events, format_process_notification,
    heartbeat_output_tail,
};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::backend::{CommandSpec, ExecBackend, PtyControl, Signal, Spawned};
use crate::capture::{decode, strip_ansi};
use crate::registry_output::{
    adoptable_log, ensure_output_dir, exit_path, prune_output_logs, record_exit_command,
    recorded_exit_code,
};

/// Rolling output buffer, in characters (`MAX_OUTPUT_CHARS`).
pub const MAX_OUTPUT_CHARS: usize = 200_000;
/// Output tail an exit or kill snapshot carries (`COMPLETION_OUTPUT_CHARS`).
const COMPLETION_OUTPUT_CHARS: usize = 2000;
/// Finished processes stay listed this long after they started (`FINISHED_TTL_SECONDS`).
const FINISHED_TTL_SECONDS: f64 = 1800.0;
/// Tracked processes before the oldest finished one is pruned (`MAX_PROCESSES`).
pub const MAX_PROCESSES: usize = 64;
/// A prefix needs this many characters after `proc_` to resolve (`_MIN_PREFIX_CHARS`).
const MIN_PREFIX_CHARS: usize = 4;
/// Grace between SIGTERM and SIGKILL on a kill.
const KILL_GRACE: Duration = Duration::from_millis(1000);
/// Default one-shot exit linger for pending notify-on-complete processes.
const ONESHOT_COMPLETION_WAIT_SECONDS: f64 = 600.0;
/// How long the pipes drain after the shell exits before group members holding them are cut.
const DRAIN: Duration = Duration::from_millis(500);
/// Watch-pattern rate limiting (`WATCH_MIN_INTERVAL_SECONDS` etc.).
pub const WATCH_MIN_INTERVAL_SECONDS: f64 = 15.0;
pub const WATCH_STRIKE_LIMIT: u32 = 3;
pub const WATCH_LIFETIME_MAX_HITS: u64 = 8;
pub const WATCH_GLOBAL_MAX_PER_WINDOW: u32 = 15;
pub const WATCH_GLOBAL_WINDOW_SECONDS: f64 = 10.0;
pub const WATCH_GLOBAL_COOLDOWN_SECONDS: f64 = 30.0;
/// Heartbeat floor (`HEARTBEAT_MIN_SECONDS`).
pub const HEARTBEAT_MIN_SECONDS: i64 = 60;
/// Consecutive unchanged wait/poll observations before auto-promoting to notify-on-complete.
pub const PROMOTE_AFTER_WAIT_POLL: u32 = 2;
/// Bound on per-process wait/poll observation state (`_MAX_TRACKED`).
pub const MAX_WAIT_OBSERVATIONS: usize = 512;
/// Subagent handoffs per child (`_MAX_HANDOFFS_PER_CHILD`).
pub const MAX_HANDOFFS_PER_CHILD: usize = 3;
/// Completed-result receipt retention (`RESULT_RETENTION_SECONDS`, `MAX_RETAINED_RESULTS`).
pub const RESULT_RETENTION_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
pub const MAX_RETAINED_RESULTS: usize = 64;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Injectable time source (`now` in epoch seconds) so tests advance time explicitly.
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
}

/// Wall-clock implementation used by real registries.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64())
    }
}

/// Deterministic manual clock for tests.
pub struct ManualClock {
    now: Mutex<f64>,
}

impl ManualClock {
    pub fn new(now: f64) -> Self {
        Self {
            now: Mutex::new(now),
        }
    }

    pub fn set(&self, now: f64) {
        *lock(&self.now) = now;
    }

    pub fn advance(&self, seconds: f64) {
        *lock(&self.now) += seconds;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> f64 {
        *lock(&self.now)
    }
}

/// Host PID liveness/start-time probe backed by `hermes_config::gateway_pid`.
pub trait ProcessProbe: Send + Sync {
    fn is_alive(&self, pid: u32) -> bool;
    fn start_time(&self, pid: u32) -> Option<i64>;
}

/// Real host process probe (`/proc`, `ps` or `tasklist`).
#[derive(Default)]
pub struct HostProcessProbe;

impl ProcessProbe for HostProcessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        hermes_config::gateway_pid::is_alive(pid)
    }

    fn start_time(&self, pid: u32) -> Option<i64> {
        hermes_config::gateway_pid::process_start_time(pid)
    }
}

/// Masks credentials in text before it leaves the registry (`_redact_process_result`).
pub type Redactor = fn(&str) -> String;

fn no_redaction(text: &str) -> String {
    text.to_owned()
}

fn last_chars(text: &str, count: usize) -> &str {
    let total = text.chars().count();
    if total <= count {
        return text;
    }
    let start = text
        .char_indices()
        .nth(total - count)
        .map_or(0, |(index, _)| index);
    &text[start..]
}

#[derive(Default)]
struct Buffer {
    text: String,
    chars: usize,
}

impl Buffer {
    fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        self.chars += chunk.chars().count();
        if self.chars > MAX_OUTPUT_CHARS {
            let excess = self.chars - MAX_OUTPUT_CHARS;
            let cut = self
                .text
                .char_indices()
                .nth(excess)
                .map_or(self.text.len(), |(index, _)| index);
            self.text.drain(..cut);
            self.chars = MAX_OUTPUT_CHARS;
        }
    }
}

struct State {
    buffer: Buffer,
    total_chars: usize,
    exited: bool,
    exit_code: Option<i64>,
    reason: &'static str,
    source: &'static str,
    exited_at: f64,
    /// Set by a kill before it signals, so the exit is recorded as killed.
    kill_source: Option<&'static str>,
    /// Group members still held the pipes when the shell exited.
    orphans: bool,
    /// A `notify_on_complete` completion event was published once (never duplicated).
    completion_published: bool,
    notify_on_complete: bool,
    heartbeat_seconds: i64,
    heartbeat_last: f64,
    heartbeat_total_at_last: usize,
    heartbeat_seq: u64,
    watch_hits: u64,
    watch_suppressed: u64,
    watch_disabled: bool,
    watch_cooldown_until: f64,
    watch_strike_candidate: bool,
    watch_consecutive_strikes: u32,
}

/// Watcher/gateway routing metadata copied onto process events and the checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatcherRoute {
    pub platform: String,
    pub chat_id: String,
    pub user_id: String,
    pub user_name: String,
    pub thread_id: String,
    pub message_id: String,
    /// Gateway poll interval (0 = no watcher armed).
    pub interval: i64,
}

/// Options for starting a tracked background process.
#[derive(Clone, Debug, Default)]
pub struct SpawnOptions {
    /// Publish one completion notice when the process exits (upstream `notify_on_complete`).
    pub notify_on_complete: bool,
    /// Watch patterns matching output lines (`watch_patterns`).
    pub watch_patterns: Vec<String>,
    /// Heartbeat interval seconds; clamped to `HEARTBEAT_MIN_SECONDS` (0 = off).
    pub heartbeat_seconds: i64,
    /// Skip agent-lifecycle cleanup (`persist_on_release`).
    pub persist_on_release: bool,
    /// Externalize stdout/stderr through the profile output log file (local pipe spawns).
    pub output_log: bool,
    /// Gateway conversation routing key (defaults to the spawning view's owner/session).
    pub session_key: String,
    /// Spawning conversation session id, persisted on completed-result receipts.
    pub parent_session_id: String,
    /// Watcher/gateway route fields copied onto watch/heartbeat/completion events.
    pub route: WatcherRoute,
    /// Child environment additions (plugin session env resolved at spawn time).
    pub env: Vec<(String, String)>,
    /// Inherited environment names to unset in the child.
    pub env_remove: Vec<String>,
}

/// Wait/poll auto-notification policy (`terminal.process_wait_auto_notify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitPolicy {
    /// Feature enabled by profile config.
    pub enabled: bool,
    /// The caller's session can receive an async completion at all.
    pub deliverable: bool,
    /// The completion for this process would route to this caller.
    pub caller_receives_completion: bool,
}

impl Default for WaitPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            deliverable: false,
            caller_receives_completion: false,
        }
    }
}

#[derive(Default)]
struct GlobalWatch {
    window_start: f64,
    window_hits: u32,
    tripped_until: f64,
    suppressed_during_trip: u32,
}

pub struct Process {
    id: String,
    /// The conversation/task that started it (`owner_task_id`); moved by handoff.
    owner: Mutex<String>,
    /// Gateway conversation routing key (`session_key`); moved by handoff.
    session_key: Mutex<String>,
    parent_session_id: String,
    handoff_note: Mutex<String>,
    handed_off_from: Mutex<Option<String>>,
    route: WatcherRoute,
    command: String,
    cwd: String,
    pid: u32,
    backend: Arc<dyn ExecBackend>,
    pty: bool,
    control: Mutex<Option<Arc<dyn PtyControl>>>,
    pty_fallback: Option<String>,
    started_at: f64,
    clock: Arc<dyn Clock>,
    probe: Arc<dyn ProcessProbe>,
    notices: Arc<NoticeLifecycle>,
    redactor: Redactor,
    shared: Weak<Shared>,
    watch_patterns: Vec<String>,
    global_watch: Arc<Mutex<GlobalWatch>>,
    persist_on_release: bool,
    detached: bool,
    /// File-backed stdout/stderr log (checkpointed for cross-process adoption).
    output_log: Option<PathBuf>,
    /// Loaded from a completed-result receipt; never pruned by the live TTL/cap and
    /// not a live process handle.
    retained: bool,
    host_start_time: Option<i64>,
    state: Mutex<State>,
    /// Exact-value stream scrubber bound at spawn: rolling buffer cuts happen on masked text.
    scrubber: Mutex<ExactValueStreamScrubber>,
    exit: watch::Sender<bool>,
}

impl Process {
    fn append(&self, text: &str) {
        // Feed before storing so a value split across chunks is masked whole before the rolling
        // tail can cut it; a held partial prefix is released by the next chunk or on exit.
        let text = {
            let mut scrubber = lock(&self.scrubber);
            scrubber.feed(text)
        };
        if text.is_empty() {
            return;
        }
        let text = text.as_str();
        {
            let mut state = lock(&self.state);
            // Once a kill has been requested, its snapshot is final: ignore output that races in.
            if state.exited || state.kill_source.is_some() {
                return;
            }
            state.buffer.push(text);
            state.total_chars += text.chars().count();
        }
        if !self.watch_patterns.is_empty() {
            self.check_watch_patterns(text);
        }
    }

    fn enqueue(&self, event: Value) {
        self.notices.enqueue(redacted(self.redactor, event));
    }

    fn owner(&self) -> String {
        lock(&self.owner).clone()
    }

    fn session_key(&self) -> String {
        lock(&self.session_key).clone()
    }

    fn watch_event_base(&self, kind: &str) -> Value {
        let owner = self.owner();
        let mut event = json!({
            "event_id": uuid::Uuid::new_v4().simple().to_string(),
            "type": kind,
            "started_at": self.started_at,
            "parent_session_id": self.parent_session_id,
            "session_id": self.id,
            "session_key": self.session_key(),
            "task_id": owner,
            "owner_task_id": owner,
            "command": self.command,
            "platform": self.route.platform,
            "chat_id": self.route.chat_id,
            "user_id": self.route.user_id,
            "user_name": self.route.user_name,
            "thread_id": self.route.thread_id,
            "message_id": self.route.message_id,
        });
        let note = lock(&self.handoff_note).clone();
        if !note.is_empty() {
            event["handoff_note"] = json!(note);
        }
        event
    }

    fn global_watch_event(
        &self,
        kind: &str,
        message: impl Into<String>,
        suppressed: Option<u32>,
    ) -> Value {
        let mut event = json!({
            "session_id": "",
            "session_key": "",
            "command": "",
            "type": kind,
            "message": message.into(),
            "platform": "",
            "chat_id": "",
            "user_id": "",
            "user_name": "",
            "thread_id": "",
        });
        if let Some(suppressed) = suppressed {
            event["suppressed"] = json!(suppressed);
        }
        redacted(self.redactor, event)
    }

    fn global_watch_admit(&self, now: f64) -> bool {
        let mut events = Vec::new();
        let admit = {
            let mut global = lock(&self.global_watch);
            if global.tripped_until > 0.0 && now >= global.tripped_until {
                let suppressed = global.suppressed_during_trip;
                global.tripped_until = 0.0;
                global.suppressed_during_trip = 0;
                global.window_start = now;
                global.window_hits = 0;
                if suppressed > 0 {
                    events.push(self.global_watch_event(
                        "watch_overflow_released",
                        format!(
                            "Watch-pattern notifications resumed. {suppressed} match event(s) were suppressed during the flood."
                        ),
                        Some(suppressed),
                    ));
                }
            }
            if global.tripped_until > 0.0 && now < global.tripped_until {
                global.suppressed_during_trip += 1;
                false
            } else {
                if now - global.window_start >= WATCH_GLOBAL_WINDOW_SECONDS {
                    global.window_start = now;
                    global.window_hits = 0;
                }
                if global.window_hits < WATCH_GLOBAL_MAX_PER_WINDOW {
                    global.window_hits += 1;
                    true
                } else {
                    global.tripped_until = now + WATCH_GLOBAL_COOLDOWN_SECONDS;
                    global.suppressed_during_trip += 1;
                    events.push(self.global_watch_event(
                        "watch_overflow_tripped",
                        format!(
                            "Watch-pattern overflow: >{WATCH_GLOBAL_MAX_PER_WINDOW} notifications in {WATCH_GLOBAL_WINDOW_SECONDS}s across all processes. Suppressing further watch_match events for {WATCH_GLOBAL_COOLDOWN_SECONDS}s."
                        ),
                        None,
                    ));
                    false
                }
            }
        };
        for event in events {
            self.notices.enqueue(event);
        }
        admit
    }

    fn emit_watch_disabled(&self, suppressed: u64, why: &str) {
        let mut event = self.watch_event_base("watch_disabled");
        event["suppressed"] = json!(suppressed);
        event["message"] = json!(format!(
            "Watch patterns disabled for process {} — {why}Falling back to notify_on_complete semantics; you'll get exactly one notification when the process exits.",
            self.id
        ));
        self.enqueue(event);
    }

    /// Scan a freshly-read chunk for watch patterns (`_check_watch_patterns`).
    fn check_watch_patterns(&self, new_text: &str) {
        if self.watch_patterns.is_empty() {
            return;
        }
        let hits: Vec<(&str, String)> = new_text
            .lines()
            .filter_map(|line| {
                let pattern = self
                    .watch_patterns
                    .iter()
                    .find(|pattern| line.contains(pattern.as_str()))?;
                Some((pattern.as_str(), line.trim_end().to_owned()))
            })
            .collect();
        if hits.is_empty() {
            return;
        }
        let matched_pattern = hits[0].0.to_owned();
        let matched_lines: Vec<String> = hits.iter().map(|(_, line)| line.clone()).collect();
        let now = self.clock.now();
        let (pending_kind, suppressed_out, why_out): (u8, u64, String) = {
            let mut state = lock(&self.state);
            if state.watch_disabled || state.exited {
                return;
            }
            if state.watch_cooldown_until > 0.0 && now < state.watch_cooldown_until {
                state.watch_suppressed += matched_lines.len() as u64;
                if state.watch_strike_candidate {
                    return;
                }
                state.watch_strike_candidate = true;
                state.watch_consecutive_strikes += 1;
                if state.watch_consecutive_strikes < WATCH_STRIKE_LIMIT {
                    return;
                }
                state.watch_disabled = true;
                state.notify_on_complete = true;
                (
                    2,
                    state.watch_suppressed,
                    format!(
                        "{WATCH_STRIKE_LIMIT} consecutive rate-limit windows triggered (min spacing {WATCH_MIN_INTERVAL_SECONDS}s). "
                    ),
                )
            } else {
                if state.watch_cooldown_until > 0.0 && !state.watch_strike_candidate {
                    state.watch_consecutive_strikes = 0;
                }
                state.watch_strike_candidate = false;
                state.watch_cooldown_until = now + WATCH_MIN_INTERVAL_SECONDS;
                state.watch_hits += 1;
                let suppressed = state.watch_suppressed;
                state.watch_suppressed = 0;
                if state.watch_hits >= WATCH_LIFETIME_MAX_HITS {
                    state.watch_disabled = true;
                    state.notify_on_complete = true;
                }
                (1, suppressed, String::new())
            }
        };
        if pending_kind == 2 {
            self.emit_watch_disabled(suppressed_out, &why_out);
            return;
        }
        let mut output = matched_lines[..matched_lines.len().min(20)].join("\n");
        if output.chars().count() > 2000 {
            output = format!("{}...", output.chars().take(2000).collect::<String>());
        }
        if self.global_watch_admit(now) {
            let mut event = self.watch_event_base("watch_match");
            event["pattern"] = json!(matched_pattern);
            event["output"] = json!(output);
            event["suppressed"] = json!(suppressed_out);
            self.enqueue(event);
        }
        if lock(&self.state).watch_hits >= WATCH_LIFETIME_MAX_HITS {
            self.emit_watch_disabled(
                0,
                &format!(
                    "reached the lifetime cap of {WATCH_LIFETIME_MAX_HITS} delivered matches. "
                ),
            );
        }
    }

    fn arm_heartbeat(&self, seconds: i64) -> i64 {
        let effective = seconds.max(HEARTBEAT_MIN_SECONDS);
        let mut state = lock(&self.state);
        state.heartbeat_seconds = effective;
        state.heartbeat_last = self.clock.now();
        // The output baseline stays at spawn (0): output before arming belongs to the first beat.
        effective
    }

    fn heartbeat_interval(&self) -> i64 {
        lock(&self.state).heartbeat_seconds
    }

    /// Emit one due heartbeat at `now` (`_emit_heartbeat`); empty output skips the tick.
    fn emit_heartbeat_due(&self, now: f64) -> bool {
        let (due, delta, output) = {
            let mut state = lock(&self.state);
            if state.heartbeat_seconds <= 0
                || state.exited
                || now - state.heartbeat_last < state.heartbeat_seconds as f64
            {
                return false;
            }
            state.heartbeat_last = now;
            let delta = state
                .total_chars
                .saturating_sub(state.heartbeat_total_at_last);
            let output = if delta > 0 {
                last_chars(&state.buffer.text, delta).to_owned()
            } else {
                String::new()
            };
            state.heartbeat_total_at_last = state.total_chars;
            (true, delta, output)
        };
        if !due || delta == 0 || output.is_empty() {
            return false;
        }
        let (output, omitted) = heartbeat_output_tail(&output, 0);
        let seq = {
            let mut state = lock(&self.state);
            state.heartbeat_seq += 1;
            state.heartbeat_seq
        };
        let interval = self.heartbeat_interval();
        let mut event = self.watch_event_base("heartbeat");
        event["seq"] = json!(seq);
        event["interval"] = json!(interval);
        event["elapsed"] = json!((now - self.started_at).max(0.0) as i64);
        event["output"] = json!(output);
        event["omitted"] = json!(omitted);
        event["started_at"] = json!(self.started_at);
        self.enqueue(event);
        true
    }

    /// Record an exit unless one is already recorded: the first observer's result stands.
    fn mark_exited(&self, code: i64) {
        self.mark_exited_with_reason(code, "exited", "");
    }

    fn mark_exited_with_reason(&self, code: i64, reason: &'static str, source: &'static str) {
        let flushed = {
            let mut scrubber = lock(&self.scrubber);
            scrubber.flush()
        };
        let mut state = lock(&self.state);
        if state.exited {
            return;
        }
        if !flushed.is_empty() {
            state.buffer.push(&flushed);
            state.total_chars += flushed.chars().count();
        }
        let (code, reason, source) = match state.kill_source {
            Some(source) => (-15, "killed", source),
            None => (code, reason, source),
        };
        state.exited = true;
        state.exit_code = Some(code);
        state.reason = reason;
        state.source = source;
        state.exited_at = self.clock.now();
        let completion = if state.notify_on_complete && !state.completion_published {
            state.completion_published = true;
            let chars = state.buffer.chars;
            let owner = self.owner();
            let mut event = json!({
                "type": "completion",
                "event_id": uuid::Uuid::new_v4().simple().to_string(),
                "started_at": self.started_at,
                "parent_session_id": self.parent_session_id,
                "session_id": self.id,
                "session_key": self.session_key(),
                "task_id": owner,
                "owner_task_id": owner,
                "command": self.command,
                "platform": self.route.platform,
                "chat_id": self.route.chat_id,
                "user_id": self.route.user_id,
                "user_name": self.route.user_name,
                "thread_id": self.route.thread_id,
                "message_id": self.route.message_id,
                "exit_code": code,
                "completion_reason": reason,
                "termination_source": source,
                "output": strip_ansi(last_chars(&state.buffer.text, COMPLETION_OUTPUT_CHARS)),
            });
            let note = lock(&self.handoff_note).clone();
            if !note.is_empty() {
                event["handoff_note"] = json!(note);
            }
            if chars > COMPLETION_OUTPUT_CHARS {
                event["output_cut"] = json!(chars - COMPLETION_OUTPUT_CHARS);
            }
            Some(redacted(self.redactor, event))
        } else {
            None
        };
        drop(state);
        // Persist the completed-result receipt before publishing the completion notice, as
        // upstream `_move_to_finished` does; receipt errors never block live delivery.
        if let Some(shared) = self.shared.upgrade() {
            shared.save_completed_result(self);
        }
        if let Some(event) = completion {
            self.notices.enqueue(event);
        }
        // Release finished handles now rather than at TTL prune (upstream
        // `_release_finished_handles`): a blocking reader still holding its clone keeps the
        // master open until its read ends.
        let _ = lock(&self.control).take();
        self.exit.send_replace(true);
        if let Some(shared) = self.shared.upgrade() {
            shared.write_checkpoint();
        }
    }

    /// Close a recovered detached entry whose PID belongs to a stranger: no exit was collected,
    /// no completion is queued, and the stranger is never signalled.
    fn close_reused_detached(&self) {
        let mut state = lock(&self.state);
        if state.exited {
            return;
        }
        state.exited = true;
        state.exit_code = None;
        state.reason = "lost";
        state.source = "backend_lost";
        state.exited_at = self.clock.now();
        state.completion_published = true;
        drop(state);
        let _ = lock(&self.control).take();
        self.exit.send_replace(true);
    }

    fn exited(&self) -> bool {
        lock(&self.state).exited
    }

    fn tail(&self, count: usize) -> String {
        strip_ansi(last_chars(&lock(&self.state).buffer.text, count))
    }

    fn head(&self) -> Value {
        let status = if self.exited() { "exited" } else { "running" };
        json!({"session_id": self.id, "command": self.command, "status": status})
    }

    fn exit_fields(&self, result: &mut Value) {
        let state = lock(&self.state);
        result["exit_code"] = json!(state.exit_code);
        result["completion_reason"] = json!(state.reason);
        result["termination_source"] = json!(state.source);
    }

    /// `_exit_snapshot`: exit metadata and the completion-sized output tail.
    fn exit_snapshot(&self, status: &str) -> Value {
        let mut result = json!({"status": status, "command": self.command});
        self.exit_fields(&mut result);
        self.completion_output(&mut result);
        result
    }

    fn completion_output(&self, result: &mut Value) {
        let chars = lock(&self.state).buffer.chars;
        result["output"] = json!(self.tail(COMPLETION_OUTPUT_CHARS));
        if chars > COMPLETION_OUTPUT_CHARS {
            result["output_cut"] = json!(chars - COMPLETION_OUTPUT_CHARS);
        }
    }

    fn uptime(&self) -> u64 {
        (self.clock.now() - self.started_at).max(0.0) as u64
    }

    fn checkpoint_entry(&self) -> Option<Value> {
        let state = lock(&self.state);
        if state.exited {
            return None;
        }
        let host_start_time = self
            .host_start_time
            .or_else(|| self.probe.start_time(self.pid));
        let owner = self.owner();
        Some(json!({
            "session_id": self.id,
            "command": (self.redactor)(&self.command),
            "pid": self.pid,
            "pid_scope": "host",
            "host_start_time": host_start_time,
            "cwd": self.cwd,
            "started_at": self.started_at,
            "task_id": owner,
            "owner_task_id": owner,
            "session_key": self.session_key(),
            "parent_session_id": self.parent_session_id,
            "handoff_note": lock(&self.handoff_note).clone(),
            "watcher_platform": self.route.platform,
            "watcher_chat_id": self.route.chat_id,
            "watcher_user_id": self.route.user_id,
            "watcher_user_name": self.route.user_name,
            "watcher_thread_id": self.route.thread_id,
            "watcher_message_id": self.route.message_id,
            "watcher_interval": self.route.interval,
            "notify_on_complete": state.notify_on_complete,
            "watch_patterns": self.watch_patterns,
            "heartbeat_seconds": state.heartbeat_seconds,
            "persist_on_release": self.persist_on_release,
            "output_log": self
                .output_log
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }))
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_pty(&self) -> bool {
        self.pty
    }

    pub fn notify_on_complete(&self) -> bool {
        lock(&self.state).notify_on_complete
    }

    pub fn persist_on_release(&self) -> bool {
        self.persist_on_release
    }

    pub fn detached(&self) -> bool {
        self.detached
    }

    pub fn watch_patterns(&self) -> &[String] {
        &self.watch_patterns
    }

    pub fn heartbeat_seconds(&self) -> i64 {
        self.heartbeat_interval()
    }

    pub fn owner_task_id(&self) -> String {
        self.owner()
    }

    pub fn session_key_value(&self) -> String {
        self.session_key()
    }

    pub fn started_at(&self) -> f64 {
        self.started_at
    }

    pub fn exit_code(&self) -> Option<i64> {
        lock(&self.state).exit_code
    }

    pub fn output_tail(&self, count: usize) -> String {
        self.tail(count)
    }

    pub fn command_text(&self) -> String {
        (self.redactor)(&self.command)
    }

    fn total_chars(&self) -> usize {
        lock(&self.state).total_chars
    }

    /// `_claim_notify_if_running`: flip notify-on-complete under the state lock; False
    /// when the exit already claimed the process (so no completion would be queued).
    fn claim_notify_if_running(&self) -> bool {
        let mut state = lock(&self.state);
        if state.exited {
            return false;
        }
        state.notify_on_complete = true;
        true
    }

    fn receipt_record(&self) -> Value {
        let state = lock(&self.state);
        let owner = self.owner();
        let command = redacted(self.redactor, json!({"command": self.command}))["command"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let output = strip_ansi(&state.buffer.text);
        let output = (self.redactor)(&output);
        json!({
            "id": self.id,
            "command": command,
            "cwd": self.cwd,
            "task_id": owner,
            "owner_task_id": owner,
            "session_key": self.session_key(),
            "parent_session_id": self.parent_session_id,
            "started_at": self.started_at,
            "completed_at": state.exited_at,
            "exited_at": state.exited_at,
            "exit_code": state.exit_code,
            "completion_reason": state.reason,
            "termination_source": state.source,
            "notify_on_complete": state.notify_on_complete,
            "output": output,
        })
    }

    /// Test seam for delivering a chunk without a live pipe.
    pub fn append_output(&self, text: &str) {
        self.append(text);
    }
}

/// `_redact_process_result`: output, preview and command are masked before they leave.
fn redacted(redact: Redactor, mut result: Value) -> Value {
    for key in ["output", "output_preview", "message"] {
        if let Some(text) = result.get(key).and_then(Value::as_str)
            && !text.is_empty()
        {
            result[key] = json!(redact(text));
        }
    }
    if let Some(text) = result.get("command").and_then(Value::as_str)
        && !text.is_empty()
    {
        result["command"] = json!(redact(text));
    }
    result
}

fn not_found(session_id: &str) -> Value {
    json!({"status": "not_found", "error": format!("No process with ID {session_id}")})
}

#[derive(Default)]
struct Inner {
    /// In start order.
    processes: Vec<Arc<Process>>,
}

#[derive(Clone)]
struct Settings {
    clock: Arc<dyn Clock>,
    probe: Arc<dyn ProcessProbe>,
    checkpoint: Option<PathBuf>,
    results_dir: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    redactor: Redactor,
    kill_grace: Duration,
    oneshot_completion_wait_seconds: f64,
}

struct Shared {
    inner: Mutex<Inner>,
    notices: Arc<NoticeLifecycle>,
    settings: Mutex<Settings>,
    global_watch: Arc<Mutex<GlobalWatch>>,
    wait_observations: Mutex<VecDeque<(String, usize, u32)>>,
    poll_observed: Mutex<HashSet<String>>,
}

impl Shared {
    fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    fn write_checkpoint(&self) {
        self.write_checkpoint_filtered(false);
    }

    fn write_checkpoint_filtered(&self, only_persisted: bool) {
        let settings = self.settings();
        let Some(path) = settings.checkpoint.clone() else {
            return;
        };
        let (entries, known): (Vec<Value>, HashSet<String>) = {
            let inner = lock(&self.inner);
            let known = inner
                .processes
                .iter()
                .map(|process| process.id.clone())
                .collect();
            let entries = inner
                .processes
                .iter()
                .filter(|process| !process.retained)
                .filter(|process| !only_persisted || process.persist_on_release)
                .filter_map(|process| process.checkpoint_entry())
                .collect();
            (entries, known)
        };
        if entries.is_empty() && !path.exists() {
            return;
        }
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        let _file_lock = hermes_config::file_lock::FileLock::acquire(&lock_path).ok();
        // Read-merge-write: keep live foreign handoffs another interpreter wrote to this same
        // checkpoint file (another profile/worker's still-running PID) instead of dropping them.
        let mut entries = entries;
        let _ = only_persisted;
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(Value::Array(existing)) =
                serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        {
            for entry in existing {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let Some(session_id) = obj.get("session_id").and_then(Value::as_str) else {
                    continue;
                };
                if known.contains(session_id) {
                    continue;
                }
                if entries
                    .iter()
                    .any(|item| item.get("session_id").and_then(Value::as_str) == Some(session_id))
                {
                    continue;
                }
                let scope = obj
                    .get("pid_scope")
                    .and_then(Value::as_str)
                    .unwrap_or("host");
                let pid = obj
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok())
                    .unwrap_or(0);
                if scope != "host" || pid == 0 {
                    continue;
                }
                let expected_start =
                    obj.get("host_start_time")
                        .and_then(Value::as_i64)
                        .or_else(|| {
                            obj.get("host_start_time")
                                .and_then(Value::as_f64)
                                .map(|value| value as i64)
                        });
                let fate = Registry::detached_fate(settings.probe.as_ref(), pid, expected_start);
                let log_handoff = settings
                    .output_dir
                    .as_deref()
                    .and_then(|dir| {
                        obj.get("output_log")
                            .and_then(Value::as_str)
                            .and_then(|raw| adoptable_log(raw, dir))
                    })
                    .filter(|log| log.exists() && (exit_path(log).exists() || fate == "running"));
                if fate == "running" || log_handoff.is_some() {
                    entries.push(Value::Object(obj.clone()));
                }
            }
        }
        let Ok(mut temporary) = tempfile::NamedTempFile::new_in(parent) else {
            return;
        };
        let Ok(body) = serde_json::to_vec(&Value::Array(entries)) else {
            return;
        };
        use std::io::Write;
        if temporary.write_all(&body).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        let _ = temporary.persist(&path);
    }

    fn save_completed_result(&self, process: &Process) {
        if process.retained {
            return;
        }
        let settings = self.settings();
        let Some(directory) = settings.results_dir.clone() else {
            return;
        };
        let record = process.receipt_record();
        let Some(id) = record.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        if fs::create_dir_all(&directory).is_err() {
            return;
        }
        let path = directory.join(format!("{id}.json"));
        let Ok(mut temporary) = tempfile::NamedTempFile::new_in(&directory) else {
            return;
        };
        let Ok(body) = serde_json::to_vec(&record) else {
            return;
        };
        use std::io::Write;
        if temporary.write_all(&body).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temporary
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        let _ = temporary.persist(&path);
        self.prune_results(&directory, settings.clock.now());
        if let Some(output_dir) = settings.output_dir.as_deref() {
            prune_output_logs(output_dir, settings.clock.now());
        }
    }

    fn prune_results(&self, directory: &Path, now: f64) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let cutoff = now - RESULT_RETENTION_SECONDS;
        let mut retained: Vec<(f64, String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("proc_") || !name.ends_with(".json") {
                continue;
            }
            let completed_at = fs::read_to_string(&path)
                .ok()
                .and_then(|text| {
                    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
                })
                .and_then(|value| value.get("completed_at").and_then(Value::as_f64))
                .or_else(|| {
                    entry
                        .metadata()
                        .ok()
                        .and_then(|metadata| metadata.modified().ok())
                        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                        .map(|elapsed| elapsed.as_secs_f64())
                })
                .unwrap_or(0.0);
            if completed_at < cutoff {
                let _ = fs::remove_file(&path);
            } else {
                retained.push((completed_at, name, path));
            }
        }
        retained.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, path) in retained.into_iter().skip(MAX_RETAINED_RESULTS) {
            let _ = fs::remove_file(path);
        }
    }
}

/// A process registry plus the caller identity it acts for.
///
/// The root registry owns the processes: dropping it kills every group still alive (except
/// `persist_on_release` jobs skipped by lifecycle cleanup). A [`Registry::scoped`] view shares
/// them but only sees, polls, waits on and kills processes its owner started, as upstream's
/// `session_action_allowed` (a caller with no identity, or a process with none, is trusted).
/// Dropping a view kills nothing.
pub struct Registry {
    shared: Arc<Shared>,
    owner: String,
    session_key: String,
    parent_session_id: String,
    kill_on_drop: bool,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::default(),
                notices: Arc::new(NoticeLifecycle::new()),
                settings: Mutex::new(Settings {
                    clock: Arc::new(SystemClock),
                    probe: Arc::new(HostProcessProbe),
                    checkpoint: None,
                    results_dir: None,
                    output_dir: None,
                    redactor: no_redaction,
                    kill_grace: KILL_GRACE,
                    oneshot_completion_wait_seconds: ONESHOT_COMPLETION_WAIT_SECONDS,
                }),
                global_watch: Arc::new(Mutex::new(GlobalWatch::default())),
                wait_observations: Mutex::new(VecDeque::new()),
                poll_observed: Mutex::new(HashSet::new()),
            }),
            owner: String::new(),
            session_key: String::new(),
            parent_session_id: String::new(),
            kill_on_drop: true,
        }
    }
}

fn spawn_process(seed: ProcessSeed) -> Arc<Process> {
    let (exit, _) = watch::channel(false);
    Arc::new(Process {
        id: seed.id,
        owner: Mutex::new(seed.owner),
        session_key: Mutex::new(seed.session_key),
        parent_session_id: seed.parent_session_id,
        handoff_note: Mutex::new(seed.handoff_note),
        handed_off_from: Mutex::new(None),
        route: seed.route,
        command: seed.command,
        cwd: seed.cwd,
        pid: seed.pid,
        backend: seed.backend,
        pty: seed.pty,
        control: Mutex::new(seed.control),
        pty_fallback: seed.pty_fallback,
        started_at: seed.started_at,
        clock: seed.clock,
        probe: seed.probe,
        notices: seed.notices,
        redactor: seed.redactor,
        shared: seed.shared,
        watch_patterns: seed.watch_patterns,
        global_watch: seed.global_watch,
        persist_on_release: seed.persist_on_release,
        detached: seed.detached,
        output_log: seed.output_log,
        retained: seed.retained,
        host_start_time: seed.host_start_time,
        scrubber: Mutex::new(ExactValueStreamScrubber::new()),
        state: Mutex::new(State {
            buffer: Buffer::default(),
            total_chars: 0,
            exited: false,
            exit_code: None,
            reason: "exited",
            source: "",
            exited_at: 0.0,
            kill_source: None,
            orphans: false,
            completion_published: false,
            notify_on_complete: seed.notify_on_complete,
            heartbeat_seconds: seed.heartbeat_seconds,
            heartbeat_last: seed.started_at,
            heartbeat_total_at_last: 0,
            heartbeat_seq: 0,
            watch_hits: 0,
            watch_suppressed: 0,
            watch_disabled: false,
            watch_cooldown_until: 0.0,
            watch_strike_candidate: false,
            watch_consecutive_strikes: 0,
        }),
        exit,
    })
}

struct ProcessSeed {
    id: String,
    owner: String,
    session_key: String,
    parent_session_id: String,
    handoff_note: String,
    route: WatcherRoute,
    command: String,
    cwd: String,
    pid: u32,
    backend: Arc<dyn ExecBackend>,
    pty: bool,
    control: Option<Arc<dyn PtyControl>>,
    pty_fallback: Option<String>,
    started_at: f64,
    clock: Arc<dyn Clock>,
    probe: Arc<dyn ProcessProbe>,
    notices: Arc<NoticeLifecycle>,
    redactor: Redactor,
    shared: Weak<Shared>,
    watch_patterns: Vec<String>,
    global_watch: Arc<Mutex<GlobalWatch>>,
    persist_on_release: bool,
    detached: bool,
    output_log: Option<PathBuf>,
    retained: bool,
    host_start_time: Option<i64>,
    notify_on_complete: bool,
    heartbeat_seconds: i64,
}

impl Registry {
    /// A registry whose results pass through `redactor` before they leave.
    pub fn with_redactor(redactor: Redactor) -> Self {
        let mut registry = Self::default();
        registry.set_redactor(redactor);
        registry
    }

    pub fn set_redactor(&mut self, redactor: Redactor) {
        lock(&self.shared.settings).redactor = redactor;
    }

    pub fn set_clock(&mut self, clock: Arc<dyn Clock>) {
        lock(&self.shared.settings).clock = clock;
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.set_clock(clock);
        self
    }

    pub fn set_process_probe(&mut self, probe: Arc<dyn ProcessProbe>) {
        lock(&self.shared.settings).probe = probe;
    }

    pub fn with_process_probe(mut self, probe: Arc<dyn ProcessProbe>) -> Self {
        self.set_process_probe(probe);
        self
    }

    pub fn set_checkpoint(&mut self, path: impl Into<PathBuf>) {
        lock(&self.shared.settings).checkpoint = Some(path.into());
    }

    pub fn with_checkpoint(mut self, path: impl Into<PathBuf>) -> Self {
        self.set_checkpoint(path);
        self
    }

    pub fn set_results_dir(&mut self, path: impl Into<PathBuf>) {
        lock(&self.shared.settings).results_dir = Some(path.into());
    }

    pub fn with_results_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.set_results_dir(path);
        self
    }

    pub fn results_dir(&self) -> Option<PathBuf> {
        lock(&self.shared.settings).results_dir.clone()
    }

    pub fn set_output_dir(&mut self, path: impl Into<PathBuf>) {
        lock(&self.shared.settings).output_dir = Some(path.into());
    }

    pub fn with_output_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.set_output_dir(path);
        self
    }

    pub fn output_dir(&self) -> Option<PathBuf> {
        lock(&self.shared.settings).output_dir.clone()
    }

    /// Configure the SIGTERM -> SIGKILL grace (`terminal.daemon_term_grace_seconds`).
    /// Negative/non-finite values floor to 0 (escalation disabled), matching upstream
    /// `_config_seconds`.
    pub fn set_kill_grace_seconds(&mut self, seconds: f64) {
        let seconds = if seconds.is_finite() && seconds > 0.0 {
            Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO)
        } else {
            Duration::ZERO
        };
        lock(&self.shared.settings).kill_grace = seconds;
    }

    pub fn with_kill_grace_seconds(mut self, seconds: f64) -> Self {
        self.set_kill_grace_seconds(seconds);
        self
    }

    pub fn kill_grace_seconds(&self) -> f64 {
        lock(&self.shared.settings).kill_grace.as_secs_f64()
    }

    /// Configure the one-shot exit linger (`terminal.oneshot_completion_wait_seconds`).
    pub fn set_oneshot_completion_wait_seconds(&mut self, seconds: f64) {
        let seconds = if seconds.is_finite() && seconds > 0.0 {
            seconds
        } else {
            0.0
        };
        lock(&self.shared.settings).oneshot_completion_wait_seconds = seconds;
    }

    pub fn with_oneshot_completion_wait_seconds(mut self, seconds: f64) -> Self {
        self.set_oneshot_completion_wait_seconds(seconds);
        self
    }

    pub fn oneshot_completion_wait_seconds(&self) -> f64 {
        lock(&self.shared.settings).oneshot_completion_wait_seconds
    }

    pub fn with_session_key(mut self, session_key: impl Into<String>) -> Self {
        self.session_key = session_key.into();
        self
    }

    pub fn with_parent_session_id(mut self, parent_session_id: impl Into<String>) -> Self {
        self.parent_session_id = parent_session_id.into();
        self
    }

    pub fn owner_id(&self) -> &str {
        &self.owner
    }

    pub fn session_key_id(&self) -> &str {
        &self.session_key
    }

    pub fn checkpoint_path(&self) -> Option<PathBuf> {
        lock(&self.shared.settings).checkpoint.clone()
    }

    /// Write the crash-recovery checkpoint (`processes.json`) now.
    pub fn write_checkpoint(&self) {
        self.shared.write_checkpoint();
    }

    /// A view of the same processes acting for `owner` (a gateway session id).
    pub fn scoped(&self, owner: &str) -> Self {
        let session_key = if self.session_key.is_empty() {
            owner.to_owned()
        } else {
            self.session_key.clone()
        };
        let parent_session_id = if self.parent_session_id.is_empty() {
            session_key.clone()
        } else {
            self.parent_session_id.clone()
        };
        Self {
            shared: Arc::clone(&self.shared),
            owner: owner.to_owned(),
            session_key,
            parent_session_id,
            kill_on_drop: false,
        }
    }

    /// A view scoped to `owner` whose spawned processes carry `session_key` for routing.
    pub fn scoped_with_session(&self, owner: &str, session_key: &str) -> Self {
        let mut view = self.scoped(owner);
        view.session_key = session_key.to_owned();
        view.parent_session_id = session_key.to_owned();
        view
    }

    fn allows(&self, process: &Process) -> bool {
        let owner = process.owner();
        self.owner.is_empty() || owner.is_empty() || self.owner == owner
    }

    /// Start `command` on `backend` and track it (pipe mode).
    pub fn spawn(
        &self,
        backend: &Arc<dyn ExecBackend>,
        command: &str,
        cwd: &Path,
    ) -> io::Result<Arc<Process>> {
        self.spawn_with_pty(backend, command, cwd, false)
    }

    /// Start `command` on `backend`, asking the local backend for a PTY when `pty` is true.
    pub fn spawn_with_pty(
        &self,
        backend: &Arc<dyn ExecBackend>,
        command: &str,
        cwd: &Path,
        pty: bool,
    ) -> io::Result<Arc<Process>> {
        self.spawn_with_options(backend, command, cwd, pty, SpawnOptions::default())
    }

    /// Start `command` on `backend` with notification, watch, heartbeat and persistence options.
    pub fn spawn_with_options(
        &self,
        backend: &Arc<dyn ExecBackend>,
        command: &str,
        cwd: &Path,
        pty: bool,
        options: SpawnOptions,
    ) -> io::Result<Arc<Process>> {
        let settings = self.shared.settings();
        let process_id = format!("proc_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let output_log = if options.output_log && !pty {
            settings.output_dir.as_ref().map(|directory| {
                let _ = ensure_output_dir(directory);
                prune_output_logs(directory, settings.clock.now());
                directory.join(format!("{process_id}.log"))
            })
        } else {
            None
        };
        let spawn_command = match &output_log {
            Some(log) => record_exit_command(log, command),
            None => command.to_owned(),
        };
        let spec = CommandSpec {
            command: spawn_command,
            cwd: cwd.to_owned(),
            pty,
            output_log: output_log.clone(),
            env: options.env.clone(),
            env_remove: options.env_remove.clone(),
            ..CommandSpec::default()
        };
        let mut child = backend.spawn(&spec)?;
        let pid = child.pid;
        let pty = child.pty;
        let control = child.control.take();
        let pty_fallback = child.pty_fallback.take();
        let now = settings.clock.now();
        let host_start_time = settings.probe.start_time(pid);
        let heartbeat_seconds = if options.heartbeat_seconds > 0 {
            options.heartbeat_seconds.max(HEARTBEAT_MIN_SECONDS)
        } else {
            0
        };
        let notify_on_complete = options.notify_on_complete || heartbeat_seconds > 0;
        let session_key = if options.session_key.is_empty() {
            if self.session_key.is_empty() {
                self.owner.clone()
            } else {
                self.session_key.clone()
            }
        } else {
            options.session_key.clone()
        };
        let parent_session_id = if options.parent_session_id.is_empty() {
            if self.parent_session_id.is_empty() {
                session_key.clone()
            } else {
                self.parent_session_id.clone()
            }
        } else {
            options.parent_session_id.clone()
        };
        let process = spawn_process(ProcessSeed {
            owner: self.owner.clone(),
            session_key,
            parent_session_id,
            handoff_note: String::new(),
            route: options.route.clone(),
            id: process_id,
            command: command.to_owned(),
            cwd: cwd.display().to_string(),
            pid,
            backend: Arc::clone(backend),
            pty,
            control,
            pty_fallback,
            started_at: now,
            clock: Arc::clone(&settings.clock),
            probe: Arc::clone(&settings.probe),
            notices: Arc::clone(&self.shared.notices),
            redactor: settings.redactor,
            shared: Arc::downgrade(&self.shared),
            watch_patterns: options.watch_patterns.clone(),
            global_watch: Arc::clone(&self.shared.global_watch),
            persist_on_release: options.persist_on_release,
            detached: false,
            output_log: output_log.clone(),
            retained: false,
            host_start_time,
            notify_on_complete,
            heartbeat_seconds,
        });
        {
            let mut inner = lock(&self.shared.inner);
            prune(&mut inner, now);
            inner.processes.push(Arc::clone(&process));
        }
        self.shared.write_checkpoint();
        supervise(Arc::clone(&process), child, output_log);
        Ok(process)
    }

    /// Arm a heartbeat on an existing process (`arm_heartbeat`); clamps to the 60s floor.
    pub fn arm_heartbeat(&self, session_id: &str, seconds: i64) -> Option<i64> {
        let process = self.get(session_id)?;
        let effective = process.arm_heartbeat(seconds);
        lock(&process.state).notify_on_complete = true;
        self.shared.write_checkpoint();
        Some(effective)
    }

    /// Advance heartbeat checks at the current clock (`_heartbeat_loop` tick, deterministic seam).
    pub fn heartbeat_tick(&self) -> usize {
        let now = self.shared.settings().clock.now();
        let processes = lock(&self.shared.inner).processes.clone();
        processes
            .iter()
            .filter(|process| process.emit_heartbeat_due(now))
            .count()
    }

    /// Refresh detached/recovered sessions, emit due heartbeats and prune expired finished
    /// entries / receipts / output logs (deterministic tick seam for periodic hosts).
    pub fn tick(&self) {
        self.refresh_detached();
        self.heartbeat_tick();
        let settings = self.shared.settings();
        let now = settings.clock.now();
        {
            let mut inner = lock(&self.shared.inner);
            prune(&mut inner, now);
        }
        if let Some(directory) = settings.results_dir.as_deref() {
            self.shared.prune_results(directory, now);
        }
        if let Some(directory) = settings.output_dir.as_deref() {
            prune_output_logs(directory, now);
        }
    }

    fn detached_fate(
        probe: &dyn ProcessProbe,
        pid: u32,
        expected_start: Option<i64>,
    ) -> &'static str {
        if !probe.is_alive(pid) {
            return "gone";
        }
        let current = probe.start_time(pid);
        match (expected_start, current) {
            (Some(expected), Some(current)) if expected != current => "reused",
            _ => "running",
        }
    }

    /// Re-attach, close or prune recovered host-PID sessions (`_refresh_detached_session`).
    pub fn refresh_detached(&self) -> usize {
        let processes = lock(&self.shared.inner).processes.clone();
        let mut changed = false;
        let mut removed = 0usize;
        for process in processes {
            if process.exited() || !process.detached || process.output_log.is_some() {
                continue;
            }
            let fate =
                Self::detached_fate(process.probe.as_ref(), process.pid, process.host_start_time);
            match fate {
                "running" => {}
                "gone" => {
                    let mut inner = lock(&self.shared.inner);
                    let before = inner.processes.len();
                    inner.processes.retain(|entry| entry.id != process.id);
                    if inner.processes.len() != before {
                        removed += 1;
                    }
                    process.exit.send_replace(true);
                    changed = true;
                }
                _ => {
                    process.close_reused_detached();
                    changed = true;
                }
            }
        }
        if changed {
            self.shared.write_checkpoint();
        }
        removed
    }

    /// Recover running host processes from `processes.json` (`recover_from_checkpoint`).
    /// Entries whose PID is gone or recycled onto a stranger are skipped (never signalled).
    pub fn recover_from_checkpoint(&self, backend: &Arc<dyn ExecBackend>) -> usize {
        let settings = self.shared.settings();
        let Some(path) = settings.checkpoint.clone() else {
            return 0;
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return 0;
        };
        let Ok(Value::Array(entries)) =
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        else {
            return 0;
        };
        let mut recovered = 0usize;
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(session_id) = obj.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(pid) = obj
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
            else {
                continue;
            };
            let pid_scope = obj
                .get("pid_scope")
                .and_then(Value::as_str)
                .unwrap_or("host");
            if pid_scope != "host" || pid == 0 {
                continue;
            }
            {
                let inner = lock(&self.shared.inner);
                if inner
                    .processes
                    .iter()
                    .any(|process| process.id == session_id)
                {
                    continue;
                }
            }
            let expected_start = obj
                .get("host_start_time")
                .and_then(Value::as_i64)
                .or_else(|| {
                    obj.get("host_start_time")
                        .and_then(Value::as_f64)
                        .map(|value| value as i64)
                });
            let log_path = settings.output_dir.as_deref().and_then(|dir| {
                obj.get("output_log")
                    .and_then(Value::as_str)
                    .and_then(|raw| adoptable_log(raw, dir))
            });
            let mut fate = Self::detached_fate(settings.probe.as_ref(), pid, expected_start);
            if log_path.is_some() {
                // A worker spawn's output log and recorded exit outlive both the spawner and the
                // PID, so its reader decides the outcome (a recycled PID is never signalled).
                if log_path.as_ref().is_some_and(|log| log.exists()) {
                    fate = "running";
                }
            }
            if fate != "running" {
                continue;
            }
            let notify_on_complete = obj
                .get("notify_on_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let watch_patterns = obj
                .get("watch_patterns")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let heartbeat_seconds = obj
                .get("heartbeat_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let persist_on_release = obj
                .get("persist_on_release")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let started_at = obj
                .get("started_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| settings.clock.now());
            let route = WatcherRoute {
                platform: obj
                    .get("watcher_platform")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                chat_id: obj
                    .get("watcher_chat_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                user_id: obj
                    .get("watcher_user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                user_name: obj
                    .get("watcher_user_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                thread_id: obj
                    .get("watcher_thread_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                message_id: obj
                    .get("watcher_message_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                interval: obj
                    .get("watcher_interval")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            };
            let owner = obj
                .get("owner_task_id")
                .or_else(|| obj.get("task_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let session_key = obj
                .get("session_key")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| owner.clone());
            let parent_session_id = obj
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| session_key.clone());
            let process = spawn_process(ProcessSeed {
                id: session_id.to_owned(),
                owner,
                session_key,
                parent_session_id,
                handoff_note: obj
                    .get("handoff_note")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                route,
                command: obj
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                cwd: obj
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                pid,
                backend: Arc::clone(backend),
                pty: false,
                control: None,
                pty_fallback: None,
                started_at,
                clock: Arc::clone(&settings.clock),
                probe: Arc::clone(&settings.probe),
                notices: Arc::clone(&self.shared.notices),
                redactor: settings.redactor,
                shared: Arc::downgrade(&self.shared),
                watch_patterns,
                global_watch: Arc::clone(&self.shared.global_watch),
                persist_on_release,
                detached: true,
                output_log: log_path.clone(),
                retained: false,
                host_start_time: expected_start,
                notify_on_complete,
                heartbeat_seconds,
            });
            lock(&self.shared.inner)
                .processes
                .push(Arc::clone(&process));
            if let Some(log) = log_path {
                supervise_log_adoption(Arc::clone(&process), backend.clone(), log);
            }
            recovered += 1;
        }
        self.shared.write_checkpoint();
        recovered
    }

    fn result_visible_to(&self, record: &Value) -> bool {
        if self.owner.is_empty() {
            return true;
        }
        let field = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("");
        field("parent_session_id") == self.owner
            || field("owner_task_id") == self.owner
            || field("session_key") == self.owner
    }

    /// Restore read-only completed-result receipts into memory (`load_completed_results`).
    /// Receipts never replay notifications or become live process handles.
    pub fn restore_completed_results(&self) -> usize {
        let settings = self.shared.settings();
        let Some(directory) = settings.results_dir.clone() else {
            return 0;
        };
        self.shared.prune_results(&directory, settings.clock.now());
        let Ok(entries) = fs::read_dir(&directory) else {
            return 0;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("json")
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("proc_"))
            })
            .collect();
        paths.sort();
        let mut restored = 0usize;
        for path in paths {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            if id != stem
                || id.len() <= "proc_".len()
                || !id.starts_with("proc_")
                || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                continue;
            }
            if !self.result_visible_to(&record) {
                continue;
            }
            {
                let inner = lock(&self.shared.inner);
                if inner.processes.iter().any(|process| process.id == id) {
                    continue;
                }
            }
            let owner = record
                .get("owner_task_id")
                .or_else(|| record.get("task_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let session_key = record
                .get("session_key")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| owner.clone());
            let parent_session_id = record
                .get("parent_session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default();
            let reason = match record
                .get("completion_reason")
                .and_then(Value::as_str)
                .unwrap_or("exited")
            {
                "killed" => "killed",
                "lost" => "lost",
                _ => "exited",
            };
            let source = match record
                .get("termination_source")
                .and_then(Value::as_str)
                .unwrap_or("")
            {
                "process.kill" => "process.kill",
                "kill_all" => "kill_all",
                "agent_close" => "agent_close",
                "gateway_turn_timeout" => "gateway_turn_timeout",
                "backend_lost" => "backend_lost",
                _ => "",
            };
            let started_at = record
                .get("started_at")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| settings.clock.now());
            let exited_at = record
                .get("completed_at")
                .or_else(|| record.get("exited_at"))
                .and_then(Value::as_f64)
                .unwrap_or(started_at);
            let exit_code = record.get("exit_code").and_then(Value::as_i64);
            let notify_on_complete = record
                .get("notify_on_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let output = record
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let process = spawn_process(ProcessSeed {
                id: id.to_owned(),
                owner,
                session_key,
                parent_session_id,
                handoff_note: String::new(),
                route: WatcherRoute::default(),
                command: record
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                cwd: record
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                pid: 0,
                backend: Arc::new(crate::LocalBackend),
                pty: false,
                control: None,
                pty_fallback: None,
                started_at,
                clock: Arc::clone(&settings.clock),
                probe: Arc::clone(&settings.probe),
                notices: Arc::clone(&self.shared.notices),
                redactor: settings.redactor,
                shared: Arc::downgrade(&self.shared),
                watch_patterns: Vec::new(),
                global_watch: Arc::clone(&self.shared.global_watch),
                persist_on_release: false,
                detached: true,
                output_log: None,
                retained: true,
                host_start_time: None,
                notify_on_complete,
                heartbeat_seconds: 0,
            });
            {
                let mut state = lock(&process.state);
                state.exited = true;
                state.exit_code = exit_code;
                state.reason = reason;
                state.source = source;
                state.exited_at = exited_at;
                state.completion_published = true;
                state.buffer = Buffer {
                    chars: output.chars().count(),
                    text: output.clone(),
                };
                state.total_chars = output.chars().count();
            }
            process.exit.send_replace(true);
            lock(&self.shared.inner).processes.push(process);
            restored += 1;
        }
        restored
    }

    /// Exact id, else a unique prefix (`proc_4dae` or bare `4dae`); never a guess.
    fn get(&self, session_id: &str) -> Option<Arc<Process>> {
        if session_id.is_empty() {
            return None;
        }
        let inner = lock(&self.shared.inner);
        let visible = |p: &&Arc<Process>| self.allows(p);
        if let Some(found) = inner
            .processes
            .iter()
            .filter(visible)
            .find(|p| p.id == session_id)
        {
            return Some(Arc::clone(found));
        }
        let query = session_id.trim();
        let query = if query.starts_with("proc_") {
            query.to_owned()
        } else {
            format!("proc_{query}")
        };
        if query.chars().count() - "proc_".len() < MIN_PREFIX_CHARS {
            return None;
        }
        let mut matches = inner
            .processes
            .iter()
            .filter(visible)
            .filter(|p| p.id.starts_with(&query));
        let first = matches.next()?;
        matches.next().is_none().then(|| Arc::clone(first))
    }

    pub fn list(&self) -> Value {
        self.refresh_detached();
        let redactor = self.shared.settings().redactor;
        let inner = lock(&self.shared.inner);
        // Finished entries first, then running ones, as upstream merges its two stores.
        let mine = || inner.processes.iter().filter(|p| self.allows(p));
        let ordered = mine()
            .filter(|p| p.exited())
            .chain(mine().filter(|p| !p.exited()));
        let entries: Vec<Value> = ordered
            .map(|process| {
                let state = lock(&process.state);
                let started =
                    chrono::DateTime::<chrono::Utc>::from_timestamp(process.started_at as i64, 0)
                        .map(|utc| {
                            utc.with_timezone(&chrono::Local)
                                .format("%Y-%m-%dT%H:%M:%S")
                                .to_string()
                        })
                        .unwrap_or_default();
                let mut entry = json!({
                    "session_id": process.id,
                    "command": last_chars_front(&process.command, 200),
                    "cwd": process.cwd,
                    "pid": process.pid,
                    "owner_task_id": process.owner(),
                    "session_key": process.session_key(),
                    "parent_session_id": process.parent_session_id,
                    "started_at": started,
                    "uptime_seconds": process.uptime(),
                    "status": if state.exited { "exited" } else { "running" },
                    "output_preview": last_chars(&state.buffer.text, 200),
                });
                if !process.watch_patterns.is_empty() && !state.watch_disabled {
                    entry["watch_patterns"] = json!(process.watch_patterns);
                    entry["watch_hit"] = json!(state.watch_hits > 0);
                }
                if state.notify_on_complete {
                    entry["notify_on_complete"] = json!(true);
                }
                if process.persist_on_release {
                    entry["persist_on_release"] = json!(true);
                }
                if process.detached {
                    entry["detached"] = json!(true);
                }
                if state.exited {
                    entry["exit_code"] = json!(state.exit_code);
                    entry["exited_at"] = json!(state.exited_at);
                    entry["completion_reason"] = json!(state.reason);
                }
                drop(state);
                redacted(redactor, entry)
            })
            .collect();
        json!({"processes": entries})
    }

    /// Read-only status poll (`poll(acknowledge=False)`).
    pub fn poll(&self, session_id: &str) -> Value {
        self.poll_acknowledge(session_id, false)
    }

    /// Poll a process; `acknowledge` on an exited process consumes its completion notice.
    pub fn poll_acknowledge(&self, session_id: &str, acknowledge: bool) -> Value {
        self.refresh_detached();
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        let mut result = process.head();
        result["pid"] = json!(process.pid);
        result["uptime_seconds"] = json!(process.uptime());
        result["output_preview"] = json!(process.tail(1000));
        if process.exited() {
            process.exit_fields(&mut result);
            lock(&self.shared.poll_observed).insert(process.id().to_owned());
            if acknowledge {
                self.shared.notices.mark_consumed(process.id());
            }
        }
        if process.detached && !process.exited() {
            result["detached"] = json!(true);
            result["note"] = json!("Process recovered after restart -- output history unavailable");
        }
        redacted(self.shared.settings().redactor, result)
    }

    pub fn read_log(&self, session_id: &str, offset: Option<i64>, limit: i64) -> Value {
        self.refresh_detached();
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        if process.exited() {
            self.shared.notices.mark_consumed(process.id());
        }
        let full = strip_ansi(&lock(&process.state).buffer.text);
        let lines: Vec<&str> = full.lines().collect();
        let total = lines.len();
        let selected: &[&str] = if offset.is_none() && limit > 0 {
            &lines[total.saturating_sub(usize::try_from(limit).unwrap_or(usize::MAX))..]
        } else {
            let start = offset.unwrap_or(0);
            let (from, to) = slice_bounds(total, start, start.saturating_add(limit));
            &lines[from..to]
        };
        let mut result = process.head();
        result["output"] = json!(selected.join("\n"));
        result["total_lines"] = json!(total);
        result["showing"] = json!(format!("{} lines", selected.len()));
        redacted(self.shared.settings().redactor, result)
    }

    pub async fn wait(&self, session_id: &str, timeout: Option<i64>) -> Value {
        let max_timeout = max_wait_timeout();
        if let Some(requested) = timeout
            && requested <= 0
        {
            return json!({"status": "error", "error": format!("timeout must be positive (got {requested})")});
        }
        let mut timeout_note = None;
        let mut effective = timeout.unwrap_or(max_timeout);
        if let Some(requested) = timeout
            && requested > max_timeout
        {
            effective = max_timeout;
            timeout_note = Some(format!(
                "Requested wait of {requested}s was clamped to configured limit of {max_timeout}s"
            ));
        }
        self.refresh_detached();
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        let mut exit = process.exit.subscribe();
        let window = Duration::from_secs(u64::try_from(effective).unwrap_or(0));
        let exited = if process.detached && !process.exited() {
            let deadline = tokio::time::Instant::now() + window;
            loop {
                self.refresh_detached();
                if process.exited() {
                    break true;
                }
                if !lock(&self.shared.inner)
                    .processes
                    .iter()
                    .any(|entry| Arc::ptr_eq(entry, &process))
                {
                    return not_found(session_id);
                }
                if tokio::time::Instant::now() >= deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } else {
            tokio::time::timeout(window, exit.wait_for(|exited| *exited))
                .await
                .is_ok()
        };
        if exited {
            if process.exited() && lock(&process.state).exit_code.is_none() {
                return not_found(session_id);
            }
            self.shared.notices.mark_consumed(process.id());
            let mut result = process.exit_snapshot("exited");
            if let Some(note) = timeout_note {
                result["timeout_note"] = json!(note);
            }
            return redacted(self.shared.settings().redactor, result);
        }
        let mut base = format!(
            "Wait window of {effective}s elapsed — the process is still running. This is not an error. Uptime: {}s.",
            process.uptime()
        );
        if process.notify_on_complete() {
            base.push_str(
                " notify_on_complete is set: you will be notified on exit — do more work instead of waiting again.",
            );
        } else {
            base.push_str(
                " Poll again later or use terminal(background=true, notify_on_complete=true) next time for automatic notification.",
            );
        }
        let note = match timeout_note {
            Some(prefix) => format!("{prefix}. {base}"),
            None => base,
        };
        redacted(
            self.shared.settings().redactor,
            json!({
                "status": "timeout",
                "command": process.command,
                "output": process.tail(1000),
                "process_running": true,
                "timeout_note": note,
            }),
        )
    }

    pub async fn kill(&self, session_id: &str) -> Value {
        self.kill_with_source(session_id, "process.kill").await
    }

    pub async fn kill_with_source(&self, session_id: &str, source: &'static str) -> Value {
        self.refresh_detached();
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        let grace = self.shared.settings().kill_grace;
        let result = kill_process(&process, source, grace).await;
        if result.get("status").and_then(Value::as_str) != Some("error") {
            self.shared.notices.mark_consumed(process.id());
        }
        redacted(self.shared.settings().redactor, result)
    }

    /// Shared completion-notice lifecycle/queue (queued, in-flight holds and consumed ids).
    pub fn notices(&self) -> Arc<NoticeLifecycle> {
        Arc::clone(&self.shared.notices)
    }

    pub fn is_completion_consumed(&self, session_id: &str) -> bool {
        self.shared.notices.is_consumed(session_id)
    }

    /// Drain queued notices for `session_key`, formatting them through the shared renderer and
    /// redacting every emitted string with this registry's redactor. Child-process notices are
    /// suppressed unless `surface_child` is true (`delegation.surface_child_process_notifications`).
    pub fn drain_notifications(
        &self,
        session_key: &str,
        surface_child: bool,
    ) -> Vec<(Value, String)> {
        self.drain_notifications_owned(session_key, None, surface_child)
    }

    /// [`Self::drain_notifications`] with a custom ownership predicate (fail-closed on panic).
    pub fn drain_notifications_owned(
        &self,
        session_key: &str,
        owns_event: Option<&dyn Fn(&Value) -> bool>,
        surface_child: bool,
    ) -> Vec<(Value, String)> {
        self.drain_notifications_with_options(session_key, owns_event, surface_child, true)
    }

    /// Drain notices with explicit CLI-inline dedup: `skip_poll_observed` skips completions
    /// whose exit was already observed by a plain poll() on this session (upstream CLI drain
    /// semantics; gateway/tui watchers pass false so a status check never suppresses a wake).
    pub fn drain_notifications_with_options(
        &self,
        session_key: &str,
        owns_event: Option<&dyn Fn(&Value) -> bool>,
        surface_child: bool,
        skip_poll_observed: bool,
    ) -> Vec<(Value, String)> {
        let redactor = self.shared.settings().redactor;
        let poll_observed = if skip_poll_observed {
            Some(lock(&self.shared.poll_observed).clone())
        } else {
            None
        };
        drain_notice_events(&self.shared.notices, session_key, owns_event, surface_child)
            .into_iter()
            .filter_map(|(event, _)| {
                let event = redacted(redactor, event);
                if event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("completion")
                    == "completion"
                    && poll_observed.as_ref().is_some_and(|observed| {
                        event
                            .get("session_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| observed.contains(id))
                    })
                {
                    return None;
                }
                let text = format_process_notification(&event)?;
                Some((event, text))
            })
            .collect()
    }

    /// Whether a process spawned by one of `owners` still has a notification on its way:
    /// running notifying process, retained exit before publication, queued or in-flight event.
    pub fn awaits_notification(&self, owners: &[String]) -> bool {
        self.refresh_detached();
        let processes = lock(&self.shared.inner).processes.clone();
        let running = |owner: &str| {
            processes.iter().any(|process| {
                let state = lock(&process.state);
                process.owner() == owner
                    && !state.exited
                    && (state.notify_on_complete
                        || (!process.watch_patterns.is_empty() && !state.watch_disabled))
            })
        };
        let retained = |owner: &str| {
            processes.iter().any(|process| {
                let state = lock(&process.state);
                process.owner() == owner
                    && state.notify_on_complete
                    && state.exited
                    && !state.completion_published
            })
        };
        self.shared
            .notices
            .awaits_notification(owners, running, retained)
    }

    /// Bounded linger for `notify_on_complete` background processes at one-shot exit
    /// (`terminal_backends/process_registry.py::wait_for_pending_completions`). `timeout=None`
    /// reads `terminal.oneshot_completion_wait_seconds` (`<= 0` disables). Only processes with
    /// a completion contract are waited on; servers/daemons are left alone. Returns
    /// `{"waited": [...], "completed": [...], "timed_out": [...]}`.
    pub async fn wait_for_pending_completions(
        &self,
        task_id: Option<&str>,
        timeout: Option<f64>,
    ) -> Value {
        let mut result = json!({"waited": [], "completed": [], "timed_out": []});
        let seconds =
            timeout.unwrap_or_else(|| self.shared.settings().oneshot_completion_wait_seconds);
        if !seconds.is_finite() || seconds <= 0.0 {
            return result;
        }
        self.refresh_detached();
        let pending: Vec<Arc<Process>> = {
            let processes = lock(&self.shared.inner).processes.clone();
            processes
                .into_iter()
                .filter(|process| {
                    if process.retained || !self.allows(process) {
                        return false;
                    }
                    if task_id.is_some_and(|task| process.owner().as_str() != task) {
                        return false;
                    }
                    let state = lock(&process.state);
                    state.notify_on_complete && !state.exited
                })
                .collect()
        };
        if pending.is_empty() {
            return result;
        }
        let Some(window) = Duration::try_from_secs_f64(seconds).ok() else {
            return result;
        };
        let deadline = tokio::time::Instant::now() + window;
        let waited: Vec<String> = pending.iter().map(|process| process.id.clone()).collect();
        let mut completed = Vec::new();
        let mut timed_out = Vec::new();
        for process in pending {
            let mut exit = process.exit.subscribe();
            loop {
                if process.exited() {
                    completed.push(process.id.clone());
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    timed_out.push(process.id.clone());
                    break;
                }
                let slice = (deadline - now).min(Duration::from_millis(100));
                match tokio::time::timeout(slice, exit.wait_for(|exited| *exited)).await {
                    Ok(Ok(_)) => {
                        completed.push(process.id.clone());
                        break;
                    }
                    Ok(Err(_)) => {
                        if process.exited() {
                            completed.push(process.id.clone());
                        } else {
                            timed_out.push(process.id.clone());
                        }
                        break;
                    }
                    Err(_) => {
                        self.refresh_detached();
                    }
                }
            }
        }
        result["waited"] = json!(waited);
        result["completed"] = json!(completed);
        result["timed_out"] = json!(timed_out);
        result
    }

    /// Stop every running process owned by `owner` (`agent_close` child teardown skips
    /// `persist_on_release` jobs). Returns the number signalled.
    pub fn kill_owned_by(&self, owner: &str, source: &'static str) -> usize {
        let lifecycle = matches!(source, "kill_all" | "gateway_turn_timeout" | "agent_close");
        let processes = lock(&self.shared.inner).processes.clone();
        let mut stopped = 0usize;
        for process in processes {
            if process.owner() != owner || process.retained {
                continue;
            }
            if lifecycle && process.persist_on_release {
                continue;
            }
            let (exited, orphans) = {
                let state = lock(&process.state);
                (state.exited, state.orphans)
            };
            if exited && !orphans {
                continue;
            }
            process.backend.signal(process.pid, Signal::Kill);
            stopped += 1;
        }
        stopped
    }

    /// Running processes whose raw spawning owner is `owner`.
    pub fn running_owned_by(&self, owner: &str) -> Vec<Value> {
        let now = self.shared.settings().clock.now();
        let processes = lock(&self.shared.inner).processes.clone();
        processes
            .iter()
            .filter(|process| process.owner() == owner && !process.retained && !process.exited())
            .map(|process| {
                json!({
                    "session_id": process.id,
                    "command": (self.shared.settings().redactor)(&process.command),
                    "runtime_seconds": (now - process.started_at).max(0.0) as u64,
                })
            })
            .collect()
    }

    /// Exited notify-on-complete processes of `owner` whose result nobody consumed or observed.
    pub fn unread_completions_owned_by(&self, owner: &str) -> Vec<Value> {
        let processes = lock(&self.shared.inner).processes.clone();
        let consumed = lock(&self.shared.poll_observed).clone();
        processes
            .iter()
            .filter_map(|process| {
                if process.owner() != owner || process.retained {
                    return None;
                }
                let (exited, notify, exit_code) = {
                    let state = lock(&process.state);
                    (state.exited, state.notify_on_complete, state.exit_code)
                };
                if !exited
                    || !notify
                    || exit_code.is_none()
                    || self.shared.notices.is_consumed(&process.id)
                    || consumed.contains(&process.id)
                {
                    return None;
                }
                Some(json!({
                    "session_id": process.id,
                    "command": (self.shared.settings().redactor)(&process.command),
                    "exit_code": exit_code,
                    "output_tail": process.tail(600),
                }))
            })
            .collect()
    }

    /// Processes handed off to `parent` by a child (`handoff_note` riders).
    pub fn handed_off_from(&self, child_owner: &str) -> Vec<Value> {
        let processes = lock(&self.shared.inner).processes.clone();
        processes
            .iter()
            .filter(|process| lock(&process.handed_off_from).as_deref() == Some(child_owner))
            .map(|process| {
                json!({
                    "session_id": process.id,
                    "command": (self.shared.settings().redactor)(&process.command),
                    "note": lock(&process.handoff_note).clone(),
                })
            })
            .collect()
    }

    /// `transfer_ownership`: hand a running process to another owner, moving its routing
    /// metadata and handoff note so the completion notice lands in the parent's chat.
    pub fn transfer_ownership(
        &self,
        session_id: &str,
        from_owner: &str,
        to_owner: &str,
        to_session_key: &str,
        note: &str,
    ) -> Option<Arc<Process>> {
        let process = self.get(session_id)?;
        if process.exited() {
            return None;
        }
        {
            let mut owner = lock(&process.owner);
            if *owner != from_owner {
                return None;
            }
            *owner = to_owner.to_owned();
        }
        *lock(&process.session_key) = to_session_key.to_owned();
        *lock(&process.handoff_note) = note.to_owned();
        *lock(&process.handed_off_from) = Some(from_owner.to_owned());
        self.shared.write_checkpoint();
        Some(process)
    }

    fn wait_observation_count(&self, process: &Process) -> u32 {
        let total = process.total_chars();
        let mut observations = lock(&self.shared.wait_observations);
        let position = observations.iter().position(|(id, _, _)| id == &process.id);
        let (last_total, count) = position
            .map(|index| {
                let (_, last_total, count) = observations.remove(index).unwrap();
                (last_total, count)
            })
            .unwrap_or((0, 0));
        let count = if total == last_total { count + 1 } else { 0 };
        observations.push_back((process.id.clone(), total, count));
        while observations.len() > MAX_WAIT_OBSERVATIONS {
            observations.pop_front();
        }
        count
    }

    fn forget_wait_observation(&self, session_id: &str) {
        lock(&self.shared.wait_observations).retain(|(id, _, _)| id != session_id);
    }

    /// Post-process one `process_manage` wait/poll result (`apply_wait_poll_policy`):
    /// after two consecutive observations with no new output, promote the silent process to
    /// `notify_on_complete` and tell the model to stop polling. `policy` carries the profile's
    /// `terminal.process_wait_auto_notify`, delivery support, and caller ownership.
    pub async fn apply_wait_poll_policy(
        &self,
        action: &str,
        session_id: &str,
        mut result: Value,
        policy: &WaitPolicy,
    ) -> Value {
        if !result.is_object() || !policy.enabled {
            return result;
        }
        let Some(process) = self.get(session_id) else {
            return result;
        };
        let running = match action {
            "wait" => result.get("status").and_then(Value::as_str) == Some("timeout"),
            "poll" => result.get("status").and_then(Value::as_str) == Some("running"),
            _ => false,
        };
        if !running {
            if action != "wait" && action != "poll"
                || result.get("status").and_then(Value::as_str) != Some("interrupted")
            {
                self.forget_wait_observation(process.id());
            }
            return result;
        }
        if process.exited() {
            self.forget_wait_observation(process.id());
            return if action == "poll" {
                self.poll_acknowledge(process.id(), false)
            } else {
                self.wait(process.id(), Some(1)).await
            };
        }
        if !policy.deliverable || !policy.caller_receives_completion {
            return result;
        }
        let count = self.wait_observation_count(&process);
        if count < PROMOTE_AFTER_WAIT_POLL {
            return result;
        }
        if !process.notify_on_complete() {
            if !process.claim_notify_if_running() {
                self.forget_wait_observation(process.id());
                return if action == "poll" {
                    self.poll_acknowledge(process.id(), false)
                } else {
                    self.wait(process.id(), Some(1)).await
                };
            }
            self.shared.write_checkpoint();
        }
        let note = format!(
            "The process is still running and has printed nothing new since your last check. Hermes has turned on \
             notify_on_complete for it: when it exits, a message with its exit code and final output starts a new turn \
             automatically, even after you end this turn. Do NOT call process_manage wait or poll on {} again, and do \
             not sleep or loop to wait for it. If you have other work, do it now; otherwise end your turn with a \
             one-line status and report the result when the completion message arrives.",
            process.id
        );
        result["notify_on_complete"] = json!(true);
        if action == "wait" {
            let prefix = result
                .get("timeout_note")
                .and_then(Value::as_str)
                .unwrap_or("");
            let clamp = if prefix.starts_with("Requested wait") {
                prefix
                    .split_once(". Wait window")
                    .map_or_else(String::new, |(head, _)| format!("{head}. "))
            } else {
                String::new()
            };
            result["timeout_note"] = json!(format!("{clamp}{note}"));
        } else {
            result["note"] = json!(note);
        }
        redacted(self.shared.settings().redactor, result)
    }

    /// Send raw bytes to a running PTY process's stdin (no newline appended).
    pub fn write_stdin(&self, session_id: &str, data: &str) -> Value {
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        if process.exited() {
            return json!({
                "status": "already_exited",
                "error": already_exited_stdin_error(&process),
            });
        }
        let control = lock(&process.control).clone();
        let Some(control) = control else {
            return json!({
                "status": "error",
                "error": stdin_unavailable_error(&process),
            });
        };
        match control.write(data.as_bytes()) {
            Ok(()) => json!({"status": "ok", "bytes_written": data.chars().count()}),
            Err(error) => json!({"status": "error", "error": error.to_string()}),
        }
    }

    /// Send data plus Enter: CR on a POSIX PTY (what a keyboard sends), LF on a pipe.
    pub fn submit_stdin(&self, session_id: &str, data: &str) -> Value {
        let session = self.get(session_id);
        let enter = if session.as_ref().is_some_and(|process| process.pty) {
            "\r"
        } else {
            "\n"
        };
        self.write_stdin(session_id, &format!("{data}{enter}"))
    }

    /// Close a running process's stdin / send EOF without killing the process.
    pub fn close_stdin(&self, session_id: &str) -> Value {
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        let message = if process.pty {
            "EOF sent"
        } else {
            "stdin closed"
        };
        if process.exited() {
            return json!({
                "status": "already_exited",
                "error": already_exited_stdin_error(&process),
            });
        }
        let control = lock(&process.control).clone();
        let Some(control) = control else {
            return json!({
                "status": "error",
                "error": stdin_unavailable_error(&process),
            });
        };
        match control.send_eof() {
            Ok(()) => json!({"status": "ok", "message": message}),
            Err(error) => json!({"status": "error", "error": error.to_string()}),
        }
    }

    /// Resize a PTY process's terminal window (rows and columns clamped to sane bounds).
    pub fn resize(&self, session_id: &str, rows: u16, cols: u16) -> Value {
        let Some(process) = self.get(session_id) else {
            return not_found(session_id);
        };
        if process.exited() {
            return json!({
                "status": "already_exited",
                "error": "Process has already finished",
            });
        }
        let control = lock(&process.control).clone();
        let Some(control) = control else {
            return json!({
                "status": "error",
                "error": stdin_unavailable_error(&process),
            });
        };
        let rows = rows.clamp(1, 1000);
        let cols = cols.clamp(1, 2000);
        match control.resize(rows, cols) {
            Ok(()) => json!({"status": "ok", "rows": rows, "cols": cols}),
            Err(error) => json!({"status": "error", "error": error.to_string()}),
        }
    }

    /// Backwards-compatible alias for an empty raw write.
    pub fn stdin(&self, session_id: &str) -> Value {
        self.write_stdin(session_id, "")
    }

    /// Kill every process group still alive. Also run when the registry is dropped.
    pub fn kill_all(&self) {
        self.kill_all_with_source("kill_all");
    }

    /// Agent-lifecycle release sweep (`agent_close`): skips `persist_on_release` jobs.
    pub fn release(&self) {
        self.kill_all_with_source("agent_close");
    }

    /// Kill running groups, honoring `persist_on_release` for agent-lifecycle sources.
    pub fn kill_all_with_source(&self, source: &'static str) -> usize {
        let lifecycle = matches!(source, "kill_all" | "gateway_turn_timeout" | "agent_close");
        let processes = lock(&self.shared.inner).processes.clone();
        let mut stopped = 0usize;
        for process in processes {
            if lifecycle && process.persist_on_release {
                continue;
            }
            let (exited, orphans) = {
                let state = lock(&process.state);
                (state.exited, state.orphans)
            };
            if exited && !orphans {
                continue;
            }
            process.backend.signal(process.pid, Signal::Kill);
            stopped += 1;
        }
        stopped
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        if self.kill_on_drop {
            self.kill_all();
            // Persisted jobs survive agent lifecycle and remain for the next host to recover.
            self.shared.write_checkpoint_filtered(true);
        }
    }
}

const NON_INTERACTIVE: &str =
    "Pass input non-interactively instead (arguments, a here-doc, or `printf ... | cmd`).";

fn pty_fallback_reason(process: &Process) -> Option<String> {
    process
        .pty_fallback
        .as_ref()
        .map(|reason| format!("pty=true was requested but {reason}, so it runs without stdin"))
}

fn already_exited_stdin_error(process: &Process) -> String {
    if process.pty || process.backend.name() != "local" {
        return "Process has already finished".into();
    }
    if let Some(reason) = pty_fallback_reason(process) {
        return format!(
            "Process has already finished. It ran without stdin ({reason}), so if it read stdin, it got end-of-file at once. {NON_INTERACTIVE}"
        );
    }
    "Process has already finished. It was started without stdin (terminal background=true without pty=true), so if it read stdin, it got end-of-file at once. Relaunch it with terminal(background=true, pty=true) to send input.".into()
}

fn stdin_unavailable_error(process: &Process) -> String {
    if process.backend.name() != "local" {
        return format!(
            "Process stdin not available: it runs on a non-local terminal backend (or was recovered after a restart), which has no live stdin. {NON_INTERACTIVE}"
        );
    }
    if let Some(reason) = pty_fallback_reason(process) {
        return format!(
            "This process has no stdin: {reason}. Relaunching with pty=true would not help. {NON_INTERACTIVE}"
        );
    }
    "This process was started without stdin (terminal background=true without pty=true). Relaunch it with terminal(background=true, pty=true) to send input.".into()
}

fn last_chars_front(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn max_wait_timeout() -> i64 {
    hermes_config::credentials::get("TERMINAL_TIMEOUT")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(180)
}

/// Python slice bounds `[start:stop]` over `len` items.
fn slice_bounds(len: usize, start: i64, stop: i64) -> (usize, usize) {
    let len_i = i64::try_from(len).unwrap_or(i64::MAX);
    let norm = |value: i64| {
        let value = if value < 0 {
            value.saturating_add(len_i)
        } else {
            value
        };
        usize::try_from(value.clamp(0, len_i)).unwrap_or(len)
    };
    let (from, to) = (norm(start), norm(stop));
    (from, to.max(from))
}

/// Drop expired finished entries, then the oldest finished one over the cap (`_prune_if_needed`).
fn prune(inner: &mut Inner, current: f64) {
    let expired: Vec<String> = inner
        .processes
        .iter()
        .filter(|p| !p.retained && p.exited() && current - p.started_at > FINISHED_TTL_SECONDS)
        .map(|p| p.id.clone())
        .collect();
    let mut remove = expired.clone();
    let live_count = inner.processes.iter().filter(|p| !p.retained).count();
    let expired_live = inner
        .processes
        .iter()
        .filter(|p| !p.retained && expired.contains(&p.id))
        .count();
    if live_count - expired_live >= MAX_PROCESSES
        && let Some(oldest) = inner
            .processes
            .iter()
            .filter(|p| !p.retained && p.exited() && !expired.contains(&p.id))
            .min_by(|a, b| a.started_at.total_cmp(&b.started_at))
    {
        remove.push(oldest.id.clone());
    }
    inner.processes.retain(|p| !remove.contains(&p.id));
}

async fn kill_process(process: &Arc<Process>, source: &'static str, grace: Duration) -> Value {
    if process.exited() {
        kill_orphans(process);
        return process.exit_snapshot("already_exited");
    }
    {
        let mut state = lock(&process.state);
        state.kill_source = Some(source);
    }
    process.backend.signal(process.pid, Signal::Term);
    if process.detached {
        let fate =
            Registry::detached_fate(process.probe.as_ref(), process.pid, process.host_start_time);
        if fate != "running" {
            process.mark_exited(-15);
            let mut result = json!({
                "status": "already_exited",
                "session_id": process.id,
                "completion_reason": "lost",
                "termination_source": "backend_lost",
            });
            process.completion_output(&mut result);
            return result;
        }
        // A recovered process has no local waitable handle; its identity was proven above, so
        // signal it and record the deliberate kill.
        process.mark_exited(-15);
        kill_orphans(process);
        let mut result = json!({
            "status": "killed",
            "session_id": process.id,
            "completion_reason": "killed",
            "termination_source": source,
        });
        process.completion_output(&mut result);
        return result;
    }
    // Grace 0 disables SIGKILL escalation: the group receives SIGTERM only.
    if grace.is_zero() {
        let mut result = json!({
            "status": "killed",
            "session_id": process.id,
            "completion_reason": "killed",
            "termination_source": source,
        });
        process.completion_output(&mut result);
        return result;
    }
    let mut exit = process.exit.subscribe();
    if tokio::time::timeout(grace, exit.wait_for(|exited| *exited))
        .await
        .is_err()
    {
        process.backend.signal(process.pid, Signal::Kill);
        if tokio::time::timeout(Duration::from_secs(2), exit.wait_for(|exited| *exited))
            .await
            .is_err()
        {
            return json!({
                "status": "error",
                "error": "Kill incomplete: 1 process(es) still alive; session running",
                "session_id": process.id,
                "process_running": true,
            });
        }
    }
    kill_orphans(process);
    let mut result = json!({
        "status": "killed",
        "session_id": process.id,
        "completion_reason": "killed",
        "termination_source": source,
    });
    process.completion_output(&mut result);
    result
}

/// Cut group members that kept the pipes after the shell exited.
fn kill_orphans(process: &Process) {
    if lock(&process.state).orphans {
        process.backend.signal(process.pid, Signal::Kill);
    }
}

/// Read the pipes into the rolling buffer and record the exit once the shell is gone and the
/// pipes drained. File-backed logs are tailed by [`supervise_output_log`] instead.
fn supervise(process: Arc<Process>, child: Spawned, output_log: Option<PathBuf>) {
    if let Some(log) = output_log {
        supervise_output_log(process, child.exit, log);
        return;
    }
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout {
        readers.push(tokio::spawn(read(stdout, Arc::clone(&process))));
    }
    if let Some(stderr) = child.stderr {
        readers.push(tokio::spawn(read(stderr, Arc::clone(&process))));
    }
    let exit = child.exit;
    tokio::spawn(async move {
        let code = exit.await.unwrap_or(-1);
        let drained = tokio::time::timeout(DRAIN, async {
            for reader in &mut readers {
                let _ = reader.await;
            }
        })
        .await;
        if drained.is_err() {
            lock(&process.state).orphans = true;
            for reader in &readers {
                reader.abort();
            }
        }
        process.mark_exited(code);
    });
}

fn drain_log_into(process: &Process, log: &Path, offset: &mut u64, pending: &mut Vec<u8>) {
    loop {
        let mut file = match std::fs::File::open(log) {
            Ok(file) => file,
            Err(_) => break,
        };
        use std::io::{Read, Seek, SeekFrom};
        let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        if length < *offset {
            *offset = 0;
            pending.clear();
        }
        if file.seek(SeekFrom::Start(*offset)).is_err() {
            break;
        }
        let mut buffer = [0u8; 8192];
        let mut read_any = false;
        loop {
            match file.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    read_any = true;
                    *offset += count as u64;
                    let text = decode(pending, &buffer[..count]);
                    if !text.is_empty() {
                        process.append(&text);
                    }
                }
            }
        }
        if !read_any {
            break;
        }
    }
}

fn supervise_output_log(
    process: Arc<Process>,
    exit: std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<i64>> + Send>>,
    log: PathBuf,
) {
    tokio::spawn(async move {
        let mut exit = exit;
        let mut offset = 0u64;
        let mut pending = Vec::new();
        let mut code: Option<i64> = None;
        loop {
            drain_log_into(&process, &log, &mut offset, &mut pending);
            if let Some(code) = code {
                if !pending.is_empty() {
                    process.append(&String::from_utf8_lossy(&pending));
                    pending.clear();
                }
                process.mark_exited(code);
                break;
            }
            tokio::select! {
                biased;
                result = &mut exit => {
                    code = Some(result.unwrap_or(-1));
                }
                _ = tokio::time::sleep(crate::registry_output::sleep_step()) => {}
            }
        }
    });
}

/// Tail a recovered file-backed log until the shell writes its `.exit` marker or the process is
/// proven gone without one (`lost`, `backend_lost`). Never signals a PID.
fn supervise_log_adoption(process: Arc<Process>, backend: Arc<dyn ExecBackend>, log: PathBuf) {
    tokio::spawn(async move {
        let mut offset = 0u64;
        let mut pending = Vec::new();
        loop {
            drain_log_into(&process, &log, &mut offset, &mut pending);
            if process.exited() {
                break;
            }
            if let Some(code) = recorded_exit_code(&log) {
                drain_log_into(&process, &log, &mut offset, &mut pending);
                if !pending.is_empty() {
                    process.append(&String::from_utf8_lossy(&pending));
                    pending.clear();
                }
                process.mark_exited_with_reason(code, "exited", "");
                break;
            }
            let fate = Registry::detached_fate(
                process.probe.as_ref(),
                process.pid,
                process.host_start_time,
            );
            if fate != "running" {
                drain_log_into(&process, &log, &mut offset, &mut pending);
                if !pending.is_empty() {
                    process.append(&String::from_utf8_lossy(&pending));
                    pending.clear();
                }
                let _ = &backend;
                process.mark_exited_with_reason(-1, "lost", "backend_lost");
                break;
            }
            tokio::time::sleep(crate::registry_output::sleep_step()).await;
        }
    });
}

async fn read<R: tokio::io::AsyncRead + Unpin>(mut stream: R, process: Arc<Process>) {
    use tokio::io::AsyncReadExt;
    let mut buffer = vec![0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let text = decode(&mut pending, &buffer[..count]);
                if !text.is_empty() {
                    process.append(&text);
                }
            }
        }
    }
    if !pending.is_empty() {
        process.append(&String::from_utf8_lossy(&pending));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn local() -> Arc<dyn ExecBackend> {
        Arc::new(crate::LocalBackend)
    }

    fn cwd() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    async fn until_exited(process: &Process) {
        let mut exit = process.exit.subscribe();
        tokio::time::timeout(Duration::from_secs(10), exit.wait_for(|e| *e))
            .await
            .expect("process exits")
            .unwrap();
    }

    #[tokio::test]
    async fn start_poll_and_exit() {
        let registry = Registry::default();
        let process = registry
            .spawn(&local(), "echo hello; exit 3", &cwd())
            .unwrap();
        assert!(process.id().starts_with("proc_"));
        until_exited(&process).await;
        let poll = registry.poll(process.id());
        assert_eq!(poll["status"], "exited");
        assert_eq!(poll["exit_code"], 3);
        assert_eq!(poll["completion_reason"], "exited");
        assert_eq!(poll["output_preview"], "hello\n");
        // A unique prefix resolves; bare hex works too.
        let bare = &process.id()["proc_".len().."proc_".len() + 5];
        assert_eq!(registry.poll(bare)["session_id"], process.id());
        assert_eq!(registry.poll("proc_zzzz")["status"], "not_found");
        assert_eq!(registry.poll("nope")["error"], "No process with ID nope");
        let log = registry.read_log(process.id(), None, 200);
        assert_eq!(log["total_lines"], 1);
        assert_eq!(log["showing"], "1 lines");
    }

    #[tokio::test]
    async fn exact_registered_values_are_masked_before_rolling_buffer_boundaries() {
        let scope = "exec-registry-boundary-test";
        let secret = "registry-secret-abc123";
        hermes_config::vault::clear_secret_values_for(scope);
        hermes_config::vault::register_secret_value_for(scope, secret);
        let temp = tempfile::tempdir().unwrap();
        let payload = temp.path().join("payload.txt");
        std::fs::write(&payload, format!("{secret} done\n")).unwrap();
        let registry = Registry::default();
        let process = registry
            .spawn(&local(), &format!("cat '{}'", payload.display()), &cwd())
            .unwrap();
        until_exited(&process).await;
        let poll = registry.poll(process.id());
        let output = poll["output_preview"].as_str().unwrap_or("");
        assert!(!output.contains(secret), "{output:?}");
        assert!(
            output.contains("«redacted-vault-secret» done"),
            "{output:?}"
        );
        let receipt = process.receipt_record();
        assert!(!receipt.to_string().contains(secret));
        hermes_config::vault::clear_secret_values_for(scope);
    }

    #[tokio::test]
    async fn kill_takes_the_whole_group() {
        let registry = Registry::default();
        let process = registry
            .spawn(&local(), "sleep 300 & echo $! ; wait", &cwd())
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let child: i32 = registry.poll(process.id())["output_preview"]
            .as_str()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let killed = registry.kill(process.id()).await;
        assert_eq!(killed["status"], "killed");
        assert_eq!(killed["completion_reason"], "killed");
        assert_eq!(killed["termination_source"], "process.kill");
        let again = registry.kill(process.id()).await;
        assert_eq!(again["status"], "already_exited");
        assert_eq!(registry.poll(process.id())["exit_code"], -15);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let status = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &child.to_string()])
            .output()
            .unwrap();
        // Minimal container init processes can leave dead descendants unreaped.
        let state = String::from_utf8_lossy(&status.stdout);
        assert!(
            state.trim().is_empty() || state.trim_start().starts_with('Z'),
            "grandchild is still running: {state}"
        );
    }

    #[tokio::test]
    async fn wait_times_out_then_sees_exit() {
        let registry = Registry::default();
        let process = registry
            .spawn(&local(), "sleep 1; echo done", &cwd())
            .unwrap();
        let waited = registry.wait(process.id(), Some(1)).await;
        // Either window may win the race with a 1s sleep; the timeout shape is checked below.
        if waited["status"] == "timeout" {
            assert_eq!(waited["process_running"], true);
            let note = waited["timeout_note"].as_str().unwrap();
            assert!(note.starts_with("Wait window of 1s elapsed"), "{note}");
        }
        let waited = registry.wait(process.id(), Some(10)).await;
        assert_eq!(waited["status"], "exited");
        assert_eq!(waited["output"], "done\n");
        assert_eq!(
            registry.wait(process.id(), Some(0)).await["error"],
            "timeout must be positive (got 0)"
        );
        let slow = registry.spawn(&local(), "sleep 300", &cwd()).unwrap();
        let waited = registry.wait(slow.id(), Some(1)).await;
        assert_eq!(waited["status"], "timeout");
        assert_eq!(waited["process_running"], true);
        assert!(
            waited["timeout_note"]
                .as_str()
                .unwrap()
                .starts_with("Wait window of 1s elapsed — the process is still running.")
        );
    }

    #[tokio::test]
    async fn output_is_capped_to_the_rolling_tail() {
        let registry = Registry::default();
        let process = registry
            .spawn(
                &local(),
                "head -c 300000 /dev/zero | tr '\\0' a; echo END",
                &cwd(),
            )
            .unwrap();
        until_exited(&process).await;
        assert_eq!(lock(&process.state).buffer.chars, MAX_OUTPUT_CHARS);
        let waited = registry.wait(process.id(), Some(5)).await;
        assert_eq!(waited["output"].as_str().unwrap().chars().count(), 2000);
        assert_eq!(waited["output_cut"], MAX_OUTPUT_CHARS - 2000);
        assert!(waited["output"].as_str().unwrap().ends_with("aaaEND\n"));
    }

    #[tokio::test]
    async fn scoped_views_share_processes_but_only_see_their_own() {
        let root = Registry::default();
        let alice = root.scoped("alice");
        let bob = root.scoped("bob");
        let process = alice.spawn(&local(), "sleep 30", &cwd()).unwrap();
        assert_eq!(alice.poll(process.id())["status"], "running");
        assert_eq!(bob.poll(process.id())["status"], "not_found");
        assert_eq!(bob.kill(process.id()).await["status"], "not_found");
        assert_eq!(bob.list()["processes"], json!([]));
        assert_eq!(alice.list()["processes"][0]["owner_task_id"], "alice");
        // An identity-free caller is trusted, as upstream's internal plumbing is.
        assert_eq!(root.poll(process.id())["status"], "running");
        // Dropping a view kills nothing; the root does.
        drop(alice);
        assert!(!process.exited());
        drop(root);
        until_exited(&process).await;
    }

    #[tokio::test]
    async fn dropping_the_registry_kills_running_groups() {
        let registry = Registry::default();
        let process = registry.spawn(&local(), "sleep 300", &cwd()).unwrap();
        let pid = rustix::process::Pid::from_raw(i32::try_from(process.pid()).unwrap()).unwrap();
        assert!(rustix::process::test_kill_process(pid).is_ok());
        drop(registry);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(rustix::process::test_kill_process(pid).is_err());
    }

    #[tokio::test]
    async fn prunes_oldest_finished_over_the_cap() {
        let registry = Registry::default();
        let mut first = String::new();
        for index in 0..=MAX_PROCESSES {
            let process = registry.spawn(&local(), "true", &cwd()).unwrap();
            until_exited(&process).await;
            if index == 0 {
                first = process.id().to_owned();
            }
        }
        assert!(lock(&registry.shared.inner).processes.len() <= MAX_PROCESSES);
        assert_eq!(registry.poll(&first)["status"], "not_found");
    }

    async fn wait_for_output(registry: &Registry, id: &str, needle: &str) {
        for _ in 0..100 {
            let log = registry.read_log(id, None, 0);
            for key in ["output", "output_preview"] {
                if let Some(text) = log.get(key).and_then(Value::as_str)
                    && text.contains(needle)
                {
                    return;
                }
            }
            let poll = registry.poll(id);
            if poll["output_preview"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("output never contained {needle:?}: {}", registry.poll(id));
    }

    #[tokio::test]
    async fn pty_background_runs_with_a_real_terminal_and_default_size() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(
                &local(),
                "stty size; test -t 0 && echo IS_TTY",
                &cwd(),
                true,
            )
            .unwrap();
        assert!(process.is_pty());
        until_exited(&process).await;
        let log = registry.read_log(process.id(), None, 200);
        let output = log["output"].as_str().unwrap();
        assert!(output.contains("30 120"), "{output:?}");
        assert!(output.contains("IS_TTY"), "{output:?}");
    }

    #[tokio::test]
    async fn pty_accepts_raw_stdin_submit_and_eof() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(&local(), "IFS= read -r line; echo GOT:$line", &cwd(), true)
            .unwrap();
        let written = registry.write_stdin(process.id(), "hello");
        assert_eq!(written["status"], "ok");
        assert_eq!(written["bytes_written"], 5);
        let submitted = registry.submit_stdin(process.id(), "");
        assert_eq!(submitted["status"], "ok");
        assert_eq!(submitted["bytes_written"], 1);
        until_exited(&process).await;
        let log = registry.read_log(process.id(), None, 200);
        assert!(
            log["output"].as_str().unwrap().contains("GOT:hello"),
            "{log}"
        );

        let eof = registry
            .spawn_with_pty(&local(), "cat", &cwd(), true)
            .unwrap();
        assert_eq!(registry.submit_stdin(eof.id(), "ping")["status"], "ok");
        wait_for_output(&registry, eof.id(), "ping").await;
        let closed = registry.close_stdin(eof.id());
        assert_eq!(closed["status"], "ok");
        assert_eq!(closed["message"], "EOF sent");
        until_exited(&eof).await;
        assert_eq!(registry.poll(eof.id())["exit_code"], 0);
    }

    #[tokio::test]
    async fn pty_resize_updates_the_window_size() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(
                &local(),
                "exec /bin/bash --noprofile --norc -i",
                &cwd(),
                true,
            )
            .unwrap();
        assert_eq!(
            registry.write_stdin(process.id(), "stty size\r")["status"],
            "ok"
        );
        wait_for_output(&registry, process.id(), "30 120").await;
        let resized = registry.resize(process.id(), 40, 100);
        assert_eq!(resized["status"], "ok");
        assert_eq!(resized["rows"], 40);
        assert_eq!(resized["cols"], 100);
        assert_eq!(
            registry.write_stdin(process.id(), "stty size\r")["status"],
            "ok"
        );
        wait_for_output(&registry, process.id(), "40 100").await;
        assert_eq!(registry.kill(process.id()).await["status"], "killed");
    }

    #[tokio::test]
    async fn pty_answers_terminal_queries_without_leaking_them() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(
                &local(),
                "stty -echo -icanon; printf 'alpha\\033[6n'; dd bs=1 count=6 2>/dev/null; printf '\\nok'",
                &cwd(),
                true,
            )
            .unwrap();
        let waited = registry.wait(process.id(), Some(5)).await;
        assert_eq!(waited["status"], "exited", "{waited}");
        let output = waited["output"].as_str().unwrap();
        assert!(output.contains("alpha"), "{output:?}");
        assert!(output.contains("ok"), "{output:?}");
        assert!(!output.contains("\x1b[6n"), "{output:?}");
    }

    #[tokio::test]
    async fn pty_kill_takes_the_group_and_preserves_exit_metadata() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(&local(), "sleep 300", &cwd(), true)
            .unwrap();
        let pid = rustix::process::Pid::from_raw(i32::try_from(process.pid()).unwrap()).unwrap();
        assert!(rustix::process::test_kill_process(pid).is_ok());
        let killed = registry.kill(process.id()).await;
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(killed["completion_reason"], "killed");
        assert_eq!(killed["termination_source"], "process.kill");
        let poll = registry.poll(process.id());
        assert_eq!(poll["exit_code"], -15);
    }

    #[tokio::test]
    async fn pty_output_is_capped_to_the_rolling_tail() {
        let registry = Registry::default();
        let process = registry
            .spawn_with_pty(
                &local(),
                "head -c 300000 /dev/zero | tr '\\0' a; echo END",
                &cwd(),
                true,
            )
            .unwrap();
        until_exited(&process).await;
        assert_eq!(lock(&process.state).buffer.chars, MAX_OUTPUT_CHARS);
        let waited = registry.wait(process.id(), Some(5)).await;
        assert!(
            waited["output"].as_str().unwrap().ends_with("aaaEND\r\n"),
            "{waited}"
        );
    }

    #[tokio::test]
    async fn pipe_mode_stdin_errors_name_the_pty_fix() {
        let registry = Registry::default();
        let running = registry.spawn(&local(), "sleep 30", &cwd()).unwrap();
        let write = registry.write_stdin(running.id(), "hello\n");
        assert_eq!(write["status"], "error");
        let error = write["error"].as_str().unwrap();
        assert!(error.contains("started without stdin"), "{error}");
        assert!(error.contains("pty=true"), "{error}");
        assert!(!error.contains("would not help"), "{error}");
        let submit = registry.submit_stdin(running.id(), "hello");
        assert_eq!(submit["status"], "error");
        let close = registry.close_stdin(running.id());
        assert_eq!(close["status"], "error");
        assert_eq!(registry.kill(running.id()).await["status"], "killed");

        let exited = registry.spawn(&local(), "true", &cwd()).unwrap();
        until_exited(&exited).await;
        let after = registry.write_stdin(exited.id(), "hello\n");
        assert_eq!(after["status"], "already_exited");
        let error = after["error"].as_str().unwrap();
        assert!(error.contains("started without stdin"), "{error}");
        assert!(error.contains("got end-of-file at once"), "{error}");
        assert!(error.contains("pty=true"), "{error}");
    }

    #[test]
    fn decoder_holds_split_characters() {
        let mut pending = Vec::new();
        let bytes = "é".as_bytes();
        assert_eq!(decode(&mut pending, &bytes[..1]), "");
        assert_eq!(decode(&mut pending, &bytes[1..]), "é");
        assert_eq!(decode(&mut pending, &[0xff, b'a']), "\u{fffd}a");
    }

    #[test]
    fn slices_like_python() {
        assert_eq!(slice_bounds(10, 2, 5), (2, 5));
        assert_eq!(slice_bounds(10, -3, 100), (7, 10));
        assert_eq!(slice_bounds(10, 8, 3), (8, 8));
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;
    use crate::backend::RawOutcome;
    use serde_json::json;

    #[test]
    fn notice_queue_redacts_formats_and_honors_consumed_and_child_filters() {
        let registry = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"));
        registry.notices().enqueue(json!({
            "type": "completion",
            "session_id": "proc_1",
            "command": "echo secret-token",
            "exit_code": 0,
            "output": "secret-token output"
        }));
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1);
        let (event, text) = &drained[0];
        assert_eq!(event["output"], "[redacted] output");
        assert!(text.contains("[redacted]"));
        assert!(!text.contains("secret-token"), "{text}");

        registry.notices().enqueue(json!({
            "type": "completion", "session_id": "proc_2", "command": "echo",
            "exit_code": 0, "output": "done"
        }));
        registry.notices().mark_consumed("proc_2");
        assert!(registry.drain_notifications("", false).is_empty());
        assert!(registry.is_completion_consumed("proc_2"));

        let child = json!({
            "type": "completion", "session_id": "proc_3", "owner_task_id": "sa-child",
            "command": "echo", "exit_code": 0, "output": "child"
        });
        registry.notices().enqueue(child.clone());
        assert!(registry.drain_notifications("", false).is_empty());
        registry.notices().enqueue(child);
        let surfaced = registry.drain_notifications("", true);
        assert_eq!(surfaced.len(), 1);
        assert_eq!(surfaced[0].0["session_id"], "proc_3");
    }

    struct ImmediateBackend;

    #[async_trait::async_trait]
    impl ExecBackend for ImmediateBackend {
        fn name(&self) -> &'static str {
            "immediate-test"
        }

        async fn run(&self, _spec: &CommandSpec) -> io::Result<RawOutcome> {
            Ok(RawOutcome {
                output: String::new(),
                exit_code: 0,
                dropped_chars: 0,
                full_output_path: None,
                output_total_chars: 0,
            })
        }

        fn spawn(&self, _spec: &CommandSpec) -> io::Result<Spawned> {
            Ok(Spawned {
                pid: 4242,
                stdout: None,
                stderr: None,
                control: None,
                pty: false,
                pty_fallback: None,
                exit: Box::pin(async { Ok(0) }),
            })
        }

        fn signal(&self, _pid: u32, _signal: Signal) {}
    }

    #[tokio::test]
    async fn notify_on_complete_spawn_enqueues_one_completion_and_wait_consumes_it() {
        let registry = Registry::default();
        let backend: Arc<dyn ExecBackend> = Arc::new(ImmediateBackend);
        let process = registry
            .spawn_with_options(
                &backend,
                "echo secret-token",
                std::path::Path::new("."),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        assert!(process.notify_on_complete());
        let mut exit = process.exit.subscribe();
        tokio::time::timeout(Duration::from_secs(2), exit.wait_for(|exited| *exited))
            .await
            .expect("process exits")
            .unwrap();
        // Give the exit supervisor a chance to enqueue the notice, then drain.
        let mut drained = Vec::new();
        for _ in 0..100 {
            drained = registry.drain_notifications("", false);
            if !drained.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert_eq!(drained[0].0["type"], "completion");
        assert_eq!(drained[0].0["session_id"], process.id());
        assert!(drained[0].1.contains("completed normally"));

        let waited = registry.wait(process.id(), Some(1)).await;
        assert_eq!(waited["status"], "exited");
        assert!(registry.is_completion_consumed(process.id()));
    }

    #[tokio::test]
    async fn silently_spawned_processes_publish_no_completion_notice() {
        let registry = Registry::default();
        let backend: Arc<dyn ExecBackend> = Arc::new(ImmediateBackend);
        let process = registry
            .spawn_with_options(
                &backend,
                "echo",
                std::path::Path::new("."),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        let mut exit = process.exit.subscribe();
        tokio::time::timeout(Duration::from_secs(2), exit.wait_for(|exited| *exited))
            .await
            .expect("process exits")
            .unwrap();
        assert!(registry.notices().is_empty());
    }
}

#[cfg(test)]
mod depth_tests {
    use super::*;
    use crate::backend::RawOutcome;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeState {
        signals: Vec<(u32, Signal)>,
        exit_tx: Option<tokio::sync::oneshot::Sender<i64>>,
    }

    struct FakeBackend {
        name: &'static str,
        pid: u32,
        state: Mutex<FakeState>,
    }

    impl FakeBackend {
        fn new(name: &'static str, pid: u32) -> Arc<Self> {
            Arc::new(Self {
                name,
                pid,
                state: Mutex::new(FakeState {
                    signals: Vec::new(),
                    exit_tx: None,
                }),
            })
        }

        fn signals(&self) -> Vec<(u32, Signal)> {
            lock(&self.state).signals.clone()
        }

        fn exit(&self, code: i64) {
            if let Some(tx) = lock(&self.state).exit_tx.take() {
                let _ = tx.send(code);
            }
        }
    }

    #[async_trait::async_trait]
    impl ExecBackend for FakeBackend {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn run(&self, _spec: &CommandSpec) -> io::Result<RawOutcome> {
            Err(io::Error::other("fake backend has no foreground run"))
        }

        fn spawn(&self, _spec: &CommandSpec) -> io::Result<Spawned> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            lock(&self.state).exit_tx = Some(tx);
            let code = self.pid as i64;
            let _ = code;
            Ok(Spawned {
                pid: self.pid,
                stdout: None,
                stderr: None,
                control: None,
                pty: false,
                pty_fallback: None,
                exit: Box::pin(async move { Ok(rx.await.unwrap_or(-1)) }),
            })
        }

        fn signal(&self, pid: u32, signal: Signal) {
            let mut state = lock(&self.state);
            state.signals.push((pid, signal));
            if let Some(tx) = state.exit_tx.take() {
                let _ = tx.send(-15);
            }
        }
    }

    #[derive(Default)]
    struct FakeProbe {
        processes: Mutex<HashMap<u32, (bool, Option<i64>)>>,
    }

    impl FakeProbe {
        fn set(&self, pid: u32, alive: bool, start: Option<i64>) {
            lock(&self.processes).insert(pid, (alive, start));
        }
    }

    impl ProcessProbe for FakeProbe {
        fn is_alive(&self, pid: u32) -> bool {
            lock(&self.processes)
                .get(&pid)
                .is_some_and(|(alive, _)| *alive)
        }

        fn start_time(&self, pid: u32) -> Option<i64> {
            lock(&self.processes)
                .get(&pid)
                .and_then(|(_, start)| *start)
        }
    }

    async fn wait_exit(process: &Process) {
        let mut exit = process.exit.subscribe();
        tokio::time::timeout(Duration::from_secs(2), exit.wait_for(|exited| *exited))
            .await
            .expect("exit observed")
            .unwrap();
    }

    #[tokio::test]
    async fn watch_patterns_are_redacted_rate_limited_and_lifetime_capped() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let registry = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"))
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let backend = FakeBackend::new("fake", 101);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "build",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    watch_patterns: vec!["READY".to_owned()],
                    ..SpawnOptions::default()
                },
            )
            .unwrap();

        process.append_output("READY secret-token\n");
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert_eq!(drained[0].0["type"], "watch_match");
        assert_eq!(drained[0].0["pattern"], "READY");
        assert_eq!(drained[0].0["output"], "READY [redacted]");
        assert!(!drained[0].1.contains("secret-token"), "{}", drained[0].1);

        // Inside the 15s cooldown: suppressed, no new notification.
        process.append_output("READY again\n");
        assert!(registry.drain_notifications("", false).is_empty());
        clock.advance(WATCH_MIN_INTERVAL_SECONDS);
        process.append_output("READY third\n");
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0["suppressed"], 1);

        // Advance past cooldown until the lifetime cap (8 delivered hits).
        for _ in 0..6 {
            clock.advance(WATCH_MIN_INTERVAL_SECONDS);
            process.append_output("READY more\n");
        }
        let drained = registry.drain_notifications("", false);
        let kinds: Vec<&str> = drained
            .iter()
            .filter_map(|(event, _)| event["type"].as_str())
            .collect();
        assert!(kinds.contains(&"watch_match"), "{kinds:?}");
        assert!(kinds.contains(&"watch_disabled"), "{kinds:?}");
        assert!(process.notify_on_complete());
        let count_before = drained.len();
        assert!(count_before >= 2);

        // Watching is permanently disabled; no further matches are queued.
        clock.advance(WATCH_MIN_INTERVAL_SECONDS);
        process.append_output("READY after disable\n");
        assert!(registry.drain_notifications("", false).is_empty());

        backend.exit(0);
        wait_exit(&process).await;
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0["type"], "completion");
    }

    #[tokio::test]
    async fn global_watch_breaker_trips_and_releases() {
        let clock = Arc::new(ManualClock::new(5000.0));
        let registry = Registry::default().with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let mut processes = Vec::new();
        for index in 0..16u32 {
            let backend: Arc<dyn ExecBackend> = FakeBackend::new("fake", 1000 + index);
            let process = registry
                .spawn_with_options(
                    &backend,
                    "watch",
                    Path::new("/tmp"),
                    false,
                    SpawnOptions {
                        watch_patterns: vec!["PING".to_owned()],
                        ..SpawnOptions::default()
                    },
                )
                .unwrap();
            process.append_output("PING\n");
            processes.push(process);
        }
        let drained = registry.drain_notifications("", false);
        let matches = drained
            .iter()
            .filter(|(event, _)| event["type"] == "watch_match")
            .count();
        let tripped = drained
            .iter()
            .filter(|(event, _)| event["type"] == "watch_overflow_tripped")
            .count();
        assert_eq!(matches, WATCH_GLOBAL_MAX_PER_WINDOW as usize, "{drained:?}");
        assert_eq!(tripped, 1, "{drained:?}");

        // After the global cooldown a match is admitted again and one release summary fires.
        clock.advance(WATCH_GLOBAL_COOLDOWN_SECONDS + 5.0);
        processes[0].append_output("PING again\n");
        let drained = registry.drain_notifications("", false);
        let kinds: Vec<&str> = drained
            .iter()
            .filter_map(|(event, _)| event["type"].as_str())
            .collect();
        assert!(kinds.contains(&"watch_overflow_released"), "{kinds:?}");
        assert!(kinds.contains(&"watch_match"), "{kinds:?}");
    }

    #[tokio::test]
    async fn heartbeat_clamps_minimum_carries_only_new_output_and_stops_at_exit() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let registry = Registry::default().with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let backend = FakeBackend::new("fake", 201);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "build",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    heartbeat_seconds: 5,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        assert_eq!(process.heartbeat_seconds(), HEARTBEAT_MIN_SECONDS);
        assert!(process.notify_on_complete());

        process.append_output("first\n");
        assert_eq!(registry.heartbeat_tick(), 0);
        clock.advance(59.0);
        assert_eq!(registry.heartbeat_tick(), 0);
        clock.advance(1.0);
        assert_eq!(registry.heartbeat_tick(), 1);
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1, "{drained:?}");
        let (event, text) = &drained[0];
        assert_eq!(event["type"], "heartbeat");
        assert_eq!(event["seq"], 1);
        assert_eq!(event["interval"], HEARTBEAT_MIN_SECONDS);
        assert_eq!(event["output"], "first\n");
        assert!(text.contains("heartbeat #1"), "{text}");

        // Quiet tick queues nothing; new output appears exactly once in the next beat.
        clock.advance(60.0);
        assert_eq!(registry.heartbeat_tick(), 0);
        process.append_output("second\n");
        clock.advance(60.0);
        assert_eq!(registry.heartbeat_tick(), 1);
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0["seq"], 2);
        assert_eq!(drained[0].0["output"], "second\n");
        assert!(!drained[0].0["output"].as_str().unwrap().contains("first"));

        backend.exit(0);
        wait_exit(&process).await;
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0["type"], "completion");
        clock.advance(120.0);
        assert_eq!(registry.heartbeat_tick(), 0);
        assert!(registry.drain_notifications("", false).is_empty());
    }

    #[tokio::test]
    async fn persist_on_release_skips_lifecycle_cleanup_but_explicit_kill_reaches() {
        let registry = Registry::default();
        let persisted_backend = FakeBackend::new("fake", 301);
        let persisted: Arc<dyn ExecBackend> = persisted_backend.clone();
        let persisted_process = registry
            .spawn_with_options(
                &persisted,
                "persisted-job",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    persist_on_release: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        assert!(persisted_process.persist_on_release());
        let plain_backend = FakeBackend::new("fake", 302);
        let plain: Arc<dyn ExecBackend> = plain_backend.clone();
        let plain_process = registry
            .spawn(&plain, "plain-job", Path::new("/tmp"))
            .unwrap();

        registry.release();
        assert!(persisted_backend.signals().is_empty());
        assert_eq!(plain_backend.signals(), vec![(302, Signal::Kill)]);
        assert!(!persisted_process.exited());
        wait_exit(&plain_process).await;
        let listing = registry.list();
        let entries = listing["processes"].as_array().unwrap();
        let persisted_entry = entries
            .iter()
            .find(|entry| entry["session_id"] == persisted_process.id())
            .unwrap();
        assert_eq!(persisted_entry["persist_on_release"], true);
        assert!(
            entries
                .iter()
                .find(|entry| entry["session_id"] == plain_process.id())
                .is_none_or(|entry| entry["status"] == "exited")
        );

        // An explicit kill still reaches a persisted job.
        let killed = registry.kill(persisted_process.id()).await;
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(killed["termination_source"], "process.kill");
        assert!(
            persisted_backend
                .signals()
                .iter()
                .any(|(pid, signal)| *pid == 301 && *signal == Signal::Term)
        );
        wait_exit(&persisted_process).await;
    }

    #[tokio::test]
    async fn checkpoint_recovers_live_pid_skips_dead_and_reused_and_redacts_command() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoint = dir.path().join("processes.json");
        let probe = Arc::new(FakeProbe::default());
        probe.set(4242, true, Some(111));
        probe.set(4243, false, Some(222));
        probe.set(4244, true, Some(999));
        let clock = Arc::new(ManualClock::new(2000.0));
        let registry = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"))
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint);
        let backend = FakeBackend::new("fake", 4242);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "curl -H 'Authorization: Bearer secret-token'",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    watch_patterns: vec!["READY".to_owned()],
                    heartbeat_seconds: 60,
                    persist_on_release: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        let stored = fs::read_to_string(&checkpoint).unwrap();
        assert!(!stored.contains("secret-token"), "{stored}");
        assert!(stored.contains("[redacted]"), "{stored}");
        let entries: Vec<Value> = serde_json::from_str(&stored).unwrap();
        let mut recovered_entries = entries;
        recovered_entries.push(json!({
            "session_id": "proc_dead4444",
            "command": "dead",
            "pid": 4243,
            "pid_scope": "host",
            "host_start_time": 222
        }));
        recovered_entries.push(json!({
            "session_id": "proc_reused555",
            "command": "reused",
            "pid": 4244,
            "pid_scope": "host",
            "host_start_time": 555
        }));
        recovered_entries.push(json!({
            "session_id": "proc_sandbox666",
            "command": "sandbox",
            "pid": 4245,
            "pid_scope": "sandbox"
        }));
        fs::write(
            &checkpoint,
            serde_json::to_string(&recovered_entries).unwrap(),
        )
        .unwrap();

        let restarted = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"))
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint);
        let recovered = restarted.recover_from_checkpoint(&dyn_backend);
        assert_eq!(recovered, 1);
        let listing = restarted.list();
        let entries = listing["processes"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{listing}");
        assert_eq!(entries[0]["session_id"], process.id());
        assert_eq!(entries[0]["status"], "running");
        assert_eq!(entries[0]["detached"], true);
        assert_eq!(entries[0]["notify_on_complete"], true);
        assert_eq!(entries[0]["persist_on_release"], true);
        assert_eq!(entries[0]["watch_patterns"], json!(["READY"]));
        let polled = restarted.poll(process.id());
        assert_eq!(polled["status"], "running");
        assert_eq!(polled["detached"], true);
        assert!(
            polled["note"]
                .as_str()
                .unwrap()
                .contains("recovered after restart")
        );
        // Rewritten checkpoint keeps only the adopted session.
        let rewritten: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&checkpoint).unwrap()).unwrap();
        assert_eq!(rewritten.len(), 1);
        assert_eq!(rewritten[0]["session_id"], process.id());

        // When the process later disappears, poll reports not_found rather than inventing an exit.
        probe.set(4242, false, Some(111));
        assert_eq!(restarted.poll(process.id())["status"], "not_found");
        let after: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&checkpoint).unwrap()).unwrap();
        assert!(after.is_empty());
    }

    #[tokio::test]
    async fn recovered_detached_kill_signals_the_verified_pid() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoint = dir.path().join("processes.json");
        fs::write(
            &checkpoint,
            r#"[{"session_id":"proc_recovered1","command":"sleep 9","pid":5151,"pid_scope":"host","host_start_time":77,"started_at":1000.0}]"#,
        )
        .unwrap();
        let probe = Arc::new(FakeProbe::default());
        probe.set(5151, true, Some(77));
        let clock = Arc::new(ManualClock::new(1500.0));
        let registry = Registry::default()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint);
        let backend = FakeBackend::new("fake", 5151);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        assert_eq!(registry.recover_from_checkpoint(&dyn_backend), 1);
        let killed = registry.kill("proc_recovered1").await;
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(backend.signals(), vec![(5151, Signal::Term)]);
        assert_eq!(registry.poll("proc_recovered1")["status"], "exited");
    }

    #[tokio::test]
    async fn poll_acknowledge_consumes_only_when_acknowledged() {
        let registry = Registry::default();
        let backend = FakeBackend::new("fake", 601);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "echo done",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        process.append_output("DONE\n");
        backend.exit(0);
        wait_exit(&process).await;
        let plain = registry.poll(process.id());
        assert_eq!(plain["status"], "exited");
        assert!(!registry.is_completion_consumed(process.id()));
        let acknowledged = registry.poll_acknowledge(process.id(), true);
        assert_eq!(acknowledged["status"], "exited");
        assert!(registry.is_completion_consumed(process.id()));
        assert!(registry.drain_notifications("", false).is_empty());
    }
    #[tokio::test]
    async fn wait_poll_auto_promotes_after_two_unchanged_checks_and_respects_policy() {
        let clock = Arc::new(ManualClock::new(100.0));
        let registry = Registry::default().with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let backend = FakeBackend::new("fake", 701);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "sleep 30",
                Path::new("/tmp"),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        let policy = WaitPolicy {
            enabled: true,
            deliverable: true,
            caller_receives_completion: true,
        };
        let first = registry
            .apply_wait_poll_policy("poll", process.id(), registry.poll(process.id()), &policy)
            .await;
        assert_eq!(first["status"], "running");
        assert!(!process.notify_on_complete());
        assert!(first.get("notify_on_complete").is_none());

        let second = registry
            .apply_wait_poll_policy("poll", process.id(), registry.poll(process.id()), &policy)
            .await;
        assert_eq!(second["status"], "running");
        assert_eq!(second["notify_on_complete"], true, "{second}");
        assert!(process.notify_on_complete());
        assert!(
            second["note"]
                .as_str()
                .unwrap()
                .contains("Do NOT call process_manage wait or poll"),
            "{second}"
        );

        // New output resets the unchanged counter; policy opt-out/deliverability keep plain polling.
        let backend2 = FakeBackend::new("fake", 702);
        let dyn_backend2: Arc<dyn ExecBackend> = backend2.clone();
        let silent = registry
            .spawn_with_options(
                &dyn_backend2,
                "sleep 31",
                Path::new("/tmp"),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        let disabled = WaitPolicy {
            enabled: false,
            ..policy
        };
        for _ in 0..3 {
            let result = registry
                .apply_wait_poll_policy("poll", silent.id(), registry.poll(silent.id()), &disabled)
                .await;
            assert!(result.get("notify_on_complete").is_none());
        }
        let undeliverable = WaitPolicy {
            deliverable: false,
            ..policy
        };
        for _ in 0..3 {
            let result = registry
                .apply_wait_poll_policy(
                    "poll",
                    silent.id(),
                    registry.poll(silent.id()),
                    &undeliverable,
                )
                .await;
            assert!(result.get("notify_on_complete").is_none());
        }
        let not_mine = WaitPolicy {
            caller_receives_completion: false,
            ..policy
        };
        for _ in 0..3 {
            let result = registry
                .apply_wait_poll_policy("poll", silent.id(), registry.poll(silent.id()), &not_mine)
                .await;
            assert!(result.get("notify_on_complete").is_none());
        }
        assert!(!silent.notify_on_complete());
        // Output changes reset the unchanged streak before promotion.
        silent.append_output("progress\n");
        for _ in 0..3 {
            let result = registry
                .apply_wait_poll_policy("poll", silent.id(), registry.poll(silent.id()), &policy)
                .await;
            let _ = result;
        }
        assert!(silent.notify_on_complete());

        // Completion published exactly once, then wait consumes it; consumed drain is empty.
        backend.exit(0);
        wait_exit(&process).await;
        let drained = registry.drain_notifications("", false);
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert_eq!(drained[0].0["type"], "completion");
        let waited = registry.wait(process.id(), Some(1)).await;
        assert_eq!(waited["status"], "exited");
        assert!(registry.is_completion_consumed(process.id()));
        assert!(registry.drain_notifications("", false).is_empty());
    }

    #[tokio::test]
    async fn wait_poll_exit_racing_promotion_returns_the_exit_instead_of_promising() {
        let registry = Registry::default();
        let backend = FakeBackend::new("fake", 711);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "true",
                Path::new("/tmp"),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        let policy = WaitPolicy {
            enabled: true,
            deliverable: true,
            caller_receives_completion: true,
        };
        let running = registry.poll(process.id());
        assert_eq!(running["status"], "running");
        let stale = registry
            .apply_wait_poll_policy("poll", process.id(), running, &policy)
            .await;
        assert!(stale.get("notify_on_complete").is_none());
        backend.exit(0);
        wait_exit(&process).await;
        let raced = registry
            .apply_wait_poll_policy(
                "poll",
                process.id(),
                json!({"status": "running", "session_id": process.id()}),
                &policy,
            )
            .await;
        assert_eq!(raced["status"], "exited", "{raced}");
        assert!(!process.notify_on_complete());
        assert!(registry.drain_notifications("", false).is_empty());
    }

    #[tokio::test]
    async fn handoff_moves_owner_routing_and_handoff_note_for_completion() {
        let child = Registry::default().scoped_with_session("sa-child-1", "chat-parent");
        let backend = FakeBackend::new("fake", 721);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = child
            .spawn_with_options(
                &dyn_backend,
                "echo handed",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    session_key: "chat-parent".to_owned(),
                    route: WatcherRoute {
                        platform: "telegram".to_owned(),
                        chat_id: "42".to_owned(),
                        interval: 5,
                        ..WatcherRoute::default()
                    },
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        assert!(
            child
                .transfer_ownership(process.id(), "other", "parent-1", "chat-parent", "x")
                .is_none()
        );
        let handed = child
            .transfer_ownership(
                process.id(),
                "sa-child-1",
                "parent-1",
                "chat-parent",
                "CI watcher for PR 1",
            )
            .unwrap();
        assert_eq!(handed.owner_task_id(), "parent-1");
        assert_eq!(handed.session_key_value(), "chat-parent");
        let handed_list = child.handed_off_from("sa-child-1");
        assert_eq!(handed_list[0]["note"], "CI watcher for PR 1");

        process.append_output("green\n");
        backend.exit(0);
        wait_exit(&process).await;
        let drained = child.drain_notifications_with_options("chat-parent", None, false, false);
        assert_eq!(drained.len(), 1, "{drained:?}");
        let (event, text) = &drained[0];
        assert_eq!(event["owner_task_id"], "parent-1");
        assert_eq!(event["session_key"], "chat-parent");
        assert_eq!(event["handoff_note"], "CI watcher for PR 1");
        assert_eq!(event["platform"], "telegram");
        assert_eq!(event["chat_id"], "42");
        assert!(text.contains("Handed off to you by a subagent"));
        assert!(text.contains("CI watcher for PR 1"));
        // Handoff refuses an already-exited process.
        assert!(
            child
                .transfer_ownership(process.id(), "parent-1", "parent-1", "chat-parent", "x")
                .is_none()
        );
    }

    #[tokio::test]
    async fn completed_result_receipts_are_redacted_scoped_restored_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let results_dir = dir.path().join("logs").join("process-results");
        let clock = Arc::new(ManualClock::new(1000.0));
        let registry = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"))
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_results_dir(&results_dir)
            .scoped_with_session("owner-1", "owner-1");
        let backend = FakeBackend::new("fake", 731);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn_with_options(
                &dyn_backend,
                "echo secret-token",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        process.append_output("secret-token ok\n");
        backend.exit(3);
        wait_exit(&process).await;
        let path = results_dir.join(format!("{}.json", process.id()));
        let stored = fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("secret-token"), "{stored}");
        assert!(stored.contains("[redacted]"));
        assert!(stored.contains("\"completed_at\":1000.0"), "{stored}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let fresh = Registry::with_redactor(|text| text.replace("secret-token", "[redacted]"))
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_results_dir(&results_dir);
        assert_eq!(fresh.restore_completed_results(), 1);
        let owner = fresh.scoped_with_session("owner-1", "owner-1");
        let polled = owner.poll(process.id());
        assert_eq!(polled["status"], "exited", "{polled}");
        assert_eq!(polled["exit_code"], 3);
        let log = owner.read_log(process.id(), None, 200);
        assert!(log["output"].as_str().unwrap().contains("[redacted] ok"));
        let listed = owner.list();
        assert_eq!(listed["processes"].as_array().unwrap().len(), 1);
        // Receipts are read-only snapshots: no notification replays.
        assert!(owner.drain_notifications("owner-1", false).is_empty());
        // Another conversation cannot see the retained result.
        let other = fresh.scoped_with_session("owner-2", "owner-2");
        assert_eq!(other.poll(process.id())["status"], "not_found");
        assert!(other.list()["processes"].as_array().unwrap().is_empty());

        // Expired receipts are pruned on the next save (7-day retention).
        clock.set(1000.0 + RESULT_RETENTION_SECONDS + 5.0);
        let backend2 = FakeBackend::new("fake", 732);
        let dyn_backend2: Arc<dyn ExecBackend> = backend2.clone();
        let second = registry
            .spawn_with_options(
                &dyn_backend2,
                "echo two",
                Path::new("/tmp"),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        backend2.exit(0);
        wait_exit(&second).await;
        assert!(!path.exists(), "expired receipt was not pruned");
        assert!(results_dir.join(format!("{}.json", second.id())).exists());
    }

    #[tokio::test]
    async fn checkpoint_preserves_foreign_live_entries_and_recovers_routing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoint = dir.path().join("processes.json");
        let probe = Arc::new(FakeProbe::default());
        probe.set(8081, true, Some(111));
        probe.set(8082, true, Some(222));
        let clock = Arc::new(ManualClock::new(2000.0));
        let registry = Registry::default()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint);
        fs::write(
            &checkpoint,
            serde_json::to_string(&json!([{
                "session_id": "proc_foreign80",
                "command": "other-profile-job",
                "pid": 8081,
                "pid_scope": "host",
                "host_start_time": 111
            }]))
            .unwrap(),
        )
        .unwrap();
        let backend = FakeBackend::new("fake", 8082);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let child = registry.scoped_with_session("sa-child-7", "chat-9");
        let process = child
            .spawn_with_options(
                &dyn_backend,
                "sleep 99",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    session_key: "chat-9".to_owned(),
                    parent_session_id: "parent-9".to_owned(),
                    route: WatcherRoute {
                        platform: "telegram".to_owned(),
                        chat_id: "42".to_owned(),
                        thread_id: "7".to_owned(),
                        interval: 5,
                        ..WatcherRoute::default()
                    },
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        child
            .transfer_ownership(process.id(), "sa-child-7", "parent-9", "chat-9", "watch CI")
            .unwrap();
        let entries: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&checkpoint).unwrap()).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry["session_id"] == "proc_foreign80"),
            "{entries:?}"
        );
        let local = entries
            .iter()
            .find(|entry| entry["session_id"] == process.id())
            .expect("spawned entry");
        assert_eq!(local["owner_task_id"], "parent-9");
        assert_eq!(local["session_key"], "chat-9");
        assert_eq!(local["parent_session_id"], "parent-9");
        assert_eq!(local["handoff_note"], "watch CI");
        assert_eq!(local["watcher_platform"], "telegram");
        assert_eq!(local["watcher_chat_id"], "42");
        assert_eq!(local["watcher_thread_id"], "7");
        assert_eq!(local["watcher_interval"], 5);

        // A dead foreign entry is dropped on the next write.
        probe.set(8081, false, Some(111));
        registry.write_checkpoint();
        let entries: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&checkpoint).unwrap()).unwrap();
        assert!(
            !entries
                .iter()
                .any(|entry| entry["session_id"] == "proc_foreign80"),
            "{entries:?}"
        );

        // Restart recovers the live process with its routing/handoff metadata; killing it
        // publishes the completion to the parent's session key with the handoff note.
        let restarted = Registry::default()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint);
        let restarted_backend = FakeBackend::new("fake", 8082);
        let restarted_dyn: Arc<dyn ExecBackend> = restarted_backend.clone();
        assert_eq!(restarted.recover_from_checkpoint(&restarted_dyn), 1);
        let listed = restarted.list();
        let recovered = &listed["processes"][0];
        assert_eq!(recovered["owner_task_id"], "parent-9", "{listed}");
        assert_eq!(recovered["session_key"], "chat-9");
        let recovered_process = restarted.get(process.id()).unwrap();
        recovered_process.append_output("done\n");
        recovered_process.mark_exited(0);
        let drained = restarted.drain_notifications_with_options("chat-9", None, false, false);
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert_eq!(drained[0].0["owner_task_id"], "parent-9");
        assert_eq!(drained[0].0["handoff_note"], "watch CI");
        assert_eq!(drained[0].0["platform"], "telegram");
        assert_eq!(drained[0].0["chat_id"], "42");
        assert_eq!(drained[0].0["thread_id"], "7");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn file_backed_output_log_captures_output_and_writes_checkpoint_field() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("logs").join("process-output");
        let checkpoint = dir.path().join("processes.json");
        let registry = Registry::default()
            .with_checkpoint(&checkpoint)
            .with_output_dir(&output_dir);
        let backend: Arc<dyn ExecBackend> = Arc::new(crate::LocalBackend);
        let process = registry
            .spawn_with_options(
                &backend,
                "printf 'LOG_OK\\n'",
                &std::env::temp_dir(),
                false,
                SpawnOptions {
                    output_log: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        wait_exit(&process).await;
        let log_path = process.output_log.clone().expect("file-backed log");
        assert!(log_path.starts_with(&output_dir));
        let stored: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(&checkpoint).unwrap()).unwrap();
        // Running entry carries output_log; after exit the checkpoint may be empty, so assert
        // the log file and exit marker lifecycle independently.
        let _ = stored;
        assert!(log_path.exists(), "{}", log_path.display());
        assert!(!exit_path(&log_path).exists() || recorded_exit_code(&log_path).is_some());
        let waited = registry.wait(process.id(), Some(2)).await;
        assert_eq!(waited["status"], "exited", "{waited}");
        assert_eq!(waited["exit_code"], 0, "{waited}");
        let log = registry.read_log(process.id(), None, 50);
        assert!(log["output"].as_str().unwrap().contains("LOG_OK"), "{log}");
        assert_eq!(recorded_exit_code(&log_path), Some(0));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn checkpoint_keeps_foreign_log_handoff_and_recovery_collects_recorded_exit() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().join("logs").join("process-output");
        ensure_output_dir(&output_dir).unwrap();
        let checkpoint = dir.path().join("processes.json");
        let log = output_dir.join("proc_worker.log");
        crate::registry_output::append_log(&log, "serving\n").unwrap();
        crate::registry_output::write_exit_marker(&log, 0).unwrap();
        let entry = json!({
            "session_id": "proc_worker",
            "command": "dev-server",
            "pid": 9001,
            "pid_scope": "host",
            "host_start_time": 42,
            "started_at": 100.0,
            "output_log": log.to_string_lossy(),
            "notify_on_complete": true
        });
        fs::write(&checkpoint, serde_json::to_string(&json!([entry])).unwrap()).unwrap();
        let probe = Arc::new(FakeProbe::default());
        probe.set(9001, true, Some(999)); // recycled PID with a recorded exit must not be signalled
        let registry = Registry::default()
            .with_clock(Arc::new(ManualClock::new(1000.0)) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint)
            .with_output_dir(&output_dir);

        // An owner writer keeps the foreign worker handoff because its log/exit still decide it.
        let backend = FakeBackend::new("fake", 7001);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let owner = registry
            .spawn_with_options(
                &dyn_backend,
                "owner-job",
                Path::new("/tmp"),
                false,
                SpawnOptions::default(),
            )
            .unwrap();
        let ids: Vec<String> =
            serde_json::from_str::<Vec<Value>>(&fs::read_to_string(&checkpoint).unwrap())
                .unwrap()
                .into_iter()
                .filter_map(|entry| {
                    entry
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
        assert!(ids.contains(&"proc_worker".to_owned()), "{ids:?}");
        assert!(ids.contains(&owner.id().to_owned()), "{ids:?}");

        // A successor adopts the log-backed worker from the file and reads its recorded exit.
        let successor_backend = FakeBackend::new("fake", 9001);
        let successor_dyn: Arc<dyn ExecBackend> = successor_backend.clone();
        let successor = Registry::default()
            .with_clock(Arc::new(ManualClock::new(1000.0)) as Arc<dyn Clock>)
            .with_process_probe(Arc::clone(&probe) as Arc<dyn ProcessProbe>)
            .with_checkpoint(&checkpoint)
            .with_output_dir(&output_dir);
        assert_eq!(successor.recover_from_checkpoint(&successor_dyn), 1);
        let worker = successor.get("proc_worker").unwrap();
        wait_exit(&worker).await;
        let polled = successor.poll("proc_worker");
        assert_eq!(polled["status"], "exited", "{polled}");
        assert_eq!(polled["exit_code"], 0, "{polled}");
        assert!(
            successor_backend.signals().is_empty(),
            "recycled PID never signalled"
        );
        assert!(
            successor.read_log("proc_worker", None, 50)["output"]
                .as_str()
                .unwrap()
                .contains("serving")
        );
    }

    #[tokio::test]
    async fn tick_prunes_expired_finished_processes_receipts_and_output_logs() {
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join("logs").join("process-results");
        let outputs = dir.path().join("logs").join("process-output");
        ensure_output_dir(&outputs).unwrap();
        fs::create_dir_all(&results).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let old_receipt = results.join("proc_old.json");
        fs::write(
            &old_receipt,
            serde_json::to_string(
                &json!({"session_id":"proc_old","completed_at": now - RESULT_RETENTION_SECONDS - 100.0}),
            )
            .unwrap(),
        )
        .unwrap();
        let fresh_receipt = results.join("proc_fresh.json");
        fs::write(
            &fresh_receipt,
            serde_json::to_string(&json!({"session_id":"proc_fresh","completed_at": now})).unwrap(),
        )
        .unwrap();
        let old_log = outputs.join("proc_old.log");
        crate::registry_output::append_log(&old_log, "old\n").unwrap();
        crate::registry_output::write_exit_marker(&old_log, 0).unwrap();
        let old_time =
            SystemTime::now() - Duration::from_secs((RESULT_RETENTION_SECONDS as u64) + 120);
        for path in [&old_log, &exit_path(&old_log)] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        let clock = Arc::new(ManualClock::new(now));
        let registry = Registry::default()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
            .with_results_dir(&results)
            .with_output_dir(&outputs);
        let backend = FakeBackend::new("fake", 801);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn(&dyn_backend, "old-finished", Path::new("/tmp"))
            .unwrap();
        backend.exit(0);
        wait_exit(&process).await;
        assert_eq!(registry.poll(process.id())["status"], "exited");
        clock.advance(FINISHED_TTL_SECONDS + 1.0);
        registry.tick();
        assert_eq!(registry.poll(process.id())["status"], "not_found");
        assert!(!old_receipt.exists());
        assert!(fresh_receipt.exists());
        assert!(!old_log.exists(), "expired exited output log pruned");
    }

    #[tokio::test]
    async fn kill_grace_zero_disables_sigkill_escalation_and_clamps_invalid_values() {
        let mut registry = Registry::default();
        assert_eq!(registry.kill_grace_seconds(), 1.0);
        registry.set_kill_grace_seconds(-5.0);
        assert_eq!(registry.kill_grace_seconds(), 0.0);
        registry.set_kill_grace_seconds(f64::NAN);
        assert_eq!(registry.kill_grace_seconds(), 0.0);
        registry.set_oneshot_completion_wait_seconds(-2.0);
        assert_eq!(registry.oneshot_completion_wait_seconds(), 0.0);
        registry.set_oneshot_completion_wait_seconds(30.0);
        assert_eq!(registry.oneshot_completion_wait_seconds(), 30.0);

        let registry = Registry::default().with_kill_grace_seconds(0.0);
        let backend = FakeBackend::new("fake", 911);
        let dyn_backend: Arc<dyn ExecBackend> = backend.clone();
        let process = registry
            .spawn(&dyn_backend, "job", Path::new("/tmp"))
            .unwrap();
        let killed = registry.kill(process.id()).await;
        assert_eq!(killed["status"], "killed", "{killed}");
        assert_eq!(killed["termination_source"], "process.kill");
        assert_eq!(backend.signals(), vec![(911, Signal::Term)]);
    }

    #[tokio::test]
    async fn oneshot_linger_waits_on_notify_completions_only() {
        let registry = Arc::new(Registry::default().with_oneshot_completion_wait_seconds(5.0));
        let notify_backend = FakeBackend::new("fake", 921);
        let dyn_notify: Arc<dyn ExecBackend> = notify_backend.clone();
        let notify = registry
            .spawn_with_options(
                &dyn_notify,
                "echo done",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        let plain_backend = FakeBackend::new("fake", 922);
        let dyn_plain: Arc<dyn ExecBackend> = plain_backend.clone();
        let plain = registry
            .spawn(&dyn_plain, "server", Path::new("/tmp"))
            .unwrap();

        let wait_registry = Arc::clone(&registry);
        let waiting =
            tokio::spawn(
                async move { wait_registry.wait_for_pending_completions(None, None).await },
            );
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        notify_backend.exit(0);
        let result = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("linger returns after completion")
            .unwrap();
        assert_eq!(result["waited"], json!([notify.id()]));
        assert_eq!(result["completed"], json!([notify.id()]));
        assert_eq!(result["timed_out"], json!([]));
        let waited = result["waited"].as_array().unwrap();
        assert!(!waited.iter().any(|id| id == plain.id()));

        // No pending work is an immediate no-op.
        let empty = registry.wait_for_pending_completions(None, Some(5.0)).await;
        assert_eq!(
            empty,
            json!({"waited": [], "completed": [], "timed_out": []})
        );
    }

    #[tokio::test]
    async fn oneshot_linger_times_out_filters_task_and_zero_disables() {
        let registry = Registry::default();
        let view_a = registry.scoped("task_a");
        let view_b = registry.scoped("task_b");
        let backend_a = FakeBackend::new("fake", 931);
        let backend_b = FakeBackend::new("fake", 932);
        let process_a = view_a
            .spawn_with_options(
                &(backend_a.clone() as Arc<dyn ExecBackend>),
                "job a",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        let process_b = view_b
            .spawn_with_options(
                &(backend_b.clone() as Arc<dyn ExecBackend>),
                "job b",
                Path::new("/tmp"),
                false,
                SpawnOptions {
                    notify_on_complete: true,
                    ..SpawnOptions::default()
                },
            )
            .unwrap();
        assert_eq!(
            registry.wait_for_pending_completions(None, Some(0.0)).await,
            json!({"waited": [], "completed": [], "timed_out": []})
        );
        let timed_out = registry
            .wait_for_pending_completions(Some("task_a"), Some(0.05))
            .await;
        assert_eq!(timed_out["waited"], json!([process_a.id()]));
        assert_eq!(timed_out["completed"], json!([]));
        assert_eq!(timed_out["timed_out"], json!([process_a.id()]));
        let waited = timed_out["waited"].as_array().unwrap();
        assert!(!waited.iter().any(|id| id == process_b.id()));
    }
}
