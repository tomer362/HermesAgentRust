//! Explicit opt-in Kanban dispatcher CLI: one bounded tick or a bounded daemon loop.
//!
//! Activation is never implicit: `kanban tick` requires `--enable-dispatcher-tick`, and
//! `kanban daemon` requires `--enable-dispatcher-daemon` plus a finite `--max-iterations`.
//! The loop shares `hermes_gateway::kanban_dispatch::dispatch_tick` with the gateway watcher.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use hermes_gateway::kanban_dispatch::{
    DispatchReport, DispatchSettings, KanbanWorkerRunner, LocalCommandWorkerRunner,
    UnavailableWorkerRunner, dispatch_tick_with_probe,
};
use hermes_gateway::kanban_supervision::SystemProcessProbe;
use hermes_sqlite::KanbanStore;
use hermes_tools::workspace::Workspace;

#[derive(Debug, Clone)]
pub struct TickOptions {
    pub board: String,
    pub dry_run: bool,
    pub max_spawn: Option<usize>,
    pub max_in_progress_per_profile: Option<usize>,
    pub failure_limit: i64,
    pub claim_ttl_seconds: i64,
    pub stale_timeout_seconds: i64,
    pub default_assignee: Option<String>,
    pub review_dispatch: bool,
    pub worker_program: Option<PathBuf>,
    pub now: Option<String>,
}

impl Default for TickOptions {
    fn default() -> Self {
        Self {
            board: hermes_sqlite::DEFAULT_BOARD.to_owned(),
            dry_run: false,
            max_spawn: None,
            max_in_progress_per_profile: None,
            failure_limit: 2,
            claim_ttl_seconds: 1800,
            stale_timeout_seconds: 0,
            default_assignee: None,
            review_dispatch: true,
            worker_program: None,
            now: None,
        }
    }
}

pub fn parse_now(raw: Option<&str>) -> Result<i64> {
    let Some(raw) = raw else {
        return Ok(chrono::Utc::now().timestamp());
    };
    if let Ok(epoch) = raw.trim().parse::<i64>() {
        return Ok(epoch);
    }
    Ok(chrono::DateTime::parse_from_rfc3339(raw.trim())
        .context("--now must be RFC 3339 with an offset, or an epoch-seconds integer")?
        .with_timezone(&chrono::Utc)
        .timestamp())
}

/// Open a chat workspace. Hermes state is never a workspace, except that a dispatched worker
/// may use the scratch directory recorded for the very task it was assigned.
pub fn open_chat_workspace(path: &Path, state_root: &Path) -> std::io::Result<Workspace> {
    let error = match Workspace::open(path, state_root) {
        Ok(workspace) => return Ok(workspace),
        Err(error) => error,
    };
    let pinned = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let (Some(task_id), Some(db_path)) = (pinned("HERMES_KANBAN_TASK"), pinned("HERMES_KANBAN_DB"))
    else {
        return Err(error);
    };
    let board =
        pinned("HERMES_KANBAN_BOARD").unwrap_or_else(|| hermes_sqlite::DEFAULT_BOARD.to_owned());
    let db_path = PathBuf::from(db_path);
    let assigned = KanbanStore::open_at(&db_path)
        .and_then(|store| store.task_for_dispatch(&board, &task_id))
        .ok()
        .filter(|task| task.workspace_kind == "scratch")
        .and_then(|task| task.workspace_path)
        .and_then(|assigned| Path::new(&assigned).canonicalize().ok());
    if assigned.is_none() || assigned != path.canonicalize().ok() {
        return Err(error);
    }
    Workspace::open_managed_scratch(
        path,
        &hermes_sqlite::managed_workspace_roots(&db_path, &board),
    )
}

fn runner_for(program: Option<&Path>, root: &Path) -> std::sync::Arc<dyn KanbanWorkerRunner> {
    if let Some(program) = program {
        return std::sync::Arc::new(LocalCommandWorkerRunner::new(program, root));
    }
    match LocalCommandWorkerRunner::current_exe(root) {
        Ok(runner) => std::sync::Arc::new(runner),
        Err(_) => std::sync::Arc::new(UnavailableWorkerRunner),
    }
}

