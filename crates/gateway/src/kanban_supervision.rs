//! Kanban dispatcher supervision seams: process liveness/fingerprints, max-runtime
//! enforcement, live-worker claim extension and the respawn guard.
//!
//! Upstream reference: `hermes_cli/kanban_db_dispatch.py` (`_worker_alive`, `_pid_recycled`,
//! `enforce_max_runtime`, `_reclaim_dead_workers`, `heartbeat_worker`) and
//! `hermes_cli/kanban_db_respawn_guard.py` (`check_respawn_guard`). Every OS probe is behind
//! [`WorkerProcessProbe`] so tests inject a deterministic fake process table and fake clock.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use hermes_sqlite::{KanbanStore, RunningWorker};
use regex::Regex;
use serde_json::{Value, json};

pub const DEFAULT_CRASH_GRACE_SECONDS: i64 = 60;
pub const DEFAULT_RATE_LIMIT_COOLDOWN_SECONDS: i64 = 300;
pub const RESPAWN_SUCCESS_WINDOW_SECONDS: i64 = 3600;
pub const RESPAWN_PR_WINDOW_SECONDS: i64 = 86400;
pub const KANBAN_RATE_LIMIT_EXIT_CODE: i32 = 75;
pub const KANBAN_TERMINAL_PROVIDER_EXIT_CODE: i32 = 78;
pub const KANBAN_WORKER_EXIT_TRAILER: &str = "[kanban-worker-exit] rc=";
pub const PROTOCOL_VIOLATION_FAILURE_LIMIT: i64 = 3;
pub const PROTOCOL_VIOLATION_ERROR: &str = "worker exited cleanly (rc=0) without kanban_complete, kanban_block or kanban_request_review — protocol violation. If the prior run already did the work, verify it and report it via kanban_complete (or kanban_request_review); a run without a terminal kanban call counts as failed no matter what it did.";
pub const DEFAULT_LOG_ROTATE_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_LOG_BACKUP_COUNT: u32 = 1;
pub const MEMORY_GUARD_MB_PER_WORKER: i64 = 512;
pub const DERIVED_MAX_IN_PROGRESS_FLOOR: usize = 2;
pub const DERIVED_MAX_IN_PROGRESS_CEILING: usize = 8;

