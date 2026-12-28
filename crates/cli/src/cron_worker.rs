//! Detached cron delivery-drain worker process (`hermes cron drain-worker`).
//!
//! The gateway ticker's queue watch spawns this bounded, queue-only worker when a profile's
//! `cron/deliveries.db` (or WAL) moves between scheduled ticks. The worker opens the profile's
//! configured live platform bridge, drains pending handoff rows (and fences dead owners unknown
//! without replay through the shared queue claim/recovery path), then exits. The spawner is kept
//! behind an injectable seam (`cron_ticker::DrainSpawner`) so tests can fake process launch.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use crate::cron_scheduler::{self, SchedulerConfig};

/// Maximum queue rows one detached drain pass processes (same limit as ticker housekeeping).
pub const DEFAULT_DRAIN_LIMIT: u32 = 20;

/// Build the detached worker command invocation (kept separate for deterministic tests).
fn worker_command(program: &Path, root: &Path, log: std::fs::File) -> Command {
    let mut command = Command::new(program);
    command
        .arg("--state-dir")
        .arg(root)
        .arg("cron")
        .arg("drain-worker")
        .arg("--root")
        .arg(root)
        .arg("--limit")
        .arg(DEFAULT_DRAIN_LIMIT.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        std::os::windows::process::CommandExt::creation_flags(&mut command, DETACHED_PROCESS);
    }
    command
}

