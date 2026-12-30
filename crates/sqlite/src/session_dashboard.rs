//! Dashboard session depth: rich listing/search, display timeline/around pages, import/prune/
//! bulk-delete maintenance, revision receipts, active-session leases and mutation snapshots.
//!
//! Bounded port of the pinned upstream `hermes_cli/web_routers/sessions.py` and
//! `hermes_cli/web_server_sessions.py` over the Rust profile `sessions.sqlite3` schema
//! (`session_metadata` + `messages`). It never exposes prompts or model connection snapshots in
//! list rows, keeps all mutation fences inside one `BEGIN IMMEDIATE` transaction, and treats
//! expired leases as reclaimable.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_runtime::AdapterError;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::session_projection::{
    content_text, normalize_stored_message, project_message_for_display,
    project_messages_for_display, timeline_prompt_preview,
};
use crate::{connect, connect_existing, initialize_session_schema, sanitize_title};

const ACTIVE_WINDOW_SECONDS: f64 = 300.0;
const TURN_LEASE_TTL_SECONDS: f64 = 300.0;
const IMPORT_MAX_SESSIONS: usize = 500;
const IMPORT_MAX_MESSAGES_PER_SESSION: usize = 10_000;
const IMPORT_MAX_TOTAL_MESSAGES: usize = 50_000;
const IMPORT_MAX_SESSION_BYTES: usize = 5 * 1024 * 1024;
const IMPORT_MAX_TOTAL_BYTES: usize = 25 * 1024 * 1024;
const STORED_EPOCH_MAX: f64 = 4_200_000_000.0;
const HIDDEN_SOURCES: [&str; 3] = ["kanban", "subagent", "tool"];

#[derive(Clone, Debug, PartialEq)]
pub enum DashboardSessionError {
    NotFound,
    Busy(Vec<String>),
    RevisionConflict,
    StaleGeneration,
    StaleEpoch,
    IdentityRequired,
    AdmissionConflict,
    InvalidParams(String),
    ImportInvalid(Vec<Value>),
    InvalidTitle(String),
    Deleted(String),
    Exists(String),
    Corrupt(String),
    Store(String),
}