static EXIT_TRAILER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[kanban-worker-exit\] rc=(\d+)\s*$").expect("exit trailer regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerExitKind {
    Unknown,
    CleanExit,
    RateLimited,
    TerminalProvider,
    NonzeroExit,
    Signaled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerExitClassification {
    pub kind: WorkerExitKind,
    pub code: Option<i32>,
    pub outcome: &'static str,
    pub event_kind: &'static str,
    pub error: String,
    pub protocol_violation: bool,
    pub rate_limited: bool,
    pub terminal_provider: bool,
}

/// Destructured log trailer exit code (`[kanban-worker-exit] rc=<code>`); last trailer wins
/// because worker logs are append-mode across re-runs.
pub fn parse_worker_log_exit_code(raw: &str) -> Option<i32> {
    EXIT_TRAILER_RE
        .captures_iter(raw)
        .filter_map(|capture| capture.get(1))
        .filter_map(|value| value.as_str().parse::<i32>().ok())
        .last()
}

/// Worker log path for a board/task (`<kanban home>[/boards/<board>]/logs/<task>.log`).
pub fn worker_log_path(db_path: &Path, board: &str, task_id: &str) -> PathBuf {
    let mut logs = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("kanban");
    if board != hermes_sqlite::DEFAULT_BOARD {
        logs = logs.join("boards").join(board);
    }
    logs.join("logs").join(format!("{task_id}.log"))
}

/// Best-effort exit code from the worker's own durable log trailer.
pub fn read_worker_log_exit_code(db_path: &Path, board: &str, task_id: &str) -> Option<i32> {
    let raw = std::fs::read(worker_log_path(db_path, board, task_id)).ok()?;
    let start = raw.len().saturating_sub(4000);
    let tail = String::from_utf8_lossy(&raw[start..]);
    parse_worker_log_exit_code(&tail)
}

/// Map an exit code (or absent trailer) to the reclaim booking upstream assigns.
pub fn classify_worker_exit(
    pid: i64,
    claimer: Option<&str>,
    exit_code: Option<i32>,
) -> WorkerExitClassification {
    let claimer_text = claimer.unwrap_or_default();
    match exit_code {
        None => WorkerExitClassification {
            kind: WorkerExitKind::Unknown,
            code: None,
            outcome: "crashed",
            event_kind: "crashed",
            error: format!(
                "worker pid {pid} exited without completing the task (no completion handoff)"
            ),
            protocol_violation: false,
            rate_limited: false,
            terminal_provider: false,
        },
        Some(0) => WorkerExitClassification {
            kind: WorkerExitKind::CleanExit,
            code: Some(0),
            outcome: "crashed",
            event_kind: "protocol_violation",
            error: PROTOCOL_VIOLATION_ERROR.to_owned(),
            protocol_violation: true,
            rate_limited: false,
            terminal_provider: false,
        },
        Some(code) if code == KANBAN_RATE_LIMIT_EXIT_CODE => WorkerExitClassification {
            kind: WorkerExitKind::RateLimited,
            code: Some(code),
            outcome: "rate_limited",
            event_kind: "rate_limited",
            error: format!(
                "pid {pid} exited rate-limited (quota wall) — requeued without counting a failure (claimer: {claimer_text})"
            ),
            protocol_violation: false,
            rate_limited: true,
            terminal_provider: false,
        },
        Some(code) if code == KANBAN_TERMINAL_PROVIDER_EXIT_CODE => WorkerExitClassification {
            kind: WorkerExitKind::TerminalProvider,
            code: Some(code),
            outcome: "crashed",
            event_kind: "crashed",
            error: format!(
                "pid {pid} exited on a terminal provider error (exit {code}): the provider rejected this profile's credential or model — fix the configuration, then unblock."
            ),
            protocol_violation: false,
            rate_limited: false,
            terminal_provider: true,
        },
        Some(code) => WorkerExitClassification {
            kind: WorkerExitKind::NonzeroExit,
            code: Some(code),
            outcome: "crashed",
            event_kind: "crashed",
            error: format!("worker pid {pid} exited with code {code}"),
            protocol_violation: false,
            rate_limited: false,
            terminal_provider: false,
        },
    }
}

/// Rotate a worker log when it exceeds `max_bytes`: `<log>` -> `<log>.1`, older
/// generations shift up to `backup_count`; `backup_count == 0` deletes instead.
/// Best-effort, mirroring upstream `kanban_worker_log.rotate_worker_log`.
pub fn rotate_worker_log(
    log_path: &Path,
    max_bytes: u64,
    backup_count: u32,
) -> std::io::Result<()> {
    let Ok(meta) = std::fs::metadata(log_path) else {
        return Ok(());
    };
    if meta.len() <= max_bytes {
        return Ok(());
    }
    if backup_count == 0 {
        let _ = std::fs::remove_file(log_path);
        return Ok(());
    }
    let rotated = |generation: u32| {
        let mut name = log_path.as_os_str().to_os_string();
        name.push(format!(".{generation}"));
        PathBuf::from(name)
    };
    let oldest = rotated(backup_count);
    if oldest.exists() {
        let _ = std::fs::remove_file(&oldest);
    }
    for generation in (1..backup_count).rev() {
        let source = rotated(generation);
        if source.exists() {
            let _ = std::fs::rename(&source, rotated(generation + 1));
        }
    }
    std::fs::rename(log_path, rotated(1))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(rotated(1)) {
            let mode = meta.permissions().mode() & 0o7770;
            let _ = std::fs::set_permissions(rotated(1), std::fs::Permissions::from_mode(mode));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemorySample {
    pub mem_total_kib: Option<i64>,
    pub mem_available_kib: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressure {
    Unknown,
    Ok,
    Elevated,
    Critical,
}

impl MemoryPressure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Elevated => "elevated",
            Self::Critical => "critical",
        }
    }
}

/// Memory-derived default for `kanban.max_in_progress` when unset:
/// `clamp(MemTotal / 512MiB, 2, 8)`; `None` when total memory is unknown.
pub fn derive_default_max_in_progress(sample: &MemorySample) -> Option<usize> {
    let total = sample.mem_total_kib?;
    if total <= 0 {
        return None;
    }
    let workers = ((total / 1024) / MEMORY_GUARD_MB_PER_WORKER).max(0) as usize;
    Some(workers.clamp(
        DERIVED_MAX_IN_PROGRESS_FLOOR,
        DERIVED_MAX_IN_PROGRESS_CEILING,
    ))
}

/// Explicit configuration wins, otherwise the memory-derived default.
pub fn resolve_max_in_progress(configured: Option<usize>, sample: &MemorySample) -> Option<usize> {
    match configured {
        Some(value) => Some(value),
        None => derive_default_max_in_progress(sample),
    }
}

/// Classify memory pressure from MemAvailable/MemTotal: critical below 64 MiB or 5%,
/// elevated below 128 MiB or 15%, unknown when the sample is missing/malformed.
pub fn classify_memory_pressure(sample: &MemorySample) -> MemoryPressure {
    let Some(available) = sample.mem_available_kib.filter(|value| *value >= 0) else {
        return MemoryPressure::Unknown;
    };
    let total = sample.mem_total_kib.filter(|value| *value > 0);
    let fraction = total.map(|total| available as f64 / total as f64);
    if available < 64 * 1024 || fraction.is_some_and(|value| value < 0.05) {
        return MemoryPressure::Critical;
    }
    if available < 128 * 1024 || fraction.is_some_and(|value| value < 0.15) {
        return MemoryPressure::Elevated;
    }
    MemoryPressure::Ok
}

/// Production best-effort memory snapshot (Linux `/proc/meminfo`); unknown elsewhere.
pub fn sample_system_memory() -> MemorySample {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::fs::read_to_string("/proc/meminfo") {
            let read = |key: &str| {
                raw.lines().find_map(|line| {
                    let rest = line.strip_prefix(key)?;
                    rest.split_whitespace().next()?.parse::<i64>().ok()
                })
            };
            return MemorySample {
                mem_total_kib: read("MemTotal:"),
                mem_available_kib: read("MemAvailable:"),
            };
        }
    }
    MemorySample::default()
}

