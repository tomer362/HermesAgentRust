//! Deterministic bounds for external memory-provider calls.
//!
//! Ports the admission/timeout/drain machinery from upstream `agent/memory_manager.py`:
//! the daemon single-worker background executor (serialized sync/prefetch, bounded shutdown
//! drain with an explicit abandoned-work report), the bounded external prefetch runner, and
//! the process-wide stuck-call admission gate keyed by `(profile home, provider)`. Every
//! time-dependent decision reads an injectable [`MemoryClock`], and both the executor and
//! prefetch runner are traits so tests can drive them without sleeping.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// `shutdown_all()` drain bound (upstream `_SYNC_DRAIN_TIMEOUT_S`).
pub const SYNC_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Soft release flushes pending writes before teardown (`release_soft` timeout=10).
pub const RELEASE_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded external prefetch timeout (upstream `_EXTERNAL_PREFETCH_TIMEOUT_S`).
pub const EXTERNAL_PREFETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// A background provider call running longer than this counts as stuck.
pub const BACKGROUND_CALL_STALL_SECONDS: f64 = 30.0;
/// Gate closes once this many post-last-success calls are past their deadline.
pub const MAX_STUCK_CALLS: usize = 4;
/// While closed, one half-open probe is admitted per interval.
pub const PROBE_INTERVAL_SECONDS: f64 = 60.0;
/// Hard cap on calls in flight per `(home, provider)`, orphans included.
pub const MAX_INFLIGHT_CALLS: usize = 16;

/// Monotonic clock used by the stuck-call gate. Tests inject a [`ManualClock`].
pub trait MemoryClock: Send + Sync {
    fn now_seconds(&self) -> f64;
}

impl<F> MemoryClock for F
where
    F: Fn() -> f64 + Send + Sync,
{
    fn now_seconds(&self) -> f64 {
        self()
    }
}

/// Production monotonic clock.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl MemoryClock for SystemClock {
    fn now_seconds(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }
}

/// Deterministic test clock.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: Mutex<f64>,
}

impl ManualClock {
    pub fn new(seconds: f64) -> Self {
        Self {
            now: Mutex::new(seconds),
        }
    }

    pub fn set(&self, seconds: f64) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = seconds;
    }

    pub fn advance(&self, delta: f64) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *now += delta;
    }

    pub fn now(&self) -> f64 {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MemoryClock for ManualClock {
    fn now_seconds(&self) -> f64 {
        self.now()
    }
}

/// Process registry key: `(profile home key, provider name)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GateKey {
    pub home: String,
    pub provider: String,
}