impl std::fmt::Display for DashboardSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("Session not found"),
            Self::Busy(ids) => write!(f, "session_busy: {}", ids.join(",")),
            Self::RevisionConflict => f.write_str("revision_conflict"),
            Self::StaleGeneration => f.write_str("stale_generation"),
            Self::StaleEpoch => f.write_str("stale_epoch"),
            Self::IdentityRequired => f.write_str("mutation_identity_required"),
            Self::AdmissionConflict => f.write_str("admission_conflict"),
            Self::InvalidParams(message) => f.write_str(message),
            Self::ImportInvalid(_) => f.write_str("Invalid session import payload"),
            Self::InvalidTitle(message) => f.write_str(message),
            Self::Deleted(id) => write!(f, "Session was deleted; its id cannot be reused: {id}"),
            Self::Exists(id) => write!(f, "Session already exists: {id}"),
            Self::Corrupt(reason) => f.write_str(reason),
            Self::Store(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for DashboardSessionError {}

impl From<rusqlite::Error> for DashboardSessionError {
    fn from(error: rusqlite::Error) -> Self {
        let text = error.to_string();
        let lowered = text.to_ascii_lowercase();
        if lowered.contains("malformed") || lowered.contains("not a database") {
            Self::Corrupt(text)
        } else {
            Self::Store(text)
        }
    }
}

impl From<AdapterError> for DashboardSessionError {
    fn from(error: AdapterError) -> Self {
        let text = error.to_string();
        if text.to_ascii_lowercase().contains("malformed")
            || text.to_ascii_lowercase().contains("not a database")
        {
            Self::Corrupt(text)
        } else {
            Self::Store(text)
        }
    }
}

impl From<io::Error> for DashboardSessionError {
    fn from(error: io::Error) -> Self {
        Self::Store(error.to_string())
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn ensure_dashboard_schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_tombstones (
            session_id TEXT PRIMARY KEY NOT NULL,
            retired_at REAL NOT NULL
        );
        CREATE TABLE IF NOT EXISTS session_mutation_receipts (
            receipt_key TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL,
            request_id TEXT NOT NULL,
            digest TEXT NOT NULL,
            result_json TEXT NOT NULL,
            created_at REAL NOT NULL,
            epoch INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS runtime_epoch (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            epoch INTEGER NOT NULL,
            instance_id TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS session_leases (
            session_id TEXT NOT NULL,
            lease_id TEXT NOT NULL,
            owner_pid INTEGER NOT NULL,
            acquired_at REAL NOT NULL,
            expires_at REAL NOT NULL,
            PRIMARY KEY (session_id, lease_id)
        );",
    )?;
    let receipt_has_epoch: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_mutation_receipts') WHERE name = 'epoch')",
        [],
        |row| row.get(0),
    )?;
    if !receipt_has_epoch {
        connection.execute(
            "ALTER TABLE session_mutation_receipts ADD COLUMN epoch INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    for (column, ddl) in [
        ("compacted", "INTEGER NOT NULL DEFAULT 0"),
        ("display_kind", "TEXT"),
        ("message_uid", "TEXT"),
        ("display_metadata", "TEXT"),
    ] {
        let present: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )?;
        if !present {
            connection.execute(
                &format!("ALTER TABLE messages ADD COLUMN {column} {ddl}"),
                [],
            )?;
        }
    }
    Ok(())
}

fn write_connection(root: &Path) -> Result<Connection, DashboardSessionError> {
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    let db_path = root.join("sessions.sqlite3");
    let mut connection = connect(&db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    ensure_dashboard_schema(&transaction)?;
    transaction.commit()?;
    Ok(connection)
}

fn open_read_connection(root: &Path) -> Result<Option<Connection>, DashboardSessionError> {
    let db_path = root.join("sessions.sqlite3");
    let metadata = match fs::symlink_metadata(&db_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Err(DashboardSessionError::Store(
            "profile session database must be a regular file".to_owned(),
        ));
    }
    if metadata.len() == 0 {
        return Err(DashboardSessionError::Corrupt(
            "Session store is not initialized. Start this profile's gateway to initialize it."
                .to_owned(),
        ));
    }
    match connect_existing(&db_path) {
        Ok(connection) => Ok(Some(connection)),
        Err(error) => Err(error.into()),
    }
}

fn has_table(connection: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

fn table_columns(connection: &Connection, table: &str) -> Result<HashSet<String>, rusqlite::Error> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect()
}

fn sql_text(value: Option<SqlValue>) -> Option<String> {
    match value {
        Some(SqlValue::Text(text)) => Some(text),
        Some(SqlValue::Integer(number)) => Some(number.to_string()),
        Some(SqlValue::Real(number)) => Some(number.to_string()),
        _ => None,
    }
}

fn sql_f64(value: Option<SqlValue>) -> Option<f64> {
    match value {
        Some(SqlValue::Real(number)) => Some(number),
        Some(SqlValue::Integer(number)) => Some(number as f64),
        Some(SqlValue::Text(text)) => text.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    }
}

fn sql_i64(value: Option<SqlValue>) -> Option<i64> {
    match value {
        Some(SqlValue::Integer(number)) => Some(number),
        Some(SqlValue::Real(number)) => Some(number as i64),
        Some(SqlValue::Text(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

fn sql_bool(value: Option<SqlValue>) -> bool {
    match value {
        Some(SqlValue::Integer(number)) => number != 0,
        Some(SqlValue::Real(number)) => number != 0.0,
        Some(SqlValue::Text(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        _ => false,
    }
}

fn value_at(
    row: &rusqlite::Row<'_>,
    index: &HashMap<String, usize>,
    key: &str,
) -> Option<SqlValue> {
    let idx = *index.get(key)?;
    row.get::<_, SqlValue>(idx).ok()
}

fn row_text(row: &rusqlite::Row<'_>, index: &HashMap<String, usize>, key: &str) -> Option<String> {
    sql_text(value_at(row, index, key))
}

fn row_f64(row: &rusqlite::Row<'_>, index: &HashMap<String, usize>, key: &str) -> Option<f64> {
    sql_f64(value_at(row, index, key))
}

fn row_i64(row: &rusqlite::Row<'_>, index: &HashMap<String, usize>, key: &str) -> Option<i64> {
    sql_i64(value_at(row, index, key))
}

fn row_bool(row: &rusqlite::Row<'_>, index: &HashMap<String, usize>, key: &str) -> bool {
    sql_bool(value_at(row, index, key))
}

/// One rich dashboard session row.
#[derive(Clone, Debug, PartialEq)]
pub struct DashboardSession {
    pub id: String,
    pub source: Option<String>,
    pub user_id: Option<String>,
    pub model: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub end_reason: Option<String>,
    pub message_count: i64,
    pub tool_call_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub estimated_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub api_call_count: i64,
    pub parent_session_id: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub auto_archived: bool,
    pub hidden: bool,
    pub last_active: f64,
    pub last_read_at: Option<f64>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub git_repo_root: Option<String>,
    pub profile_name: Option<String>,
    pub billing_provider: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub model_config: Option<String>,
    pub system_prompt: Option<String>,
    pub runtime_revision: i64,
    pub runtime_generation: Option<i64>,
    pub preview: Option<String>,
    pub lineage_root_id: Option<String>,
}

impl DashboardSession {
    pub fn is_internal_child(&self) -> bool {
        self.model_config
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
            .is_some_and(|object| object.get("_delegate_from").is_some_and(|v| !v.is_null()))
    }

    pub fn has_system_prompt(&self) -> bool {
        self.system_prompt
            .as_deref()
            .is_some_and(|prompt| !prompt.is_empty())
    }

    pub fn has_model_config(&self) -> bool {
        self.model_config
            .as_deref()
            .is_some_and(|config| !config.trim().is_empty())
    }

    pub fn is_active(&self, now: f64) -> bool {
        self.ended_at.is_none() && now - self.last_active < ACTIVE_WINDOW_SECONDS
    }

    pub fn unread(&self) -> bool {
        self.last_read_at.is_none_or(|read| self.last_active > read)
    }

    pub fn to_json(&self, profile: &str, now: f64, full: bool) -> Value {
        let mut object = Map::new();
        object.insert("id".to_owned(), json!(self.id));
        object.insert("session_id".to_owned(), json!(self.id));
        object.insert("source".to_owned(), json!(self.source));
        object.insert("user_id".to_owned(), json!(self.user_id));
        object.insert("model".to_owned(), json!(self.model));
        object.insert("title".to_owned(), json!(self.title));
        object.insert("started_at".to_owned(), json!(self.started_at));
        object.insert("ended_at".to_owned(), json!(self.ended_at));
        object.insert("end_reason".to_owned(), json!(self.end_reason));
        object.insert("message_count".to_owned(), json!(self.message_count));
        object.insert("tool_call_count".to_owned(), json!(self.tool_call_count));
        object.insert("input_tokens".to_owned(), json!(self.input_tokens));
        object.insert("output_tokens".to_owned(), json!(self.output_tokens));
        object.insert(
            "cache_read_tokens".to_owned(),
            json!(self.cache_read_tokens),
        );
        object.insert(
            "cache_write_tokens".to_owned(),
            json!(self.cache_write_tokens),
        );
        object.insert("reasoning_tokens".to_owned(), json!(self.reasoning_tokens));
        object.insert(
            "estimated_cost_usd".to_owned(),
            json!(self.estimated_cost_usd),
        );
        object.insert("actual_cost_usd".to_owned(), json!(self.actual_cost_usd));
        object.insert("api_call_count".to_owned(), json!(self.api_call_count));
        object.insert(
            "parent_session_id".to_owned(),
            json!(self.parent_session_id),
        );
        object.insert("last_active".to_owned(), json!(self.last_active));
        object.insert(
            "preview".to_owned(),
            json!(self.preview.clone().unwrap_or_default()),
        );
        object.insert("_lineage_root_id".to_owned(), json!(self.lineage_root_id));
        object.insert("pinned".to_owned(), json!(self.pinned));
        object.insert("archived".to_owned(), json!(self.archived));
        object.insert("hidden".to_owned(), json!(self.hidden));
        object.insert("unread".to_owned(), json!(self.unread()));
        object.insert(
            "workspace".to_owned(),
            json!(self.git_repo_root.clone().or_else(|| self.cwd.clone())),
        );
        object.insert("cwd".to_owned(), json!(self.cwd));
        object.insert("git_branch".to_owned(), json!(self.git_branch));
        object.insert("git_repo_root".to_owned(), json!(self.git_repo_root));
        object.insert("profile".to_owned(), json!(profile));
        object.insert("is_default_profile".to_owned(), json!(profile == "default"));
        object.insert("is_active".to_owned(), json!(self.is_active(now)));
        object.insert(
            "has_system_prompt".to_owned(),
            json!(self.has_system_prompt()),
        );
        object.insert(
            "has_model_config".to_owned(),
            json!(self.has_model_config()),
        );
        object.insert(
            "is_internal_child".to_owned(),
            json!(self.is_internal_child()),
        );
        object.insert("runtime_revision".to_owned(), json!(self.runtime_revision));
        object.insert(
            "runtime_generation".to_owned(),
            json!(self.runtime_generation),
        );
        if full {
            if let Some(prompt) = &self.system_prompt {
                object.insert("system_prompt".to_owned(), json!(prompt));
            }
            if let Some(config) = &self.model_config {
                object.insert(
                    "model_config".to_owned(),
                    serde_json::from_str(config).unwrap_or_else(|_| json!(config)),
                );
            }
        }
        Value::Object(object)
    }
}

fn load_all_sessions(
    connection: &Connection,
) -> Result<Vec<DashboardSession>, DashboardSessionError> {
    if !has_table(connection, "session_metadata")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare("SELECT * FROM session_metadata ORDER BY session_id")?;
    let column_names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let index: HashMap<String, usize> = column_names
        .iter()
        .enumerate()
        .map(|(position, name)| (name.clone(), position))
        .collect();
    let rows = statement
        .query_map([], |row| {
            let id = row_text(row, &index, "session_id").unwrap_or_default();
            let started_at = row_f64(row, &index, "started_at");
            let ended_at = row_f64(row, &index, "ended_at");
            let last_activity_at = row_f64(row, &index, "last_activity_at");
            let last_active = last_activity_at.or(ended_at).or(started_at).unwrap_or(0.0);
            Ok(DashboardSession {
                id,
                source: row_text(row, &index, "source"),
                user_id: row_text(row, &index, "user_id"),
                model: row_text(row, &index, "model"),
                title: row_text(row, &index, "title"),
                started_at,
                ended_at,
                end_reason: row_text(row, &index, "end_reason"),
                message_count: row_i64(row, &index, "message_count").unwrap_or(0),
                tool_call_count: row_i64(row, &index, "tool_call_count").unwrap_or(0),
                input_tokens: row_i64(row, &index, "input_tokens").unwrap_or(0),
                output_tokens: row_i64(row, &index, "output_tokens").unwrap_or(0),
                cache_read_tokens: row_i64(row, &index, "cache_read_tokens").unwrap_or(0),
                cache_write_tokens: row_i64(row, &index, "cache_write_tokens").unwrap_or(0),
                reasoning_tokens: row_i64(row, &index, "reasoning_tokens").unwrap_or(0),
                estimated_cost_usd: row_f64(row, &index, "estimated_cost_usd"),
                actual_cost_usd: row_f64(row, &index, "actual_cost_usd"),
                api_call_count: row_i64(row, &index, "api_call_count").unwrap_or(0),
                parent_session_id: row_text(row, &index, "parent_session_id")
                    .filter(|parent| !parent.is_empty()),
                pinned: row_bool(row, &index, "pinned"),
                archived: row_bool(row, &index, "archived"),
                auto_archived: row_bool(row, &index, "auto_archived"),
                hidden: row_bool(row, &index, "hidden"),
                last_active,
                last_read_at: row_f64(row, &index, "last_read_at"),
                cwd: row_text(row, &index, "cwd"),
                git_branch: row_text(row, &index, "git_branch"),
                git_repo_root: row_text(row, &index, "git_repo_root"),
                profile_name: row_text(row, &index, "profile_name"),
                billing_provider: row_text(row, &index, "billing_provider"),
                chat_id: row_text(row, &index, "chat_id"),
                chat_type: row_text(row, &index, "chat_type"),
                model_config: row_text(row, &index, "model_config"),
                system_prompt: row_text(row, &index, "system_prompt"),
                runtime_revision: row_i64(row, &index, "runtime_revision").unwrap_or(0),
                runtime_generation: row_i64(row, &index, "runtime_generation"),
                preview: None,
                lineage_root_id: None,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn load_session_map(
    connection: &Connection,
) -> Result<HashMap<String, DashboardSession>, DashboardSessionError> {
    Ok(load_all_sessions(connection)?
        .into_iter()
        .map(|session| (session.id.clone(), session))
        .collect())
}

fn explicit_marker_matches(model_config: Option<&str>, parent: &str) -> bool {
    let Some(object) = model_config
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
    else {
        return false;
    };
    ["_branched_from", "_delegate_from", "_reset_from"]
        .iter()
        .any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|marker| marker == parent)
        })
}

fn is_compression_edge(parent: &DashboardSession, child: &DashboardSession) -> bool {
    if parent.end_reason.as_deref() != Some("compression") {
        return false;
    }
    if child.source.as_deref() == Some("tool") {
        return false;
    }
    if explicit_marker_matches(child.model_config.as_deref(), &parent.id) {
        return false;
    }
    true
}

fn compression_children_map(
    sessions: &HashMap<String, DashboardSession>,
) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for session in sessions.values() {
        let Some(parent_id) = session.parent_session_id.as_deref() else {
            continue;
        };
        let Some(parent) = sessions.get(parent_id) else {
            continue;
        };
        if is_compression_edge(parent, session) {
            children
                .entry(parent_id.to_owned())
                .or_default()
                .push(session.id.clone());
        }
    }
    for list in children.values_mut() {
        list.sort_by(|left, right| {
            let left_session = sessions.get(left);
            let right_session = sessions.get(right);
            right_session
                .and_then(|s| s.started_at)
                .unwrap_or(0.0)
                .total_cmp(&left_session.and_then(|s| s.started_at).unwrap_or(0.0))
                .then_with(|| left.cmp(right))
        });
    }
    children
}

fn compression_ancestors(sessions: &HashMap<String, DashboardSession>, id: &str) -> Vec<String> {
    let mut chain = vec![id.to_owned()];
    let mut seen: HashSet<String> = HashSet::from([id.to_owned()]);
    let mut current = id.to_owned();
    while let Some(session) = sessions.get(&current) {
        let Some(parent_id) = session.parent_session_id.as_deref() else {
            break;
        };
        let Some(parent) = sessions.get(parent_id) else {
            break;
        };
        if !is_compression_edge(parent, session) || !seen.insert(parent_id.to_owned()) {
            break;
        }
        chain.push(parent_id.to_owned());
        current = parent_id.to_owned();
    }
    chain.reverse();
    chain
}

fn compression_tip(
    _sessions: &HashMap<String, DashboardSession>,
    children: &HashMap<String, Vec<String>>,
    id: &str,
) -> String {
    let mut current = id.to_owned();
    let mut seen: HashSet<String> = HashSet::from([id.to_owned()]);
    while let Some(next) = children
        .get(&current)
        .and_then(|list| list.iter().find(|candidate| !seen.contains(*candidate)))
    {
        if !seen.insert(next.clone()) {
            break;
        }
        current = next.clone();
    }
    current
}

fn compression_chain_root_to_tip(
    sessions: &HashMap<String, DashboardSession>,
    id: &str,
) -> Vec<String> {
    let tip = {
        let children = compression_children_map(sessions);
        compression_tip(sessions, &children, id)
    };
    compression_ancestors(sessions, &tip)
}

fn delete_targets(sessions: &HashMap<String, DashboardSession>, id: &str) -> Vec<String> {
    let children = compression_children_map(sessions);
    let mut targets: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut frontier = vec![id.to_owned()];
    while let Some(current) = frontier.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        if !sessions.contains_key(&current) {
            continue;
        }
        targets.push(current.clone());
        if let Some(parent_id) = sessions
            .get(&current)
            .and_then(|session| session.parent_session_id.clone())
            && let Some(parent) = sessions.get(&parent_id)
            && let Some(child) = sessions.get(&current)
            && is_compression_edge(parent, child)
        {
            frontier.push(parent_id);
        }
        if let Some(next) = children.get(&current) {
            frontier.extend(next.iter().cloned());
        }
        for session in sessions.values() {
            if let Some(config) = session.model_config.as_deref()
                && let Some(object) = serde_json::from_str::<Value>(config)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                && object.get("_delegate_from").and_then(Value::as_str) == Some(current.as_str())
            {
                frontier.push(session.id.clone());
            }
        }
    }
    targets
}

fn first_user_preview(
    connection: &Connection,
    id: &str,
) -> Result<Option<String>, DashboardSessionError> {
    if !has_table(connection, "messages")? {
        return Ok(None);
    }
    let columns = table_columns(connection, "messages")?;
    let active_filter = if columns.contains("active") {
        " AND (active IS NULL OR active != 0)"
    } else {
        ""
    };
    let mut statement = connection.prepare(&format!(
        "SELECT payload FROM messages WHERE session_id = ?1{active_filter} ORDER BY sequence ASC"
    ))?;
    let payloads = statement
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for payload in payloads {
        let Ok(value) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if value.get("role").and_then(Value::as_str) == Some("user") {
            let text = content_text(value.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() {
                return Ok(Some(text.chars().take(200).collect()));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------- listing

#[derive(Clone, Debug, Default)]
pub struct DashboardListQuery {
    pub limit: usize,
    pub offset: usize,
    pub order_recent: bool,
    pub archived: String,
    pub source: Option<String>,
    pub sources: Vec<String>,
    pub exclude_sources: Vec<String>,
    pub cwd_prefix: Option<String>,
    pub title: Option<String>,
    pub pinned: Option<bool>,
    pub include_children: bool,
    pub include_subagents: bool,
    pub include_hidden: bool,
    pub min_messages: i64,
    pub full: bool,
}

#[derive(Clone, Debug)]
pub struct DashboardListPage {
    pub sessions: Vec<DashboardSession>,
    pub total: usize,
    pub has_more: bool,
    pub storage: Map<String, Value>,
}

fn source_filtered(session: &DashboardSession, query: &DashboardListQuery) -> bool {
    let include_sources: Vec<&str> = if let Some(source) = query.source.as_deref() {
        vec![source]
    } else {
        query.sources.iter().map(String::as_str).collect()
    };
    if !include_sources.is_empty()
        && !session
            .source
            .as_deref()
            .is_some_and(|source| include_sources.contains(&source))
    {
        return false;
    }
    if session.source.as_deref().is_some_and(|source| {
        query
            .exclude_sources
            .iter()
            .any(|excluded| excluded == source)
    }) {
        return false;
    }
    true
}

fn cwd_prefix_matches(cwd: Option<&str>, prefix: &str) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let prefix = prefix.trim().trim_end_matches(['/', '\\']);
    if prefix.is_empty() {
        return true;
    }
    if cwd == prefix {
        return true;
    }
    cwd.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

pub fn dashboard_list_sessions(
    root: &Path,
    query: &DashboardListQuery,
    profile: &str,
) -> Result<DashboardListPage, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(DashboardListPage {
            sessions: Vec::new(),
            total: 0,
            has_more: false,
            storage: Map::new(),
        });
    };
    let mut sessions_map = load_session_map(&connection)?;
    if sessions_map.is_empty() {
        return Ok(DashboardListPage {
            sessions: Vec::new(),
            total: 0,
            has_more: false,
            storage: Map::new(),
        });
    }
    let children = compression_children_map(&sessions_map);
    // Collapse compression chains to their live tip row.
    let ancestor_ids: HashSet<String> = sessions_map
        .values()
        .filter(|session| children.contains_key(&session.id))
        .map(|session| session.id.clone())
        .collect();
    let lineage_roots: Vec<(String, Option<String>)> = sessions_map
        .keys()
        .map(|id| {
            let ancestors = compression_ancestors(&sessions_map, id);
            (id.clone(), ancestors.first().cloned())
        })
        .collect();
    for (id, root) in lineage_roots {
        if let Some(session) = sessions_map.get_mut(&id) {
            session.lineage_root_id = root;
        }
    }
    let mut rows: Vec<DashboardSession> = sessions_map
        .values()
        .filter(|session| !ancestor_ids.contains(&session.id))
        .cloned()
        .collect();
    let now_ts = now();
    let title_needle = query
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    rows.retain(|session| {
        if !source_filtered(session, query) {
            return false;
        }
        let explicitly_scoped = query.source.is_some() || !query.sources.is_empty();
        let hidden_source = session
            .source
            .as_deref()
            .is_some_and(|source| HIDDEN_SOURCES.contains(&source));
        if hidden_source {
            if session.source.as_deref() == Some("subagent") {
                if !(query.include_subagents || explicitly_scoped) {
                    return false;
                }
            } else if !explicitly_scoped {
                return false;
            }
        }
        if session.is_internal_child() && !query.include_children {
            return false;
        }
        if session.hidden && !query.include_hidden && query.archived != "only" {
            return false;
        }
        if let Some(pinned) = query.pinned
            && session.pinned != pinned
        {
            return false;
        }
        if let Some(prefix) = query
            .cwd_prefix
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            && !cwd_prefix_matches(session.cwd.as_deref(), prefix)
        {
            return false;
        }
        if let Some(needle) = title_needle.as_deref() {
            let title_match = session
                .title
                .as_deref()
                .is_some_and(|title| title.to_lowercase().contains(needle));
            let id_match = session.id.to_lowercase().contains(needle);
            if !title_match && !id_match {
                return false;
            }
        }
        if session.message_count < query.min_messages {
            return false;
        }
        match query.archived.as_str() {
            "only" => {
                if !session.archived {
                    return false;
                }
            }
            "exclude" if session.archived && !(session.pinned && query.pinned != Some(false)) => {
                return false;
            }
            _ => {}
        }
        true
    });
    if query.order_recent {
        let children_map = children;
        let mut effective: HashMap<String, f64> = HashMap::new();
        for session in &rows {
            let mut max_active = session.last_active;
            let mut current = session.id.clone();
            let mut seen = HashSet::new();
            while seen.insert(current.clone()) {
                if let Some(child_list) = children_map.get(&current) {
                    if let Some(child) = child_list.first()
                        && let Some(child_session) = sessions_map.get(child)
                    {
                        max_active = max_active.max(child_session.last_active);
                    }
                    current = child_list.first().cloned().unwrap_or_default();
                } else {
                    break;
                }
            }
            effective.insert(session.id.clone(), max_active);
        }
        rows.sort_by(|left, right| {
            effective
                .get(&right.id)
                .copied()
                .unwrap_or(right.last_active)
                .total_cmp(&effective.get(&left.id).copied().unwrap_or(left.last_active))
                .then_with(|| {
                    right
                        .started_at
                        .unwrap_or(0.0)
                        .total_cmp(&left.started_at.unwrap_or(0.0))
                })
                .then_with(|| left.id.cmp(&right.id))
        });
    } else {
        rows.sort_by(|left, right| {
            right
                .started_at
                .unwrap_or(right.last_active)
                .total_cmp(&left.started_at.unwrap_or(left.last_active))
                .then_with(|| left.id.cmp(&right.id))
        });
    }
    let total = rows.len();
    let pinned_rows: Vec<DashboardSession> = rows
        .iter()
        .filter(|session| session.pinned)
        .cloned()
        .collect();
    let unpinned: Vec<DashboardSession> =
        rows.into_iter().filter(|session| !session.pinned).collect();
    let mut page: Vec<DashboardSession> = unpinned
        .iter()
        .skip(query.offset)
        .take(query.limit)
        .cloned()
        .collect();
    let has_more = unpinned.len() > query.offset.saturating_add(query.limit);
    for pinned in pinned_rows {
        if !page.iter().any(|session| session.id == pinned.id) {
            page.push(pinned);
        }
    }
    for session in &mut page {
        session.preview = first_user_preview(&connection, &session.id)?;
    }
    let _ = (profile, now_ts, query.full);
    Ok(DashboardListPage {
        sessions: page,
        total,
        has_more,
        storage: Map::new(),
    })
}

// ---------------------------------------------------------------- details/snapshots

pub fn dashboard_session_detail(
    root: &Path,
    id: &str,
    profile: &str,
) -> Result<Option<Value>, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(None);
    };
    let mut map = load_session_map(&connection)?;
    let Some(session) = map.remove(id) else {
        return Ok(None);
    };
    let mut session = session;
    session.preview = first_user_preview(&connection, id)?;
    Ok(Some(session.to_json(profile, now(), true)))
}

#[derive(Clone, Debug, Default)]
pub struct SessionMutationSnapshot {
    pub session_id: String,
    pub exists: bool,
    pub runtime_revision: i64,
    pub runtime_generation: Option<i64>,
}

impl SessionMutationSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "exists": self.exists,
            "runtime_revision": self.runtime_revision,
            "runtime_generation": if self.exists { json!(self.runtime_generation) } else { Value::Null },
        })
    }
}

pub fn dashboard_mutation_snapshot(
    root: &Path,
    session_id: &str,
) -> Result<SessionMutationSnapshot, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(SessionMutationSnapshot {
            session_id: session_id.to_owned(),
            exists: false,
            runtime_revision: 0,
            runtime_generation: None,
        });
    };
    if !has_table(&connection, "session_metadata")? {
        return Ok(SessionMutationSnapshot {
            session_id: session_id.to_owned(),
            exists: false,
            runtime_revision: 0,
            runtime_generation: None,
        });
    }
    let columns = table_columns(&connection, "session_metadata")?;
    if !columns.contains("session_id") {
        return Ok(SessionMutationSnapshot {
            session_id: session_id.to_owned(),
            exists: false,
            runtime_revision: 0,
            runtime_generation: None,
        });
    }
    let revision = if columns.contains("runtime_revision") {
        "COALESCE(runtime_revision, 0)"
    } else {
        "0"
    };
    let generation = if columns.contains("runtime_generation") {
        "runtime_generation"
    } else {
        "NULL"
    };
    let row: Option<(i64, Option<i64>)> = connection
        .query_row(
            &format!("SELECT {revision}, {generation} FROM session_metadata WHERE session_id = ?1"),
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((runtime_revision, runtime_generation)) => SessionMutationSnapshot {
            session_id: session_id.to_owned(),
            exists: true,
            runtime_revision,
            runtime_generation: Some(runtime_generation.unwrap_or(0)),
        },
        None => SessionMutationSnapshot {
            session_id: session_id.to_owned(),
            exists: false,
            runtime_revision: 0,
            runtime_generation: None,
        },
    })
}

pub fn dashboard_latest_descendant(
    root: &Path,
    session_id: &str,
) -> Result<Option<(String, Vec<String>)>, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(None);
    };
    let sessions = load_session_map(&connection)?;
    if !sessions.contains_key(session_id) {
        return Ok(None);
    }
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for session in sessions.values() {
        let Some(parent_id) = session.parent_session_id.as_deref() else {
            continue;
        };
        if session.source.as_deref() == Some("tool")
            || explicit_marker_matches(session.model_config.as_deref(), parent_id)
        {
            continue;
        }
        children
            .entry(parent_id.to_owned())
            .or_default()
            .push(session.id.clone());
    }
    for list in children.values_mut() {
        list.sort_by(|left, right| {
            let left_started = sessions
                .get(left)
                .and_then(|session| session.started_at)
                .unwrap_or(0.0);
            let right_started = sessions
                .get(right)
                .and_then(|session| session.started_at)
                .unwrap_or(0.0);
            right_started
                .total_cmp(&left_started)
                .then_with(|| left.cmp(right))
        });
    }
    let mut current = session_id.to_owned();
    let mut path = vec![session_id.to_owned()];
    let mut seen: HashSet<String> = HashSet::from([session_id.to_owned()]);
    while let Some(next) = children
        .get(&current)
        .and_then(|list| list.iter().find(|candidate| !seen.contains(*candidate)))
    {
        seen.insert(next.clone());
        path.push(next.clone());
        current = next.clone();
    }
    Ok(Some((current, path)))
}

// ---------------------------------------------------------------- search

#[derive(Clone, Debug, Default)]
pub struct DashboardSearchQuery {
    pub q: String,
    pub limit: usize,
    pub source: Option<String>,
    pub sources: Vec<String>,
    pub exclude_sources: Vec<String>,
}

fn csv_items(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn prefix_query(q: &str) -> String {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in q.trim().chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            current.push(ch);
        } else if ch.is_whitespace() && !in_quotes {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
        .into_iter()
        .map(|token| {
            if token.starts_with('"') && token.ends_with('"') || token.ends_with('*') {
                token
            } else {
                format!("{token}*")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn session_summary_payload(
    session: &DashboardSession,
    profile: &str,
    now: f64,
) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("id".to_owned(), json!(session.id));
    object.insert("source".to_owned(), json!(session.source));
    object.insert("model".to_owned(), json!(session.model));
    object.insert("title".to_owned(), json!(session.title));
    object.insert("started_at".to_owned(), json!(session.started_at));
    object.insert("ended_at".to_owned(), json!(session.ended_at));
    object.insert("last_active".to_owned(), json!(session.last_active));
    object.insert("is_active".to_owned(), json!(session.is_active(now)));
    object.insert(
        "message_count".to_owned(),
        json!(session.message_count.max(0)),
    );
    object.insert(
        "tool_call_count".to_owned(),
        json!(session.tool_call_count.max(0)),
    );
    object.insert(
        "input_tokens".to_owned(),
        json!(session.input_tokens.max(0)),
    );
    object.insert(
        "output_tokens".to_owned(),
        json!(session.output_tokens.max(0)),
    );
    object.insert("preview".to_owned(), json!(session.preview));
    object.insert(
        "parent_session_id".to_owned(),
        json!(session.parent_session_id),
    );
    object.insert("profile".to_owned(), json!(profile));
    object.insert("archived".to_owned(), json!(session.archived));
    object
}

pub fn dashboard_search_sessions(
    root: &Path,
    profile: &str,
    query: &DashboardSearchQuery,
) -> Result<Vec<Value>, DashboardSessionError> {
    let q = query.q.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let limit = query.limit.clamp(1, 100);
    let source_filter = query.source.clone().filter(|value| !value.is_empty());
    let source_list = csv_items(&query.sources);
    let include_sources: Vec<String> = if let Some(source) = source_filter {
        vec![source]
    } else {
        source_list
    };
    let exclude_list = csv_items(&query.exclude_sources);
    let Some(reader) = crate::SessionReader::open(root)? else {
        return Ok(Vec::new());
    };
    let Some(connection) = open_read_connection(root)? else {
        return Ok(Vec::new());
    };
    let summaries = load_session_map(&connection)?;
    let map: HashMap<String, DashboardSession> = summaries;
    let now_ts = now();

    let source_allowed = |session_id: &str| -> bool {
        let Some(session) = map.get(session_id) else {
            return include_sources.is_empty() && exclude_list.is_empty();
        };
        let include_ok = include_sources.is_empty()
            || session
                .source
                .as_deref()
                .is_some_and(|source| include_sources.iter().any(|wanted| wanted == source));
        let exclude_ok = !session
            .source
            .as_deref()
            .is_some_and(|source| exclude_list.iter().any(|excluded| excluded == source));
        include_ok && exclude_ok
    };

    let all_sessions: Vec<DashboardSession> = map.values().cloned().collect();
    let children = compression_children_map(&map);

    let mut seen: HashMap<String, Value> = HashMap::new();
    let mut seen_order: Vec<String> = Vec::new();

    let add_lineage_result = |raw_sid: &str,
                              mut payload: Map<String, Value>,
                              seen: &mut HashMap<String, Value>,
                              seen_order: &mut Vec<String>| {
        if raw_sid.is_empty() {
            return;
        }
        let ancestors = compression_ancestors(&map, raw_sid);
        let root = ancestors
            .first()
            .cloned()
            .unwrap_or_else(|| raw_sid.to_owned());
        if seen.contains_key(&root) || seen.len() >= limit {
            return;
        }
        let sid = compression_tip(&map, &children, raw_sid);
        payload.insert("session_id".to_owned(), json!(sid));
        payload.insert("lineage_root".to_owned(), json!(root));
        payload.insert("profile".to_owned(), json!(profile));
        payload.insert("is_default_profile".to_owned(), json!(profile == "default"));
        if let Some(session) = map.get(&sid) {
            payload.extend(session_summary_payload(session, profile, now_ts));
        } else {
            payload.insert("id".to_owned(), json!(sid));
        }
        seen_order.push(root.clone());
        seen.insert(root, Value::Object(payload));
    };

    // Direct ID matches first: exact, prefix, substring, then recency.
    let needle = q.to_lowercase();
    let mut id_matches: Vec<(u8, f64, DashboardSession)> = all_sessions
        .iter()
        .filter(|session| source_allowed(&session.id))
        .filter_map(|session| {
            let id_lower = session.id.to_lowercase();
            let root_lower = compression_ancestors(&map, &session.id)
                .first()
                .cloned()
                .unwrap_or_else(|| session.id.clone())
                .to_lowercase();
            let score = if id_lower == needle || root_lower == needle {
                0
            } else if id_lower.starts_with(&needle) || root_lower.starts_with(&needle) {
                1
            } else if id_lower.contains(&needle) || root_lower.contains(&needle) {
                2
            } else {
                return None;
            };
            Some((score, -session.last_active, session.clone()))
        })
        .collect();
    id_matches.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.total_cmp(&right.1))
            .then_with(|| left.2.id.cmp(&right.2.id))
    });
    for (_, _, session) in id_matches {
        let preview = first_user_preview(&connection, &session.id)?
            .unwrap_or_default()
            .trim()
            .to_owned();
        let snippet = if preview.is_empty() {
            format!("Session ID: {}", session.id)
        } else {
            preview
        };
        let mut payload = Map::new();
        payload.insert("snippet".to_owned(), json!(snippet));
        payload.insert("role".to_owned(), Value::Null);
        payload.insert("source".to_owned(), json!(session.source));
        payload.insert("model".to_owned(), json!(session.model));
        payload.insert("session_started".to_owned(), json!(session.started_at));
        payload.insert("last_active".to_owned(), json!(session.last_active));
        add_lineage_result(&session.id, payload, &mut seen, &mut seen_order);
    }

    // FTS message content matches.
    if seen.len() < limit {
        let options = crate::MessageSearchOptions {
            source_filter: (!include_sources.is_empty()).then(|| include_sources.clone()),
            exclude_sources: (!exclude_list.is_empty()).then(|| exclude_list.clone()),
            limit: (limit * 5).max(50),
            offset: 0,
            ..Default::default()
        };
        let query_text = prefix_query(q);
        let hits = reader.search_messages(&query_text, &options)?;
        for hit in hits {
            if seen.len() >= limit {
                break;
            }
            let mut payload = Map::new();
            payload.insert("snippet".to_owned(), json!(hit.snippet));
            payload.insert("role".to_owned(), json!(hit.role));
            payload.insert(
                "source".to_owned(),
                json!(
                    hit.source
                        .or_else(|| map.get(&hit.session_id).and_then(|s| s.source.clone()))
                ),
            );
            payload.insert(
                "model".to_owned(),
                json!(
                    hit.model
                        .or_else(|| map.get(&hit.session_id).and_then(|s| s.model.clone()))
                ),
            );
            payload.insert(
                "session_started".to_owned(),
                json!(
                    hit.session_started
                        .or_else(|| map.get(&hit.session_id).and_then(|s| s.started_at))
                ),
            );
            payload.insert("last_active".to_owned(), Value::Null);
            add_lineage_result(&hit.session_id, payload, &mut seen, &mut seen_order);
        }
    }

    // Title matches fill remaining slots.
    if seen.len() < limit {
        let needle = q.to_lowercase();
        let mut title_rows: Vec<DashboardSession> = all_sessions
            .iter()
            .filter(|session| source_allowed(&session.id))
            .filter(|session| {
                session
                    .title
                    .as_deref()
                    .is_some_and(|title| title.to_lowercase().contains(&needle))
            })
            .cloned()
            .collect();
        title_rows.sort_by(|left, right| right.last_active.total_cmp(&left.last_active));
        for session in title_rows {
            if seen.len() >= limit {
                break;
            }
            let preview = first_user_preview(&connection, &session.id)?
                .unwrap_or_default()
                .trim()
                .to_owned();
            let snippet = if preview.is_empty() {
                format!("Session title matched: {}", q.trim())
            } else {
                preview
            };
            let mut payload = Map::new();
            payload.insert("snippet".to_owned(), json!(snippet));
            payload.insert("role".to_owned(), Value::Null);
            payload.insert("source".to_owned(), json!(session.source));
            payload.insert("model".to_owned(), json!(session.model));
            payload.insert("session_started".to_owned(), json!(session.started_at));
            payload.insert("last_active".to_owned(), json!(session.last_active));
            add_lineage_result(&session.id, payload, &mut seen, &mut seen_order);
        }
    }

    Ok(seen_order
        .into_iter()
        .filter_map(|root| seen.remove(&root))
        .collect())
}

// ---------------------------------------------------------------- messages & timeline

#[derive(Clone, Debug)]
struct StoredRow {
    rowid: i64,
    session_id: String,
    payload: String,
    timestamp: Option<f64>,
    active: bool,
    compacted: bool,
    display_kind: Option<String>,
    message_uid: Option<String>,
}

fn message_select_columns(connection: &Connection) -> Result<String, rusqlite::Error> {
    let columns = table_columns(connection, "messages")?;
    let expr = |name: &str, fallback: &str| -> String {
        if columns.contains(name) {
            name.to_owned()
        } else {
            fallback.to_owned()
        }
    };
    Ok(format!(
        "rowid, session_id, payload, {}, {}, {}, {}, {}",
        expr("timestamp", "NULL"),
        expr("active", "1"),
        expr("compacted", "0"),
        expr("display_kind", "NULL"),
        expr("message_uid", "NULL")
    ))
}

fn load_message_rows(
    connection: &Connection,
    session_id: &str,
    include_inactive: bool,
) -> Result<Vec<StoredRow>, DashboardSessionError> {
    if !has_table(connection, "messages")? {
        return Ok(Vec::new());
    }
    let select = message_select_columns(connection)?;
    let mut statement = connection.prepare(&format!(
        "SELECT {select} FROM messages WHERE session_id = ?1 ORDER BY sequence ASC"
    ))?;
    let rows = statement
        .query_map([session_id], |row| {
            let rowid: i64 = row.get(0)?;
            let session_id: String = row.get(1)?;
            let payload: String = row.get(2)?;
            let timestamp = sql_f64(row.get::<_, SqlValue>(3).ok());
            let active_value = row.get::<_, SqlValue>(4).ok();
            let compacted_value = row.get::<_, SqlValue>(5).ok();
            let active = match active_value {
                None => true,
                Some(SqlValue::Null) => true,
                Some(value) => sql_bool(Some(value)),
            };
            let compacted = sql_bool(compacted_value);
            let display_kind = sql_text(row.get::<_, SqlValue>(6).ok());
            let message_uid = sql_text(row.get::<_, SqlValue>(7).ok());
            Ok(StoredRow {
                rowid,
                session_id,
                payload,
                timestamp,
                active,
                compacted,
                display_kind,
                message_uid,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|row| {
            // Display reads keep active + compaction-archived rows, not rewound (active=0,
            // compacted=0) rows, unless every row is requested.
            include_inactive || row.active || row.compacted
        })
        .collect())
}

fn payload_display_kind(payload: &str) -> Option<String> {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("display_kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

fn normalized_row_message(row: &StoredRow, tool_names: &mut HashMap<String, String>) -> Value {
    let mut message =
        normalize_stored_message(row.rowid, &row.session_id, &row.payload, tool_names);
    if let Some(object) = message.as_object_mut() {
        let timestamp = row
            .timestamp
            .or_else(|| object.get("timestamp").and_then(Value::as_f64));
        object.insert("timestamp".to_owned(), json!(timestamp));
        if let Some(kind) = row
            .display_kind
            .clone()
            .or_else(|| payload_display_kind(&row.payload))
            && !kind.is_empty()
        {
            object
                .entry("display_kind".to_owned())
                .or_insert(json!(kind));
        }
        object.insert("active".to_owned(), json!(if row.active { 1 } else { 0 }));
        object.insert(
            "compacted".to_owned(),
            json!(if row.compacted { 1 } else { 0 }),
        );
        object.insert("observed".to_owned(), json!(1));
    }
    message
}

#[derive(Clone, Debug)]
struct DisplayRow {
    row_id: i64,
    sort_id: i64,
    row: StoredRow,
}

fn display_rows(rows: Vec<StoredRow>) -> Vec<DisplayRow> {
    #[derive(Default)]
    struct Slot {
        sort_id: i64,
        row: Option<StoredRow>,
        preference: (bool, i64),
    }
    let mut groups: HashMap<String, Slot> = HashMap::new();
    for row in rows {
        let Ok(parsed) = serde_json::from_str::<Value>(&row.payload) else {
            let key = format!("raw:{}:{}", row.rowid, row.payload);
            groups.insert(
                key,
                Slot {
                    sort_id: row.rowid,
                    preference: (row.active, row.rowid),
                    row: Some(row),
                },
            );
            continue;
        };
        let raw_role = parsed.get("role").and_then(Value::as_str).unwrap_or("");
        let role = if raw_role == "assistant_tool_calls" {
            "assistant"
        } else {
            raw_role
        };
        let content = parsed.get("content").cloned().unwrap_or(Value::Null);
        let display_kind = row.display_kind.clone().or_else(|| {
            parsed
                .get("display_kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let summary = parsed
            .get("_compressed_summary")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || parsed
                .get("compressed_summary")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let identity_content = if role == "user" && summary {
            crate::session_projection::strip_handoff_content(&content).unwrap_or(content.clone())
        } else {
            content.clone()
        };
        let key = json!([
            role,
            identity_content,
            row.timestamp
                .or_else(|| parsed.get("timestamp").and_then(Value::as_f64)),
            parsed.get("tool_call_id"),
            parsed.get("tool_calls"),
            parsed.get("tool_name"),
            display_kind,
            row.message_uid,
        ])
        .to_string();
        let preference = (row.active, row.rowid);
        match groups.get_mut(&key) {
            Some(slot) => {
                slot.sort_id = slot.sort_id.min(row.rowid);
                if preference > slot.preference {
                    slot.preference = preference;
                    slot.row = Some(row);
                }
            }
            None => {
                groups.insert(
                    key,
                    Slot {
                        sort_id: row.rowid,
                        preference,
                        row: Some(row),
                    },
                );
            }
        }
    }
    let mut out: Vec<DisplayRow> = groups
        .into_values()
        .filter_map(|slot| {
            slot.row.map(|row| DisplayRow {
                row_id: row.rowid,
                sort_id: slot.sort_id,
                row,
            })
        })
        .collect();
    out.sort_by_key(|row| row.sort_id);
    out
}

fn resolve_timeline_target(
    sessions: &HashMap<String, DashboardSession>,
    session_id: &str,
    profile: &str,
) -> Result<String, DashboardSessionError> {
    let Some(session) = sessions.get(session_id) else {
        return Err(DashboardSessionError::NotFound);
    };
    if session
        .profile_name
        .as_deref()
        .is_some_and(|owner| !owner.is_empty() && owner != profile)
    {
        return Err(DashboardSessionError::NotFound);
    }
    let children = compression_children_map(sessions);
    let tip = compression_tip(sessions, &children, session_id);
    if let Some(tip_session) = sessions.get(&tip)
        && tip_session
            .profile_name
            .as_deref()
            .is_some_and(|owner| !owner.is_empty() && owner != profile)
    {
        return Err(DashboardSessionError::NotFound);
    }
    Ok(tip)
}

#[derive(Clone, Debug)]
pub struct DashboardTimelineEntry {
    pub row_id: i64,
    pub preview: String,
    pub timestamp: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct DashboardTimelinePage {
    pub session_id: String,
    pub profile: String,
    pub entries: Vec<DashboardTimelineEntry>,
    pub limit: usize,
    pub after_row_id: i64,
    pub returned: usize,
    pub total: usize,
    pub has_more: bool,
    pub next_cursor: Option<i64>,
}

impl DashboardTimelinePage {
    pub fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "profile": self.profile,
            "entries": self.entries.iter().map(|entry| json!({
                "row_id": entry.row_id,
                "preview": entry.preview,
                "timestamp": entry.timestamp,
            })).collect::<Vec<_>>(),
            "pagination": {
                "limit": self.limit,
                "after_row_id": self.after_row_id,
                "returned": self.returned,
                "total": self.total,
                "has_more": self.has_more,
                "next_cursor": self.next_cursor,
            },
        })
    }
}

pub fn dashboard_session_timeline(
    root: &Path,
    session_id: &str,
    profile: &str,
    limit: usize,
    after_row_id: i64,
) -> Result<DashboardTimelinePage, DashboardSessionError> {
    let limit = limit.clamp(1, 500);
    let Some(connection) = open_read_connection(root)? else {
        return Err(DashboardSessionError::NotFound);
    };
    let sessions = load_session_map(&connection)?;
    let resolved = resolve_timeline_target(&sessions, session_id, profile)?;
    let rows = load_message_rows(&connection, &resolved, false)?;
    let display = display_rows(rows);
    let mut tool_names = HashMap::new();
    let mut eligible: Vec<(i64, i64, DashboardTimelineEntry)> = Vec::new();
    for entry in display {
        let mut message = normalized_row_message(&entry.row, &mut tool_names);
        if let Some(object) = message.as_object_mut() {
            object.insert("session_id".to_owned(), json!(resolved));
        }
        let Some(preview) = timeline_prompt_preview(&message) else {
            continue;
        };
        let timestamp = entry
            .row
            .timestamp
            .or_else(|| message.get("timestamp").and_then(Value::as_f64));
        eligible.push((
            entry.sort_id,
            entry.row_id,
            DashboardTimelineEntry {
                row_id: entry.row_id,
                preview,
                timestamp,
            },
        ));
    }
    let total = eligible.len();
    let mut page: Vec<(i64, DashboardTimelineEntry)> = eligible
        .into_iter()
        .filter(|(sort_id, _, _)| *sort_id > after_row_id)
        .take(limit + 1)
        .map(|(sort_id, _, entry)| (sort_id, entry))
        .collect();
    let has_more = page.len() > limit;
    page.truncate(limit);
    let next_cursor = has_more
        .then(|| page.last().map(|(sort_id, _)| *sort_id))
        .flatten();
    let entries: Vec<DashboardTimelineEntry> = page.into_iter().map(|(_, entry)| entry).collect();
    let returned = entries.len();
    Ok(DashboardTimelinePage {
        session_id: resolved,
        profile: profile.to_owned(),
        entries,
        limit,
        after_row_id,
        returned,
        total,
        has_more,
        next_cursor,
    })
}

#[derive(Clone, Debug)]
pub struct DashboardAroundPage {
    pub session_id: String,
    pub profile: String,
    pub messages: Vec<Value>,
    pub row_id: i64,
    pub limit: usize,
    pub returned: usize,
    pub offset: usize,
    pub total: usize,
    pub has_older: bool,
    pub has_newer: bool,
}

impl DashboardAroundPage {
    pub fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "profile": self.profile,
            "messages": self.messages,
            "pagination": {
                "row_id": self.row_id,
                "limit": self.limit,
                "returned": self.returned,
                "order": "oldest",
                "offset": self.offset,
                "total": self.total,
                "has_older": self.has_older,
                "has_newer": self.has_newer,
            },
        })
    }
}

pub fn dashboard_session_messages_around(
    root: &Path,
    session_id: &str,
    profile: &str,
    row_id: i64,
    limit: usize,
) -> Result<DashboardAroundPage, DashboardSessionError> {
    let limit = limit.clamp(1, 120);
    let Some(connection) = open_read_connection(root)? else {
        return Err(DashboardSessionError::NotFound);
    };
    let sessions = load_session_map(&connection)?;
    let resolved = resolve_timeline_target(&sessions, session_id, profile)?;
    let rows = load_message_rows(&connection, &resolved, false)?;
    let display = display_rows(rows);
    let mut tool_names = HashMap::new();
    let mut anchor_sort: Option<i64> = None;
    for entry in &display {
        let mut message = normalized_row_message(&entry.row, &mut tool_names);
        if let Some(object) = message.as_object_mut() {
            object.insert("session_id".to_owned(), json!(resolved));
        }
        if entry.row_id == row_id && timeline_prompt_preview(&message).is_some() {
            anchor_sort = Some(entry.sort_id);
            break;
        }
    }
    let Some(anchor_sort) = anchor_sort else {
        return Err(DashboardSessionError::NotFound);
    };
    let total = display.len();
    let offset = display
        .iter()
        .filter(|entry| entry.sort_id < anchor_sort)
        .count();
    let page_rows: Vec<&DisplayRow> = display
        .iter()
        .filter(|entry| entry.sort_id >= anchor_sort)
        .take(limit)
        .collect();
    let mut tool_names = HashMap::new();
    let mut messages = Vec::with_capacity(page_rows.len());
    for entry in &page_rows {
        let mut message = normalized_row_message(&entry.row, &mut tool_names);
        message = project_message_for_display(&message, true);
        messages.push(message);
    }
    let returned = messages.len();
    Ok(DashboardAroundPage {
        session_id: resolved.clone(),
        profile: profile.to_owned(),
        messages,
        row_id,
        limit,
        returned,
        offset,
        total,
        has_older: offset > 0,
        has_newer: offset + returned < total,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn dashboard_session_messages(
    root: &Path,
    session_id: &str,
    profile: &str,
    limit: usize,
    offset: usize,
    order: Option<&str>,
    include_compacted: bool,
    latest_default: bool,
    inline_images: bool,
) -> Result<Option<crate::MessagePage>, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(None);
    };
    let sessions = load_session_map(&connection)?;
    let resolved = resolve_timeline_target(&sessions, session_id, profile)?;
    let chain = compression_chain_root_to_tip(&sessions, &resolved);
    let mut rows: Vec<StoredRow> = Vec::new();
    for segment in chain {
        let segment_rows = load_message_rows(&connection, &segment, false)?;
        for row in segment_rows {
            if !include_compacted && !row.active {
                continue;
            }
            rows.push(row);
        }
    }
    let order_text = order.unwrap_or(if latest_default { "latest" } else { "oldest" });
    let limit = limit.min(500);
    let selected: Vec<StoredRow> = if order_text == "latest" {
        let end = rows.len().saturating_sub(offset);
        let start = end.saturating_sub(limit);
        rows[start..end].to_vec()
    } else {
        rows.into_iter().skip(offset).take(limit).collect()
    };
    let mut tool_names = HashMap::new();
    let messages: Vec<Value> = selected
        .iter()
        .map(|row| normalized_row_message(row, &mut tool_names))
        .collect();
    let messages = project_messages_for_display(&messages, inline_images);
    Ok(Some(crate::MessagePage {
        session_id: resolved,
        messages,
        limit,
        offset,
        order: order_text.to_owned(),
    }))
}

/// One stored tool-result message containing a `/pull/` URL, oldest-first by storage order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrUrlHit {
    pub session_id: String,
    pub content: String,
}

/// Loose scan for tool results containing `/pull/` across the requested session ids
/// (mirrors upstream `find_pr_url_hits`): bounded chunks keep SQLite bind variables below its
/// ceiling; returns rows in ascending storage order so a later replacement PR wins.
pub fn find_pr_url_hits(
    root: &Path,
    session_ids: &[String],
) -> Result<Vec<PrUrlHit>, DashboardSessionError> {
    let ids: Vec<&str> = session_ids
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let Some(connection) = open_read_connection(root)? else {
        return Ok(Vec::new());
    };
    if !has_table(&connection, "messages")? {
        return Ok(Vec::new());
    }
    let columns = table_columns(&connection, "messages")?;
    let mut hits = Vec::new();
    for chunk in ids.chunks(900) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        if columns.contains("payload") {
            let order = if columns.contains("sequence") {
                "sequence"
            } else {
                "rowid"
            };
            let sql = format!(
                "SELECT session_id, payload FROM messages \
                 WHERE session_id IN ({placeholders}) AND payload LIKE '%/pull/%' \
                 ORDER BY {order} ASC"
            );
            let mut statement = connection.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(chunk.iter().copied()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (session_id, payload) = row?;
                let Ok(value) = serde_json::from_str::<Value>(&payload) else {
                    continue;
                };
                if value.get("role").and_then(Value::as_str) != Some("tool") {
                    continue;
                }
                if let Some(content) = value.get("content").and_then(Value::as_str) {
                    hits.push(PrUrlHit {
                        session_id,
                        content: content.to_owned(),
                    });
                }
            }
        } else if columns.contains("role") && columns.contains("content") {
            let sql = format!(
                "SELECT session_id, content FROM messages \
                 WHERE session_id IN ({placeholders}) AND role = 'tool' AND content LIKE '%/pull/%' \
                 ORDER BY rowid ASC"
            );
            let mut statement = connection.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(chunk.iter().copied()), |row| {
                Ok(PrUrlHit {
                    session_id: row.get(0)?,
                    content: row.get(1)?,
                })
            })?;
            for row in rows {
                hits.push(row?);
            }
        }
    }
    Ok(hits)
}

// ---------------------------------------------------------------- mutation receipts & leases

#[derive(Clone, Debug)]
pub struct ReceiptIdentity {
    pub request_id: String,
    pub expected_revision: i64,
    pub expected_generation: Option<i64>,
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let fields = entries
                .into_iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{fields}}}")
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn receipt_key(session_id: &str, request_id: &str) -> String {
    sha256_hex(
        canonical_json(&json!({"session_id": session_id, "request_id": request_id})).as_bytes(),
    )
}

fn receipt_digest(
    operation: &str,
    payload: &Value,
    expected_revision: i64,
    expected_generation: Option<i64>,
) -> String {
    let mut fingerprint = json!({
        "operation": operation,
        "payload": payload,
        "expected_revision": expected_revision,
    });
    if let Some(generation) = expected_generation
        && let Some(object) = fingerprint.as_object_mut()
    {
        object.insert("expected_generation".to_owned(), json!(generation));
    }
    sha256_hex(canonical_json(&fingerprint).as_bytes())
}

fn validate_receipt(receipt: &ReceiptIdentity) -> Result<(), DashboardSessionError> {
    if receipt.request_id.trim().is_empty()
        || receipt.request_id.chars().count() > 1024
        || receipt.expected_revision < 0
        || receipt
            .expected_generation
            .is_some_and(|generation| generation < 0)
    {
        return Err(DashboardSessionError::InvalidParams(
            "invalid mutation identity".to_owned(),
        ));
    }
    Ok(())
}

fn check_receipt(
    connection: &Connection,
    session_id: &str,
    receipt: &ReceiptIdentity,
    digest: &str,
    epoch: i64,
) -> Result<Option<Value>, DashboardSessionError> {
    let key = receipt_key(session_id, &receipt.request_id);
    let row: Option<(String, String, i64)> = connection
        .query_row(
            "SELECT digest, result_json, COALESCE(epoch, 0) FROM session_mutation_receipts WHERE receipt_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match row {
        None => Ok(None),
        Some((_stored_digest, _result_json, stored_epoch)) if stored_epoch != epoch => {
            Err(DashboardSessionError::StaleEpoch)
        }
        Some((stored_digest, result_json, _)) if stored_digest == digest => {
            let result = serde_json::from_str::<Value>(&result_json)
                .map_err(|error| DashboardSessionError::Store(error.to_string()))?;
            Ok(Some(result))
        }
        Some(_) => Err(DashboardSessionError::AdmissionConflict),
    }
}

fn store_receipt(
    connection: &Connection,
    session_id: &str,
    receipt: &ReceiptIdentity,
    digest: &str,
    result: &Value,
    epoch: i64,
) -> Result<(), DashboardSessionError> {
    connection.execute(
        "INSERT OR REPLACE INTO session_mutation_receipts(receipt_key, session_id, request_id, digest, result_json, created_at, epoch)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            receipt_key(session_id, &receipt.request_id),
            session_id,
            receipt.request_id,
            digest,
            result.to_string(),
            now(),
            epoch
        ],
    )?;
    Ok(())
}

