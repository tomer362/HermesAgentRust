//! Bounded Kanban dispatcher tick: stale/orphan claim recovery, ready/review lane
//! scheduling, worker prompt/env handoff and an injectable worker runner.
//!
//! Upstream reference: `hermes_cli/kanban_db_dispatch.py` (`dispatch_once`,
//! `_dispatch_lane_task`, `_default_spawn`, `run_daemon`). Full process supervision,
//! memory-pressure caps, respawn guards and worktree creation remain gaps documented in
//! `docs/parity/KANBAN_DISPATCHER_JUDGE_PARITY.md`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hermes_config::profiles::Profiles;
use hermes_sqlite::{KanbanActor, KanbanStore, ReclaimOptions, Task, TaskQuery};
use hermes_tools::Toolset;
use hermes_tools::mcp::McpSelection;
use serde_json::json;

use crate::kanban_supervision::{
    DEFAULT_CRASH_GRACE_SECONDS, DEFAULT_LOG_BACKUP_COUNT, DEFAULT_LOG_ROTATE_BYTES,
    DEFAULT_RATE_LIMIT_COOLDOWN_SECONDS, MemoryPressure, MemorySample,
    PROTOCOL_VIOLATION_FAILURE_LIMIT, UnavailableProcessProbe, WorkerProcessProbe,
    classify_memory_pressure, classify_worker_exit, crash_payload, derive_default_max_in_progress,
    is_running_worker_alive, read_worker_log_exit_code, respawn_guard_reason, rotate_worker_log,
    sample_system_memory, worker_fingerprint, worker_log_path,
};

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

/// Bounded subprocess worker runner: launches the Hermes binary in `chat -q` mode as the
/// assigned profile, with that profile's CLI toolsets plus Kanban and the task's
/// workspace/env pins, returning its pid. Output goes to the task's worker log.
#[derive(Debug, Clone)]
pub struct LocalCommandWorkerRunner {
    program: PathBuf,
    /// The dispatching profile's directory; workers resolve their own profile beside it.
    profile_root: PathBuf,
    log_rotate_bytes: u64,
    log_backup_count: u32,
}

impl LocalCommandWorkerRunner {
    pub fn new(program: impl Into<PathBuf>, profile_root: &Path) -> Self {
        Self {
            program: program.into(),
            profile_root: profile_root.to_owned(),
            log_rotate_bytes: DEFAULT_LOG_ROTATE_BYTES,
            log_backup_count: DEFAULT_LOG_BACKUP_COUNT,
        }
    }

    /// Override worker log rotation thresholds (tests/config).
    pub fn with_log_rotation(mut self, max_bytes: u64, backup_count: u32) -> Self {
        self.log_rotate_bytes = max_bytes;
        self.log_backup_count = backup_count;
        self
    }

    pub fn current_exe(profile_root: &Path) -> Result<Self, String> {
        std::env::current_exe()
            .map(|program| Self::new(program, profile_root))
            .map_err(|error| format!("resolve current executable: {error}"))
    }
}

/// The assigned profile's CLI toolsets plus the Kanban lifecycle tools (upstream
/// `_resolve_worker_cli_toolsets`). `clarify` is left out: nobody can answer a worker.
fn worker_toolsets(config: &str) -> Result<Vec<Toolset>, String> {
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(config);
    let mut toolsets = hermes_tools::cli_default_toolsets(config)
        .map_err(|error| format!("read assignee toolsets: {error}"))?;
    let selected = hermes_config::toolsets::platform_toolsets(config, "cli")
        .map_err(|error| format!("read assignee toolsets: {error}"))?;
    match &selected {
        Some(names) => {
            toolsets.extend(
                names
                    .iter()
                    .filter(|name| !disabled.is_disabled(name))
                    .filter_map(|name| Toolset::from_name(name)),
            );
            if names
                .iter()
                .any(|name| matches!(name.as_str(), "hermes" | "hermes-cli"))
            {
                toolsets.extend(WORKER_DEFAULT_TOOLSETS);
            }
        }
        None => toolsets.extend(WORKER_DEFAULT_TOOLSETS),
    }
    toolsets.retain(|toolset| !disabled.is_disabled(toolset.name()));
    toolsets.push(Toolset::KANBAN);
    let mut unique: Vec<Toolset> = Vec::new();
    for toolset in toolsets {
        if toolset != Toolset::CLARIFY && !unique.contains(&toolset) {
            unique.push(toolset);
        }
    }
    Ok(unique)
}