impl GateKey {
    pub fn new(home: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            provider: provider.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GateLimits {
    pub max_stuck_calls: usize,
    pub probe_interval_seconds: f64,
    pub max_inflight_calls: usize,
}

impl Default for GateLimits {
    fn default() -> Self {
        Self {
            max_stuck_calls: MAX_STUCK_CALLS,
            probe_interval_seconds: PROBE_INTERVAL_SECONDS,
            max_inflight_calls: MAX_INFLIGHT_CALLS,
        }
    }
}

/// Why an admitted call was skipped and the skip count for the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateSkip {
    pub stuck: usize,
    pub in_flight: usize,
    pub skips: usize,
}

#[derive(Clone, Copy, Debug)]
struct CallEntry {
    start: f64,
    deadline: f64,
}

#[derive(Default)]
struct GateState {
    calls: HashMap<GateKey, HashMap<u64, CallEntry>>,
    last_ok: HashMap<GateKey, f64>,
    probe_at: HashMap<GateKey, f64>,
    skips: HashMap<GateKey, usize>,
}

/// Process-wide admission for one kind of external provider call.
///
/// A new `MemoryManager` is built per agent, so the gate is shared by default: it closes once
/// `max_stuck_calls` calls started after the key's last successful return are past their
/// deadline, admits one half-open probe per interval while closed, caps calls in flight, and
/// each call removes only its own entry.
pub struct StuckCallGate {
    clock: Arc<dyn MemoryClock>,
    limits: GateLimits,
    state: Mutex<GateState>,
}

impl Default for StuckCallGate {
    fn default() -> Self {
        Self::new()
    }
}

impl StuckCallGate {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock::default()))
    }

    pub fn with_clock(clock: Arc<dyn MemoryClock>) -> Self {
        Self::with_limits(clock, GateLimits::default())
    }

    pub fn with_limits(clock: Arc<dyn MemoryClock>, limits: GateLimits) -> Self {
        Self {
            clock,
            limits,
            state: Mutex::new(GateState::default()),
        }
    }

    pub fn limits(&self) -> GateLimits {
        self.limits
    }

    /// Register `token` and return `None` when admitted, or the skip details when refused.
    pub fn enter(&self, key: &GateKey, token: u64, timeout_seconds: f64) -> Option<GateSkip> {
        let now = self.clock.now_seconds();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let GateState {
            calls,
            last_ok,
            probe_at,
            skips,
        } = &mut *state;
        let entries = calls.entry(key.clone()).or_default();
        let last_success = last_ok.get(key).copied().unwrap_or(f64::NEG_INFINITY);
        let stuck = entries
            .values()
            .filter(|entry| entry.start > last_success && now > entry.deadline)
            .count();
        let in_flight = entries.len();
        let admit = if in_flight >= self.limits.max_inflight_calls {
            false
        } else if stuck < self.limits.max_stuck_calls {
            probe_at.remove(key);
            skips.remove(key);
            true
        } else {
            let probe_start = *probe_at.entry(key.clone()).or_insert(now);
            let admitted = now - probe_start >= self.limits.probe_interval_seconds;
            if admitted {
                probe_at.insert(key.clone(), now);
            }
            admitted
        };
        if !admit {
            let skip_count = {
                let count = skips.entry(key.clone()).or_insert(0);
                *count += 1;
                *count
            };
            return Some(GateSkip {
                stuck,
                in_flight,
                skips: skip_count,
            });
        }
        entries.insert(
            token,
            CallEntry {
                start: now,
                deadline: now + timeout_seconds,
            },
        );
        None
    }

    /// Remove `token`; a successful return refreshes the key's last-success watermark.
    pub fn leave(&self, key: &GateKey, token: u64, ok: bool) {
        let now = self.clock.now_seconds();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (removed, empty) = match state.calls.get_mut(key) {
            Some(calls) => (calls.remove(&token).is_some(), calls.is_empty()),
            None => (false, false),
        };
        if !removed {
            return;
        }
        if empty {
            state.calls.remove(key);
            state.last_ok.remove(key);
            state.probe_at.remove(key);
            state.skips.remove(key);
        } else if ok {
            state.last_ok.insert(key.clone(), now);
        }
    }

    pub fn in_flight(&self, key: &GateKey) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .get(key)
            .map_or(0, HashMap::len)
    }

    pub fn skips(&self, key: &GateKey) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .skips
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    pub fn active_keys(&self) -> Vec<GateKey> {
        let mut keys: Vec<GateKey> = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// Clear all state (tests and host teardown).
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.calls.clear();
        state.last_ok.clear();
        state.probe_at.clear();
        state.skips.clear();
    }
}

static PREFETCH_GATE: OnceLock<Arc<StuckCallGate>> = OnceLock::new();
static BACKGROUND_GATE: OnceLock<Arc<StuckCallGate>> = OnceLock::new();

/// Process-wide prefetch gate shared by managers built in this process.
pub fn shared_prefetch_gate() -> Arc<StuckCallGate> {
    Arc::clone(
        PREFETCH_GATE
            .get_or_init(|| Arc::new(StuckCallGate::with_clock(Arc::new(SystemClock::default())))),
    )
}