fn session_counters(
    connection: &Connection,
    session_id: &str,
) -> Result<Option<(i64, Option<i64>)>, DashboardSessionError> {
    if !has_table(connection, "session_metadata")? {
        return Ok(None);
    }
    let columns = table_columns(connection, "session_metadata")?;
    if !columns.contains("session_id") {
        return Ok(None);
    }
    let revision = if columns.contains("runtime_revision") {
        "COALESCE(runtime_revision, 0)"
    } else {
        "0"
    };
    let generation = if columns.contains("runtime_generation") {
        "runtime_generation"
    } else {
        "NULL"
    };
    let row: Option<(i64, Option<i64>)> = connection
        .query_row(
            &format!("SELECT {revision}, {generation} FROM session_metadata WHERE session_id = ?1"),
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// A held turn lease; dropping it releases the guard even when a turn unwinds.
pub struct SessionLease {
    root: PathBuf,
    session_id: String,
    lease_id: String,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if let Ok(connection) = write_connection(&self.root) {
            let _ = connection.execute(
                "DELETE FROM session_leases WHERE session_id = ?1 AND lease_id = ?2",
                params![self.session_id, self.lease_id],
            );
        }
    }
}

pub fn acquire_session_lease(
    root: &Path,
    session_id: &str,
) -> Result<SessionLease, DashboardSessionError> {
    let connection = write_connection(root)?;
    let acquired = now();
    connection.execute(
        "DELETE FROM session_leases WHERE expires_at <= ?1",
        [acquired],
    )?;
    let lease_id = uuid::Uuid::new_v4().simple().to_string();
    connection.execute(
        "INSERT INTO session_leases(session_id, lease_id, owner_pid, acquired_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            session_id,
            lease_id,
            i64::from(std::process::id()),
            acquired,
            acquired + TURN_LEASE_TTL_SECONDS
        ],
    )?;
    Ok(SessionLease {
        root: root.to_path_buf(),
        session_id: session_id.to_owned(),
        lease_id,
    })
}

