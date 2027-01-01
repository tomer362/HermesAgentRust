//! Durable Kanban board store (upstream `hermes_cli/kanban_db.py` subset).
//!
//! One SQLite database per profile (`kanban.db`, or `HERMES_KANBAN_DB`) holds boards,
//! tasks, dependency links, comments, runs, audit events and attachment metadata. Blobs for
//! attachments live under `kanban/attachments/<board>/<task>/`. State transitions are
//! validated in transactions; every mutation appends an audit event.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connect;

pub const DEFAULT_BOARD: &str = "default";
pub const VALID_STATUSES: &[&str] = &[
    "triage",
    "todo",
    "scheduled",
    "ready",
    "running",
    "blocked",
    "review",
    "done",
    "archived",
];
pub const TERMINAL_STATUSES: &[&str] = &["done", "archived"];
pub const VALID_BLOCK_KINDS: &[&str] = &["dependency", "needs_input", "capability", "transient"];
pub const VALID_WORKSPACE_KINDS: &[&str] = &["scratch", "dir", "worktree"];
pub const BLOCK_RECURRENCE_LIMIT: i64 = 3;
pub const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_CLAIM_TTL_SECONDS: i64 = 1800;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KanbanError {
    Invalid(String),
    NotFound(String),
    Forbidden(String),
    Conflict(String),
}

impl std::fmt::Display for KanbanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message)
            | Self::NotFound(message)
            | Self::Forbidden(message)
            | Self::Conflict(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for KanbanError {}

impl From<rusqlite::Error> for KanbanError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}

impl From<io::Error> for KanbanError {
    fn from(error: io::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for KanbanError {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Invalid(error.to_string())
    }
}

pub type KanbanResult<T> = Result<T, KanbanError>;

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

/// The caller identity a store operation is authorized as. A worker is pinned to one task
/// and (for run-lifecycle mutations) one run; an operator may route any card on its board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanbanActor {
    pub name: String,
    pub worker_task: Option<String>,
    pub worker_run_id: Option<i64>,
    pub tenant: Option<String>,
    pub delegated_child: bool,
}