static RESPAWN_BLOCKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(quota|rate[\s_\-]?limit|429|403|auth|authenticat(?:e|es|ed|ing|ion)|authoriz(?:e|es|ed|ing|ation)|authoris(?:e|es|ed|ing|ation)|authz|unauthorized|forbidden|billing|subscription|access[\s_]denied|permission[\s_]denied|invalid[\s_]api[\s_]key)\b",
    )
    .expect("respawn blocker regex")
});
static PR_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)https?://github\.com/[^/\s]+/[^/\s]+/pull/\d+").expect("pr url regex")
});

/// Result of attempting to terminate a worker PID.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminationOutcome {
    pub attempted: bool,
    pub killed: bool,
    pub still_alive: bool,
}

/// Injectable process table/liveness seam. The default production implementation shells out
/// to `kill -0`/`kill` (Unix) or `tasklist`/`taskkill` (Windows) and captures a Linux
/// `/proc/<pid>/stat` start-time fingerprint when available.
pub trait WorkerProcessProbe: Send + Sync {
    fn is_alive(&self, pid: i64, fingerprint: Option<i64>) -> bool;

    fn fingerprint(&self, _pid: i64) -> Option<i64> {
        None
    }

    fn terminate(&self, _pid: i64, _fingerprint: Option<i64>) -> TerminationOutcome {
        TerminationOutcome {
            attempted: false,
            killed: false,
            still_alive: false,
        }
    }
}

/// Probe used by the legacy `dispatch_tick` entry point when no supervision is configured:
/// every PID is treated as alive so no live worker is ever released beside a duplicate.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableProcessProbe;

impl WorkerProcessProbe for UnavailableProcessProbe {
    fn is_alive(&self, _pid: i64, _fingerprint: Option<i64>) -> bool {
        true
    }
}

/// Production probe over the host process table (no unsafe; best-effort external commands).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessProbe;

pub(crate) fn pid_exists(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // Prefer /proc on Linux (offline, no subprocess); fall back to `kill -0` elsewhere.
        #[cfg(target_os = "linux")]
        if std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        match std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) => status.success(),
            Err(_) => true,
        }
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output();
        match output {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                text.contains(&format!("\"{pid}\""))
            }
            Err(_) => true,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(target_os = "linux")]
fn linux_start_time(pid: i64) -> Option<i64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let fields: Vec<&str> = raw[close + 2..].split_whitespace().collect();
    // Field 22 overall = starttime; after comm (field 2) the slice starts at field 3.
    fields.get(19).and_then(|value| value.parse::<i64>().ok())
}

impl WorkerProcessProbe for SystemProcessProbe {
    fn is_alive(&self, pid: i64, fingerprint: Option<i64>) -> bool {
        if !pid_exists(pid) {
            return false;
        }
        if let Some(expected) = fingerprint
            && let Some(actual) = self.fingerprint(pid)
            && actual != expected
        {
            // PID was recycled into a stranger: not our worker.
            return false;
        }
        true
    }