fn active_lease_ids(connection: &Connection) -> Result<HashSet<String>, DashboardSessionError> {
    if !has_table(connection, "session_leases")? {
        return Ok(HashSet::new());
    }
    let now_ts = now();
    let mut statement = connection
        .prepare("SELECT DISTINCT session_id FROM session_leases WHERE expires_at > ?1")?;
    let rows = statement
        .query_map([now_ts], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(rows)
}

/// Advance the profile store's authority epoch (a new owner/takeover) and return the new value.
pub fn begin_runtime_epoch(root: &Path, instance_id: &str) -> Result<i64, DashboardSessionError> {
    let connection = write_connection(root)?;
    connection.execute(
        "INSERT INTO runtime_epoch(singleton, epoch, instance_id) VALUES (1, 1, ?1) \
         ON CONFLICT(singleton) DO UPDATE SET epoch = runtime_epoch.epoch + 1, \
         instance_id = excluded.instance_id",
        [instance_id],
    )?;
    let epoch: i64 = connection.query_row(
        "SELECT epoch FROM runtime_epoch WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(epoch)
}

/// The stored authority epoch, or `None` before the first [`begin_runtime_epoch`].
pub fn current_runtime_epoch(root: &Path) -> Result<Option<i64>, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(None);
    };
    if !has_table(&connection, "runtime_epoch")? {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT epoch FROM runtime_epoch WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

fn runtime_epoch(connection: &Connection) -> Result<i64, DashboardSessionError> {
    if !has_table(connection, "runtime_epoch")? {
        return Ok(0);
    }
    Ok(connection
        .query_row(
            "SELECT epoch FROM runtime_epoch WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

// ---------------------------------------------------------------- receipted patch/delete

#[derive(Clone, Debug, Default)]
pub struct DashboardPatch {
    pub title: Option<Option<String>>,
    pub end_reason: Option<String>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub hidden: Option<bool>,
    pub read: Option<bool>,
}

impl DashboardPatch {
    fn payload(&self) -> Value {
        let mut object = Map::new();
        if let Some(title) = &self.title {
            object.insert("title".to_owned(), json!(title));
        }
        if let Some(end_reason) = &self.end_reason {
            object.insert("end_reason".to_owned(), json!(end_reason));
        }
        if let Some(pinned) = self.pinned {
            object.insert("pinned".to_owned(), json!(pinned));
        }
        if let Some(archived) = self.archived {
            object.insert("archived".to_owned(), json!(archived));
        }
        if let Some(hidden) = self.hidden {
            object.insert("hidden".to_owned(), json!(hidden));
        }
        if let Some(read) = self.read {
            object.insert("unread".to_owned(), json!(!read));
        }
        Value::Object(object)
    }
}

pub fn dashboard_patch_session(
    root: &Path,
    session_id: &str,
    patch: &DashboardPatch,
    receipt: Option<&ReceiptIdentity>,
) -> Result<Value, DashboardSessionError> {
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let epoch = runtime_epoch(&transaction)?;
    let digest = receipt.as_ref().map(|identity| {
        receipt_digest(
            "sidebar",
            &patch.payload(),
            identity.expected_revision,
            identity.expected_generation,
        )
    });
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        validate_receipt(identity)?;
        if let Some(result) = check_receipt(&transaction, session_id, identity, digest, epoch)? {
            transaction.commit()?;
            return Ok(result);
        }
    }
    let existing = crate::session_resources::load_session(&transaction, session_id)
        .map_err(map_resource_error)?
        .ok_or(DashboardSessionError::NotFound)?;
    let counters = session_counters(&transaction, session_id)?;
    let existing_revision = counters.as_ref().map(|c| c.0).unwrap_or(0);
    let existing_generation = counters.as_ref().map(|c| c.1.unwrap_or(0));
    if let Some(identity) = receipt {
        if identity.expected_revision != existing_revision {
            return Err(DashboardSessionError::RevisionConflict);
        }
        if let Some(expected) = identity.expected_generation
            && existing_generation != Some(expected)
        {
            return Err(DashboardSessionError::StaleGeneration);
        }
    }
    let existing_title = existing.title.clone();
    let title = match &patch.title {
        Some(Some(title)) => sanitize_title(title).map_err(map_resource_error)?,
        Some(None) => None,
        None => existing.title.clone(),
    };
    if let Some(title) = title.as_deref()
        && Some(title) != existing_title.as_deref()
    {
        crate::session_resources::resolve_title_conflict(&transaction, session_id, title)
            .map_err(map_resource_error)?;
    }
    let archived = patch.archived.unwrap_or(existing.archived);
    let mut hidden = patch.hidden.unwrap_or(existing.hidden);
    let pinned = patch.pinned.unwrap_or(existing.pinned);
    if patch.pinned == Some(true) {
        hidden = false;
    }
    let ended_at_update = match patch.end_reason.as_deref() {
        Some(reason) if !reason.trim().is_empty() => Some(now()),
        _ => None,
    };
    let end_reason = match patch.end_reason.as_deref() {
        Some(reason) if !reason.trim().is_empty() => Some(reason.to_owned()),
        _ => existing.end_reason.clone(),
    };
    let last_read_update = patch.read.map(|read| if read { Some(now()) } else { None });
    transaction.execute(
        "UPDATE session_metadata SET title = ?2, archived = ?3, hidden = ?4, pinned = ?5, \
         end_reason = ?6, ended_at = COALESCE(?7, ended_at), \
         last_read_at = CASE WHEN ?8 THEN ?9 ELSE last_read_at END, \
         runtime_revision = COALESCE(runtime_revision, 0) + 1 \
         WHERE session_id = ?1",
        params![
            session_id,
            title,
            if archived { 1 } else { 0 },
            if hidden { 1 } else { 0 },
            if pinned { 1 } else { 0 },
            end_reason,
            ended_at_update,
            last_read_update.is_some(),
            last_read_update.flatten(),
        ],
    )?;
    let updated = crate::session_resources::load_session(&transaction, session_id)
        .map_err(map_resource_error)?
        .ok_or(DashboardSessionError::NotFound)?;
    let revision = existing_revision + 1;
    let execution_generation = existing_generation;
    let mut result = json!({
        "object": "hermes.session",
        "session": updated.to_json(),
        "ok": true,
        "session_id": session_id,
        "id": session_id,
        "revision": revision,
        "execution_generation": execution_generation,
        "authority_epoch": epoch,
        "operation": "sidebar",
        "title": updated.title,
        "archived": updated.archived,
        "hidden": updated.hidden,
        "pinned": updated.pinned,
        "unread": patch.read.map(|read| !read).unwrap_or(false),
    });
    if let Some(object) = result.as_object_mut() {
        if let Some(end_reason) = &updated.end_reason {
            object.insert("end_reason".to_owned(), json!(end_reason));
        }
        if let Some(end_reason) = patch
            .end_reason
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            object.insert("end_reason".to_owned(), json!(end_reason));
        }
        if let Some(read) = patch.read {
            object.insert("unread".to_owned(), json!(!read));
        }
    }
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        store_receipt(&transaction, session_id, identity, digest, &result, epoch)?;
    }
    transaction.commit()?;
    Ok(result)
}

fn delete_tables(connection: &Connection, ids: &[String]) -> Result<(), DashboardSessionError> {
    for id in ids {
        for table in [
            "messages",
            "compactions",
            "compaction_guards",
            "started_tools",
            "session_metadata",
            "session_model_usage",
        ] {
            if !has_table(connection, table)? {
                continue;
            }
            if table == "started_tools" && !table_columns(connection, table)?.contains("session_id")
            {
                continue;
            }
            if table == "compaction_guards"
                && !table_columns(connection, table)?.contains("session_id")
            {
                continue;
            }
            if let Err(error) =
                connection.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [id])
            {
                let message = error.to_string();
                if !message.contains("no such column") {
                    return Err(error.into());
                }
            }
        }
        if has_table(connection, "session_metadata")? {
            connection.execute(
                "UPDATE session_metadata SET parent_session_id = NULL, \
                 runtime_revision = COALESCE(runtime_revision, 0) + 1 \
                 WHERE parent_session_id = ?1",
                [id],
            )?;
        }
        connection.execute(
            "INSERT INTO session_tombstones(session_id, retired_at) VALUES (?1, ?2) \
             ON CONFLICT(session_id) DO UPDATE SET retired_at = excluded.retired_at",
            params![id, now()],
        )?;
    }
    if has_table(connection, "session_metadata")? {
        for id in ids {
            connection.execute(
                "UPDATE session_metadata SET parent_session_id = NULL WHERE parent_session_id = ?1",
                [id],
            )?;
        }
    }
    Ok(())
}

pub fn dashboard_delete_session(
    root: &Path,
    session_id: &str,
    receipt: Option<&ReceiptIdentity>,
) -> Result<Value, DashboardSessionError> {
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let epoch = runtime_epoch(&transaction)?;
    let payload = json!({});
    let digest = receipt.as_ref().map(|identity| {
        receipt_digest(
            "delete",
            &payload,
            identity.expected_revision,
            identity.expected_generation,
        )
    });
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        validate_receipt(identity)?;
        if let Some(result) = check_receipt(&transaction, session_id, identity, digest, epoch)? {
            transaction.commit()?;
            return Ok(result);
        }
    }
    let sessions = load_session_map(&transaction)?;
    let Some(existing) = sessions.get(session_id) else {
        let result = json!({
            "ok": true,
            "already_absent": true,
            "session_id": session_id,
            "id": session_id,
            "authority_epoch": epoch,
        });
        if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
            store_receipt(&transaction, session_id, identity, digest, &result, epoch)?;
        }
        transaction.commit()?;
        return Ok(result);
    };
    let counters = session_counters(&transaction, session_id)?;
    let existing_revision = counters
        .as_ref()
        .map(|c| c.0)
        .unwrap_or(existing.runtime_revision);
    let existing_generation = counters
        .as_ref()
        .and_then(|c| c.1)
        .or(existing.runtime_generation);
    if let Some(identity) = receipt {
        if identity.expected_revision != existing_revision {
            return Err(DashboardSessionError::RevisionConflict);
        }
        if let Some(expected) = identity.expected_generation
            && existing_generation != Some(expected)
        {
            return Err(DashboardSessionError::StaleGeneration);
        }
    }
    let targets = delete_targets(&sessions, session_id);
    let leases = active_lease_ids(&transaction)?;
    let guarded: Vec<String> = targets
        .iter()
        .filter(|id| leases.contains(*id))
        .cloned()
        .collect();
    if !guarded.is_empty() {
        return Err(DashboardSessionError::Busy(guarded));
    }
    delete_tables(&transaction, &targets)?;
    let revision = existing_revision + 1;
    let result = json!({
        "ok": true,
        "object": "hermes.session.deleted",
        "id": session_id,
        "session_id": session_id,
        "deleted": true,
        "deleted_ids": targets,
        "revision": revision,
        "execution_generation": existing_generation,
        "authority_epoch": epoch,
        "operation": "delete",
    });
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        store_receipt(&transaction, session_id, identity, digest, &result, epoch)?;
    }
    transaction.commit()?;
    Ok(result)
}