impl KanbanActor {
    pub fn operator(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            worker_task: None,
            worker_run_id: None,
            tenant: None,
            delegated_child: false,
        }
    }

    pub fn worker(
        name: impl Into<String>,
        task_id: impl Into<String>,
        run_id: Option<i64>,
        tenant: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            worker_task: Some(task_id.into()),
            worker_run_id: run_id,
            tenant,
            delegated_child: false,
        }
    }

    pub fn with_tenant(mut self, tenant: Option<String>) -> Self {
        self.tenant = tenant;
        self
    }

    pub fn is_worker(&self) -> bool {
        self.worker_task.is_some()
    }

    pub fn deny_delegated(&self, operation: &str) -> KanbanResult<()> {
        if self.delegated_child {
            return Err(KanbanError::Forbidden(format!(
                "{operation} refused: delegate_task child agents are not Kanban run owners; return findings to the parent agent"
            )));
        }
        Ok(())
    }

    fn require_orchestrator(&self, operation: &str) -> KanbanResult<()> {
        self.deny_delegated(operation)?;
        if self.is_worker() {
            return Err(KanbanError::Forbidden(format!(
                "{operation} is orchestrator-only; dispatcher-spawned workers may only act on their own task"
            )));
        }
        Ok(())
    }

    /// Worker task-ownership + lifecycle run-identity proof.
    fn authorize_task_mutation(
        &self,
        operation: &str,
        task_id: &str,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<()> {
        self.deny_delegated(operation)?;
        let Some(own_task) = self.worker_task.as_deref() else {
            return Ok(());
        };
        if own_task != task_id {
            return Err(KanbanError::Forbidden(format!(
                "{operation} refused: worker is scoped to task {own_task}; refusing to mutate {task_id}"
            )));
        }
        if let Some(run_id) = expected_run_id {
            match self.worker_run_id {
                Some(own_run) if own_run == run_id => Ok(()),
                Some(own_run) => Err(KanbanError::Forbidden(format!(
                    "{operation} refused: run id {run_id} does not match this worker's run {own_run}"
                ))),
                None => Err(KanbanError::Forbidden(format!(
                    "{operation} refused: this worker cannot resolve its run id, so it cannot prove ownership of task {task_id}"
                ))),
            }
        } else {
            Ok(())
        }
    }

    fn authorize_visibility(&self, board: &str, task: &Task) -> KanbanResult<()> {
        if task.board != board {
            return Err(KanbanError::NotFound(format!("task {} not found", task.id)));
        }
        if let Some(own_task) = self.worker_task.as_deref()
            && own_task != task.id
        {
            // Workers need cross-task comments/attachments reading for handoffs, but only
            // within their tenant scope below. Keep the ownership fence on mutations only.
        }
        if let Some(tenant) = self.tenant.as_deref()
            && task.tenant.as_deref() != Some(tenant)
        {
            return Err(KanbanError::Forbidden(format!(
                "task {} is outside this caller's tenant scope",
                task.id
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Board {
    pub slug: String,
    pub title: String,
    pub created_at: i64,
    pub default_workdir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub board: String,
    pub title: String,
    pub body: Option<String>,
    pub assignee: String,
    pub status: String,
    pub priority: i64,
    pub tenant: Option<String>,
    pub workspace_kind: String,
    pub workspace_path: Option<String>,
    pub created_by: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub result: Option<String>,
    pub current_run_id: Option<i64>,
    pub claim_lock: Option<String>,
    pub claim_expires: Option<i64>,
    pub last_heartbeat_at: Option<i64>,
    pub block_kind: Option<String>,
    pub block_recurrences: i64,
    pub goal_mode: bool,
    pub goal_max_turns: Option<i64>,
    pub idempotency_key: Option<String>,
    pub skills: Vec<String>,
    pub model_override: Option<String>,
    pub provider_override: Option<String>,
    pub completion_contract: Option<String>,
    pub session_id: Option<String>,
    pub creator_task_id: Option<String>,
    pub last_failure_error: Option<String>,
    pub project_id: Option<String>,
    pub max_runtime_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: i64,
    pub task_id: String,
    pub profile: Option<String>,
    pub status: String,
    pub outcome: Option<String>,
    pub summary: Option<String>,
    pub metadata: Option<Value>,
    pub error: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub claim_lock: Option<String>,
    pub claim_expires: Option<i64>,
    pub last_heartbeat_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comment {
    pub id: i64,
    pub task_id: String,
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub task_id: String,
    pub run_id: Option<i64>,
    pub kind: String,
    pub payload: Option<Value>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: i64,
    pub task_id: String,
    pub filename: String,
    pub content_type: Option<String>,
    pub size: i64,
    pub uploaded_by: Option<String>,
    pub stored_path: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TaskQuery {
    pub assignee: Option<String>,
    pub status: Option<String>,
    pub tenant: Option<String>,
    pub include_archived: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub title: String,
    pub body: Option<String>,
    pub assignee: String,
    pub parents: Vec<String>,
    pub tenant: Option<String>,
    pub priority: i64,
    pub workspace_kind: Option<String>,
    pub workspace_path: Option<String>,
    pub idempotency_key: Option<String>,
    pub initial_status: Option<String>,
    pub triage: bool,
    pub skills: Vec<String>,
    pub model_override: Option<String>,
    pub provider_override: Option<String>,
    pub goal_mode: bool,
    pub goal_max_turns: Option<i64>,
    pub completion_contract: Option<String>,
    pub session_id: Option<String>,
    pub creator_task_id: Option<String>,
    pub project_id: Option<String>,
    pub max_runtime_seconds: Option<i64>,
}

impl Default for NewTask {
    fn default() -> Self {
        Self {
            title: String::new(),
            body: None,
            assignee: String::new(),
            parents: Vec::new(),
            tenant: None,
            priority: 0,
            workspace_kind: None,
            workspace_path: None,
            idempotency_key: None,
            initial_status: Some("running".to_owned()),
            triage: false,
            skills: Vec::new(),
            model_override: None,
            provider_override: None,
            goal_mode: false,
            goal_max_turns: None,
            completion_contract: None,
            session_id: None,
            creator_task_id: None,
            project_id: None,
            max_runtime_seconds: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompleteInput {
    pub summary: Option<String>,
    pub result: Option<String>,
    pub metadata: Option<Value>,
    pub created_cards: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ReviewInput {
    pub summary: String,
    pub metadata: Option<Value>,
    pub reviewer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompleteOutcome {
    pub task: Task,
    pub run_id: Option<i64>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone)]
pub struct RequestChangesOutcome {
    pub task: Task,
    pub implementer: String,
}

#[derive(Debug, Clone)]
pub struct CreateOutcome {
    pub task: Task,
    pub created: bool,
    pub gated_by: Option<String>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS boards (
    slug TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    default_workdir TEXT
);
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    board TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT,
    assignee TEXT NOT NULL,
    status TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    tenant TEXT,
    workspace_kind TEXT NOT NULL DEFAULT 'scratch',
    workspace_path TEXT,
    created_by TEXT,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    completed_at INTEGER,
    result TEXT,
    current_run_id INTEGER,
    claim_lock TEXT,
    claim_expires INTEGER,
    last_heartbeat_at INTEGER,
    block_kind TEXT,
    block_recurrences INTEGER NOT NULL DEFAULT 0,
    goal_mode INTEGER NOT NULL DEFAULT 0,
    goal_max_turns INTEGER,
    idempotency_key TEXT,
    skills TEXT,
    model_override TEXT,
    provider_override TEXT,
    completion_contract TEXT,
    session_id TEXT,
    creator_task_id TEXT,
    last_failure_error TEXT,
    project_id TEXT,
    max_runtime_seconds INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    worker_pid INTEGER,
    worker_started_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_kanban_tasks_board_status ON tasks(board, status);
CREATE INDEX IF NOT EXISTS idx_kanban_tasks_board_assignee ON tasks(board, assignee);
CREATE TABLE IF NOT EXISTS task_links (
    board TEXT NOT NULL,
    parent_id TEXT NOT NULL,
    child_id TEXT NOT NULL,
    PRIMARY KEY (parent_id, child_id)
);
CREATE INDEX IF NOT EXISTS idx_kanban_links_child ON task_links(child_id);
CREATE TABLE IF NOT EXISTS task_comments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    board TEXT NOT NULL,
    task_id TEXT NOT NULL,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kanban_comments_task ON task_comments(task_id, id);
CREATE TABLE IF NOT EXISTS task_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    board TEXT NOT NULL,
    task_id TEXT NOT NULL,
    run_id INTEGER,
    kind TEXT NOT NULL,
    payload TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kanban_events_task ON task_events(task_id, id);
CREATE TABLE IF NOT EXISTS task_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    board TEXT NOT NULL,
    task_id TEXT NOT NULL,
    profile TEXT,
    status TEXT NOT NULL,
    outcome TEXT,
    summary TEXT,
    metadata TEXT,
    error TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    claim_lock TEXT,
    claim_expires INTEGER,
    last_heartbeat_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_kanban_runs_task ON task_runs(task_id, id);
CREATE TABLE IF NOT EXISTS task_attachments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    board TEXT NOT NULL,
    task_id TEXT NOT NULL,
    filename TEXT NOT NULL,
    stored_path TEXT NOT NULL,
    content_type TEXT,
    size INTEGER NOT NULL DEFAULT 0,
    uploaded_by TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kanban_attachments_task ON task_attachments(task_id, id);
CREATE TABLE IF NOT EXISTS kanban_notify_subs (
    task_id TEXT NOT NULL,
    platform TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL DEFAULT '',
    user_id TEXT,
    user_id_alt TEXT,
    chat_type TEXT NOT NULL DEFAULT 'dm',
    notifier_profile TEXT,
    delivery_mode TEXT NOT NULL DEFAULT 'notify',
    delivery_metadata TEXT,
    created_at INTEGER NOT NULL,
    last_event_id INTEGER NOT NULL DEFAULT 0,
    last_ping_event_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (task_id, platform, chat_id, thread_id)
);
CREATE INDEX IF NOT EXISTS idx_kanban_notify_task ON kanban_notify_subs(task_id);
"#;

pub(crate) fn validate_board_slug(slug: &str) -> KanbanResult<String> {
    let trimmed = slug.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('-')
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(KanbanError::Invalid(format!(
            "invalid board slug {slug:?}: use 1-64 ASCII letters, digits, '_' or '-'"
        )));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn safe_attachment_name(raw: &str) -> KanbanResult<String> {
    let leaf = raw
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
        .collect::<String>();
    let leaf = leaf.trim().trim_start_matches('.').trim().to_owned();
    if leaf.is_empty() {
        return Err(KanbanError::Invalid(
            "invalid attachment filename".to_owned(),
        ));
    }
    Ok(leaf.chars().take(200).collect())
}

pub(crate) fn collision_free_path(directory: &Path, name: &str) -> PathBuf {
    let mut candidate = directory.join(name);
    let mut index = 1;
    while candidate.exists() {
        let path = Path::new(name);
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(name);
        let extension = path.extension().and_then(|value| value.to_str());
        let next = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        candidate = directory.join(next);
        index += 1;
    }
    candidate
}

pub(crate) fn json_text(value: &Option<Value>) -> Option<String> {
    value.as_ref().map(Value::to_string)
}

fn parse_json(text: Option<String>) -> Option<Value> {
    text.and_then(|raw| serde_json::from_str(&raw).ok())
}

pub(crate) fn append_event(
    transaction: &rusqlite::Transaction<'_>,
    board: &str,
    task_id: &str,
    run_id: Option<i64>,
    kind: &str,
    payload: Option<Value>,
) -> KanbanResult<i64> {
    transaction.execute(
        "INSERT INTO task_events(board, task_id, run_id, kind, payload, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            board,
            task_id,
            run_id,
            kind,
            json_text(&payload),
            now_secs()
        ],
    )?;
    Ok(transaction.last_insert_rowid())
}

pub struct KanbanStore {
    path: PathBuf,
}

impl KanbanStore {
    /// Open the profile's Kanban database (or `HERMES_KANBAN_DB` when set) and ensure schema.
    pub fn open(profile_root: &Path) -> KanbanResult<Self> {
        let override_path = std::env::var("HERMES_KANBAN_DB")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        match override_path {
            Some(path) => Self::open_at(&path),
            None => Self::open_at(&profile_root.join("kanban.db")),
        }
    }

    pub fn open_at(path: &Path) -> KanbanResult<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(path)?;
        connection.execute_batch(SCHEMA)?;
        Self::ensure_column(&connection, "tasks", "project_id", "TEXT")?;
        Self::ensure_column(&connection, "tasks", "max_runtime_seconds", "INTEGER")?;
        Self::ensure_column(
            &connection,
            "tasks",
            "consecutive_failures",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(&connection, "tasks", "worker_pid", "INTEGER")?;
        Self::ensure_column(&connection, "tasks", "worker_started_at", "INTEGER")?;
        Self::ensure_column(&connection, "boards", "default_workdir", "TEXT")?;
        connection.execute(
            "INSERT OR IGNORE INTO boards(slug, title, created_at) VALUES (?1, ?2, ?3)",
            params![DEFAULT_BOARD, "Kanban", now_secs()],
        )?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    fn ensure_column(
        connection: &Connection,
        table: &str,
        column: &str,
        kind: &str,
    ) -> KanbanResult<()> {
        let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|name| name == column);
        if !exists {
            connection.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn connection(&self) -> KanbanResult<Connection> {
        Ok(connect(&self.path)?)
    }

    pub(crate) fn transaction(&self) -> KanbanResult<Connection> {
        let connection = self.connection()?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(connection)
    }

    fn ensure_board(connection: &Connection, slug: &str) -> KanbanResult<()> {
        let trimmed = validate_board_slug(slug)?;
        connection.execute(
            "INSERT OR IGNORE INTO boards(slug, title, created_at) VALUES (?1, ?2, ?3)",
            params![trimmed, trimmed, now_secs()],
        )?;
        Ok(())
    }

    pub fn create_board(&self, slug: &str, title: Option<&str>) -> KanbanResult<Board> {
        let slug = validate_board_slug(slug)?;
        let connection = self.transaction()?;
        connection.execute(
            "INSERT INTO boards(slug, title, created_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(slug) DO UPDATE SET title = excluded.title",
            params![slug, title.unwrap_or(&slug).trim(), now_secs()],
        )?;
        let board = connection.query_row(
            "SELECT slug, title, created_at, default_workdir FROM boards WHERE slug = ?1",
            [&slug],
            |row| {
                Ok(Board {
                    slug: row.get(0)?,
                    title: row.get(1)?,
                    created_at: row.get(2)?,
                    default_workdir: row.get(3)?,
                })
            },
        )?;
        Ok(board)
    }

    pub fn list_boards(&self) -> KanbanResult<Vec<Board>> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT slug, title, created_at, default_workdir FROM boards ORDER BY slug")?;
        let rows = statement.query_map([], |row| {
            Ok(Board {
                slug: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
                default_workdir: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Persist a board's default workdir (upstream `board.json` `default_workdir`).
    /// An empty/whitespace value clears it.
    pub fn set_board_default_workdir(
        &self,
        slug: &str,
        default_workdir: Option<&str>,
    ) -> KanbanResult<Board> {
        let slug = validate_board_slug(slug)?;
        let value = default_workdir
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let connection = self.transaction()?;
        Self::ensure_board(&connection, &slug)?;
        connection.execute(
            "UPDATE boards SET default_workdir = ?1 WHERE slug = ?2",
            params![value, slug],
        )?;
        let board = connection.query_row(
            "SELECT slug, title, created_at, default_workdir FROM boards WHERE slug = ?1",
            [&slug],
            |row| {
                Ok(Board {
                    slug: row.get(0)?,
                    title: row.get(1)?,
                    created_at: row.get(2)?,
                    default_workdir: row.get(3)?,
                })
            },
        )?;
        Ok(board)
    }

    /// The board's configured default workdir, if any (expanded later by workspace resolution).
    pub fn board_default_workdir(&self, slug: &str) -> KanbanResult<Option<String>> {
        let slug = validate_board_slug(slug)?;
        let connection = self.connection()?;
        let value: Option<Option<String>> = connection
            .query_row(
                "SELECT default_workdir FROM boards WHERE slug = ?1",
                [&slug],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value
            .flatten()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()))
    }

    pub(crate) fn task_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
        let skills: Option<String> = row.get("skills")?;
        Ok(Task {
            id: row.get("id")?,
            board: row.get("board")?,
            title: row.get("title")?,
            body: row.get("body")?,
            assignee: row.get("assignee")?,
            status: row.get("status")?,
            priority: row.get("priority")?,
            tenant: row.get("tenant")?,
            workspace_kind: row.get("workspace_kind")?,
            workspace_path: row.get("workspace_path")?,
            created_by: row.get("created_by")?,
            created_at: row.get("created_at")?,
            started_at: row.get("started_at")?,
            completed_at: row.get("completed_at")?,
            result: row.get("result")?,
            current_run_id: row.get("current_run_id")?,
            claim_lock: row.get("claim_lock")?,
            claim_expires: row.get("claim_expires")?,
            last_heartbeat_at: row.get("last_heartbeat_at")?,
            block_kind: row.get("block_kind")?,
            block_recurrences: row.get("block_recurrences")?,
            goal_mode: row.get::<_, i64>("goal_mode")? != 0,
            goal_max_turns: row.get("goal_max_turns")?,
            idempotency_key: row.get("idempotency_key")?,
            skills: skills
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default(),
            model_override: row.get("model_override")?,
            provider_override: row.get("provider_override")?,
            completion_contract: row.get("completion_contract")?,
            session_id: row.get("session_id")?,
            creator_task_id: row.get("creator_task_id")?,
            last_failure_error: row.get("last_failure_error")?,
            project_id: row.get("project_id")?,
            max_runtime_seconds: row.get("max_runtime_seconds")?,
        })
    }

    pub(crate) fn get_task_in_board(
        connection: &Connection,
        board: &str,
        task_id: &str,
    ) -> KanbanResult<Task> {
        connection
            .query_row(
                "SELECT * FROM tasks WHERE board = ?1 AND id = ?2",
                params![board, task_id],
                Self::task_from_row,
            )
            .optional()?
            .ok_or_else(|| KanbanError::NotFound(format!("task {task_id} not found")))
    }

    pub fn get_task(&self, board: &str, actor: &KanbanActor, task_id: &str) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let task = Self::get_task_in_board(&connection, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        Ok(task)
    }

    pub fn parent_ids(&self, board: &str, task_id: &str) -> KanbanResult<Vec<String>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT parent_id FROM task_links WHERE board = ?1 AND child_id = ?2 ORDER BY parent_id",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<String>, _>>()?)
    }

    pub fn child_ids(&self, board: &str, task_id: &str) -> KanbanResult<Vec<String>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT child_id FROM task_links WHERE board = ?1 AND parent_id = ?2 ORDER BY child_id",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<String>, _>>()?)
    }

    pub fn unsatisfied_parents(
        &self,
        board: &str,
        task_id: &str,
    ) -> KanbanResult<Vec<(String, String)>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT t.id, t.status FROM task_links l \
             JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
             WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') \
             ORDER BY t.id",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn create_task(
        &self,
        board: &str,
        actor: &KanbanActor,
        input: NewTask,
    ) -> KanbanResult<CreateOutcome> {
        actor.deny_delegated("kanban_create")?;
        let board = validate_board_slug(board)?;
        let title = input.title.trim();
        if title.is_empty() {
            return Err(KanbanError::Invalid("title is required".to_owned()));
        }
        let assignee = input.assignee.trim();
        if assignee.is_empty() {
            return Err(KanbanError::Invalid(
                "assignee is required — name the profile that should execute this task".to_owned(),
            ));
        }
        if input.provider_override.is_some() && input.model_override.is_none() {
            return Err(KanbanError::Invalid(
                "'provider' requires 'model' to be set as well".to_owned(),
            ));
        }
        let workspace_kind = input
            .workspace_kind
            .as_deref()
            .unwrap_or("scratch")
            .trim()
            .to_owned();
        if !VALID_WORKSPACE_KINDS.contains(&workspace_kind.as_str()) {
            return Err(KanbanError::Invalid(format!(
                "workspace_kind must be one of {VALID_WORKSPACE_KINDS:?}"
            )));
        }
        let initial_status = input
            .initial_status
            .as_deref()
            .unwrap_or("running")
            .trim()
            .to_owned();
        if !matches!(initial_status.as_str(), "running" | "blocked") {
            return Err(KanbanError::Invalid(
                "initial_status must be one of ['blocked', 'running']".to_owned(),
            ));
        }
        if let Some(path) = input.workspace_path.as_deref()
            && workspace_kind != "scratch"
            && !Path::new(path).is_absolute()
        {
            return Err(KanbanError::Invalid(format!(
                "workspace_path must be absolute for workspace_kind {workspace_kind:?}"
            )));
        }
        let tenant = input
            .tenant
            .clone()
            .filter(|value| !value.trim().is_empty());
        if let Some(actor_tenant) = actor.tenant.as_deref()
            && tenant.as_deref().is_some_and(|value| value != actor_tenant)
        {
            return Err(KanbanError::Forbidden(format!(
                "tenant {:?} is outside this caller's tenant {actor_tenant:?}",
                tenant
            )));
        }
        let mut tenant = tenant.or_else(|| actor.tenant.clone());
        let mut connection = self.transaction()?;
        Self::ensure_board(&connection, &board)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Only persistent kinds inherit the board default workdir: a scratch task
        // inheriting it would point cleanup at the user's source tree.
        let workspace_path = input.workspace_path.clone().or_else(|| {
            if matches!(workspace_kind.as_str(), "dir" | "worktree") {
                transaction
                    .query_row(
                        "SELECT default_workdir FROM boards WHERE slug = ?1",
                        [&board],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .flatten()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            } else {
                None
            }
        });
        if let Some(key) = input
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            && let Some(existing_id) = transaction
                .query_row(
                    "SELECT id FROM tasks WHERE board = ?1 AND idempotency_key = ?2 \
                     AND status != 'archived' ORDER BY created_at DESC LIMIT 1",
                    params![board, key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
        {
            let task = Self::get_task_in_board(&transaction, &board, &existing_id)?;
            return Ok(CreateOutcome {
                task,
                created: false,
                gated_by: None,
            });
        }
        let mut parents = Vec::new();
        for parent in input
            .parents
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            if parents.iter().any(|existing| existing == parent) {
                continue;
            }
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE board = ?1 AND id = ?2)",
                params![board, parent],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(KanbanError::Invalid(format!(
                    "unknown parent task {parent}"
                )));
            }
            parents.push(parent.to_owned());
        }
        let mut gating_parent: Option<String> = None;
        for parent in &parents {
            let (status, parent_tenant): (String, Option<String>) = transaction.query_row(
                "SELECT status, tenant FROM tasks WHERE board = ?1 AND id = ?2",
                params![board, parent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if tenant.is_none()
                && let Some(parent_tenant) = parent_tenant
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            {
                tenant = Some(parent_tenant);
            }
            if !TERMINAL_STATUSES.contains(&status.as_str()) && gating_parent.is_none() {
                gating_parent = Some(parent.clone());
            }
        }
        let status = if initial_status == "blocked" {
            "blocked".to_owned()
        } else if input.triage {
            "triage".to_owned()
        } else if gating_parent.is_some() {
            "todo".to_owned()
        } else {
            "ready".to_owned()
        };
        let gated_by = if status == "todo" {
            gating_parent.clone()
        } else {
            None
        };
        let now = now_secs();
        let mut task_id = String::new();
        let mut inserted = false;
        for _ in 0..4 {
            let trillion = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default();
            let candidate = format!(
                "t_{:08x}{:04x}",
                (trillion as u64) ^ (now as u64),
                rand_suffix()
            );
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1)",
                [&candidate],
                |row| row.get(0),
            )?;
            if !exists {
                task_id = candidate;
                inserted = true;
                break;
            }
        }
        if !inserted {
            return Err(KanbanError::Conflict(
                "could not allocate a unique task id".to_owned(),
            ));
        }
        let skills_json = if input.skills.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&input.skills).unwrap_or_default())
        };
        let project_id = input
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        transaction.execute(
            "INSERT INTO tasks (id, board, title, body, assignee, status, priority, tenant, \
             workspace_kind, workspace_path, created_by, created_at, goal_mode, goal_max_turns, \
             idempotency_key, skills, model_override, provider_override, completion_contract, \
             session_id, creator_task_id, project_id, max_runtime_seconds) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                task_id,
                board,
                title,
                input.body,
                assignee,
                status,
                input.priority,
                tenant,
                workspace_kind,
                workspace_path.as_deref(),
                actor.name,
                now,
                i64::from(input.goal_mode),
                input.goal_max_turns,
                input.idempotency_key.as_deref().map(str::trim).filter(|key| !key.is_empty()),
                skills_json,
                input.model_override,
                input.provider_override,
                input.completion_contract,
                input.session_id,
                input.creator_task_id,
                project_id,
                input.max_runtime_seconds,
            ],
        )?;
        for parent in &parents {
            transaction.execute(
                "INSERT OR IGNORE INTO task_links(board, parent_id, child_id) VALUES (?1, ?2, ?3)",
                params![board, parent, task_id],
            )?;
        }
        append_event(
            &transaction,
            &board,
            &task_id,
            None,
            "created",
            Some(json!({
                "assignee": assignee,
                "status": status,
                "parents": parents,
                "creator_task_id": input.creator_task_id,
                "tenant": tenant,
                "workspace_kind": workspace_kind,
                "workspace_path": workspace_path,
                "goal_mode": input.goal_mode,
                "model_override": input.model_override,
                "provider_override": input.provider_override,
            })),
        )?;
        if status == "blocked" {
            append_event(
                &transaction,
                &board,
                &task_id,
                None,
                "blocked",
                Some(json!({
                    "reason": "initial_status",
                    "kind": null,
                    "status": "blocked",
                    "actor": actor.name,
                })),
            )?;
        }
        if status == "todo"
            && let Some(parent) = &gating_parent
        {
            append_event(
                &transaction,
                &board,
                &task_id,
                None,
                "dependency_wait",
                Some(json!({"reason": "parent_not_done", "parent": parent})),
            )?;
        }
        let task = Self::get_task_in_board(&transaction, &board, &task_id)?;
        transaction.commit()?;
        Ok(CreateOutcome {
            task,
            created: true,
            gated_by,
        })
    }

    pub fn list_tasks(
        &self,
        board: &str,
        actor: &KanbanActor,
        query: &TaskQuery,
    ) -> KanbanResult<Vec<Task>> {
        let board = validate_board_slug(board)?;
        if let Some(status) = query.status.as_deref()
            && !VALID_STATUSES.contains(&status)
        {
            return Err(KanbanError::Invalid(format!(
                "status must be one of {VALID_STATUSES:?}"
            )));
        }
        if let Some(tenant) = query.tenant.as_deref()
            && actor
                .tenant
                .as_deref()
                .is_some_and(|actor_tenant| actor_tenant != tenant)
        {
            return Err(KanbanError::Forbidden(
                "requested tenant is outside this caller's tenant scope".to_owned(),
            ));
        }
        let connection = self.connection()?;
        let mut sql = String::from("SELECT * FROM tasks WHERE board = ?1");
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(board)];
        if let Some(assignee) = query.assignee.as_deref() {
            sql.push_str(&format!(" AND assignee = ?{}", values.len() + 1));
            values.push(Box::new(assignee.to_owned()));
        }
        if let Some(status) = query.status.as_deref() {
            sql.push_str(&format!(" AND status = ?{}", values.len() + 1));
            values.push(Box::new(status.to_owned()));
        }
        let tenant = actor.tenant.clone().or_else(|| query.tenant.clone());
        if let Some(tenant) = tenant {
            sql.push_str(&format!(" AND tenant = ?{}", values.len() + 1));
            values.push(Box::new(tenant));
        }
        if !query.include_archived && query.status.as_deref() != Some("archived") {
            sql.push_str(" AND status != 'archived'");
        }
        sql.push_str(" ORDER BY priority DESC, created_at ASC, id ASC");
        if let Some(limit) = query.limit {
            sql.push_str(&format!(" LIMIT {}", limit.min(10_000)));
        }
        let parameters: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| &**value).collect();
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(parameters.as_slice(), Self::task_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn recompute_ready(&self, board: &str) -> KanbanResult<usize> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let candidates: Vec<String> = {
            let mut statement = transaction.prepare(
                "SELECT t.id FROM tasks t WHERE t.board = ?1 AND t.status = 'todo' AND \
                 EXISTS(SELECT 1 FROM task_links l WHERE l.board = t.board AND l.child_id = t.id) \
                 AND NOT EXISTS(SELECT 1 FROM task_links l JOIN tasks p ON p.board = l.board AND p.id = l.parent_id \
                    WHERE l.board = t.board AND l.child_id = t.id AND p.status NOT IN ('done', 'archived'))",
            )?;
            let rows = statement.query_map([&board], |row| row.get(0))?;
            rows.collect::<Result<Vec<String>, _>>()?
        };
        for id in &candidates {
            transaction.execute(
                "UPDATE tasks SET status = 'ready' WHERE board = ?1 AND id = ?2 AND status = 'todo'",
                params![board, id],
            )?;
            append_event(
                &transaction,
                &board,
                id,
                None,
                "promoted",
                Some(json!({"from": "todo", "to": "ready", "reason": "parents_done"})),
            )?;
        }
        transaction.commit()?;
        Ok(candidates.len())
    }

    pub fn add_comment(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        body: &str,
    ) -> KanbanResult<i64> {
        actor.deny_delegated("kanban_comment")?;
        let board = validate_board_slug(board)?;
        let body = body.trim();
        if body.is_empty() {
            return Err(KanbanError::Invalid("comment body is required".to_owned()));
        }
        let author = actor.name.trim();
        if author.is_empty() {
            return Err(KanbanError::Invalid(
                "comment author is required".to_owned(),
            ));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        transaction.execute(
            "INSERT INTO task_comments(board, task_id, author, body, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![board, task_id, author, body, now_secs()],
        )?;
        let id = transaction.last_insert_rowid();
        append_event(
            &transaction,
            &board,
            task_id,
            None,
            "commented",
            Some(json!({"author": author, "len": body.chars().count()})),
        )?;
        transaction.commit()?;
        Ok(id)
    }

    pub fn list_comments(&self, board: &str, task_id: &str) -> KanbanResult<Vec<Comment>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, task_id, author, body, created_at FROM task_comments \
             WHERE board = ?1 AND task_id = ?2 ORDER BY id ASC",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| {
            Ok(Comment {
                id: row.get(0)?,
                task_id: row.get(1)?,
                author: row.get(2)?,
                body: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Append one audit event to a task's run stream (bounded helper for RPC producers that
    /// need the durable `owner_admitted` claim marker).
    pub fn append_task_event(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        kind: &str,
        payload: Option<Value>,
    ) -> KanbanResult<i64> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = append_event(&transaction, &board, task_id, run_id, kind, payload)?;
        transaction.commit()?;
        Ok(id)
    }

    pub fn list_events(&self, board: &str, task_id: &str) -> KanbanResult<Vec<Event>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, task_id, run_id, kind, payload, created_at FROM task_events \
             WHERE board = ?1 AND task_id = ?2 ORDER BY id ASC",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| {
            let payload: Option<String> = row.get(4)?;
            Ok(Event {
                id: row.get(0)?,
                task_id: row.get(1)?,
                run_id: row.get(2)?,
                kind: row.get(3)?,
                payload: parse_json(payload),
                created_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub(crate) fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
        let metadata: Option<String> = row.get("metadata")?;
        Ok(Run {
            id: row.get("id")?,
            task_id: row.get("task_id")?,
            profile: row.get("profile")?,
            status: row.get("status")?,
            outcome: row.get("outcome")?,
            summary: row.get("summary")?,
            metadata: parse_json(metadata),
            error: row.get("error")?,
            started_at: row.get("started_at")?,
            ended_at: row.get("ended_at")?,
            claim_lock: row.get("claim_lock")?,
            claim_expires: row.get("claim_expires")?,
            last_heartbeat_at: row.get("last_heartbeat_at")?,
        })
    }

    pub fn list_runs(&self, board: &str, task_id: &str) -> KanbanResult<Vec<Run>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT * FROM task_runs WHERE board = ?1 AND task_id = ?2 ORDER BY id ASC")?;
        let rows = statement.query_map(params![board, task_id], Self::run_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn latest_run(&self, board: &str, task_id: &str) -> KanbanResult<Option<Run>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT * FROM task_runs WHERE board = ?1 AND task_id = ?2 ORDER BY id DESC LIMIT 1",
                params![board, task_id],
                Self::run_from_row,
            )
            .optional()?)
    }

    fn task_exists(connection: &Connection, board: &str, task_id: &str) -> KanbanResult<bool> {
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE board = ?1 AND id = ?2)",
            params![board, task_id],
            |row| row.get(0),
        )?)
    }

    fn would_cycle(
        connection: &Connection,
        board: &str,
        parent_id: &str,
        child_id: &str,
    ) -> KanbanResult<bool> {
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![child_id.to_owned()];
        while let Some(node) = stack.pop() {
            if node == parent_id {
                return Ok(true);
            }
            if !seen.insert(node.clone()) {
                continue;
            }
            let mut statement = connection
                .prepare("SELECT child_id FROM task_links WHERE board = ?1 AND parent_id = ?2")?;
            let children = statement
                .query_map(params![board, node], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            stack.extend(children);
        }
        Ok(false)
    }

    pub fn link_tasks(
        &self,
        board: &str,
        actor: &KanbanActor,
        parent_id: &str,
        child_id: &str,
    ) -> KanbanResult<bool> {
        actor.deny_delegated("kanban_link")?;
        let board = validate_board_slug(board)?;
        if parent_id == child_id {
            return Err(KanbanError::Invalid(
                "a task cannot depend on itself".to_owned(),
            ));
        }
        if let Some(own) = actor.worker_task.as_deref()
            && own != child_id
        {
            return Err(KanbanError::Forbidden(format!(
                "kanban_link refused: worker is scoped to task {own}; refusing to mutate {child_id}"
            )));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut missing = Vec::new();
        for id in [parent_id, child_id] {
            if !Self::task_exists(&transaction, &board, id)? {
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            return Err(KanbanError::Invalid(format!(
                "unknown task(s): {}",
                missing.join(", ")
            )));
        }
        let parent = Self::get_task_in_board(&transaction, &board, parent_id)?;
        let child = Self::get_task_in_board(&transaction, &board, child_id)?;
        actor.authorize_visibility(&board, &parent)?;
        actor.authorize_visibility(&board, &child)?;
        if child.status == "running" {
            match (actor.worker_run_id, child.current_run_id) {
                (Some(own), Some(current))
                    if own == current && actor.worker_task.as_deref() == Some(child_id) => {}
                _ => {
                    return Err(KanbanError::Invalid(format!(
                        "cannot link {parent_id} -> {child_id}: child is already running"
                    )));
                }
            }
        }
        if Self::would_cycle(&transaction, &board, parent_id, child_id)? {
            return Err(KanbanError::Invalid(format!(
                "linking {parent_id} -> {child_id} would create a cycle"
            )));
        }
        let inserted = transaction.execute(
            "INSERT OR IGNORE INTO task_links(board, parent_id, child_id) VALUES (?1, ?2, ?3)",
            params![board, parent_id, child_id],
        )?;
        let mut gated = false;
        if !TERMINAL_STATUSES.contains(&parent.status.as_str()) && child.status == "ready" {
            let changed = transaction.execute(
                "UPDATE tasks SET status = 'todo' WHERE board = ?1 AND id = ?2 AND status = 'ready'",
                params![board, child_id],
            )?;
            if changed == 1 {
                gated = true;
                append_event(
                    &transaction,
                    &board,
                    child_id,
                    None,
                    "dependency_wait",
                    Some(
                        json!({"reason": "parent_not_done", "demoted": true, "parent": parent_id}),
                    ),
                )?;
            }
        }
        if inserted == 1 {
            append_event(
                &transaction,
                &board,
                child_id,
                None,
                "linked",
                Some(json!({"parent": parent_id, "child": child_id})),
            )?;
        }
        transaction.commit()?;
        Ok(gated)
    }

    pub fn claim_task(
        &self,
        board: &str,
        task_id: &str,
        profile: &str,
        claim_lock: &str,
        ttl_seconds: Option<i64>,
    ) -> KanbanResult<Run> {
        self.claim_task_at(board, task_id, profile, claim_lock, ttl_seconds, now_secs())
    }

    pub fn heartbeat(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        note: Option<&str>,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_heartbeat", task_id, expected_run_id)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if task.status != "running" {
            return Err(KanbanError::Conflict(format!(
                "could not heartbeat {task_id}: task is not running"
            )));
        }
        if let Some(expected) = expected_run_id
            && task.current_run_id != Some(expected)
        {
            return Err(KanbanError::Conflict(format!(
                "could not heartbeat {task_id}: run id mismatch"
            )));
        }
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(format!(
                "kanban_heartbeat refused: worker cannot resolve its run id for task {task_id}"
            )));
        }
        let now = now_secs();
        let expires = task.claim_lock.as_ref().map(|_| {
            task.claim_expires
                .unwrap_or(now + DEFAULT_CLAIM_TTL_SECONDS)
                .max(now + DEFAULT_CLAIM_TTL_SECONDS)
        });
        transaction.execute(
            "UPDATE tasks SET last_heartbeat_at = ?1, claim_expires = COALESCE(?2, claim_expires) \
             WHERE board = ?3 AND id = ?4",
            params![now, expires, board, task_id],
        )?;
        let run_id = task.current_run_id;
        if let Some(run_id) = run_id {
            transaction.execute(
                "UPDATE task_runs SET last_heartbeat_at = ?1, claim_expires = COALESCE(?2, claim_expires) \
                 WHERE id = ?3",
                params![now, expires, run_id],
            )?;
        }
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "heartbeat",
            note.filter(|value| !value.trim().is_empty())
                .map(|value| json!({"note": value.trim()})),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn end_run(
        transaction: &rusqlite::Transaction<'_>,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        status: &str,
        outcome: &str,
        summary: Option<&str>,
        metadata: Option<&Value>,
        profile: Option<&str>,
        now: i64,
    ) -> KanbanResult<Option<i64>> {
        if let Some(run_id) = run_id {
            transaction.execute(
                "UPDATE task_runs SET status = ?1, outcome = ?2, summary = COALESCE(?3, summary), \
                 metadata = COALESCE(?4, metadata), ended_at = ?5 WHERE id = ?6",
                params![
                    status,
                    outcome,
                    summary,
                    json_text(&metadata.cloned()),
                    now,
                    run_id
                ],
            )?;
            return Ok(Some(run_id));
        }
        if summary.is_some() || metadata.is_some() || profile.is_some() {
            transaction.execute(
                "INSERT INTO task_runs(board, task_id, profile, status, outcome, summary, metadata, started_at, ended_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![board, task_id, profile, status, outcome, summary, json_text(&metadata.cloned()), now],
            )?;
            let id = transaction.last_insert_rowid();
            transaction.execute(
                "UPDATE tasks SET current_run_id = ?1 WHERE board = ?2 AND id = ?3",
                params![id, board, task_id],
            )?;
            return Ok(Some(id));
        }
        Ok(None)
    }

    fn insert_artifact_rows(
        transaction: &rusqlite::Transaction<'_>,
        board: &str,
        task_id: &str,
        artifacts: &[(String, PathBuf, u64)],
        uploaded_by: &str,
        now: i64,
    ) -> KanbanResult<()> {
        for (filename, path, size) in artifacts {
            transaction.execute(
                "INSERT INTO task_attachments(board, task_id, filename, stored_path, content_type, size, uploaded_by, created_at) \
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7)",
                params![
                    board,
                    task_id,
                    filename,
                    path.to_string_lossy(),
                    *size as i64,
                    uploaded_by,
                    now
                ],
            )?;
            append_event(
                transaction,
                board,
                task_id,
                None,
                "attached",
                Some(json!({"filename": filename, "size": *size as i64, "by": uploaded_by})),
            )?;
        }
        Ok(())
    }

    pub fn complete_task(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        input: CompleteInput,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<CompleteOutcome> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_complete", task_id, expected_run_id)?;
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(
                "kanban_complete refused: this worker cannot resolve its run id, so it cannot prove ownership of the card's current run".to_owned(),
            ));
        }
        let summary = input
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let result = input
            .result
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let mut metadata = input.metadata.clone();
        if metadata.as_ref().is_some_and(|value| !value.is_object()) {
            return Err(KanbanError::Invalid(
                "metadata must be an object/dict".to_owned(),
            ));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if !matches!(
            task.status.as_str(),
            "running" | "ready" | "blocked" | "review"
        ) {
            return Err(KanbanError::Conflict(format!(
                "could not complete {task_id}: status {} is not completable",
                task.status
            )));
        }
        let now = now_secs();
        if expected_run_id.is_none()
            && !actor.is_worker()
            && task.status == "running"
            && task.current_run_id.is_some()
            && task.claim_expires.is_some_and(|expires| expires > now)
        {
            return Err(KanbanError::Conflict(format!(
                "could not complete {task_id}: task is running under a live claim; pass expected_run_id (worker ownership) or wait for the worker to finish"
            )));
        }
        let unsatisfied = {
            let mut statement = transaction.prepare(
                "SELECT t.id, t.status FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') ORDER BY t.id",
            )?;
            let rows = statement.query_map(params![board, task_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if !unsatisfied.is_empty() {
            let detail = unsatisfied
                .iter()
                .map(|(id, status)| format!("{id} ({status})"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(KanbanError::Conflict(format!(
                "could not complete {task_id}: unsatisfied parent dependencies: {detail}; complete the parents first (done or archived)"
            )));
        }
        if !input.created_cards.is_empty() {
            let mut phantom = Vec::new();
            for card in &input.created_cards {
                let creator: Option<Option<String>> = transaction
                    .query_row(
                        "SELECT created_by FROM tasks WHERE board = ?1 AND id = ?2",
                        params![board, card],
                        |row| row.get(0),
                    )
                    .optional()?;
                match creator {
                    Some(Some(owner)) if owner == actor.name => {}
                    _ => phantom.push(card.clone()),
                }
            }
            if !phantom.is_empty() {
                append_event(
                    &transaction,
                    &board,
                    task_id,
                    task.current_run_id,
                    "completion_blocked_hallucination",
                    Some(json!({"phantom_cards": phantom, "summary_preview": summary.or(result)})),
                )?;
                transaction.commit()?;
                return Err(KanbanError::Conflict(format!(
                    "kanban_complete blocked: the following created_cards do not exist or were not created by this worker: {}",
                    phantom.join(", ")
                )));
            }
        }
        if task.status != "review"
            && summary.is_none()
            && result.is_none()
            && task
                .result
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            append_event(
                &transaction,
                &board,
                task_id,
                task.current_run_id,
                "completion_blocked_empty_result",
                Some(json!({"result_preview": result, "summary_preview": summary})),
            )?;
            transaction.commit()?;
            return Err(KanbanError::Conflict(
                "kanban_complete blocked: provide a non-empty summary or result".to_owned(),
            ));
        }
        if task.status == "running"
            && task.current_run_id.is_some()
            && expected_run_id.is_none()
            && actor.is_worker()
        {
            return Err(KanbanError::Forbidden(format!(
                "kanban_complete refused: worker cannot prove ownership of the current run for {task_id}"
            )));
        }
        if let Some(expected) = expected_run_id
            && task.current_run_id != Some(expected)
        {
            return Err(KanbanError::Conflict(format!(
                "could not complete {task_id}: run id mismatch"
            )));
        }
        let prose: Vec<&str> = [summary, result].into_iter().flatten().collect();
        let mut prepared =
            self.prepare_artifacts_for_handoff(&board, &task, metadata.as_ref(), None, &prose)?;
        metadata = prepared.metadata.take();
        let artifacts = prepared.rows.clone();
        let artifact_paths = prepared.artifact_paths.clone();
        let updated = transaction.execute(
            "UPDATE tasks SET status = 'done', result = ?1, completed_at = ?2, claim_lock = NULL, \
             claim_expires = NULL, block_kind = NULL, block_recurrences = 0, last_failure_error = NULL \
             WHERE board = ?3 AND id = ?4 AND status IN ('running', 'ready', 'blocked', 'review')",
            params![result, now, board, task_id],
        )?;
        if updated != 1 {
            return Err(KanbanError::Conflict(format!(
                "could not complete {task_id}: task changed"
            )));
        }
        let handoff_summary = summary.or(result);
        let run_id = Self::end_run(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            "done",
            "completed",
            handoff_summary,
            metadata.as_ref(),
            Some(&actor.name),
            now,
        )?;
        Self::insert_artifact_rows(
            &transaction,
            &board,
            task_id,
            &artifacts,
            "kanban_complete",
            now,
        )?;
        let mut completed_payload = json!({
            "result": result,
            "summary": handoff_summary,
            "metadata": metadata,
            "created_cards": input.created_cards,
            "status": "done",
        });
        if !artifact_paths.is_empty() {
            completed_payload["artifacts"] = json!(artifact_paths);
        }
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "completed",
            Some(completed_payload),
        )?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        prepared.guard.disarm();
        self.recompute_ready(&board)?;
        let _ = self.cleanup_workspace_after_terminal(&board, task_id);
        let attachments = self.list_attachments_for_board(&board, task_id)?;
        Ok(CompleteOutcome {
            task,
            run_id,
            attachments,
        })
    }

    pub fn block_task(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        reason: Option<&str>,
        kind: Option<&str>,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_block", task_id, expected_run_id)?;
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(
                "kanban_block refused: this worker cannot resolve its run id, so it cannot prove ownership of the card's current run".to_owned(),
            ));
        }
        let kind = kind.map(str::trim).filter(|value| !value.is_empty());
        if let Some(kind) = kind
            && !VALID_BLOCK_KINDS.contains(&kind)
        {
            return Err(KanbanError::Invalid(format!(
                "block kind must be one of {VALID_BLOCK_KINDS:?} or None"
            )));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if task.status == "blocked"
            && task.block_kind.is_none()
            && task.current_run_id.is_none()
            && expected_run_id.is_none()
            && let Some(classified_kind) = kind
        {
            transaction.execute(
                "UPDATE tasks SET block_kind = ?1, block_recurrences = 1 \
                 WHERE board = ?2 AND id = ?3 AND status = 'blocked' AND block_kind IS NULL \
                 AND current_run_id IS NULL",
                params![classified_kind, board, task_id],
            )?;
            append_event(
                &transaction,
                &board,
                task_id,
                None,
                "blocked",
                Some(json!({
                    "kind": classified_kind,
                    "reason": reason,
                    "classified_in_place": true,
                    "actor": actor.name,
                })),
            )?;
            let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
            transaction.commit()?;
            return Ok(updated);
        }
        if !matches!(task.status.as_str(), "running" | "ready") {
            return Err(KanbanError::Conflict(format!(
                "could not block {task_id}: task is not in running/ready"
            )));
        }
        if let Some(expected) = expected_run_id
            && task.current_run_id != Some(expected)
        {
            return Err(KanbanError::Conflict(format!(
                "could not block {task_id}: run id mismatch"
            )));
        }
        let unsatisfied = {
            let mut statement = transaction.prepare(
                "SELECT t.id, t.status FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') ORDER BY t.id",
            )?;
            let rows = statement.query_map(params![board, task_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let requested_kind = kind;
        let mut detail_kind = kind.map(str::to_owned);
        let mut status = "blocked".to_owned();
        let mut event_kind = "blocked";
        let mut rekind_reason = None;
        if kind == Some("dependency") {
            if unsatisfied.is_empty() {
                detail_kind = Some("needs_input".to_owned());
                rekind_reason = Some("no_open_parent");
            } else {
                status = "todo".to_owned();
                event_kind = "dependency_wait";
            }
        }
        let same_kind = task.block_kind.as_deref() == detail_kind.as_deref();
        let mut recurrences = if same_kind {
            task.block_recurrences + 1
        } else {
            1
        };
        if recurrences >= BLOCK_RECURRENCE_LIMIT && status == "blocked" {
            status = "triage".to_owned();
            event_kind = "block_loop_detected";
        }
        if detail_kind.as_deref() == Some("dependency") {
            // Dependency waits route to todo and are promoted by recompute_ready, not
            // escalated as a human-block loop.
            recurrences = task.block_recurrences.max(1);
        }
        let run_source_status: Option<String> = match task.current_run_id {
            Some(run_id) => transaction
                .query_row(
                    "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 \
                     AND run_id = ?3 AND kind = 'claimed' ORDER BY id DESC LIMIT 1",
                    params![board, task_id, run_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|payload| {
                    payload
                        .get("source_status")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
            None => None,
        };
        let source_status = run_source_status.unwrap_or_else(|| task.status.clone());
        let now = now_secs();
        transaction.execute(
            "UPDATE tasks SET status = ?1, block_kind = ?2, block_recurrences = ?3, \
             claim_lock = NULL, claim_expires = NULL, last_failure_error = ?4, \
             current_run_id = current_run_id WHERE board = ?5 AND id = ?6",
            params![status, detail_kind, recurrences, reason, board, task_id],
        )?;
        let run_id = Self::end_run(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            "blocked",
            "blocked",
            reason,
            None,
            Some(&actor.name),
            now,
        )?;
        let payload = json!({
            "kind": detail_kind,
            "requested_kind": requested_kind,
            "rekind_reason": rekind_reason,
            "reason": reason,
            "status": status,
            "source_status": source_status,
            "block_recurrences": recurrences,
            "actor": actor.name,
            "parent": unsatisfied.first().map(|(id, _)| id.clone()),
        });
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            event_kind,
            Some(payload),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    pub fn schedule_task(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        reason: Option<&str>,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_schedule", task_id, expected_run_id)?;
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(
                "kanban_schedule refused: this worker cannot resolve its run id, so it cannot prove ownership of the card's current run".to_owned(),
            ));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if !matches!(
            task.status.as_str(),
            "todo" | "ready" | "running" | "blocked"
        ) {
            return Err(KanbanError::Conflict(format!(
                "could not schedule {task_id}: task status {} is not schedulable",
                task.status
            )));
        }
        if let Some(expected) = expected_run_id
            && task.current_run_id != Some(expected)
        {
            return Err(KanbanError::Conflict(format!(
                "could not schedule {task_id}: run id mismatch"
            )));
        }
        let now = now_secs();
        transaction.execute(
            "UPDATE tasks SET status = 'scheduled', claim_lock = NULL, claim_expires = NULL \
             WHERE board = ?1 AND id = ?2",
            params![board, task_id],
        )?;
        let run_id = Self::end_run(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            "scheduled",
            "scheduled",
            reason,
            None,
            Some(&actor.name),
            now,
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "scheduled",
            Some(json!({"reason": reason, "actor": actor.name})),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    pub fn request_review(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        input: ReviewInput,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_request_review", task_id, expected_run_id)?;
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(
                "kanban_request_review refused: this worker cannot resolve its run id, so it cannot prove ownership of the card's current run".to_owned(),
            ));
        }
        let summary = input.summary.trim();
        if summary.is_empty() {
            return Err(KanbanError::Invalid(
                "summary is required — describe what was implemented and how it was verified"
                    .to_owned(),
            ));
        }
        if input
            .metadata
            .as_ref()
            .is_some_and(|value| !value.is_object())
        {
            return Err(KanbanError::Invalid(
                "metadata must be an object/dict".to_owned(),
            ));
        }
        let explicit_reviewer = input
            .reviewer
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut metadata = input.metadata.clone();
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if !matches!(task.status.as_str(), "running" | "ready") {
            return Err(KanbanError::Conflict(format!(
                "could not request review for {task_id}: task is not in running/ready"
            )));
        }
        if expected_run_id.is_none()
            && !actor.is_worker()
            && task.status == "running"
            && task.current_run_id.is_some()
            && task
                .claim_expires
                .is_some_and(|expires| expires > now_secs())
        {
            return Err(KanbanError::Conflict(format!(
                "could not request review for {task_id}: task is running under a live claim; pass expected_run_id (worker ownership) or wait for the worker to finish"
            )));
        }
        let reviewer = match explicit_reviewer {
            Some(reviewer) => Some(reviewer),
            None => {
                let prior_run: Option<i64> = transaction
                    .query_row(
                        "SELECT id FROM task_runs WHERE board = ?1 AND task_id = ?2 \
                         AND outcome = 'changes_requested' ORDER BY id DESC LIMIT 1",
                        params![board, task_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match prior_run {
                    None => None,
                    Some(run_id) => {
                        let payload: Option<String> = transaction
                            .query_row(
                                "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 \
                                 AND run_id = ?3 AND kind = 'changes_requested' \
                                 ORDER BY id DESC LIMIT 1",
                                params![board, task_id, run_id],
                                |row| row.get(0),
                            )
                            .optional()?
                            .flatten();
                        let reviewer = payload
                            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                            .and_then(|payload| {
                                payload
                                    .get("reviewer")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|value| !value.is_empty())
                                    .map(str::to_owned)
                            });
                        Some(reviewer.ok_or_else(|| {
                            KanbanError::Conflict(
                                "re-review has no durable reviewer provenance (the latest changes_requested event is missing or malformed); pass reviewer explicitly".to_owned(),
                            )
                        })?)
                    }
                }
            }
        };
        if let Some(expected) = expected_run_id
            && task.current_run_id != Some(expected)
        {
            return Err(KanbanError::Conflict(format!(
                "could not request review for {task_id}: run id mismatch"
            )));
        }
        let unsatisfied = {
            let mut statement = transaction.prepare(
                "SELECT t.id, t.status FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') ORDER BY t.id",
            )?;
            let rows = statement.query_map(params![board, task_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if !unsatisfied.is_empty() {
            return Err(KanbanError::Conflict(
                "parent dependencies are not satisfied".to_owned(),
            ));
        }
        let mut implementer = None;
        if let Some(run_id) = task.current_run_id {
            implementer = transaction
                .query_row(
                    "SELECT profile FROM task_runs WHERE id = ?1",
                    [run_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
        }
        if implementer.is_none() && reviewer.as_deref() != Some(task.assignee.as_str()) {
            implementer = Some(task.assignee.clone());
        }
        let new_assignee = reviewer.clone().unwrap_or_else(|| task.assignee.clone());
        let now = now_secs();
        let mut prepared =
            self.prepare_artifacts_for_handoff(&board, &task, metadata.as_ref(), None, &[summary])?;
        metadata = prepared.metadata.take();
        let artifacts = prepared.rows.clone();
        let artifact_paths = prepared.artifact_paths.clone();
        let changed = transaction.execute(
            "UPDATE tasks SET status = 'review', assignee = ?1, claim_lock = NULL, claim_expires = NULL \
             WHERE board = ?2 AND id = ?3 AND status IN ('running', 'ready')",
            params![new_assignee, board, task_id],
        )?;
        if changed != 1 {
            return Err(KanbanError::Conflict(format!(
                "could not request review for {task_id}: task changed"
            )));
        }
        let run_id = Self::end_run(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            "review",
            "review_requested",
            Some(summary),
            metadata.as_ref(),
            implementer.as_deref().or(Some(actor.name.as_str())),
            now,
        )?;
        Self::insert_artifact_rows(
            &transaction,
            &board,
            task_id,
            &artifacts,
            "kanban_request_review",
            now,
        )?;
        let mut review_payload = json!({
            "summary": summary,
            "implementer": implementer,
            "reviewer": reviewer,
            "metadata": metadata,
            "actor": actor.name,
        });
        if !artifact_paths.is_empty() {
            review_payload["artifacts"] = json!(artifact_paths);
        }
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "review_requested",
            Some(review_payload),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        prepared.guard.disarm();
        Ok(updated)
    }

    pub fn request_changes(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        reason: &str,
        expected_run_id: Option<i64>,
    ) -> KanbanResult<RequestChangesOutcome> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_request_changes", task_id, expected_run_id)?;
        if actor.is_worker() && actor.worker_run_id.is_none() {
            return Err(KanbanError::Forbidden(
                "kanban_request_changes refused: this worker cannot resolve its run id, so it cannot prove ownership of the card's current run".to_owned(),
            ));
        }
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(KanbanError::Invalid("reason is required".to_owned()));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        let current_run_id = task.current_run_id.ok_or_else(|| {
            KanbanError::Conflict(format!(
                "could not request changes for {task_id}: task is not in an active review run"
            ))
        })?;
        if task.status != "running" {
            return Err(KanbanError::Conflict(format!(
                "could not request changes for {task_id}: task is not in an active review run"
            )));
        }
        if let Some(expected) = expected_run_id
            && expected != current_run_id
        {
            return Err(KanbanError::Conflict(
                "could not request changes: run_id mismatch".to_owned(),
            ));
        }
        let source_status: Option<String> = transaction
            .query_row(
                "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 AND run_id = ?3 AND kind = 'claimed' ORDER BY id DESC LIMIT 1",
                params![board, task_id, current_run_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
            .and_then(|payload| {
                payload
                    .get("source_status")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        if source_status.as_deref() != Some("review") {
            return Err(KanbanError::Conflict(format!(
                "could not request changes for {task_id}: active run was not claimed from review"
            )));
        }
        let review_payload: Option<Value> = transaction
            .query_row(
                "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 AND kind = 'review_requested' ORDER BY id DESC LIMIT 1",
                params![board, task_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .and_then(|payload| serde_json::from_str(&payload).ok());
        let implementer = review_payload
            .as_ref()
            .and_then(|payload| payload.get("implementer"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                KanbanError::Conflict(
                    "could not request changes: review handoff has no valid implementer provenance"
                        .to_owned(),
                )
            })?;
        let unsatisfied: bool = {
            let mut statement = transaction.prepare(
                "SELECT t.id FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') LIMIT 1",
            )?;
            let mut rows = statement.query(params![board, task_id])?;
            rows.next()?.is_some()
        };
        let landing = if unsatisfied { "todo" } else { "ready" };
        let reviewer = task.assignee.clone();
        let now = now_secs();
        let changed = transaction.execute(
            "UPDATE tasks SET status = ?1, assignee = ?2, claim_lock = NULL, claim_expires = NULL \
             WHERE board = ?3 AND id = ?4 AND status = 'running' AND current_run_id = ?5",
            params![landing, implementer, board, task_id, current_run_id],
        )?;
        if changed != 1 {
            return Err(KanbanError::Conflict(
                "task changed during review handoff".to_owned(),
            ));
        }
        transaction.execute(
            "UPDATE task_runs SET status = ?1, outcome = 'changes_requested', summary = ?2, ended_at = ?3 WHERE id = ?4",
            params![landing, reason, now, current_run_id],
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            Some(current_run_id),
            "changes_requested",
            Some(json!({
                "reason": reason,
                "implementer": implementer,
                "reviewer": reviewer,
                "status": landing,
                "actor": actor.name,
            })),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(RequestChangesOutcome {
            task: updated,
            implementer,
        })
    }

    pub fn unblock_task(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
    ) -> KanbanResult<Task> {
        actor.require_orchestrator("kanban_unblock")?;
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        if !matches!(task.status.as_str(), "blocked" | "scheduled") {
            return Err(KanbanError::Conflict(format!(
                "could not unblock {task_id} (not blocked or unknown)"
            )));
        }
        let unsatisfied: bool = {
            let mut statement = transaction.prepare(
                "SELECT t.id FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') LIMIT 1",
            )?;
            let mut rows = statement.query(params![board, task_id])?;
            rows.next()?.is_some()
        };
        let resume_status = if task.status == "blocked" {
            let payload: Option<String> = transaction
                .query_row(
                    "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 \
                     AND kind IN ('blocked', 'block_loop_detected', 'dependency_wait', 'gave_up', \
                     'unblocked', 'changes_requested', 'review_reopened', 'status', 'reclaimed', \
                     'stale', 'timed_out', 'crashed', 'spawn_failed', 'rate_limited') \
                     ORDER BY id DESC LIMIT 1",
                    params![board, task_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            let resumed = payload
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|payload| {
                    ["resume_status", "retry_status", "source_status"]
                        .into_iter()
                        .find_map(|key| payload.get(key).and_then(Value::as_str).map(str::to_owned))
                });
            if resumed.as_deref() == Some("review") {
                "review".to_owned()
            } else {
                task.status.clone()
            }
        } else {
            task.status.clone()
        };
        let landing = if unsatisfied {
            "todo"
        } else if resume_status == "review" {
            "review"
        } else {
            "ready"
        };
        transaction.execute(
            "UPDATE tasks SET status = ?1, current_run_id = NULL, claim_lock = NULL, \
             claim_expires = NULL, last_failure_error = NULL WHERE board = ?2 AND id = ?3",
            params![landing, board, task_id],
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            None,
            "unblocked",
            Some(json!({"status": landing, "resume_status": resume_status, "actor": actor.name})),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    pub(crate) fn attachments_root_for(path: &Path) -> PathBuf {
        path.parent()
            .unwrap_or_else(|| Path::new("."))
            .join("kanban")
            .join("attachments")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store_attachment_bytes(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        filename: &str,
        data: &[u8],
        content_type: Option<&str>,
        attachments_root: Option<&Path>,
    ) -> KanbanResult<Attachment> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_attach", task_id, actor.worker_run_id)?;
        if data.len() > MAX_ATTACHMENT_BYTES {
            return Err(KanbanError::Invalid(format!(
                "attachment exceeds {} MB limit",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            )));
        }
        let safe_name = safe_attachment_name(filename)?;
        let connection = self.connection()?;
        let task = Self::get_task_in_board(&connection, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        let root = attachments_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| Self::attachments_root_for(&self.path));
        let directory = root.join(&board).join(task_id);
        fs::create_dir_all(&directory)?;
        let destination = collision_free_path(&directory, &safe_name);
        let written = (|| -> io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&destination)?;
            io::Write::write_all(&mut file, data)
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&destination);
            return Err(error.into());
        }
        let stored_path = destination
            .canonicalize()
            .unwrap_or(destination)
            .to_string_lossy()
            .into_owned();
        let filename_on_disk = Path::new(&stored_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&safe_name)
            .to_owned();
        let result = (|| -> KanbanResult<Attachment> {
            let mut connection = self.transaction()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let task = Self::get_task_in_board(&transaction, &board, task_id)?;
            actor.authorize_visibility(&board, &task)?;
            let now = now_secs();
            transaction.execute(
                "INSERT INTO task_attachments(board, task_id, filename, stored_path, content_type, size, uploaded_by, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    board,
                    task_id,
                    filename_on_disk,
                    stored_path,
                    content_type,
                    data.len() as i64,
                    actor.name,
                    now
                ],
            )?;
            let id = transaction.last_insert_rowid();
            append_event(
                &transaction,
                &board,
                task_id,
                None,
                "attached",
                Some(json!({"filename": filename_on_disk, "size": data.len(), "by": actor.name})),
            )?;
            let attachment = transaction.query_row(
                "SELECT id, task_id, filename, content_type, size, uploaded_by, stored_path, created_at \
                 FROM task_attachments WHERE id = ?1",
                [id],
                Self::attachment_from_row,
            )?;
            transaction.commit()?;
            Ok(attachment)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&stored_path);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_attachment_path(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
        filename: &str,
        stored_path: &str,
        content_type: Option<&str>,
        size: i64,
    ) -> KanbanResult<Attachment> {
        let board = validate_board_slug(board)?;
        actor.authorize_task_mutation("kanban_attach", task_id, actor.worker_run_id)?;
        let filename = safe_attachment_name(filename)?;
        if stored_path.trim().is_empty() {
            return Err(KanbanError::Invalid(
                "attachment stored_path is required".to_owned(),
            ));
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        let now = now_secs();
        transaction.execute(
            "INSERT INTO task_attachments(board, task_id, filename, stored_path, content_type, size, uploaded_by, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                board,
                task_id,
                filename,
                stored_path,
                content_type,
                size,
                actor.name,
                now
            ],
        )?;
        let id = transaction.last_insert_rowid();
        append_event(
            &transaction,
            &board,
            task_id,
            None,
            "attached",
            Some(json!({"filename": filename, "size": size, "by": actor.name})),
        )?;
        let attachment = transaction.query_row(
            "SELECT id, task_id, filename, content_type, size, uploaded_by, stored_path, created_at \
             FROM task_attachments WHERE id = ?1",
            [id],
            Self::attachment_from_row,
        )?;
        transaction.commit()?;
        Ok(attachment)
    }

    fn attachment_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Attachment> {
        Ok(Attachment {
            id: row.get("id")?,
            task_id: row.get("task_id")?,
            filename: row.get("filename")?,
            content_type: row.get("content_type")?,
            size: row.get("size")?,
            uploaded_by: row.get("uploaded_by")?,
            stored_path: row.get("stored_path")?,
            created_at: row.get("created_at")?,
        })
    }

    fn list_attachments_for_board(
        &self,
        board: &str,
        task_id: &str,
    ) -> KanbanResult<Vec<Attachment>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, task_id, filename, content_type, size, uploaded_by, stored_path, created_at \
             FROM task_attachments WHERE board = ?1 AND task_id = ?2 ORDER BY id ASC",
        )?;
        let rows = statement.query_map(params![board, task_id], Self::attachment_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn list_attachments(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
    ) -> KanbanResult<Vec<Attachment>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let task = Self::get_task_in_board(&connection, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        drop(connection);
        self.list_attachments_for_board(&board, task_id)
    }

    pub fn build_worker_context(
        &self,
        board: &str,
        actor: &KanbanActor,
        task_id: &str,
    ) -> KanbanResult<String> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let task = Self::get_task_in_board(&connection, &board, task_id)?;
        actor.authorize_visibility(&board, &task)?;
        drop(connection);
        let comments = self.list_comments(&board, task_id)?;
        let attachments = self.list_attachments_for_board(&board, task_id)?;
        let parents = self.parent_ids(&board, task_id)?;
        let mut lines = vec![
            format!("# Kanban task {} — {}", task.id, task.title),
            format!("Status: {} | Assignee: {}", task.status, task.assignee),
        ];
        if let Some(body) = task.body.as_deref().filter(|body| !body.trim().is_empty()) {
            lines.push(String::new());
            lines.push(body.trim().to_owned());
        }
        if !parents.is_empty() {
            lines.push(format!("Parents: {}", parents.join(", ")));
        }
        if !comments.is_empty() {
            lines.push(String::new());
            lines.push("## Comments".to_owned());
            for comment in comments {
                lines.push(format!("- **{}**: {}", comment.author, comment.body));
            }
        }
        if !attachments.is_empty() {
            lines.push(String::new());
            lines.push("## Attachments".to_owned());
            for attachment in attachments {
                lines.push(format!(
                    "- {} ({}) at {}",
                    attachment.filename, attachment.size, attachment.stored_path
                ));
            }
        }
        Ok(lines.join("\n"))
    }
}

fn rand_suffix() -> u16 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or_default();
    ((nanos ^ count.wrapping_mul(0x9e37)) & 0xffff) as u16
}