    fn fingerprint(&self, pid: i64) -> Option<i64> {
        #[cfg(target_os = "linux")]
        {
            linux_start_time(pid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }

    fn terminate(&self, pid: i64, fingerprint: Option<i64>) -> TerminationOutcome {
        if !pid_exists(pid) {
            return TerminationOutcome::default();
        }
        if let (Some(expected), Some(actual)) = (fingerprint, self.fingerprint(pid))
            && actual != expected
        {
            return TerminationOutcome {
                attempted: false,
                killed: false,
                still_alive: false,
            };
        }
        let signal = |flag: &str| {
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .arg(flag)
                    .arg(pid.to_string())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            #[cfg(windows)]
            {
                let _ = flag;
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = flag;
            }
        };
        signal("-TERM");
        let alive = pid_exists(pid);
        let killed = if alive {
            signal("-KILL");
            !pid_exists(pid)
        } else {
            true
        };
        TerminationOutcome {
            attempted: true,
            killed,
            still_alive: pid_exists(pid),
        }
    }
}

/// Why a ready/review card must not be spawned on this tick (upstream
/// `check_respawn_guard`), evaluated at the supplied fake clock.
pub fn respawn_guard_reason(
    store: &KanbanStore,
    board: &str,
    task_id: &str,
    lane: &str,
    now: i64,
    rate_limit_cooldown_seconds: i64,
) -> Option<String> {
    let task = store.task_for_dispatch(board, task_id).ok()?;
    let runs = store.list_runs(board, task_id).unwrap_or_default();
    let comments = store.list_comments(board, task_id).unwrap_or_default();
    let events = store.list_events(board, task_id).unwrap_or_default();
    let latest_run = runs
        .iter()
        .filter(|run| run.ended_at.is_some())
        .max_by_key(|run| (run.ended_at.unwrap_or(0), run.id));
    if let Some(latest) = latest_run
        && latest.outcome.as_deref() == Some("rate_limited")
    {
        if rate_limit_cooldown_seconds <= 0 {
            return None;
        }
        if let Some(ended) = latest.ended_at
            && now.saturating_sub(ended) < rate_limit_cooldown_seconds
        {
            return Some("rate_limit_cooldown".to_owned());
        }
        return None;
    }
    if let Some(stamp) = task.last_failure_error.as_deref()
        && !stamp.trim().is_empty()
    {
        let evidence = latest_run
            .and_then(|run| run.error.as_deref())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(stamp);
        let latest_outcome = latest_run.and_then(|run| run.outcome.as_deref());
        if latest_outcome != Some("crashed") && RESPAWN_BLOCKER_RE.is_match(evidence) {
            return Some("blocker_auth".to_owned());
        }
    }
    if lane == "review" {
        return None;
    }
    let success_at = runs
        .iter()
        .filter(|run| {
            run.outcome.as_deref() == Some("completed")
                && run.ended_at.is_some_and(|ended| {
                    ended >= now.saturating_sub(RESPAWN_SUCCESS_WINDOW_SECONDS)
                })
        })
        .filter_map(|run| run.ended_at)
        .max();
    if let Some(success_at) = success_at {
        let requeued = events.iter().any(|event| {
            event.created_at > success_at
                && matches!(
                    event.kind.as_str(),
                    "status" | "promoted" | "unblocked" | "reclaimed"
                )
        });
        if !requeued {
            return Some("recent_success".to_owned());
        }
    }
    let pr_times: Vec<i64> = comments
        .iter()
        .filter(|comment| {
            comment.created_at >= now.saturating_sub(RESPAWN_PR_WINDOW_SECONDS)
                && PR_URL_RE.is_match(&comment.body)
        })
        .map(|comment| comment.created_at)
        .collect();
    if let Some(newest_pr) = pr_times.into_iter().max() {
        let handoff = events.iter().any(|event| {
            event.created_at > newest_pr
                && matches!(
                    event.kind.as_str(),
                    "assigned" | "changes_requested" | "review_reopened"
                )
        });
        if !handoff {
            return Some("active_pr".to_owned());
        }
    }
    None
}

pub fn worker_fingerprint(probe: &dyn WorkerProcessProbe, pid: i64) -> Option<i64> {
    probe.fingerprint(pid)
}

pub fn is_running_worker_alive(probe: &dyn WorkerProcessProbe, worker: &RunningWorker) -> bool {
    worker
        .worker_pid
        .is_some_and(|pid| probe.is_alive(pid, worker.worker_started_at))
}

/// Best-effort production helper used before a sweep: never blocks long.
#[allow(dead_code)]
pub fn default_probe_timeout() -> Duration {
    Duration::from_secs(1)
}

/// JSON payload used for a crash reclaim event.
pub fn crash_payload(worker: &RunningWorker, now: i64) -> Value {
    json!({
        "pid": worker.worker_pid,
        "claimer": worker.claim_lock,
        "now": now,
        "worker_started_at": worker.worker_started_at,
    })
}