/// Default CLI toolsets that `cli_default_toolsets` omits because they need a workspace.
const WORKER_DEFAULT_TOOLSETS: [Toolset; 3] =
    [Toolset::FILE, Toolset::TERMINAL, Toolset::CODE_EXECUTION];

/// Append-only, size-rotated worker log at
/// `<kanban home>/kanban[/boards/<board>]/logs/<task>.log`.
fn open_worker_log(
    request: &WorkerSpawnRequest,
    max_bytes: u64,
    backup_count: u32,
) -> Result<File, String> {
    let db_path = request
        .env
        .get("HERMES_KANBAN_DB")
        .map(Path::new)
        .ok_or("worker request has no Kanban database")?;
    let path = worker_log_path(db_path, &request.board, &request.task.id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("create worker logs: {error}"))?;
    }
    let _ = rotate_worker_log(&path, max_bytes, backup_count);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|error| format!("open worker log: {error}"))
}

#[async_trait]
impl KanbanWorkerRunner for LocalCommandWorkerRunner {
    async fn spawn(&self, request: WorkerSpawnRequest) -> Result<WorkerSpawnOutcome, String> {
        // The worker runs in the task workspace, so no path may depend on this process's cwd.
        let profile_root = std::path::absolute(&self.profile_root)
            .map_err(|error| format!("resolve state directory: {error}"))?;
        let profiles = Profiles::at(profile_root)
            .map_err(|error| format!("resolve state directory: {error:#}"))?;
        let profile = profiles
            .show_details(&request.task.assignee)
            .map_err(|error| format!("assignee profile: {error:#}"))?;
        if let Some(entry) =
            hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(&profile.path)
        {
            return Err(entry.message());
        }
        let config = hermes_config::profiles::read_config(&profile.path)
            .map_err(|error| format!("read assignee config: {error:#}"))?;
        let toolsets = worker_toolsets(&config)?;
        let selected = hermes_config::toolsets::platform_toolsets(&config, "cli")
            .map_err(|error| format!("read assignee toolsets: {error}"))?;
        let mcp_servers = McpSelection::Configured(selected).servers(
            &hermes_tools::mcp::try_load_servers(&profile.path)
                .map_err(|error| format!("read assignee mcp_servers: {error}"))?,
        );
        let log = open_worker_log(&request, self.log_rotate_bytes, self.log_backup_count)?;
        let errors = log
            .try_clone()
            .map_err(|error| format!("open worker log: {error}"))?;

        let mut command = std::process::Command::new(&self.program);
        command
            .arg("--state-dir")
            .arg(profiles.state_root())
            .arg("--profile")
            .arg(&profile.name)
            .arg("chat")
            .arg("-q")
            .arg(&request.prompt);
        for toolset in &toolsets {
            command.arg("--toolset").arg(toolset.name());
        }
        // Explicit toolsets are an allowlist, so the assignee's MCP servers are named too.
        for server in &mcp_servers {
            command.arg("--toolset").arg(format!("mcp-{server}"));
        }
        // The CLI accepts a workspace only together with a toolset that uses it.
        if toolsets
            .iter()
            .any(|toolset| WORKER_DEFAULT_TOOLSETS.contains(toolset))
        {
            command.arg("--workspace").arg(&request.workspace);
        }
        if request.workspace.is_dir() {
            command.current_dir(&request.workspace);
        }
        command
            .env_remove("HERMES_DELEGATED_CHILD_CONTEXT")
            .env_remove("HERMES_DELEGATED_CHILD_PROCESS_CONTEXT")
            .envs(&request.env)
            .stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(errors);
        // Interrupting the dispatcher must not take down the workers it handed off to.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("spawn worker {}: {error}", self.program.display()))?;
        let pid = i64::from(child.id());
        // Reap the worker when it exits so a long-lived gateway does not collect zombies.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(WorkerSpawnOutcome { pid: Some(pid) })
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
    /// Reap running tasks whose worker PID is gone (requires a process probe).
    pub reap_dead_workers: bool,
    /// Terminate/reclaim running tasks exceeding their per-task `max_runtime_seconds`.
    pub enforce_max_runtime: bool,
    /// Extend claims on live workers so a healthy long-running worker is not reclaimed.
    pub extend_live_worker_claims: bool,
    /// Skip respawns guarded by rate-limit/auth blockers, recent success or an active PR.
    pub respawn_guard: bool,
    pub crash_grace_seconds: i64,
    pub rate_limit_cooldown_seconds: i64,
    /// Host-level concurrency cap across every board; falls back to the memory-derived
    /// default when `memory_guard` is enabled and this is unset.
    pub max_in_progress: Option<usize>,
    /// Enable live memory-pressure guard and memory-derived cap (production hosts).
    pub memory_guard: bool,
    /// Deterministic memory sample for tests; production samples `/proc/meminfo`.
    pub memory_sample: Option<MemorySample>,
    /// Per-home claim allowlist (`kanban.dispatch_profiles`); `Some(empty)` claims nothing.
    pub dispatch_profiles: Option<Vec<String>>,
    /// Dispatching profile's home; when set, cards assigned to a profile marked run elsewhere are
    /// skipped (`profile_exists_here` / `run_elsewhere_for_home`).
    pub profile_root: Option<PathBuf>,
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
            reap_dead_workers: false,
            enforce_max_runtime: false,
            extend_live_worker_claims: false,
            respawn_guard: false,
            crash_grace_seconds: DEFAULT_CRASH_GRACE_SECONDS,
            rate_limit_cooldown_seconds: DEFAULT_RATE_LIMIT_COOLDOWN_SECONDS,
            max_in_progress: None,
            memory_guard: false,
            memory_sample: None,
            dispatch_profiles: None,
            profile_root: None,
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
    pub crashed: Vec<String>,
    pub timed_out: Vec<String>,
    pub extended_claims: Vec<String>,
    pub respawn_guarded: Vec<(String, String)>,
    pub rate_limited: Vec<String>,
    pub protocol_violations: Vec<String>,
    pub skipped_profile_not_allowed: Vec<String>,
    pub skipped_run_elsewhere: Vec<String>,
    pub memory_pressure: Option<String>,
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
            if self.crashed.is_empty() {
                String::new()
            } else {
                format!(" crashed={}", self.crashed.len())
            },
        ) + &format!(
            "{}{}{}",
            if self.timed_out.is_empty() {
                String::new()
            } else {
                format!(" timed_out={}", self.timed_out.len())
            },
            if self.respawn_guarded.is_empty() {
                String::new()
            } else {
                format!(" guarded={}", self.respawn_guarded.len())
            },
            if self.skipped_locked {
                " skipped_locked=true"
            } else {
                ""
            }
        ) + &format!(
            "{}{}{}",
            if self.rate_limited.is_empty() {
                String::new()
            } else {
                format!(" rate_limited={}", self.rate_limited.len())
            },
            if self.protocol_violations.is_empty() {
                String::new()
            } else {
                format!(" protocol_violations={}", self.protocol_violations.len())
            },
            self.memory_pressure
                .as_deref()
                .map(|pressure| format!(" memory_pressure={pressure}"))
                .unwrap_or_default()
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
    if !task.skills.is_empty() {
        prompt.push_str(&format!("Force-load skills: {}\n", task.skills.join(", ")));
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
        std::path::absolute(store.path())
            .unwrap_or_else(|_| store.path().to_owned())
            .to_string_lossy()
            .into_owned(),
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
    if !task.skills.is_empty() {
        env.insert("HERMES_KANBAN_SKILLS".to_owned(), task.skills.join(","));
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
/// The default probe treats every PID as alive so existing callers never release a
/// running worker beside a duplicate; production hosts call [`dispatch_tick_with_probe`]
/// with [`SystemProcessProbe`].
pub async fn dispatch_tick(
    store: &KanbanStore,
    runner: &dyn KanbanWorkerRunner,
    settings: &DispatchSettings,
    now: i64,
) -> Result<DispatchReport, String> {
    dispatch_tick_with_probe(store, runner, settings, now, &UnavailableProcessProbe).await
}

pub async fn dispatch_tick_with_probe(
    store: &KanbanStore,
    runner: &dyn KanbanWorkerRunner,
    settings: &DispatchSettings,
    now: i64,
    probe: &dyn WorkerProcessProbe,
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
    let memory_sample = if settings.memory_guard {
        settings
            .memory_sample
            .clone()
            .unwrap_or_else(sample_system_memory)
    } else {
        MemorySample::default()
    };
    let memory_pressure = if settings.memory_guard {
        classify_memory_pressure(&memory_sample)
    } else {
        MemoryPressure::Unknown
    };
    let effective_max_in_progress = settings.max_in_progress.or_else(|| {
        if settings.memory_guard {
            derive_default_max_in_progress(&memory_sample)
        } else {
            None
        }
    });
    let mut extended_claims = Vec::new();
    if settings.extend_live_worker_claims {
        for worker in store
            .running_workers_for_supervision(board)
            .map_err(|error| error.to_string())?
        {
            let (Some(pid), Some(lock)) = (worker.worker_pid, worker.claim_lock.as_deref()) else {
                continue;
            };
            if !is_running_worker_alive(probe, &worker) {
                continue;
            }
            if store
                .extend_worker_claim_at(
                    board,
                    &worker.task_id,
                    pid,
                    lock,
                    now,
                    settings.claim_ttl_seconds.max(1),
                    worker.current_run_id,
                )
                .map_err(|error| error.to_string())?
            {
                extended_claims.push(worker.task_id.clone());
            }
        }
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
    let mut crashed = Vec::new();
    let mut timed_out = Vec::new();
    let mut auto_blocked = Vec::new();
    let mut rate_limited = Vec::new();
    let mut protocol_violations = Vec::new();
    if settings.reap_dead_workers || settings.enforce_max_runtime {
        for worker in store
            .running_workers_for_supervision(board)
            .map_err(|error| error.to_string())?
        {
            let Some(pid) = worker.worker_pid else {
                continue;
            };
            if settings.reap_dead_workers
                && !is_running_worker_alive(probe, &worker)
                && worker.active_started_at.is_none_or(|started| {
                    now.saturating_sub(started) >= settings.crash_grace_seconds.max(0)
                })
            {
                let exit_code = read_worker_log_exit_code(store.path(), board, &worker.task_id);
                let classified = classify_worker_exit(pid, worker.claim_lock.as_deref(), exit_code);
                let mut payload = crash_payload(&worker, now);
                if let Some(object) = payload.as_object_mut() {
                    if let Some(code) = classified.code {
                        object.insert("exit_code".to_owned(), json!(code));
                    }
                    let exit_kind = match classified.kind {
                        crate::kanban_supervision::WorkerExitKind::Unknown => "unknown",
                        crate::kanban_supervision::WorkerExitKind::CleanExit => "clean_exit",
                        crate::kanban_supervision::WorkerExitKind::RateLimited => "rate_limited",
                        crate::kanban_supervision::WorkerExitKind::TerminalProvider => {
                            "terminal_provider"
                        }
                        crate::kanban_supervision::WorkerExitKind::NonzeroExit => "nonzero_exit",
                        crate::kanban_supervision::WorkerExitKind::Signaled => "signaled",
                    };
                    if classified.code.is_some() {
                        object.insert("exit_kind".to_owned(), json!(exit_kind));
                    }
                    if classified.protocol_violation {
                        object.insert("protocol_violation".to_owned(), json!(true));
                    }
                    if classified.terminal_provider {
                        object.insert("terminal_provider".to_owned(), json!(true));
                    }
                }
                let (options, limit, outcome, event_kind) = if classified.protocol_violation {
                    let prior = store
                        .protocol_violation_streak(board, &worker.task_id)
                        .map_err(|error| error.to_string())?;
                    let streak = prior + 1;
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("protocol_violations".to_owned(), json!(streak));
                        object.insert(
                            "protocol_violation_limit".to_owned(),
                            json!(PROTOCOL_VIOLATION_FAILURE_LIMIT),
                        );
                    }
                    if streak >= PROTOCOL_VIOLATION_FAILURE_LIMIT {
                        (
                            ReclaimOptions {
                                count_failure: true,
                                force_block: true,
                                stamp_error: true,
                            },
                            PROTOCOL_VIOLATION_FAILURE_LIMIT,
                            "crashed",
                            "protocol_violation",
                        )
                    } else {
                        (
                            ReclaimOptions {
                                count_failure: false,
                                force_block: false,
                                stamp_error: true,
                            },
                            PROTOCOL_VIOLATION_FAILURE_LIMIT,
                            "crashed",
                            "protocol_violation",
                        )
                    }
                } else if classified.rate_limited {
                    (
                        ReclaimOptions {
                            count_failure: false,
                            force_block: false,
                            stamp_error: true,
                        },
                        settings.failure_limit,
                        "rate_limited",
                        "rate_limited",
                    )
                } else if classified.terminal_provider {
                    (
                        ReclaimOptions {
                            count_failure: true,
                            force_block: true,
                            stamp_error: true,
                        },
                        1,
                        "crashed",
                        "crashed",
                    )
                } else {
                    (
                        ReclaimOptions {
                            count_failure: true,
                            force_block: false,
                            stamp_error: true,
                        },
                        settings.failure_limit,
                        "crashed",
                        "crashed",
                    )
                };
                if let Some(record) = store
                    .reclaim_running_task_with_options_at(
                        board,
                        &worker.task_id,
                        Some(pid),
                        worker.claim_lock.as_deref(),
                        outcome,
                        event_kind,
                        &classified.error,
                        payload,
                        limit,
                        options,
                        now,
                    )
                    .map_err(|error| error.to_string())?
                {
                    if classified.rate_limited {
                        rate_limited.push(worker.task_id.clone());
                    }
                    if classified.protocol_violation {
                        protocol_violations.push(worker.task_id.clone());
                    }
                    if !classified.rate_limited {
                        crashed.push(worker.task_id.clone());
                    }
                    if record.auto_blocked {
                        auto_blocked.push(worker.task_id.clone());
                    }
                }
                continue;
            }
            if settings.enforce_max_runtime
                && let Some(limit) = worker.max_runtime_seconds
                && limit > 0
                && let Some(started) = worker.active_started_at
            {
                let elapsed = now.saturating_sub(started);
                if elapsed < limit {
                    continue;
                }
                let termination = probe.terminate(pid, worker.worker_started_at);
                if termination.still_alive {
                    continue;
                }
                let error = format!("elapsed {elapsed}s > limit {limit}s");
                let payload = json!({
                    "pid": pid,
                    "elapsed_seconds": elapsed,
                    "limit_seconds": limit,
                    "sigkill": termination.killed,
                    "termination_attempted": termination.attempted,
                    "now": now,
                });
                if let Some(record) = store
                    .reclaim_running_task_at(
                        board,
                        &worker.task_id,
                        Some(pid),
                        worker.claim_lock.as_deref(),
                        "timed_out",
                        "timed_out",
                        &error,
                        payload,
                        settings.failure_limit,
                        true,
                        now,
                    )
                    .map_err(|error| error.to_string())?
                {
                    timed_out.push(worker.task_id.clone());
                    if record.auto_blocked {
                        auto_blocked.push(worker.task_id.clone());
                    }
                }
            }
        }
    }
    let promoted = store
        .recompute_ready(board)
        .map_err(|error| error.to_string())?;
    let mut report = DispatchReport {
        reclaimed,
        reconciled_orphans,
        stale,
        promoted,
        crashed,
        timed_out,
        extended_claims,
        auto_blocked,
        rate_limited,
        protocol_violations,
        ..DispatchReport::default()
    };

    let running = store
        .count_running_tasks(board)
        .map_err(|error| error.to_string())?;
    let mut spawn_budget = settings.max_spawn.map(|cap| cap.saturating_sub(running));
    if let Some(cap) = effective_max_in_progress
        && cap > 0
    {
        let total_running = store
            .count_running_tasks_all_boards()
            .map_err(|error| error.to_string())?;
        if total_running >= cap {
            return Ok(report);
        }
        let remaining = cap - total_running;
        spawn_budget = Some(spawn_budget.map_or(remaining, |budget| budget.min(remaining)));
    }
    if memory_pressure == MemoryPressure::Critical {
        report.memory_pressure = Some("critical".to_owned());
        return Ok(report);
    }
    if memory_pressure == MemoryPressure::Elevated {
        report.memory_pressure = Some("elevated".to_owned());
        spawn_budget = Some(spawn_budget.map_or(1, |budget| budget.min(1)));
    }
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
        if settings.respawn_guard
            && let Some(reason) = respawn_guard_reason(
                store,
                board,
                &task.id,
                &task.status,
                now,
                settings.rate_limit_cooldown_seconds,
            )
        {
            report.respawn_guarded.push((task.id.clone(), reason));
            continue;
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
            if let Some(profile_root) = settings.profile_root.as_deref() {
                let state_root =
                    hermes_config::profiles_run_elsewhere::state_root_for_home(profile_root);
                if hermes_config::profiles_run_elsewhere::profile_runs_elsewhere(
                    &state_root,
                    default_assignee,
                ) {
                    report.skipped_run_elsewhere.push(task.id);
                    continue;
                }
            }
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
        if let Some(profile_root) = settings.profile_root.as_deref() {
            let state_root =
                hermes_config::profiles_run_elsewhere::state_root_for_home(profile_root);
            if hermes_config::profiles_run_elsewhere::profile_runs_elsewhere(
                &state_root,
                task.assignee.trim(),
            ) {
                report.skipped_run_elsewhere.push(task.id.clone());
                continue;
            }
        }
        if let Some(allowed) = settings.dispatch_profiles.as_ref()
            && !allowed
                .iter()
                .any(|profile| profile.trim().eq_ignore_ascii_case(task.assignee.trim()))
        {
            report.skipped_profile_not_allowed.push(task.id.clone());
            continue;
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
        let mut claimed = match store.task_for_dispatch(board, &task.id) {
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
        if task.status == "review" && !claimed.skills.iter().any(|skill| skill == "sdlc-review") {
            claimed.skills.push("sdlc-review".to_owned());
        }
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
                let fingerprint = outcome.pid.and_then(|pid| worker_fingerprint(probe, pid));
                store
                    .record_worker_spawned_with_identity(
                        board,
                        &task.id,
                        Some(run.id),
                        outcome.pid,
                        fingerprint,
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