fn map_resource_error(error: crate::SessionResourceError) -> DashboardSessionError {
    match error {
        crate::SessionResourceError::NotFound => DashboardSessionError::NotFound,
        crate::SessionResourceError::Exists(id) => DashboardSessionError::Exists(id),
        crate::SessionResourceError::Deleted(id) => DashboardSessionError::Deleted(id),
        crate::SessionResourceError::TitleConflict(_, _) => {
            DashboardSessionError::InvalidTitle(error.to_string())
        }
        crate::SessionResourceError::InvalidTitle(message) => {
            DashboardSessionError::InvalidTitle(message)
        }
        crate::SessionResourceError::Invalid(message) => {
            DashboardSessionError::InvalidParams(message)
        }
        crate::SessionResourceError::Store(message) => DashboardSessionError::Store(message),
    }
}

// ---------------------------------------------------------------- bulk delete / empty / prune

#[derive(Clone, Debug)]
pub struct BulkDeleteOutcome {
    pub deleted: usize,
    pub skipped_active: Vec<String>,
    pub deleted_ids: Vec<String>,
}

pub fn dashboard_bulk_delete(
    root: &Path,
    ids: &[String],
) -> Result<BulkDeleteOutcome, DashboardSessionError> {
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sessions = load_session_map(&transaction)?;
    let leases = active_lease_ids(&transaction)?;
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for id in ids {
        let id = id.trim();
        if !id.is_empty() && seen.insert(id.to_owned()) {
            unique.push(id.to_owned());
        }
    }
    let mut deleted = 0usize;
    let mut skipped_active = Vec::new();
    let mut deleted_ids = Vec::new();
    for selected in unique {
        if !sessions.contains_key(&selected) {
            continue;
        }
        let targets = delete_targets(&sessions, &selected);
        if targets.iter().any(|id| leases.contains(id)) {
            skipped_active.push(selected);
            continue;
        }
        delete_tables(&transaction, &targets)?;
        deleted += 1;
        for id in targets {
            if !deleted_ids.contains(&id) {
                deleted_ids.push(id);
            }
        }
    }
    transaction.commit()?;
    Ok(BulkDeleteOutcome {
        deleted,
        skipped_active,
        deleted_ids,
    })
}

pub fn count_empty_sessions(root: &Path) -> Result<usize, DashboardSessionError> {
    let Some(connection) = open_read_connection(root)? else {
        return Ok(0);
    };
    if !has_table(&connection, "session_metadata")? {
        return Ok(0);
    }
    let columns = table_columns(&connection, "session_metadata")?;
    if !columns.contains("ended_at") || !columns.contains("archived") {
        return Ok(0);
    }
    let message_count = if columns.contains("message_count") {
        "COALESCE(message_count, 0) = 0"
    } else {
        "1 = 1"
    };
    let count: i64 = connection.query_row(
        &format!(
            "SELECT COUNT(*) FROM session_metadata sm WHERE {message_count} \
             AND ended_at IS NOT NULL AND COALESCE(archived, 0) = 0 \
             AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = sm.session_id)"
        ),
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

pub fn delete_empty_sessions(root: &Path) -> Result<Vec<String>, DashboardSessionError> {
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let columns = table_columns(&transaction, "session_metadata")?;
    let message_count = if columns.contains("message_count") {
        "COALESCE(message_count, 0) = 0"
    } else {
        "1 = 1"
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT session_id FROM session_metadata sm WHERE {message_count} \
         AND ended_at IS NOT NULL AND COALESCE(archived, 0) = 0 \
         AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = sm.session_id)"
    ))?;
    let candidates = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let leases = active_lease_ids(&transaction)?;
    let removable: Vec<String> = candidates
        .into_iter()
        .filter(|id| !leases.contains(id))
        .collect();
    if removable.is_empty() {
        transaction.commit()?;
        return Ok(Vec::new());
    }
    delete_tables(&transaction, &removable)?;
    transaction.commit()?;
    Ok(removable)
}