/// Process-wide background sync/queue-prefetch gate shared by managers in this process.
pub fn shared_background_gate() -> Arc<StuckCallGate> {
    Arc::clone(
        BACKGROUND_GATE
            .get_or_init(|| Arc::new(StuckCallGate::with_clock(Arc::new(SystemClock::default())))),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainStatus {
    NotStarted,
    Draining,
    Drained,
    TimedOut,
}

impl DrainStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Draining => "draining",
            Self::Drained => "drained",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Snapshot of the most recent bounded shutdown drain outcome (upstream `shutdown_drain_state`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShutdownDrainState {
    pub status: DrainStatus,
    pub abandoned_writes: usize,
    pub abandoned_prefetches: usize,
    pub active_tasks: usize,
}

impl Default for ShutdownDrainState {
    fn default() -> Self {
        Self {
            status: DrainStatus::NotStarted,
            abandoned_writes: 0,
            abandoned_prefetches: 0,
            active_tasks: 0,
        }
    }
}

impl ShutdownDrainState {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status.as_str(),
            "abandoned_writes": self.abandoned_writes,
            "abandoned_prefetches": self.abandoned_prefetches,
            "active_tasks": self.active_tasks,
        })
    }
}

/// Outcome of one bounded background drain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainReport {
    pub status: DrainStatus,
    pub abandoned_writes: usize,
    pub abandoned_prefetches: usize,
    pub active_tasks: usize,
}

impl DrainReport {
    pub fn into_state(self) -> ShutdownDrainState {
        ShutdownDrainState {
            status: self.status,
            abandoned_writes: self.abandoned_writes,
            abandoned_prefetches: self.abandoned_prefetches,
            active_tasks: self.active_tasks,
        }
    }

