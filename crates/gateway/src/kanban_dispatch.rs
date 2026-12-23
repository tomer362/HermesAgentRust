//! Bounded Kanban dispatcher tick: stale/orphan claim recovery, ready/review lane
//! scheduling, worker prompt/env handoff and an injectable worker runner.
//!
//! Upstream reference: `hermes_cli/kanban_db_dispatch.py` (`dispatch_once`,
//! `_dispatch_lane_task`, `_default_spawn`, `run_daemon`). Full process supervision,
//! memory-pressure caps, respawn guards and worktree creation remain gaps documented in
//! `KANBAN_DISPATCHER_JUDGE_PARITY.md`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hermes_sqlite::{KanbanActor, KanbanStore, Task, TaskQuery};

pub const DEFAULT_CLAIM_TTL_SECONDS: i64 = 1800;
pub const DEFAULT_FAILURE_LIMIT: i64 = 2;

#[derive(Debug, Clone)]
pub struct WorkerSpawnRequest {
    pub board: String,
    pub task: Task,
    pub run_id: Option<i64>,
    pub claim_lock: Option<String>,
    pub workspace: PathBuf,
    pub prompt: String,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerSpawnOutcome {
    pub pid: Option<i64>,
}

/// Injectable worker spawn handoff. Production code may spawn a bounded subprocess
/// ([`LocalCommandWorkerRunner`]) while tests inject a deterministic fake.
#[async_trait]
pub trait KanbanWorkerRunner: Send + Sync {
    async fn spawn(&self, request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String>;
}

/// Fail-closed runner used when no launch mechanism is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableWorkerRunner;

#[async_trait]
impl KanbanWorkerRunner for UnavailableWorkerRunner {
    async fn spawn(&self, _request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String> {
        Err("no Kanban worker runner is configured".to_owned())
    }
}

/// Bounded subprocess worker runner: launches the current Hermes binary in `chat -q`
/// mode with the Kanban toolset and the task's workspace/env pins, returning its pid.
#[derive(Debug, Clone)]
pub struct LocalCommandWorkerRunner {
    pub program: PathBuf,
    pub extra_args: Vec<String>,
}

impl LocalCommandWorkerRunner {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            extra_args: Vec::new(),
        }
    }