#[derive(Clone, Debug, Default)]
pub struct DashboardPruneQuery {
    pub older_than_days: Option<f64>,
    pub source: Option<String>,
    pub started_before: Option<f64>,
    pub started_after: Option<f64>,
    pub last_active_before: Option<f64>,
    pub last_active_after: Option<f64>,
    pub archived: Option<bool>,
    pub include_pinned: bool,
    pub lineage_tips_only: bool,
    pub title_like: Option<String>,
    pub end_reason: Option<String>,
    pub cwd_prefix: Option<String>,
    pub min_messages: Option<i64>,
    pub max_messages: Option<i64>,
    pub model_like: Option<String>,
    pub provider: Option<String>,
    pub user_id: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub branch_like: Option<String>,
    pub min_tokens: Option<i64>,
    pub max_tokens: Option<i64>,
    pub min_cost: Option<f64>,
    pub max_cost: Option<f64>,
    pub min_tool_calls: Option<i64>,
    pub max_tool_calls: Option<i64>,
    pub include_archived: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug)]
pub struct PruneOutcome {
    pub response: Value,
    pub deleted_ids: Vec<String>,
}

fn nonempty(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn contains_ci(haystack: Option<&str>, needle: &str) -> bool {
    haystack
        .unwrap_or("")
        .to_lowercase()
        .contains(&needle.to_lowercase())
}

fn prune_filter_match(
    session: &DashboardSession,
    query: &DashboardPruneQuery,
    now_ts: f64,
) -> bool {
    if !query.include_archived && session.archived {
        return false;
    }
    if session.pinned && !query.include_pinned {
        return false;
    }
    if let Some(archived) = query.archived
        && session.archived != archived
    {
        return false;
    }
    if let Some(bound) = query.last_active_before
        && session.last_active >= bound
    {
        return false;
    }
    if let Some(bound) = query.last_active_after
        && session.last_active < bound
    {
        return false;
    }
    if let Some(days) = query.older_than_days
        && session.last_active >= now_ts - days * 86_400.0
    {
        return false;
    }
    if let Some(source) = nonempty(&query.source)
        && session.source.as_deref() != Some(source)
    {
        return false;
    }
    if let Some(bound) = query.started_before
        && !session.started_at.is_some_and(|started| started < bound)
    {
        return false;
    }
    if let Some(bound) = query.started_after
        && !session.started_at.is_some_and(|started| started >= bound)
    {
        return false;
    }
    if let Some(needle) = nonempty(&query.title_like)
        && !contains_ci(session.title.as_deref(), needle)
    {
        return false;
    }
    if let Some(end_reason) = nonempty(&query.end_reason)
        && session.end_reason.as_deref() != Some(end_reason)
    {
        return false;
    }
    if let Some(prefix) = nonempty(&query.cwd_prefix)
        && !cwd_prefix_matches(session.cwd.as_deref(), prefix)
    {
        return false;
    }
    if let Some(minimum) = query.min_messages
        && session.message_count < minimum
    {
        return false;
    }
    if let Some(maximum) = query.max_messages
        && session.message_count > maximum
    {
        return false;
    }
    if let Some(needle) = nonempty(&query.model_like)
        && !contains_ci(session.model.as_deref(), needle)
    {
        return false;
    }
    if let Some(provider) = nonempty(&query.provider)
        && !session
            .billing_provider
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case(provider))
    {
        return false;
    }
    if let Some(user_id) = nonempty(&query.user_id)
        && session.user_id.as_deref() != Some(user_id)
    {
        return false;
    }
    if let Some(chat_id) = nonempty(&query.chat_id)
        && session.chat_id.as_deref() != Some(chat_id)
    {
        return false;
    }
    if let Some(chat_type) = nonempty(&query.chat_type)
        && session.chat_type.as_deref() != Some(chat_type)
    {
        return false;
    }
    if let Some(needle) = nonempty(&query.branch_like)
        && !contains_ci(session.git_branch.as_deref(), needle)
    {
        return false;
    }
    let tokens = session.input_tokens.saturating_add(session.output_tokens);
    if let Some(minimum) = query.min_tokens
        && tokens < minimum
    {
        return false;
    }
    if let Some(maximum) = query.max_tokens
        && tokens > maximum
    {
        return false;
    }
    let cost = session
        .actual_cost_usd
        .or(session.estimated_cost_usd)
        .unwrap_or(0.0);
    if let Some(minimum) = query.min_cost
        && cost < minimum
    {
        return false;
    }
    if let Some(maximum) = query.max_cost
        && cost > maximum
    {
        return false;
    }
    if let Some(minimum) = query.min_tool_calls
        && session.tool_call_count < minimum
    {
        return false;
    }
    if let Some(maximum) = query.max_tool_calls
        && session.tool_call_count > maximum
    {
        return false;
    }
    true
}

fn prune_kept_ancestors(
    sessions: &HashMap<String, DashboardSession>,
    selected: &HashSet<String>,
) -> HashSet<String> {
    let mut kept = HashSet::new();
    for session in sessions.values() {
        if selected.contains(&session.id) {
            continue;
        }
        let mut current = session;
        while let Some(parent_id) = current.parent_session_id.as_deref() {
            let Some(parent) = sessions.get(parent_id) else {
                break;
            };
            if !is_compression_edge(parent, current) {
                break;
            }
            if !kept.insert(parent.id.clone()) {
                break;
            }
            current = parent;
        }
    }
    kept
}

pub fn dashboard_prune_sessions(
    root: &Path,
    query: &DashboardPruneQuery,
) -> Result<PruneOutcome, DashboardSessionError> {
    if query.dry_run {
        let Some(connection) = open_read_connection(root)? else {
            return Ok(PruneOutcome {
                response: json!({
                    "ok": true,
                    "removed": 0,
                    "matched": 0,
                    "skipped_open": 0,
                    "oldest_last_active": null,
                    "newest_last_active": null,
                    "oldest_started_at": null,
                    "newest_started_at": null,
                    "sessions": [],
                }),
                deleted_ids: Vec::new(),
            });
        };
        let sessions_map = load_session_map(&connection)?;
        let now_ts = now();
        let skipped_open = sessions_map
            .values()
            .filter(|session| {
                session.ended_at.is_none() && prune_filter_match(session, query, now_ts)
            })
            .count();
        let mut matched: Vec<DashboardSession> = sessions_map
            .values()
            .filter(|session| session.ended_at.is_some())
            .filter(|session| prune_filter_match(session, query, now_ts))
            .cloned()
            .collect();
        // Whole-lineage rule: an ancestor stays while any continuation is not selected.
        let selected: HashSet<String> = matched.iter().map(|session| session.id.clone()).collect();
        let kept_ancestors = prune_kept_ancestors(&sessions_map, &selected);
        matched.retain(|session| !kept_ancestors.contains(&session.id));
        matched.sort_by(|left, right| {
            left.last_active
                .total_cmp(&right.last_active)
                .then_with(|| {
                    left.started_at
                        .unwrap_or(0.0)
                        .total_cmp(&right.started_at.unwrap_or(0.0))
                })
        });
        let oldest_last_active = matched.first().map(|session| session.last_active);
        let newest_last_active = matched.last().map(|session| session.last_active);
        let oldest_started_at = matched
            .iter()
            .filter_map(|s| s.started_at)
            .min_by(f64::total_cmp);
        let newest_started_at = matched
            .iter()
            .filter_map(|s| s.started_at)
            .max_by(f64::total_cmp);
        let rows: Vec<Value> = matched
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "source": session.source,
                    "title": session.title,
                    "model": session.model,
                    "started_at": session.started_at,
                    "last_active": session.last_active,
                    "message_count": session.message_count,
                })
            })
            .collect();
        return Ok(PruneOutcome {
            response: json!({
                "ok": true,
                "removed": 0,
                "matched": matched.len(),
                "skipped_open": skipped_open,
                "oldest_last_active": oldest_last_active,
                "newest_last_active": newest_last_active,
                "oldest_started_at": oldest_started_at,
                "newest_started_at": newest_started_at,
                "sessions": rows,
            }),
            deleted_ids: Vec::new(),
        });
    }
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sessions_map = load_session_map(&transaction)?;
    let now_ts = now();
    let skipped_open = sessions_map
        .values()
        .filter(|session| session.ended_at.is_none() && prune_filter_match(session, query, now_ts))
        .count();
    let mut candidates: Vec<DashboardSession> = sessions_map
        .values()
        .filter(|session| session.ended_at.is_some())
        .filter(|session| prune_filter_match(session, query, now_ts))
        .cloned()
        .collect();
    let selected: HashSet<String> = candidates
        .iter()
        .map(|session| session.id.clone())
        .collect();
    let kept_ancestors = prune_kept_ancestors(&sessions_map, &selected);
    candidates.retain(|session| !kept_ancestors.contains(&session.id));
    let leases = active_lease_ids(&transaction)?;
    let removable_ids: Vec<String> = candidates
        .iter()
        .filter(|session| !leases.contains(&session.id))
        .map(|session| session.id.clone())
        .collect();
    delete_tables(&transaction, &removable_ids)?;
    transaction.commit()?;
    Ok(PruneOutcome {
        response: json!({
            "ok": true,
            "removed": removable_ids.len(),
            "skipped_open": skipped_open,
        }),
        deleted_ids: removable_ids,
    })
}

pub fn dashboard_owner_backfill(root: &Path, stamp: &str) -> Result<u64, DashboardSessionError> {
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = transaction.execute(
        "UPDATE session_metadata SET profile_name = ?1 WHERE profile_name IS NULL OR profile_name = ''",
        [stamp],
    )?;
    transaction.commit()?;
    Ok(changed as u64)
}

// ---------------------------------------------------------------- import

fn non_finite_path(value: &Value, path: &str) -> Option<String> {
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|number| !number.is_finite())
            .map(|_| path.to_owned()),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, item)| non_finite_path(item, &format!("{path}[{index}]"))),
        Value::Object(map) => map
            .iter()
            .find_map(|(key, item)| non_finite_path(item, &format!("{path}.{key}"))),
        _ => None,
    }
}

fn text_or_none(value: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{field} must be a string")),
    }
}

fn int_or_none(value: Option<&Value>, field: &str) -> Result<Option<i64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                Ok(Some(value))
            } else if number.as_u64().is_some() {
                Err(format!("{field} is outside SQLite's integer range"))
            } else if let Some(value) = number.as_f64() {
                if !value.is_finite() {
                    Err(format!("non-finite number at {field}"))
                } else {
                    Ok(Some(value as i64))
                }
            } else {
                Err(format!("{field} must be an integer"))
            }
        }
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("{field} must be an integer")),
        Some(Value::Bool(true)) => Ok(Some(1)),
        Some(Value::Bool(false)) => Ok(Some(0)),
        Some(_) => Err(format!("{field} must be an integer")),
    }
}

fn valid_unix_timestamp(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (number.is_finite() && (0.0..=STORED_EPOCH_MAX).contains(&number)).then_some(number)
}

fn flag_coerce(value: Option<&Value>) -> i64 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(flag)) => i64::from(*flag),
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                i64::from(value != 0)
            } else if let Some(value) = number.as_f64() {
                i64::from(value != 0.0)
            } else {
                0
            }
        }
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map(|value| i64::from(value != 0))
            .unwrap_or(0),
        _ => 0,
    }
}

fn validate_import_message(message: &Value, index: usize) -> Result<(), String> {
    let Some(object) = message.as_object() else {
        return Err("messages must contain only objects".to_owned());
    };
    let role = object.get("role");
    if !role
        .and_then(Value::as_str)
        .is_some_and(|role| !role.is_empty())
    {
        return Err(format!("messages[{index}].role must be a non-empty string"));
    }
    for field in [
        "tool_call_id",
        "tool_name",
        "effect_disposition",
        "finish_reason",
        "reasoning",
        "reasoning_content",
        "platform_message_id",
        "message_id",
    ] {
        text_or_none(object.get(field), field)?;
    }
    int_or_none(object.get("token_count"), "token_count")?;
    if let Some(value) = object.get("timestamp").filter(|value| !value.is_null())
        && valid_unix_timestamp(value).is_none()
    {
        return Err(format!(
            "session.messages[{index}].timestamp must be a supported Unix timestamp"
        ));
    }
    let message_path = format!("session.messages[{index}]");
    if let Some(content) = object.get("content")
        && let Value::Number(number) = content
    {
        if number.as_i64().is_none() && number.as_u64().is_some() {
            return Err(format!(
                "{message_path}.content is outside SQLite's integer range"
            ));
        }
        if let Some(value) = number.as_f64()
            && !value.is_finite()
        {
            return Err(format!("non-finite number at {message_path}.content"));
        }
    }
    for field in [
        "reasoning_details",
        "codex_reasoning_items",
        "codex_message_items",
        "absorbed_message_uids",
        "tool_call_uids",
    ] {
        if let Some(value) = object.get(field).filter(|value| !value.is_null()) {
            if let Value::String(text) = value {
                if let Ok(parsed) = serde_json::from_str::<Value>(text)
                    && let Some(path) = non_finite_path(&parsed, &format!("{message_path}.{field}"))
                {
                    return Err(format!("non-finite number at {path}"));
                }
            } else if let Some(path) = non_finite_path(value, &format!("{message_path}.{field}")) {
                return Err(format!("non-finite number at {path}"));
            }
        }
    }
    Ok(())
}

fn validate_import_session(
    raw: &Value,
    index: usize,
) -> Result<(String, Value, Vec<Value>), Value> {
    let error_value = |sid: Option<&str>, message: &str| -> Value {
        let mut object = Map::new();
        object.insert("index".to_owned(), json!(index));
        object.insert("error".to_owned(), json!(message));
        if let Some(sid) = sid.filter(|id| !id.is_empty()) {
            object.insert("session_id".to_owned(), json!(sid));
        }
        Value::Object(object)
    };
    let Some(object) = raw.as_object() else {
        return Err(error_value(None, "session must be an object"));
    };
    let session_id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let sid_for_error = session_id.clone();
    let fail = |message: &str| Err(error_value(Some(&sid_for_error), message));
    if session_id.is_empty() {
        return fail("session id is required");
    }
    let bytes = session_id.as_bytes();
    let drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if session_id.chars().count() > 256
        || bytes.iter().any(|byte| byte.is_ascii_control())
        || session_id.contains("..")
        || session_id.contains(['/', '\\'])
        || drive_prefix
    {
        return fail("Invalid session ID");
    }
    let messages = match object.get("messages") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return fail("messages must be a list"),
    };
    if messages.len() > IMPORT_MAX_MESSAGES_PER_SESSION {
        return fail("messages exceeds the per-session import limit");
    }
    if messages.iter().any(|message| !message.is_object()) {
        return fail("messages must contain only objects");
    }
    let mut measured = object.clone();
    measured.remove("timings");
    let session_bytes = serde_json::to_string(&Value::Object(measured))
        .map_err(|_| error_value(Some(&sid_for_error), "session must be JSON serializable"))?
        .len();
    if session_bytes > IMPORT_MAX_SESSION_BYTES {
        return fail("session exceeds the import size limit");
    }
    for field in [
        "parent_session_id",
        "source",
        "user_id",
        "model",
        "system_prompt",
        "end_reason",
        "cwd",
        "git_branch",
        "git_repo_root",
        "billing_provider",
        "billing_base_url",
        "billing_mode",
        "cost_status",
        "cost_source",
        "pricing_version",
        "title",
    ] {
        if let Err(message) = text_or_none(object.get(field), field) {
            return fail(&message);
        }
    }
    if let Some(config) = object.get("model_config").filter(|value| !value.is_null()) {
        let parsed: Option<Value> = match config {
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(value) => Some(value),
                Err(_) => return fail("model_config must be valid JSON"),
            },
            Value::Object(_) => Some(config.clone()),
            _ => return fail("model_config must be a JSON object"),
        };
        let Some(parsed) = parsed else {
            return fail("model_config must be a JSON object");
        };
        if !parsed.is_object() {
            return fail("model_config must be a JSON object");
        }
        if let Some(path) = non_finite_path(&parsed, "session.model_config") {
            return fail(&format!("non-finite number at {path}"));
        }
    }
    if let Some(value) = object.get("started_at").filter(|value| !value.is_null())
        && valid_unix_timestamp(value).is_none()
    {
        return fail("session.started_at must be a supported Unix timestamp");
    }
    for field in ["ended_at", "estimated_cost_usd", "actual_cost_usd"] {
        if let Some(Value::Number(number)) = object.get(field)
            && number.as_f64().is_none_or(|number| !number.is_finite())
        {
            return fail(&format!("non-finite number at session.{field}"));
        }
    }
    for field in [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "api_call_count",
    ] {
        if let Some(Value::Number(number)) = object.get(field)
            && number.as_i64().is_none()
        {
            return fail(&format!("{field} is outside SQLite's integer range"));
        }
    }
    for (message_index, message) in messages.iter().enumerate() {
        if let Err(message) = validate_import_message(message, message_index) {
            return fail(&message);
        }
    }
    Ok((session_id, Value::Object(object.clone()), messages))
}