fn dispatch_settings(root: &Path, options: &TickOptions) -> DispatchSettings {
    DispatchSettings {
        board: options.board.clone(),
        claim_ttl_seconds: options.claim_ttl_seconds.max(1),
        max_spawn: options.max_spawn,
        max_in_progress_per_profile: options.max_in_progress_per_profile,
        failure_limit: options.failure_limit.max(1),
        stale_timeout_seconds: options.stale_timeout_seconds.max(0),
        reconcile_orphans: true,
        default_assignee: options.default_assignee.clone(),
        review_dispatch: options.review_dispatch,
        dry_run: options.dry_run,
        reap_dead_workers: true,
        enforce_max_runtime: true,
        extend_live_worker_claims: true,
        respawn_guard: true,
        profile_root: Some(root.to_path_buf()),
        ..DispatchSettings::default()
    }
}

pub async fn run_tick(root: &Path, options: &TickOptions) -> Result<DispatchReport> {
    let store = KanbanStore::open(root).context("open Kanban store")?;
    let now = parse_now(options.now.as_deref())?;
    let runner = runner_for(options.worker_program.as_deref(), root);
    let settings = dispatch_settings(root, options);
    dispatch_tick_with_probe(&store, runner.as_ref(), &settings, now, &SystemProcessProbe)
        .await
        .map_err(|error| anyhow::anyhow!(error))
}

pub async fn run_daemon(
    root: &Path,
    options: &TickOptions,
    interval_seconds: u64,
    max_iterations: usize,
) -> Result<Vec<DispatchReport>> {
    ensure!(
        max_iterations >= 1,
        "--max-iterations must be at least 1 for a bounded daemon"
    );
    let store = KanbanStore::open(root).context("open Kanban store")?;
    let runner = runner_for(options.worker_program.as_deref(), root);
    let settings = dispatch_settings(root, options);
    let step = i64::try_from(interval_seconds.max(1)).unwrap_or(i64::MAX);
    let base_now = options
        .now
        .as_deref()
        .map(|raw| parse_now(Some(raw)))
        .transpose()?;
    let mut reports = Vec::with_capacity(max_iterations);
    for iteration in 0..max_iterations {
        let now = match base_now {
            Some(base) => base.saturating_add(
                i64::try_from(iteration)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(step),
            ),
            None => chrono::Utc::now().timestamp(),
        };
        let report =
            dispatch_tick_with_probe(&store, runner.as_ref(), &settings, now, &SystemProcessProbe)
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        reports.push(report);
        if iteration + 1 < max_iterations && options.now.is_none() {
            tokio::time::sleep(Duration::from_secs(interval_seconds.max(1))).await;
        }
    }
    Ok(reports)
}

pub fn print_report(report: &DispatchReport) {
    println!("{}", report.summary_line());
    for (task_id, assignee, workspace) in &report.spawned {
        println!("spawned {task_id} -> {assignee} ({workspace})");
    }
    for (task_id, assignee) in &report.planned {
        println!("planned {task_id} -> {assignee}");
    }
    for (task_id, error) in &report.failed_spawns {
        println!("spawn_failed {task_id}: {error}");
    }
    for task_id in &report.reclaimed {
        println!("reclaimed {task_id}");
    }
    for task_id in &report.stale {
        println!("stale {task_id}");
    }
    for task_id in &report.reconciled_orphans {
        println!("reconciled {task_id}");
    }
    for task_id in &report.skipped_unassigned {
        println!("skipped_unassigned {task_id}");
    }
    for task_id in &report.skipped_run_elsewhere {
        println!("skipped_run_elsewhere {task_id}");
    }
    for task_id in &report.crashed {
        println!("crashed {task_id}");
    }
    for task_id in &report.timed_out {
        println!("timed_out {task_id}");
    }
    for (task_id, reason) in &report.respawn_guarded {
        println!("guarded {task_id} ({reason})");
    }
    for task_id in &report.auto_blocked {
        println!("auto_blocked {task_id}");
    }
}