    pub fn drained() -> Self {
        Self {
            status: DrainStatus::Drained,
            abandoned_writes: 0,
            abandoned_prefetches: 0,
            active_tasks: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundTaskKind {
    Write,
    Prefetch,
}

/// Injectable serialized background queue for end-of-turn sync/queue-prefetch work.
pub trait BackgroundExecutor: Send + Sync {
    /// Queue `task` FIFO; false when the executor is shutting down and rejected it.
    fn submit(&self, kind: BackgroundTaskKind, task: Box<dyn FnOnce() + Send + 'static>) -> bool;
    /// Wait up to `timeout` for queued/active work without closing submission.
    fn flush(&self, timeout: Duration) -> bool;
    /// Close submission, run queued FIFO work for up to `timeout`, then abandon queued tasks.
    fn drain(&self, timeout: Duration) -> DrainReport;
}

struct TaskEntry {
    kind: BackgroundTaskKind,
    task: Option<Box<dyn FnOnce() + Send + 'static>>,
}

#[derive(Default)]
struct ExecutorState {
    queue: VecDeque<TaskEntry>,
    active: usize,
    shutting_down: bool,
    drained_report: Option<DrainReport>,
}

#[derive(Default)]
struct ThreadedShared {
    state: Mutex<ExecutorState>,
    ready: Condvar,
    done: Condvar,
}

/// Single-worker daemon-style executor: serializes writes, keeps a bounded drain, and
/// abandons queued tasks explicitly when a wedged provider misses the shutdown deadline.
pub struct ThreadedBackgroundExecutor {
    shared: Arc<ThreadedShared>,
}

impl Default for ThreadedBackgroundExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadedBackgroundExecutor {
    pub fn new() -> Self {
        let shared = Arc::new(ThreadedShared::default());
        let worker_shared = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("mem-sync".to_owned())
            .spawn(move || worker_loop(worker_shared));
        Self { shared }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ExecutorState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for ThreadedBackgroundExecutor {
    fn drop(&mut self) {
        let mut state = self.lock();
        state.shutting_down = true;
        drop(state);
        self.shared.ready.notify_all();
    }
}

fn worker_loop(shared: Arc<ThreadedShared>) {
    loop {
        let job = {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(mut entry) = state.queue.pop_front() {
                    state.active += 1;
                    break entry.task.take();
                }
                if state.shutting_down {
                    return;
                }
                state = shared
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        if let Some(task) = job {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
        }
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        drop(state);
        shared.done.notify_all();
    }
}

impl BackgroundExecutor for ThreadedBackgroundExecutor {
    fn submit(&self, kind: BackgroundTaskKind, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        let mut state = self.lock();
        if state.shutting_down {
            return false;
        }
        state.queue.push_back(TaskEntry {
            kind,
            task: Some(task),
        });
        drop(state);
        self.shared.ready.notify_one();
        true
    }

    fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.queue.is_empty() && state.active == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self
                .shared
                .done
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    fn drain(&self, timeout: Duration) -> DrainReport {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        if let Some(report) = &state.drained_report {
            return report.clone();
        }
        state.shutting_down = true;
        drop(state);
        self.shared.ready.notify_all();
        let mut state = self.lock();
        loop {
            if state.queue.is_empty() && state.active == 0 {
                let report = DrainReport::drained();
                state.drained_report = Some(report.clone());
                return report;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self
                .shared
                .done
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
        let abandoned: Vec<TaskEntry> = state.queue.drain(..).collect();
        let abandoned_prefetches = abandoned
            .iter()
            .filter(|entry| entry.kind == BackgroundTaskKind::Prefetch)
            .count();
        let abandoned_writes = abandoned.len() - abandoned_prefetches;
        let active_tasks = state.active;
        let timed_out = abandoned_writes + abandoned_prefetches + active_tasks > 0;
        let report = DrainReport {
            status: if timed_out {
                DrainStatus::TimedOut
            } else {
                DrainStatus::Drained
            },
            abandoned_writes,
            abandoned_prefetches,
            active_tasks,
        };
        state.drained_report = Some(report.clone());
        drop(state);
        drop(abandoned);
        report
    }
}

#[derive(Default)]
struct ManualExecutorState {
    queue: VecDeque<TaskEntry>,
    shutting_down: bool,
    drained_report: Option<DrainReport>,
}

/// Deterministic executor for tests: tasks queue up and run only when asked.
#[derive(Default)]
pub struct ManualBackgroundExecutor {
    state: Mutex<ManualExecutorState>,
}

impl ManualBackgroundExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queue
            .len()
    }

    pub fn pending_kinds(&self) -> Vec<BackgroundTaskKind> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queue
            .iter()
            .map(|entry| entry.kind)
            .collect()
    }

    pub fn run_next(&self) -> Option<BackgroundTaskKind> {
        let popped = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.queue.pop_front()
        };
        let mut entry = popped?;
        if let Some(task) = entry.task.take() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
        }
        Some(entry.kind)
    }

    pub fn run_all(&self) -> usize {
        let mut ran = 0;
        while self.run_next().is_some() {
            ran += 1;
        }
        ran
    }
}

impl BackgroundExecutor for ManualBackgroundExecutor {
    fn submit(&self, kind: BackgroundTaskKind, task: Box<dyn FnOnce() + Send + 'static>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shutting_down {
            return false;
        }
        state.queue.push_back(TaskEntry {
            kind,
            task: Some(task),
        });
        true
    }

    fn flush(&self, _timeout: Duration) -> bool {
        self.pending() == 0
    }

    fn drain(&self, _timeout: Duration) -> DrainReport {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(report) = &state.drained_report {
            return report.clone();
        }
        state.shutting_down = true;
        let abandoned: Vec<TaskEntry> = state.queue.drain(..).collect();
        let abandoned_prefetches = abandoned
            .iter()
            .filter(|entry| entry.kind == BackgroundTaskKind::Prefetch)
            .count();
        let abandoned_writes = abandoned.len() - abandoned_prefetches;
        let report = DrainReport {
            status: if abandoned_writes + abandoned_prefetches > 0 {
                DrainStatus::TimedOut
            } else {
                DrainStatus::Drained
            },
            abandoned_writes,
            abandoned_prefetches,
            active_tasks: 0,
        };
        state.drained_report = Some(report.clone());
        drop(state);
        drop(abandoned);
        report
    }
}

/// Task body for a bounded external prefetch. Returning `Err` keeps provider failures
/// non-fatal; panics are converted by the runner.
pub type PrefetchTask = Box<dyn FnOnce() -> Result<String, String> + Send + 'static>;

/// Result of one bounded prefetch run.
pub enum PrefetchRun {
    Completed(Result<String, String>),
    TimedOut,
}

/// Injectable runner bounding an external provider prefetch by a timeout.
pub trait PrefetchRunner: Send + Sync {
    fn run(&self, provider_name: &str, task: PrefetchTask, timeout: Duration) -> PrefetchRun;
}

/// Production runner: spawns a context-bound daemon-style thread and waits up to `timeout`.
/// On timeout the call keeps running detached (the stuck-call gate decides later admissions).
#[derive(Debug, Default, Clone, Copy)]
pub struct ThreadPrefetchRunner;

impl PrefetchRunner for ThreadPrefetchRunner {
    fn run(&self, provider_name: &str, task: PrefetchTask, timeout: Duration) -> PrefetchRun {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let name = format!("memory-prefetch-{provider_name}");
        let thread_name = provider_name.to_owned();
        let spawn = std::thread::Builder::new().name(name).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task))
                .unwrap_or_else(|_| {
                    Err(format!("Memory provider '{thread_name}' prefetch panicked"))
                });
            let _ = sender.send(result);
        });
        if spawn.is_err() {
            return PrefetchRun::TimedOut;
        }
        match receiver.recv_timeout(timeout) {
            Ok(result) => PrefetchRun::Completed(result),
            Err(_) => PrefetchRun::TimedOut,
        }
    }
}

