//! Kanban dispatcher supervision seams: process liveness/fingerprints, max-runtime
//! enforcement, live-worker claim extension and the respawn guard.
//!
//! Upstream reference: `hermes_cli/kanban_db_dispatch.py` (`_worker_alive`, `_pid_recycled`,
//! `enforce_max_runtime`, `_reclaim_dead_workers`, `heartbeat_worker`) and
//! `hermes_cli/kanban_db_respawn_guard.py` (`check_respawn_guard`). Every OS probe is behind
//! [`WorkerProcessProbe`] so tests inject a deterministic fake process table and fake clock.

use std::sync::LazyLock;
use std::time::Duration;

use hermes_sqlite::{KanbanStore, RunningWorker};
use regex::Regex;
use serde_json::{Value, json};

pub const DEFAULT_CRASH_GRACE_SECONDS: i64 = 60;
pub const DEFAULT_RATE_LIMIT_COOLDOWN_SECONDS: i64 = 300;
pub const RESPAWN_SUCCESS_WINDOW_SECONDS: i64 = 3600;
pub const RESPAWN_PR_WINDOW_SECONDS: i64 = 86400;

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