struct NormalizedImport {
    session: Value,
    messages: Vec<Value>,
}

fn validate_import_payload(raw_sessions: &[Value]) -> Result<Vec<NormalizedImport>, Vec<Value>> {
    let mut normalized = Vec::new();
    let mut errors = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut total_messages = 0usize;
    let mut total_bytes = 0usize;
    for (index, raw) in raw_sessions.iter().enumerate() {
        match validate_import_session(raw, index) {
            Ok((session_id, session, messages)) => {
                if seen_ids.contains(&session_id) {
                    let mut error = Map::new();
                    error.insert("index".to_owned(), json!(index));
                    error.insert("error".to_owned(), json!("duplicate session id"));
                    error.insert("session_id".to_owned(), json!(session_id));
                    errors.push(Value::Object(error));
                    continue;
                }
                let mut measured = session.clone();
                if let Some(object) = measured.as_object_mut() {
                    object.remove("timings");
                }
                let session_bytes = serde_json::to_string(&measured)
                    .map(|text| text.len())
                    .unwrap_or(0);
                total_bytes += session_bytes;
                if total_bytes > IMPORT_MAX_TOTAL_BYTES {
                    let mut error = Map::new();
                    error.insert("index".to_owned(), json!(index));
                    error.insert(
                        "error".to_owned(),
                        json!("import exceeds the total size limit"),
                    );
                    error.insert("session_id".to_owned(), json!(session_id));
                    errors.push(Value::Object(error));
                    continue;
                }
                total_messages += messages.len();
                if total_messages > IMPORT_MAX_TOTAL_MESSAGES {
                    let mut error = Map::new();
                    error.insert("index".to_owned(), json!(index));
                    error.insert(
                        "error".to_owned(),
                        json!("messages exceeds the total import limit"),
                    );
                    error.insert("session_id".to_owned(), json!(session_id));
                    errors.push(Value::Object(error));
                    continue;
                }
                seen_ids.insert(session_id);
                normalized.push(NormalizedImport { session, messages });
            }
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(normalized)
    } else {
        Err(errors)
    }
}

fn session_exists(connection: &Connection, session_id: &str) -> Result<bool, rusqlite::Error> {
    let in_metadata = has_table(connection, "session_metadata")?
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1)",
            [session_id],
            |row| row.get::<_, bool>(0),
        )?;
    if in_metadata {
        return Ok(true);
    }
    if has_table(connection, "messages")? {
        return connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
            [session_id],
            |row| row.get::<_, bool>(0),
        );
    }
    Ok(false)
}

fn insert_imported_session(
    connection: &Connection,
    session: &Value,
    messages: &[Value],
    session_id: &str,
) -> Result<(), DashboardSessionError> {
    let object = session.as_object().cloned().unwrap_or_default();
    let str_field = |key: &str| -> Option<String> {
        object.get(key).and_then(Value::as_str).map(str::to_owned)
    };
    let float_field = |key: &str| -> Option<f64> {
        match object.get(key) {
            Some(Value::Number(number)) => number.as_f64().filter(|value| value.is_finite()),
            Some(Value::String(text)) => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
            _ => None,
        }
    };
    let int_field = |key: &str| -> i64 {
        match object.get(key) {
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|value| value as i64))
                .unwrap_or(0),
            Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
            _ => 0,
        }
    };
    let model_config = match object.get("model_config") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Object(map)) => Some(Value::Object(map.clone()).to_string()),
        _ => None,
    };
    let started_at = object
        .get("started_at")
        .and_then(valid_unix_timestamp)
        .unwrap_or_else(now);
    let title = str_field("title");
    let archived = flag_coerce(object.get("archived"));
    let auto_archived = if archived != 0 {
        flag_coerce(object.get("auto_archived"))
    } else {
        0
    };
    let pinned = flag_coerce(object.get("pinned"));
    let hidden = flag_coerce(object.get("hidden"));
    let live_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| flag_or_default(message.get("active"), 1) != 0)
        .collect();
    let tool_call_count: i64 = live_messages
        .iter()
        .map(|message| {
            let parsed = if message.get("tool_calls").is_some() {
                message.get("tool_calls")
            } else {
                message.get("calls")
            };
            parsed
                .and_then(Value::as_array)
                .map(|items| items.len() as i64)
                .unwrap_or(0)
        })
        .sum();
    connection.execute(
        "INSERT INTO session_metadata(
            session_id, source, user_id, model, model_config, system_prompt,
            parent_session_id, started_at, ended_at, end_reason, message_count, tool_call_count,
            input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
            cwd, git_branch, git_repo_root, billing_provider, billing_base_url, billing_mode,
            estimated_cost_usd, actual_cost_usd, cost_status, cost_source, pricing_version,
            title, api_call_count, archived, auto_archived, pinned, hidden,
            session_key, chat_id, chat_type, thread_id, display_name, runtime_revision
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
            ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32,
            ?33, ?34, ?35, ?36, ?37, ?38, 0
         )",
        params![
            session_id,
            str_field("source").unwrap_or_else(|| "import".to_owned()),
            str_field("user_id"),
            str_field("model"),
            model_config,
            str_field("system_prompt"),
            started_at,
            float_field("ended_at"),
            str_field("end_reason"),
            live_messages.len() as i64,
            tool_call_count,
            int_field("input_tokens"),
            int_field("output_tokens"),
            int_field("cache_read_tokens"),
            int_field("cache_write_tokens"),
            int_field("reasoning_tokens"),
            str_field("cwd"),
            str_field("git_branch"),
            str_field("git_repo_root"),
            str_field("billing_provider"),
            str_field("billing_base_url"),
            str_field("billing_mode"),
            float_field("estimated_cost_usd"),
            float_field("actual_cost_usd"),
            str_field("cost_status"),
            str_field("cost_source"),
            str_field("pricing_version"),
            title,
            int_field("api_call_count"),
            archived,
            auto_archived,
            pinned,
            hidden,
            str_field("session_key"),
            str_field("chat_id"),
            str_field("chat_type"),
            str_field("thread_id"),
            str_field("display_name"),
        ],
    )?;
    for message in messages {
        let active = flag_or_default(message.get("active"), 1) != 0;
        let compacted = if active {
            0
        } else {
            flag_coerce(message.get("compacted"))
        };
        let timestamp = message.get("timestamp").and_then(valid_unix_timestamp);
        let token_count = int_or_none(message.get("token_count"), "token_count")
            .ok()
            .flatten();
        let finish_reason = message.get("finish_reason").and_then(Value::as_str);
        let display_kind = message.get("display_kind").and_then(Value::as_str);
        let message_uid = message.get("message_uid").and_then(Value::as_str);
        let display_metadata = message
            .get("display_metadata")
            .filter(|value| !value.is_null())
            .map(Value::to_string);
        connection.execute(
            "INSERT INTO messages(session_id, payload, timestamp, token_count, finish_reason, active, compacted, display_kind, message_uid, display_metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session_id,
                Value::Object(message.as_object().cloned().unwrap_or_default()).to_string(),
                timestamp,
                token_count,
                finish_reason,
                if active { 1 } else { 0 },
                compacted,
                display_kind,
                message_uid,
                display_metadata,
            ],
        )?;
    }
    Ok(())
}

fn flag_or_default(value: Option<&Value>, default: i64) -> i64 {
    match value {
        None | Some(Value::Null) => default,
        other => flag_coerce(other),
    }
}