struct ManualPrefetchJob {
    provider: String,
    timeout: Duration,
    task: Option<PrefetchTask>,
}

#[derive(Default)]
struct ManualPrefetchState {
    jobs: VecDeque<ManualPrefetchJob>,
    complete_inline: bool,
}

/// Deterministic prefetch runner: records timed-out tasks for explicit completion.
#[derive(Default)]
pub struct ManualPrefetchRunner {
    state: Mutex<ManualPrefetchState>,
}

impl ManualPrefetchRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Switch between simulating timeouts (default: store and return `TimedOut`) and
    /// running tasks inline (`Completed`).
    pub fn set_complete_inline(&self, complete: bool) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .complete_inline = complete;
    }

    pub fn pending(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .jobs
            .len()
    }

    /// `(provider, timeout)` for each stored timed-out job, in order.
    pub fn pending_details(&self) -> Vec<(String, Duration)> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .jobs
            .iter()
            .map(|job| (job.provider.clone(), job.timeout))
            .collect()
    }

    /// Run the oldest stored timed-out task, returning its provider result.
    pub fn run_next(&self) -> Option<Result<String, String>> {
        let task = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut job = state.jobs.pop_front()?;
            job.task.take()
        };
        task.map(|task| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(task))
                .unwrap_or_else(|_| Err("memory prefetch task panicked".to_owned()))
        })
    }
}