/// Spawn a detached queue-only drain worker for `root`, returning its pid.
///
/// Output is appended to `<profile>/logs/cron-drain-worker.log`; the child runs in its own
/// process group on POSIX and is reaped by a short-lived waiter thread so a long-lived gateway
/// does not collect zombies. The worker's own delivery-queue claims carry its pid/start-time
/// stamps, so a worker that dies mid-send is fenced `unknown` by the next drain.
pub fn spawn_detached_drain(root: &Path) -> Result<u32, String> {
    let root =
        std::path::absolute(root).map_err(|error| format!("resolve profile root: {error}"))?;
    let logs = root.join("logs");
    std::fs::create_dir_all(&logs).map_err(|error| format!("create logs dir: {error}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options
        .open(logs.join("cron-drain-worker.log"))
        .map_err(|error| format!("open drain worker log: {error}"))?;
    let program =
        std::env::current_exe().map_err(|error| format!("locate hermes executable: {error}"))?;
    let mut command = worker_command(&program, &root, log);
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn detached drain worker: {error}"))?;
    let pid = child.id();
    // Reap the worker when it exits; the thread owns no state and ends with the child.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// Run one bounded queue-only drain against an explicit scheduler config (testable worker body).
pub async fn run_drain_worker_with_config(
    config: &SchedulerConfig,
    now: DateTime<Utc>,
    limit: u32,
) -> Result<Vec<String>> {
    if hermes_config::estop::is_engaged(&config.root) {
        return Ok(Vec::new());
    }
    cron_scheduler::drain_delivery_handoff_limited(
        config,
        now,
        &CancellationToken::new(),
        limit.max(1),
    )
    .await
}

/// `hermes cron drain-worker` entry point: hydrate the profile env, build its configured live
/// sender bridge, and drain pending delivery rows once without evaluating due jobs.
pub async fn run_drain_worker(
    root: PathBuf,
    limit: u32,
    now: Option<DateTime<Utc>>,
) -> Result<Vec<String>> {
    hermes_config::credentials::activate(&root);
    let config = cron_scheduler::scheduler_config_for_profile(root);
    let now = now.unwrap_or_else(Utc::now);
    run_drain_worker_with_config(&config, now, limit)
        .await
        .context("run detached cron delivery drain worker")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_gateway::delivery::DeliveryResult;
    use hermes_sqlite::{CronExecutions, DeliveryQueue, DeliveryQueueStatus};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    fn seed_profile(root: &Path, jobs: Value) {
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::write(root.join("config.yaml"), "timezone: UTC\n").unwrap();
        std::fs::write(root.join("cron/jobs.json"), jobs.to_string()).unwrap();
    }

    #[test]
    fn detached_worker_command_targets_hidden_drain_subcommand_and_logs_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("worker.log"))
            .unwrap();
        let command = worker_command(Path::new("/bin/hermes"), &root, log);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--state-dir".to_owned(),
                root.to_string_lossy().into_owned(),
                "cron".to_owned(),
                "drain-worker".to_owned(),
                "--root".to_owned(),
                root.to_string_lossy().into_owned(),
                "--limit".to_owned(),
                DEFAULT_DRAIN_LIMIT.to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn detached_worker_drains_queue_fences_dead_owner_and_does_not_tick_due_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let mut queued_job = json!({
            "id": "queued", "name": "queued", "prompt": "hi", "enabled": true,
            "state": "scheduled", "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2020-01-01T10:00:00+00:00",
            "last_status": "delivery_queued",
            "last_delivery_queued": {"canonical": {"status": "pending"}},
            "canonical_completions": ["exec-queued"],
        });
        let dead_job = json!({
            "id": "dead", "name": "dead", "prompt": "hi", "enabled": true,
            "state": "scheduled", "deliver": "telegram:42",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2020-01-01T10:00:00+00:00",
            "last_status": "delivery_queued",
            "last_delivery_queued": {"canonical": {"status": "pending"}},
            "canonical_completions": ["exec-dead"],
        });
        seed_profile(&root, json!({"jobs": [queued_job.clone(), dead_job]}));
        let executions = CronExecutions::open(root.clone()).unwrap();
        let queued_exec = executions
            .create(
                "queued",
                "scheduler",
                None,
                "proc",
                42,
                None,
                "2020-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &queued_exec.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("queued"),
                "2020-01-01T09:00:01Z",
            )
            .unwrap();
        let dead_exec = executions
            .create(
                "dead",
                "scheduler",
                None,
                "dead-proc",
                999_999_999,
                Some(1),
                "2020-01-01T09:00:00Z",
            )
            .unwrap();
        executions
            .finish(
                &dead_exec.id,
                "dead-proc",
                999_999_999,
                true,
                None,
                false,
                Some("queued"),
                "2020-01-01T09:00:01Z",
            )
            .unwrap();
        queued_job["canonical_completions"] = json!([queued_exec.id]);
        let mut dead_job = dead_job;
        dead_job["canonical_completions"] = json!([dead_exec.id]);
        seed_profile(
            &root,
            json!({"jobs": [queued_job.clone(), dead_job.clone()]}),
        );

        let queue = DeliveryQueue::open(root.clone());
        queue
            .enqueue(
                &queued_exec.id,
                &queued_job,
                "handoff report",
                false,
                "2020-01-01T09:00:00Z",
            )
            .unwrap();
        queue
            .enqueue(
                &dead_exec.id,
                &dead_job,
                "never resend",
                false,
                "2020-01-01T09:00:00Z",
            )
            .unwrap();
        queue
            .claim_specific(&dead_exec.id, "dead-proc", 999_999_999, Some(1))
            .unwrap()
            .unwrap();

        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_sender = sent.clone();
        let config = SchedulerConfig::new(root.clone()).with_sender(move |target, body| {
            sent_sender
                .lock()
                .unwrap()
                .push((target.to_target_string(), body.to_owned()));
            DeliveryResult {
                target: target.to_target_string(),
                success: true,
                message_id: Some("m1".to_owned()),
                error: None,
            }
        });
        let now = DateTime::parse_from_rfc3339("2020-01-01T10:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let lines = run_drain_worker_with_config(&config, now, 20)
            .await
            .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&queued_exec.id) && line.contains("delivered")),
            "{lines:?}"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            vec![("telegram:42".to_owned(), "handoff report".to_owned())]
        );
        assert_eq!(
            queue.get_status(&queued_exec.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Delivered
        );
        assert_eq!(
            queue.get_status(&dead_exec.id).unwrap().unwrap().status,
            DeliveryQueueStatus::Unknown
        );
        // Queue-only: the due job was not executed or advanced by the detached worker.
        let stored: Value =
            serde_json::from_slice(&std::fs::read(root.join("cron/jobs.json")).unwrap()).unwrap();
        assert_eq!(
            stored["jobs"][0]["next_run_at"],
            "2020-01-01T10:00:00+00:00"
        );
        assert_eq!(stored["jobs"][0]["last_status"], "ok");
        assert!(stored["jobs"][0]["last_delivery_queued"].is_null());
        assert_eq!(stored["jobs"][1]["last_status"], "delivery_failed");
        assert_eq!(executions.list(Some("queued"), 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn worker_skips_drain_while_estopped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        seed_profile(&root, json!({"jobs": []}));
        std::fs::write(root.join("ESTOP"), "").unwrap();
        let config = SchedulerConfig::new(root.clone());
        let lines = run_drain_worker_with_config(
            &config,
            DateTime::parse_from_rfc3339("2020-01-01T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            20,
        )
        .await
        .unwrap();
        assert!(lines.is_empty());
        assert!(!root.join("cron/deliveries.db").exists());
    }
}