    pub fn current_exe() -> Result<Self, String> {
        std::env::current_exe()
            .map(Self::new)
            .map_err(|error| format!("resolve current executable: {error}"))
    }
}

#[async_trait]
impl KanbanWorkerRunner for LocalCommandWorkerRunner {
    async fn spawn(&self, request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String> {
        let mut command = std::process::Command::new(&self.program);
        command
            .arg("chat")
            .arg("-q")
            .arg(&request.prompt)
            .arg("--toolset")
            .arg("kanban")
            .args(&self.extra_args);
        if request.workspace.is_dir() {
            command.current_dir(&request.workspace);
        }
        command.envs(&request.env);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command
            .spawn()
            .map_err(|error| format!("spawn worker {}: {error}", self.program.display()))?;
        Ok(WorkerSpawnOutcome {
            pid: Some(child.id() as i64),
        })
    }
}

#[derive(Debug, Clone)]
pub struct DispatchSettings {
    pub board: String,
    pub claim_ttl_seconds: i64,
    pub max_spawn: Option<usize>,
    pub max_in_progress_per_profile: Option<usize>,
    pub failure_limit: i64,
    /// Running longer than this with no recent heartbeat is reclaimed as stale; 0 disables.
    pub stale_timeout_seconds: i64,
    pub reconcile_orphans: bool,
    pub default_assignee: Option<String>,
    pub review_dispatch: bool,
    pub dry_run: bool,
}

impl Default for DispatchSettings {
    fn default() -> Self {
        Self {
            board: hermes_sqlite::DEFAULT_BOARD.to_owned(),
            claim_ttl_seconds: DEFAULT_CLAIM_TTL_SECONDS,
            max_spawn: None,
            max_in_progress_per_profile: None,
            failure_limit: DEFAULT_FAILURE_LIMIT,
            stale_timeout_seconds: 0,
            reconcile_orphans: true,
            default_assignee: None,
            review_dispatch: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DispatchReport {
    pub reclaimed: Vec<String>,
    pub reconciled_orphans: Vec<String>,
    pub stale: Vec<String>,
    pub promoted: usize,
    pub spawned: Vec<(String, String, String)>,
    pub planned: Vec<(String, String)>,
    pub skipped_unassigned: Vec<String>,
    pub skipped_per_profile_capped: Vec<(String, String, usize)>,
    pub failed_spawns: Vec<(String, String)>,
    pub auto_blocked: Vec<String>,
    pub skipped_locked: bool,
}

impl DispatchReport {
    pub fn summary_line(&self) -> String {
        format!(
            "spawned={} planned={} reclaimed={} stale={} promoted={} failed={} auto_blocked={} skipped_unassigned={}{}",
            self.spawned.len(),
            self.planned.len(),
            self.reclaimed.len(),
            self.stale.len(),
            self.promoted,
            self.failed_spawns.len(),
            self.auto_blocked.len(),
            self.skipped_unassigned.len(),
            if self.skipped_locked {
                " skipped_locked=true"
            } else {
                ""
            }
        )
    }
}

struct TickLock(File);

impl TickLock {
    fn acquire(path: &Path) -> Result<Option<Self>, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|error| format!("open dispatch lock {}: {error}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => {
                Err(format!("lock dispatch tick {}: {error}", path.display()))
            }
        }
    }
}

impl Drop for TickLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn dispatch_lock_path(db_path: &Path) -> PathBuf {
    let name = db_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("kanban.db");
    db_path.with_file_name(format!(".{name}.dispatch.lock"))
}

fn worker_prompt(store: &KanbanStore, task: &Task) -> Result<String, String> {
    let actor = KanbanActor::operator("dispatcher").with_tenant(task.tenant.clone());
    let context = store
        .build_worker_context(&task.board, &actor, &task.id)
        .map_err(|error| error.to_string())?;
    let mut prompt = String::new();
    prompt.push_str("You are a dispatcher-spawned Kanban worker.\n");
    prompt.push_str(
        "Work only on the assigned task below in the provided workspace. When done call kanban_complete with evidence; if genuinely blocked call kanban_block with kind dependency or needs_input; if a review handoff is needed call kanban_request_review.\n",
    );
    if task.goal_mode {
        prompt.push_str(
            "GOAL MODE: keep working until the acceptance criteria are satisfied and include concrete evidence in your final handoff. Completion and review handoffs are checked by the goal judge when one is available.\n",
        );
    }
    prompt.push_str("\n--- Task ---\n");
    prompt.push_str(&context);
    prompt.push('\n');
    Ok(prompt)
}

fn worker_env(
    store: &KanbanStore,
    task: &Task,
    run_id: Option<i64>,
    workspace: &Path,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("HERMES_KANBAN_TASK".to_owned(), task.id.clone());
    env.insert("HERMES_KANBAN_BOARD".to_owned(), task.board.clone());
    env.insert(
        "HERMES_KANBAN_WORKSPACE".to_owned(),
        workspace.to_string_lossy().into_owned(),
    );
    env.insert(
        "TERMINAL_CWD".to_owned(),
        workspace.to_string_lossy().into_owned(),
    );
    env.insert("HERMES_SESSION_SOURCE".to_owned(), "kanban".to_owned());
    env.insert("HERMES_PROFILE".to_owned(), task.assignee.clone());
    env.insert(
        "HERMES_KANBAN_DB".to_owned(),
        store.path().to_string_lossy().into_owned(),
    );
    if let Some(run_id) = run_id {
        env.insert("HERMES_KANBAN_RUN_ID".to_owned(), run_id.to_string());
    }
    if let Some(claim_lock) = task.claim_lock.as_deref() {
        env.insert("HERMES_KANBAN_CLAIM_LOCK".to_owned(), claim_lock.to_owned());
    }
    if let Some(tenant) = task.tenant.as_deref() {
        env.insert("HERMES_TENANT".to_owned(), tenant.to_owned());
    }
    if task.goal_mode {
        env.insert("HERMES_KANBAN_GOAL_MODE".to_owned(), "1".to_owned());
        if let Some(turns) = task.goal_max_turns {
            env.insert("HERMES_KANBAN_GOAL_MAX_TURNS".to_owned(), turns.to_string());
        }
    }
    env
}

fn running_by_assignee(store: &KanbanStore, board: &str) -> Result<HashMap<String, usize>, String> {
    let actor = KanbanActor::operator("dispatcher");
    let rows = store
        .list_tasks(
            board,
            &actor,
            &TaskQuery {
                status: Some("running".to_owned()),
                ..TaskQuery::default()
            },
        )
        .map_err(|error| error.to_string())?;
    let mut counts = HashMap::new();
    for row in rows {
        *counts.entry(row.assignee).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Run one durable dispatcher tick under the board-scoped single-writer tick lock.
/// Reclaims expired/orphaned/stale claims, promotes todo children, then claims and
/// hands off ready (and optionally review) cards within the concurrency caps.
pub async fn dispatch_tick(
    store: &KanbanStore,
    runner: &dyn KanbanWorkerRunner,
    settings: &DispatchSettings,
    now: i64,
) -> Result<DispatchReport, String> {
    let lock = TickLock::acquire(&dispatch_lock_path(store.path()))?;
    let Some(_lock) = lock else {
        return Ok(DispatchReport {
            skipped_locked: true,
            ..DispatchReport::default()
        });
    };
    let board = settings.board.trim();
    if board.is_empty() {
        return Err("board slug is required".to_owned());
    }
    let reclaimed = store
        .recover_stale_claims_at(board, now, settings.failure_limit)
        .map_err(|error| error.to_string())?;
    let reconciled_orphans = if settings.reconcile_orphans {
        store
            .reconcile_orphaned_running_at(board, now)
            .map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    let stale = store
        .detect_stale_running_at(board, now, settings.stale_timeout_seconds)
        .map_err(|error| error.to_string())?;
    let promoted = store
        .recompute_ready(board)
        .map_err(|error| error.to_string())?;
    let mut report = DispatchReport {
        reclaimed,
        reconciled_orphans,
        stale,
        promoted,
        ..DispatchReport::default()
    };

    let running = store
        .count_running_tasks(board)
        .map_err(|error| error.to_string())?;
    let spawn_budget = settings.max_spawn.map(|cap| cap.saturating_sub(running));
    if spawn_budget == Some(0) {
        return Ok(report);
    }
    let mut profiles_running = running_by_assignee(store, board)?;

    let mut candidates = store
        .list_dispatch_candidates(board, "ready", Some(100))
        .map_err(|error| error.to_string())?;
    if settings.review_dispatch {
        candidates.extend(
            store
                .list_dispatch_candidates(board, "review", Some(100))
                .map_err(|error| error.to_string())?,
        );
    }

    let mut spawned_count = 0usize;
    let mut attempts = 0usize;
    for mut task in candidates {
        if attempts >= 100 {
            break;
        }
        if let Some(budget) = spawn_budget
            && spawned_count >= budget
        {
            break;
        }
        if task.assignee.trim().is_empty() {
            let Some(default_assignee) = settings
                .default_assignee
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                report.skipped_unassigned.push(task.id);
                continue;
            };
            if !settings.dry_run
                && !store
                    .assign_default_assignee(board, &task.id, default_assignee, now)
                    .map_err(|error| error.to_string())?
            {
                report.skipped_unassigned.push(task.id);
                continue;
            }
            task.assignee = default_assignee.to_owned();
        }
        if let Some(cap) = settings.max_in_progress_per_profile
            && cap > 0
        {
            let current = profiles_running.get(&task.assignee).copied().unwrap_or(0);
            if current >= cap {
                report.skipped_per_profile_capped.push((
                    task.id.clone(),
                    task.assignee.clone(),
                    current,
                ));
                continue;
            }
        }
        if settings.dry_run {
            report
                .planned
                .push((task.id.clone(), task.assignee.clone()));
            spawned_count += 1;
            *profiles_running.entry(task.assignee.clone()).or_insert(0) += 1;
            continue;
        }
        attempts += 1;
        let claim_lock = format!("dispatcher:{}:{}:{}", std::process::id(), now, task.id);
        let run = match store.claim_task_at(
            board,
            &task.id,
            &task.assignee,
            &claim_lock,
            Some(settings.claim_ttl_seconds.max(1)),
            now,
        ) {
            Ok(run) => run,
            Err(_) => continue,
        };
        let workspace = match store.resolve_task_workspace(board, &task.id) {
            Ok(workspace) => workspace,
            Err(error) => {
                let message = format!("workspace: {error}");
                let record = store
                    .record_spawn_failure(
                        board,
                        &task.id,
                        Some(run.id),
                        &message,
                        settings.failure_limit,
                        now,
                    )
                    .map_err(|error| error.to_string())?;
                report.failed_spawns.push((task.id.clone(), message));
                if record.auto_blocked {
                    report.auto_blocked.push(task.id.clone());
                }
                continue;
            }
        };
        let claimed = match store.task_for_dispatch(board, &task.id) {
            Ok(task) => task,
            Err(error) => {
                let record = store
                    .record_spawn_failure(
                        board,
                        &task.id,
                        Some(run.id),
                        &error.to_string(),
                        settings.failure_limit,
                        now,
                    )
                    .map_err(|error| error.to_string())?;
                report
                    .failed_spawns
                    .push((task.id.clone(), error.to_string()));
                if record.auto_blocked {
                    report.auto_blocked.push(task.id.clone());
                }
                continue;
            }
        };
        let prompt = match worker_prompt(store, &claimed) {
            Ok(prompt) => prompt,
            Err(error) => {
                let record = store
                    .record_spawn_failure(
                        board,
                        &task.id,
                        Some(run.id),
                        &error,
                        settings.failure_limit,
                        now,
                    )
                    .map_err(|error| error.to_string())?;
                report.failed_spawns.push((task.id.clone(), error));
                if record.auto_blocked {
                    report.auto_blocked.push(task.id.clone());
                }
                continue;
            }
        };
        let env = worker_env(store, &claimed, Some(run.id), &workspace);
        let request = WorkerSpawnRequest {
            board: board.to_owned(),
            task: claimed.clone(),
            run_id: Some(run.id),
            claim_lock: Some(claim_lock.clone()),
            workspace: workspace.clone(),
            prompt,
            env,
        };
        match runner.spawn(request).await {
            Ok(outcome) => {
                store
                    .record_worker_spawned(
                        board,
                        &task.id,
                        Some(run.id),
                        outcome.pid,
                        &workspace.to_string_lossy(),
                        now,
                    )
                    .map_err(|error| error.to_string())?;
                report.spawned.push((
                    task.id.clone(),
                    task.assignee.clone(),
                    workspace.to_string_lossy().into_owned(),
                ));
                spawned_count += 1;
                *profiles_running.entry(task.assignee.clone()).or_insert(0) += 1;
            }
            Err(error) => {
                let record = store
                    .record_spawn_failure(
                        board,
                        &task.id,
                        Some(run.id),
                        &error,
                        settings.failure_limit,
                        now,
                    )
                    .map_err(|error| error.to_string())?;
                report.failed_spawns.push((task.id.clone(), error));
                if record.auto_blocked {
                    report.auto_blocked.push(task.id.clone());
                }
            }
        }
    }
    Ok(report)
}