impl PrefetchRunner for ManualPrefetchRunner {
    fn run(&self, provider_name: &str, task: PrefetchTask, timeout: Duration) -> PrefetchRun {
        let complete = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .complete_inline;
        if complete {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task))
                .unwrap_or_else(|_| {
                    Err(format!(
                        "Memory provider '{provider_name}' prefetch panicked"
                    ))
                });
            PrefetchRun::Completed(result)
        } else {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.jobs.push_back(ManualPrefetchJob {
                provider: provider_name.to_owned(),
                timeout,
                task: Some(task),
            });
            PrefetchRun::TimedOut
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed_gate(limits: GateLimits) -> (Arc<ManualClock>, StuckCallGate) {
        let clock = Arc::new(ManualClock::new(100.0));
        let gate = StuckCallGate::with_limits(Arc::clone(&clock) as Arc<dyn MemoryClock>, limits);
        (clock, gate)
    }

    fn key() -> GateKey {
        GateKey::new("/home/a", "hangs")
    }

    #[test]
    fn gate_closes_after_max_stuck_calls_and_reopens_when_they_return() {
        let (clock, gate) = timed_gate(GateLimits {
            max_stuck_calls: 2,
            probe_interval_seconds: 1e9,
            max_inflight_calls: 16,
        });
        let key = key();
        assert!(gate.enter(&key, 1, 1.0).is_none());
        assert!(gate.enter(&key, 2, 1.0).is_none());
        assert!(gate.enter(&key, 3, 1.0).is_none());
        assert_eq!(gate.in_flight(&key), 3);
        clock.advance(2.0);
        // Call 1 finishes late with failure; calls 2 and 3 remain stuck.
        gate.leave(&key, 1, false);
        assert_eq!(gate.in_flight(&key), 2);
        let skipped = gate.enter(&key, 4, 1.0).expect("gate closed");
        assert_eq!(skipped.stuck, 2);
        assert_eq!(skipped.in_flight, 2);
        assert_eq!(skipped.skips, 1);
        // A success refreshes last_ok, so calls started before it no longer count as stuck.
        gate.leave(&key, 2, true);
        assert_eq!(gate.in_flight(&key), 1);
        assert!(gate.enter(&key, 5, 1.0).is_none());
        gate.leave(&key, 3, true);
        gate.leave(&key, 5, true);
        assert_eq!(gate.in_flight(&key), 0);
        assert!(gate.active_keys().is_empty());
    }

    #[test]
    fn gate_admits_one_half_open_probe_per_interval_and_caps_inflight() {
        let (clock, gate) = timed_gate(GateLimits {
            max_stuck_calls: 1,
            probe_interval_seconds: 10.0,
            max_inflight_calls: 3,
        });
        let key = key();
        assert!(gate.enter(&key, 1, 1.0).is_none());
        clock.advance(2.0);
        // First call beyond the deadline closes the gate and starts the probe timer.
        let closed = gate.enter(&key, 2, 1.0).expect("closed");
        assert_eq!(closed.stuck, 1);
        assert_eq!(closed.skips, 1);
        clock.advance(5.0);
        assert!(gate.enter(&key, 3, 1.0).is_some());
        clock.advance(5.0);
        // Half-open probe admitted after the interval; it wedges too.
        assert!(gate.enter(&key, 4, 1.0).is_none());
        clock.advance(2.0);
        let wedged_probe = gate.enter(&key, 5, 1.0).expect("still closed");
        assert_eq!(wedged_probe.stuck, 2);
        assert_eq!(wedged_probe.skips, 3);
        clock.advance(10.0);
        assert!(gate.enter(&key, 5, 1.0).is_none());
        assert_eq!(gate.in_flight(&key), 3);
        clock.advance(10.0);
        // At the inflight cap probing stops too.
        assert!(gate.enter(&key, 6, 1.0).is_some());
        assert_eq!(gate.in_flight(&key), 3);
        assert_eq!(gate.skips(&key), 4);
    }

    #[test]
    fn gate_ignores_orphans_that_started_before_the_last_success() {
        let (clock, gate) = timed_gate(GateLimits {
            max_stuck_calls: 2,
            probe_interval_seconds: 1e9,
            max_inflight_calls: 16,
        });
        let key = key();
        for token in 1..=2 {
            assert!(gate.enter(&key, token, 1.0).is_none());
        }
        clock.advance(2.0);
        assert!(gate.enter(&key, 3, 1.0).is_some());
        // One orphan returns successfully; the remaining pre-success orphan is ignored.
        gate.leave(&key, 1, true);
        assert!(gate.enter(&key, 4, 1.0).is_none());
        gate.leave(&key, 4, true);
        clock.advance(2.0);
        // The new success (token 4) means the old token 2 no longer counts as stuck.
        assert!(gate.enter(&key, 5, 1.0).is_none());
    }

    #[test]
    fn threaded_executor_drains_fifo_and_abandons_queued_work_on_timeout() {
        let executor = ThreadedBackgroundExecutor::new();
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let order = Arc::new(Mutex::new(Vec::new()));
        let started_task = Arc::clone(&started);
        let release_task = Arc::clone(&release);
        let order_task = Arc::clone(&order);
        assert!(executor.submit(
            BackgroundTaskKind::Write,
            Box::new(move || {
                {
                    let (flag, cond) = &*started_task;
                    *flag.lock().unwrap() = true;
                    cond.notify_all();
                }
                let (flag, cond) = &*release_task;
                let mut released = flag.lock().unwrap();
                while !*released {
                    released = cond.wait(released).unwrap();
                }
                order_task.lock().unwrap().push("active".to_owned());
            })
        ));
        {
            let (flag, cond) = &*started;
            let mut running = flag.lock().unwrap();
            while !*running {
                running = cond.wait(running).unwrap();
            }
        }
        let order_queued = Arc::clone(&order);
        assert!(executor.submit(
            BackgroundTaskKind::Prefetch,
            Box::new(move || order_queued.lock().unwrap().push("queued".to_owned()))
        ));
        let report = executor.drain(Duration::from_millis(20));
        assert_eq!(report.status, DrainStatus::TimedOut);
        assert_eq!(report.abandoned_writes, 0);
        assert_eq!(report.abandoned_prefetches, 1);
        assert_eq!(report.active_tasks, 1);
        {
            let (flag, cond) = &*release;
            *flag.lock().unwrap() = true;
            cond.notify_all();
        }
        // The active task returns; the abandoned queued task never runs.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && order.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        assert_eq!(&*order.lock().unwrap(), &["active".to_owned()]);
    }

    #[test]
    fn threaded_executor_drains_queued_writes_in_fifo_order() {
        let executor = ThreadedBackgroundExecutor::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        for label in ["one", "two", "three"] {
            let order = Arc::clone(&order);
            assert!(executor.submit(
                BackgroundTaskKind::Write,
                Box::new(move || order.lock().unwrap().push(label.to_owned()))
            ));
        }
        assert!(executor.flush(Duration::from_secs(2)));
        assert_eq!(&*order.lock().unwrap(), &["one", "two", "three"]);
        let report = executor.drain(Duration::from_secs(2));
        assert_eq!(report, DrainReport::drained());
    }

    #[test]
    fn manual_executor_and_prefetch_runner_are_deterministic() {
        let executor = ManualBackgroundExecutor::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let ran_task = Arc::clone(&ran);
        assert!(executor.submit(
            BackgroundTaskKind::Write,
            Box::new(move || ran_task.lock().unwrap().push("write".to_owned()))
        ));
        assert_eq!(executor.pending_kinds(), vec![BackgroundTaskKind::Write]);
        assert_eq!(executor.run_next(), Some(BackgroundTaskKind::Write));
        assert_eq!(&*ran.lock().unwrap(), &["write".to_owned()]);
        let queued = Arc::clone(&ran);
        assert!(executor.submit(
            BackgroundTaskKind::Prefetch,
            Box::new(move || queued.lock().unwrap().push("prefetch".to_owned()))
        ));
        let report = executor.drain(Duration::ZERO);
        assert_eq!(report.status, DrainStatus::TimedOut);
        assert_eq!(report.abandoned_prefetches, 1);
        assert_eq!(report.abandoned_writes, 0);
        assert_eq!(report.active_tasks, 0);

        let runner = ManualPrefetchRunner::new();
        let executed = Arc::new(Mutex::new(false));
        let executed_task = Arc::clone(&executed);
        let run = runner.run(
            "slow",
            Box::new(move || {
                *executed_task.lock().unwrap() = true;
                Ok("late recall".to_owned())
            }),
            Duration::from_millis(5),
        );
        assert!(matches!(run, PrefetchRun::TimedOut));
        assert!(!*executed.lock().unwrap());
        assert_eq!(runner.pending(), 1);
        assert_eq!(
            runner.pending_details(),
            vec![("slow".to_owned(), Duration::from_millis(5))]
        );
        assert_eq!(runner.run_next(), Some(Ok("late recall".to_owned())));
        assert!(*executed.lock().unwrap());
        runner.set_complete_inline(true);
        let inline = runner.run("fast", Box::new(|| Ok("now".to_owned())), Duration::ZERO);
        assert!(matches!(inline, PrefetchRun::Completed(Ok(text)) if text == "now"));
    }
}