fn would_create_cycle(
    connection: &Connection,
    child: &str,
    parent: &str,
    pending: &HashMap<String, String>,
) -> Result<bool, rusqlite::Error> {
    let mut seen = HashSet::from([child.to_owned()]);
    let mut current = parent.to_owned();
    loop {
        if !seen.insert(current.clone()) {
            return Ok(true);
        }
        if let Some(next) = pending.get(&current) {
            current = next.clone();
            continue;
        }
        let next: Option<String> = if has_table(connection, "session_metadata")? {
            connection
                .query_row(
                    "SELECT parent_session_id FROM session_metadata WHERE session_id = ?1 LIMIT 1",
                    [&current],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
        } else {
            None
        };
        let Some(next) = next.filter(|next| !next.is_empty()) else {
            return Ok(false);
        };
        current = next;
    }
}

/// Validate an import payload without writing; exposes the same structured errors as import.
pub fn validate_dashboard_import(sessions: &[Value]) -> Result<(), Vec<Value>> {
    if sessions.is_empty() {
        return Err(vec![json!({
            "index": 0,
            "error": "sessions must not be empty",
        })]);
    }
    if sessions.len() > IMPORT_MAX_SESSIONS {
        return Err(vec![json!({
            "index": 0,
            "error": format!("sessions must contain at most {IMPORT_MAX_SESSIONS} entries"),
        })]);
    }
    validate_import_payload(sessions).map(|_| ())
}

#[derive(Clone, Debug)]
pub struct ImportOutcome {
    pub result: Value,
}

pub fn dashboard_import_sessions(
    root: &Path,
    anchor: &str,
    raw_sessions: &[Value],
    receipt: Option<&ReceiptIdentity>,
) -> Result<ImportOutcome, DashboardSessionError> {
    if raw_sessions.is_empty() {
        return Err(DashboardSessionError::InvalidParams(
            "sessions must not be empty".to_owned(),
        ));
    }
    if raw_sessions.len() > IMPORT_MAX_SESSIONS {
        return Err(DashboardSessionError::InvalidParams(format!(
            "sessions must contain at most {IMPORT_MAX_SESSIONS} entries"
        )));
    }
    let normalized =
        validate_import_payload(raw_sessions).map_err(DashboardSessionError::ImportInvalid)?;
    let normalized_anchor = normalized
        .first()
        .and_then(|item| item.session.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if !normalized_anchor.is_empty() && !anchor.is_empty() && normalized_anchor != anchor.trim() {
        return Err(DashboardSessionError::InvalidParams(
            "import anchor does not match the first session".to_owned(),
        ));
    }
    let anchor = if anchor.trim().is_empty() {
        normalized_anchor.clone()
    } else {
        anchor.trim().to_owned()
    };
    let payload = json!({"sessions": raw_sessions});
    let mut connection = write_connection(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let epoch = runtime_epoch(&transaction)?;
    let digest = receipt.as_ref().map(|identity| {
        receipt_digest(
            "import",
            &payload,
            identity.expected_revision,
            identity.expected_generation,
        )
    });
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        validate_receipt(identity)?;
        if let Some(result) = check_receipt(&transaction, &anchor, identity, digest, epoch)? {
            transaction.commit()?;
            return Ok(ImportOutcome { result });
        }
    }
    let anchor_counters = session_counters(&transaction, &anchor)?;
    if let Some(identity) = receipt {
        let anchor_revision = anchor_counters.as_ref().map(|c| c.0).unwrap_or(0);
        if identity.expected_revision != anchor_revision {
            return Err(DashboardSessionError::RevisionConflict);
        }
        if let Some(expected) = identity.expected_generation {
            let anchor_generation = anchor_counters.as_ref().map(|c| c.1.unwrap_or(0));
            if anchor_counters.is_none() || anchor_generation != Some(expected) {
                return Err(DashboardSessionError::StaleGeneration);
            }
        }
    }
    for item in &normalized {
        let sid = item
            .session
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let tombstoned: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_tombstones WHERE session_id = ?1)",
            [sid],
            |row| row.get(0),
        )?;
        if tombstoned {
            return Err(DashboardSessionError::AdmissionConflict);
        }
    }
    let mut imported_ids: Vec<String> = Vec::new();
    let mut skipped_ids: Vec<String> = Vec::new();
    let mut parents: Vec<(String, String)> = Vec::new();
    for item in &normalized {
        let sid = item
            .session
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if session_exists(&transaction, &sid)? {
            skipped_ids.push(sid);
            continue;
        }
        insert_imported_session(&transaction, &item.session, &item.messages, &sid)?;
        if let Some(parent) = item
            .session
            .get("parent_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|parent| !parent.is_empty())
        {
            parents.push((sid.clone(), parent.to_owned()));
        }
        imported_ids.push(sid);
    }
    let pending: HashMap<String, String> = parents.iter().cloned().collect();
    let mut detached = 0usize;
    for (child, parent) in &parents {
        let parent_exists = session_exists(&transaction, parent)?;
        if parent_exists && !would_create_cycle(&transaction, child, parent, &pending)? {
            transaction.execute(
                "UPDATE session_metadata SET parent_session_id = ?1 WHERE session_id = ?2",
                params![parent, child],
            )?;
        } else {
            detached += 1;
        }
    }
    for sid in &imported_ids {
        transaction.execute(
            "UPDATE session_metadata SET runtime_revision = COALESCE(runtime_revision, 0) + 1 WHERE session_id = ?1",
            [sid],
        )?;
    }
    let updated_anchor = session_counters(&transaction, &anchor)?;
    let revision = updated_anchor
        .as_ref()
        .map(|counters| counters.0)
        .unwrap_or_else(|| {
            receipt
                .map(|identity| identity.expected_revision + 1)
                .unwrap_or(0)
        });
    let execution_generation = updated_anchor
        .as_ref()
        .map(|counters| counters.1.unwrap_or(0))
        .or_else(|| receipt.and_then(|identity| identity.expected_generation));
    let result = json!({
        "ok": true,
        "session_id": anchor,
        "revision": revision,
        "execution_generation": execution_generation,
        "authority_epoch": epoch,
        "operation": "import",
        "imported": imported_ids.len(),
        "skipped": skipped_ids.len(),
        "imported_ids": imported_ids,
        "skipped_ids": skipped_ids,
        "detached": detached,
        "errors": [],
    });
    if let (Some(identity), Some(digest)) = (receipt, digest.as_deref()) {
        store_receipt(&transaction, &anchor, identity, digest, &result, epoch)?;
    }
    transaction.commit()?;
    Ok(ImportOutcome { result })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        (dir, root)
    }

    fn create(root: &Path, id: &str, source: &str, title: Option<&str>) {
        crate::create_session_api(
            root,
            crate::NewSession {
                id: Some(id.to_owned()),
                source: source.to_owned(),
                title: title.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn insert_message(root: &Path, session_id: &str, payload: Value, timestamp: f64) {
        let connection = write_connection(root).unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload, timestamp) VALUES (?1, ?2, ?3)",
                params![session_id, payload.to_string(), timestamp],
            )
            .unwrap();
    }

    #[test]
    fn listing_filters_collapse_compression_and_stamp_storage() {
        let (_dir, root) = root();
        create(&root, "root", "cli", Some("Root"));
        create(&root, "tip", "cli", Some("Tip"));
        create(&root, "child", "subagent", None);
        create(&root, "pinned", "cron", None);
        let connection = write_connection(&root).unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET end_reason='compression', ended_at=10 WHERE session_id='root'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET parent_session_id='root', started_at=11, cwd='/work/project' WHERE session_id='tip'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET pinned=1, archived=1 WHERE session_id='pinned'",
                [],
            )
            .unwrap();
        let page = dashboard_list_sessions(
            &root,
            &DashboardListQuery {
                limit: 50,
                archived: "exclude".to_owned(),
                ..Default::default()
            },
            "tester",
        )
        .unwrap();
        let ids: Vec<&str> = page.sessions.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"tip"));
        assert!(!ids.contains(&"root"));
        assert!(
            ids.contains(&"pinned"),
            "pinned rows survive the archive filter"
        );
        assert!(
            !ids.contains(&"child"),
            "subagent rows are hidden by default"
        );
        assert_eq!(page.total, 2);

        let by_cwd = dashboard_list_sessions(
            &root,
            &DashboardListQuery {
                limit: 50,
                cwd_prefix: Some("/work/".to_owned()),
                archived: "include".to_owned(),
                ..Default::default()
            },
            "tester",
        )
        .unwrap();
        assert_eq!(by_cwd.sessions.len(), 1);
        assert_eq!(by_cwd.sessions[0].id, "tip");

        let subagents = dashboard_list_sessions(
            &root,
            &DashboardListQuery {
                limit: 50,
                include_subagents: true,
                archived: "exclude".to_owned(),
                ..Default::default()
            },
            "tester",
        )
        .unwrap();
        assert!(subagents.sessions.iter().any(|s| s.id == "child"));

        let excluded = dashboard_list_sessions(
            &root,
            &DashboardListQuery {
                limit: 50,
                exclude_sources: vec!["cli".to_owned()],
                archived: "include".to_owned(),
                ..Default::default()
            },
            "tester",
        )
        .unwrap();
        assert!(
            excluded
                .sessions
                .iter()
                .all(|s| s.source.as_deref() != Some("cli"))
        );
    }

    #[test]
    fn search_matches_id_content_and_title_with_lineage_dedupe() {
        let (_dir, root) = root();
        create(&root, "alpha", "cli", Some("Building the Modpack Server"));
        create(&root, "beta", "cli", None);
        insert_message(
            &root,
            "alpha",
            json!({"role":"user","content":"hello world"}),
            100.0,
        );
        insert_message(
            &root,
            "beta",
            json!({"role":"user","content":"modpack build notes"}),
            200.0,
        );
        let by_id = dashboard_search_sessions(
            &root,
            "tester",
            &DashboardSearchQuery {
                q: "alpha".to_owned(),
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0]["session_id"], "alpha");
        assert_eq!(by_id[0]["role"], Value::Null);

        let by_title = dashboard_search_sessions(
            &root,
            "tester",
            &DashboardSearchQuery {
                q: "modpack".to_owned(),
                limit: 20,
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<&str> = by_title
            .iter()
            .filter_map(|row| row["session_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["beta", "alpha"]);

        let limited = dashboard_search_sessions(
            &root,
            "tester",
            &DashboardSearchQuery {
                q: "modpack".to_owned(),
                limit: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn timeline_and_around_project_prompts_and_reject_non_prompts() {
        let (_dir, root) = root();
        create(&root, "timeline", "desktop", None);
        insert_message(
            &root,
            "timeline",
            json!({"role":"user","content":"  First\n  prompt "}),
            200.0,
        );
        insert_message(
            &root,
            "timeline",
            json!({"role":"assistant","content":"answer"}),
            201.0,
        );
        insert_message(
            &root,
            "timeline",
            json!({"role":"tool","content":"secret tool payload","tool_call_id":"t"}),
            202.0,
        );
        let long = "é".repeat(150);
        insert_message(
            &root,
            "timeline",
            json!({"role":"user","content":long}),
            100.0,
        );
        let first = dashboard_session_timeline(&root, "timeline", "tester", 1, 0).unwrap();
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries[0].preview, "First prompt");
        assert_eq!(first.entries[0].timestamp, Some(200.0));
        assert_eq!(first.total, 2);
        assert!(first.has_more);
        let cursor = first.next_cursor.unwrap();
        let second = dashboard_session_timeline(&root, "timeline", "tester", 1, cursor).unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].preview.chars().count(), 120);
        assert!(!second.has_more);
        assert_eq!(second.next_cursor, None);

        let anchor = first.entries[0].row_id;
        let around =
            dashboard_session_messages_around(&root, "timeline", "tester", anchor, 1).unwrap();
        assert_eq!(around.messages[0]["content"], "  First\n  prompt ");
        assert_eq!(around.pagination_json()["has_older"], false);
        assert_eq!(around.pagination_json()["has_newer"], true);
        let assistant_id = anchor + 1;
        assert!(matches!(
            dashboard_session_messages_around(&root, "timeline", "tester", assistant_id, 120),
            Err(DashboardSessionError::NotFound)
        ));
    }

    impl DashboardAroundPage {
        fn pagination_json(&self) -> Value {
            self.to_json()["pagination"].clone()
        }
    }

    #[test]
    fn display_projection_compaction_scaffold_steer_tool_labels_and_images() {
        let (_dir, root) = root();
        create(&root, "proj", "dashboard", None);
        let connection = write_connection(&root).unwrap();
        let insert = |payload: Value, sequence: i64| {
            connection
                .execute(
                    "INSERT INTO messages(sequence, session_id, payload, timestamp) VALUES (?1, 'proj', ?2, ?3)",
                    params![sequence, payload.to_string(), sequence as f64],
                )
                .unwrap();
        };
        insert(
            json!({
                "role":"user",
                "content":"[CONTEXT COMPACTION — REFERENCE ONLY] earlier turns were compacted"
            }),
            1,
        );
        insert(
            json!({
                "role":"user",
                "content":"[System: recovery scaffold notice]"
            }),
            2,
        );
        insert(
            json!({
                "role":"user",
                "content":format!("{}\nfocus on the parser bug\n{}", hermes_runtime::STEER_MARKER_OPEN, hermes_runtime::STEER_MARKER_CLOSE),
                "display_kind":"steer"
            }),
            3,
        );
        insert(
            json!({
                "role":"assistant",
                "content":"working",
                "tool_calls":[
                    {"id":"c1","type":"function","function":{"name":"tool_search","arguments":"{\"queries\":[\"github\"]}"}}
                ]
            }),
            4,
        );
        insert(
            json!({
                "role":"user",
                "content":[
                    {"type":"text","text":"what is this?"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}
                ]
            }),
            5,
        );
        insert(
            json!({
                "role":"user",
                "content":"[Message withheld: a pre_llm_call policy hook blocked it.]",
                "display_metadata":{"withheld_prompt":"real typed ask"}
            }),
            6,
        );
        let page = dashboard_session_messages(
            &root,
            "proj",
            "tester",
            100,
            0,
            Some("oldest"),
            false,
            false,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(page.messages.len(), 6);
        assert_eq!(page.messages[0]["display_kind"], "hidden");
        assert_eq!(page.messages[1]["display_kind"], "hidden");
        assert_eq!(
            page.messages[2]["display_content"],
            "focus on the parser bug"
        );
        assert_eq!(
            page.messages[3]["tool_call_labels"]["c1"][0]["app"],
            "Searching tools"
        );
        assert_eq!(
            page.messages[3]["tool_call_labels"]["c1"][0]["action"],
            "github"
        );
        assert_eq!(page.messages[5]["display_content"], "real typed ask");
        assert!(
            page.messages[4]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part["type"] == "image_url")
        );
        let stripped = dashboard_session_messages(
            &root,
            "proj",
            "tester",
            100,
            0,
            Some("oldest"),
            false,
            false,
            false,
        )
        .unwrap()
        .unwrap();
        let content = stripped.messages[4]["content"].as_str().unwrap();
        assert!(content.contains("[image]"));
        assert!(!content.contains("data:image"));
    }

    #[test]
    fn import_prune_bulk_delete_receipts_and_leases_round_trip() {
        let (_dir, root) = root();
        let identity = ReceiptIdentity {
            request_id: "import-1".to_owned(),
            expected_revision: 0,
            expected_generation: None,
        };
        let import_payload = vec![
            json!({
                "id":"imported-session",
                "source":"cli",
                "title":"Imported from dashboard",
                "started_at":100.0,
                "ended_at":110.0,
                "end_reason":"complete",
                "messages":[
                    {"role":"user","content":"hello","timestamp":101.0},
                    {"role":"assistant","content":"hi","timestamp":102.0}
                ]
            }),
            json!({"source":"cli","messages":[]}),
        ];
        let invalid =
            dashboard_import_sessions(&root, "", &import_payload, Some(&identity)).unwrap_err();
        match invalid {
            DashboardSessionError::ImportInvalid(errors) => {
                assert_eq!(errors[0]["index"], 1);
                assert!(errors[0]["error"].is_string());
            }
            other => panic!("expected import validation error, got {other:?}"),
        }
        let imported = dashboard_import_sessions(
            &root,
            "imported-session",
            &import_payload[..1],
            Some(&identity),
        )
        .unwrap()
        .result;
        assert_eq!(imported["imported"], 1);
        assert_eq!(imported["skipped"], 0);
        assert_eq!(imported["revision"], 1);
        let replay = dashboard_import_sessions(
            &root,
            "imported-session",
            &import_payload[..1],
            Some(&identity),
        )
        .unwrap()
        .result;
        assert_eq!(replay, imported);
        let duplicate = dashboard_import_sessions(
            &root,
            "imported-session",
            &import_payload[..1],
            Some(&ReceiptIdentity {
                request_id: "import-2".to_owned(),
                expected_revision: imported["revision"].as_i64().unwrap(),
                expected_generation: None,
            }),
        )
        .unwrap()
        .result;
        assert_eq!(duplicate["skipped_ids"], json!(["imported-session"]));
        let detail = crate::get_session_api(&root, "imported-session")
            .unwrap()
            .unwrap();
        assert_eq!(detail.title.as_deref(), Some("Imported from dashboard"));
        assert_eq!(detail.message_count, 2);

        let snapshot = dashboard_mutation_snapshot(&root, "imported-session").unwrap();
        assert!(snapshot.exists);
        assert_eq!(snapshot.runtime_revision, 1);

        // Patch with revision fencing + replay.
        let patch = DashboardPatch {
            title: Some(Some("Renamed".to_owned())),
            pinned: Some(true),
            ..Default::default()
        };
        let patch_identity = ReceiptIdentity {
            request_id: "patch-1".to_owned(),
            expected_revision: 1,
            expected_generation: None,
        };
        let patched =
            dashboard_patch_session(&root, "imported-session", &patch, Some(&patch_identity))
                .unwrap();
        assert_eq!(patched["session"]["title"], "Renamed");
        assert_eq!(patched["revision"], 2);
        assert_eq!(
            dashboard_patch_session(&root, "imported-session", &patch, Some(&patch_identity))
                .unwrap(),
            patched
        );
        let stale = dashboard_patch_session(
            &root,
            "imported-session",
            &patch,
            Some(&ReceiptIdentity {
                request_id: "patch-2".to_owned(),
                expected_revision: 1,
                expected_generation: None,
            }),
        )
        .unwrap_err();
        assert_eq!(stale, DashboardSessionError::RevisionConflict);

        // Lease guard blocks delete; releasing it allows deletion.
        let lease = acquire_session_lease(&root, "imported-session").unwrap();
        let busy = dashboard_delete_session(&root, "imported-session", None).unwrap_err();
        assert!(matches!(busy, DashboardSessionError::Busy(_)));
        drop(lease);
        let deleted = dashboard_delete_session(
            &root,
            "imported-session",
            Some(&ReceiptIdentity {
                request_id: "delete-1".to_owned(),
                expected_revision: 2,
                expected_generation: None,
            }),
        )
        .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["deleted_ids"], json!(["imported-session"]));
        assert_eq!(
            dashboard_delete_session(&root, "never-existed", None).unwrap()["already_absent"],
            true
        );
        let refused =
            dashboard_import_sessions(&root, "imported-session", &import_payload[..1], None)
                .unwrap_err();
        assert_eq!(refused, DashboardSessionError::AdmissionConflict);

        // Bulk delete expands compression chains and skips leased targets.
        create(&root, "a_root", "tui", None);
        create(&root, "a_tip", "tui", None);
        create(&root, "b_root", "tui", None);
        create(&root, "b_tip", "tui", None);
        create(&root, "solo", "tui", None);
        let connection = write_connection(&root).unwrap();
        connection
            .execute_batch(
                "UPDATE session_metadata SET end_reason='compression', ended_at=10 WHERE session_id IN ('a_root','b_root');\n\
                 UPDATE session_metadata SET parent_session_id='a_root', started_at=11 WHERE session_id='a_tip';\n\
                 UPDATE session_metadata SET parent_session_id='b_root', started_at=11 WHERE session_id='b_tip';",
            )
            .unwrap();
        let lease = acquire_session_lease(&root, "b_tip").unwrap();
        let bulk = dashboard_bulk_delete(
            &root,
            &["a_tip".to_owned(), "b_tip".to_owned(), "absent".to_owned()],
        )
        .unwrap();
        assert_eq!(bulk.deleted, 1);
        assert_eq!(bulk.skipped_active, vec!["b_tip"]);
        assert!(crate::get_session_api(&root, "a_root").unwrap().is_none());
        assert!(crate::get_session_api(&root, "a_tip").unwrap().is_none());
        assert!(crate::get_session_api(&root, "b_root").unwrap().is_some());
        assert!(crate::get_session_api(&root, "solo").unwrap().is_some());
        drop(lease);

        // Prune dry-run and destructive pass, plus open-session safety guard.
        create(&root, "old-ended", "skip-test", None);
        create(&root, "old-open", "skip-test", None);
        connection
            .execute(
                "UPDATE session_metadata SET started_at=1, last_activity_at=1, ended_at=2, end_reason='complete' WHERE session_id='old-ended'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET started_at=1, last_activity_at=1 WHERE session_id='old-open'",
                [],
            )
            .unwrap();
        let prune_query = DashboardPruneQuery {
            older_than_days: Some(1.0),
            source: Some("skip-test".to_owned()),
            dry_run: true,
            ..Default::default()
        };
        let preview = dashboard_prune_sessions(&root, &prune_query)
            .unwrap()
            .response;
        assert_eq!(preview["matched"], 1);
        assert_eq!(preview["skipped_open"], 1);
        assert_eq!(preview["sessions"][0]["id"], "old-ended");
        assert_eq!(preview["oldest_last_active"], json!(1.0));
        let removed = dashboard_prune_sessions(
            &root,
            &DashboardPruneQuery {
                dry_run: false,
                ..prune_query.clone()
            },
        )
        .unwrap();
        assert_eq!(removed.response["removed"], 1);
        assert_eq!(removed.response["skipped_open"], 1);
        assert!(
            crate::get_session_api(&root, "old-ended")
                .unwrap()
                .is_none()
        );
        assert!(crate::get_session_api(&root, "old-open").unwrap().is_some());
    }
}
