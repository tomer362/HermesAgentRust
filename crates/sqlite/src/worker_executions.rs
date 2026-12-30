//! Durable RPC worker-execution ledger (`rpc_worker_executions` / `rpc_worker_receipts`).
//!
//! Bounded port of upstream's `worker_executions` / `worker_receipts` tables for the
//! `worker.register`, `worker.adopt` and `worker.persist` RPCs: registration binds one
//! execution id to its session generation and adoption-claim digest, adoption moves it to
//! `running`, and each typed persistence write is a sequence-fenced, digest-idempotent receipt
//! in one SQLite transaction. A bounded subset of the upstream operation table is implemented
//! here (`execution.finish`, `transcript.append`, `session.title`, `session.activity`,
//! `session.end`, `session.lifecycle`, `usage.main`, `usage.auxiliary`); other operations fail
//! closed with `invalid_params`. Process proof and capability checks live in the RPC module's
//! injectable seams.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{AdapterError, connect};

#[derive(Clone, Debug, PartialEq)]
pub struct WorkerExecutionRow {
    pub execution_id: String,
    pub session_id: String,
    pub kind: String,
    pub owner_epoch: i64,
    pub generation: i64,
    pub status: String,
    pub adoption_digest: String,
    pub last_sequence: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("not_found")]
    NotFound,
    #[error("permission_denied")]
    PermissionDenied,
    #[error("stale_generation")]
    StaleGeneration,
    #[error("stale_epoch")]
    StaleEpoch,
    #[error("admission_conflict")]
    AdmissionConflict,
    #[error("invalid_params")]
    InvalidParams,
    #[error("unknown_execution")]
    UnknownExecution,
    #[error("unsupported_producer")]
    UnsupportedProducer,
    #[error("{0}")]
    Store(String),
}

impl From<AdapterError> for WorkerError {
    fn from(error: AdapterError) -> Self {
        Self::Store(error.to_string())
    }
}

impl From<rusqlite::Error> for WorkerError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.to_string())
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn secret_digest(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn payload_digest(session_id: &str, operation: &str, payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(operation.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open(root: &Path) -> Result<Connection, WorkerError> {
    let (root, _) = crate::prepare_profile_layout(root)
        .map_err(|error| WorkerError::Store(error.to_string()))?;
    let connection = connect(&root.join("sessions.sqlite3"))?;
    schema(&connection)?;
    Ok(connection)
}

fn open_existing(root: &Path) -> Result<Option<Connection>, WorkerError> {
    let path = root.join("sessions.sqlite3");
    if !path.is_file() {
        return Ok(None);
    }
    let connection = connect(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = 'rpc_worker_executions')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    Ok(Some(connection))
}

fn schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS rpc_worker_executions (
            execution_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('cron','child','compute','kanban')),
            owner_epoch INTEGER NOT NULL,
            generation INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('registered','running','unknown','terminal')),
            adoption_digest TEXT NOT NULL,
            last_sequence INTEGER NOT NULL DEFAULT 0 CHECK (last_sequence >= 0)
        );
        CREATE INDEX IF NOT EXISTS rpc_worker_executions_session_status
            ON rpc_worker_executions(session_id, status);
        CREATE TABLE IF NOT EXISTS rpc_worker_receipts (
            execution_id TEXT NOT NULL,
            sequence INTEGER NOT NULL CHECK (sequence > 0),
            payload_digest TEXT NOT NULL,
            result_json TEXT NOT NULL,
            PRIMARY KEY (execution_id, sequence)
        );",
    )
}

const EXECUTION_COLUMNS: &str = "execution_id, session_id, kind, owner_epoch, generation, status, \
     adoption_digest, last_sequence";

fn execution_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkerExecutionRow> {
    Ok(WorkerExecutionRow {
        execution_id: row.get(0)?,
        session_id: row.get(1)?,
        kind: row.get(2)?,
        owner_epoch: row.get(3)?,
        generation: row.get(4)?,
        status: row.get(5)?,
        adoption_digest: row.get(6)?,
        last_sequence: row.get(7)?,
    })
}

pub fn worker_execution(
    root: &Path,
    execution_id: &str,
) -> Result<Option<WorkerExecutionRow>, WorkerError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    Ok(connection
        .query_row(
            &format!(
                "SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"
            ),
            [execution_id],
            execution_from_row,
        )
        .optional()?)
}

fn validate_text(value: &str) -> Result<(), WorkerError> {
    if value.is_empty() || value.len() > 512 || value.contains('\0') {
        return Err(WorkerError::InvalidParams);
    }
    Ok(())
}

fn session_generation(connection: &Connection, session_id: &str) -> Option<i64> {
    connection
        .query_row(
            "SELECT runtime_generation FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
}

/// Register one compute execution on a session generation. Registration is idempotent for the
/// same assignment/digest and refuses conflicting reuse, active prompt admissions or another
/// live worker on the session.
#[allow(clippy::too_many_arguments)]
pub fn register_worker_execution(
    root: &Path,
    epoch: i64,
    execution_id: &str,
    session_id: &str,
    generation: i64,
    kind: &str,
    adoption_secret: &str,
    require_idle: bool,
) -> Result<WorkerExecutionRow, WorkerError> {
    validate_text(execution_id)?;
    validate_text(session_id)?;
    validate_text(adoption_secret)?;
    if !matches!(kind, "cron" | "child" | "compute" | "kanban") {
        return Err(WorkerError::InvalidParams);
    }
    let digest = secret_digest(adoption_secret);
    let mut connection = open(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(stored) = session_generation(&transaction, session_id)
        && stored != generation
    {
        return Err(WorkerError::StaleGeneration);
    }
    let old = transaction
        .query_row(
            &format!(
                "SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"
            ),
            [execution_id],
            execution_from_row,
        )
        .optional()?;
    if let Some(old) = old {
        if old.session_id == session_id
            && old.generation == generation
            && old.kind == kind
            && old.owner_epoch == epoch
            && old.adoption_digest == digest
        {
            return Ok(old);
        }
        return Err(WorkerError::AdmissionConflict);
    }
    let has_unknown_admission: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = 'rpc_prompt_admissions')",
        [],
        |row| row.get(0),
    )?;
    if has_unknown_admission {
        let unknown: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM rpc_prompt_admissions \
             WHERE session_id = ?1 AND status = 'unknown')",
            [session_id],
            |row| row.get(0),
        )?;
        if unknown {
            return Err(WorkerError::UnknownExecution);
        }
        if require_idle {
            let active: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM rpc_prompt_admissions \
                 WHERE session_id = ?1 AND status IN ('queued','started','unknown'))",
                [session_id],
                |row| row.get(0),
            )?;
            if active {
                return Err(WorkerError::StaleGeneration);
            }
        }
    }
    let live_worker: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM rpc_worker_executions \
         WHERE session_id = ?1 AND status != 'terminal')",
        [session_id],
        |row| row.get(0),
    )?;
    if live_worker {
        return Err(WorkerError::StaleGeneration);
    }
    transaction.execute(
        "INSERT INTO rpc_worker_executions(execution_id, session_id, kind, owner_epoch, \
         generation, status, adoption_digest, last_sequence) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'registered', ?6, 0)",
        params![execution_id, session_id, kind, epoch, generation, digest],
    )?;
    let row = transaction.query_row(
        &format!("SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"),
        [execution_id],
        execution_from_row,
    )?;
    transaction.commit()?;
    Ok(row)
}

pub fn verify_worker_claim(
    root: &Path,
    execution_id: &str,
    session_id: &str,
    generation: i64,
    adoption_secret: &str,
) -> Result<WorkerExecutionRow, WorkerError> {
    let Some(connection) = open_existing(root)? else {
        return Err(WorkerError::NotFound);
    };
    let row = connection
        .query_row(
            &format!(
                "SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"
            ),
            [execution_id],
            execution_from_row,
        )
        .optional()?
        .ok_or(WorkerError::NotFound)?;
    verify_row(&row, session_id, generation, adoption_secret)?;
    Ok(row)
}

fn verify_row(
    row: &WorkerExecutionRow,
    session_id: &str,
    generation: i64,
    adoption_secret: &str,
) -> Result<(), WorkerError> {
    if row.session_id != session_id {
        return Err(WorkerError::PermissionDenied);
    }
    if row.generation != generation {
        return Err(WorkerError::StaleGeneration);
    }
    if row.adoption_digest != secret_digest(adoption_secret) {
        return Err(WorkerError::PermissionDenied);
    }
    Ok(())
}

pub fn adopt_worker_execution(
    root: &Path,
    epoch: i64,
    execution_id: &str,
    session_id: &str,
    generation: i64,
    adoption_secret: &str,
) -> Result<WorkerExecutionRow, WorkerError> {
    let mut connection = open(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = transaction
        .query_row(
            &format!(
                "SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"
            ),
            [execution_id],
            execution_from_row,
        )
        .optional()?
        .ok_or(WorkerError::NotFound)?;
    verify_row(&row, session_id, generation, adoption_secret)?;
    if row.status == "terminal" {
        return Err(WorkerError::StaleGeneration);
    }
    if execution_id.starts_with("admission-worker:") && row.owner_epoch != epoch {
        return Err(WorkerError::StaleEpoch);
    }
    transaction.execute(
        "UPDATE rpc_worker_executions SET owner_epoch = ?2, status = 'running' \
         WHERE execution_id = ?1",
        params![execution_id, epoch],
    )?;
    let row = transaction.query_row(
        &format!("SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"),
        [execution_id],
        execution_from_row,
    )?;
    transaction.commit()?;
    Ok(row)
}

fn supported_operation(operation: &str) -> bool {
    matches!(
        operation,
        "execution.finish"
            | "transcript.append"
            | "session.title"
            | "session.activity"
            | "session.end"
            | "session.lifecycle"
            | "usage.main"
            | "usage.auxiliary"
    )
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn non_negative_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().filter(|value| *value >= 0),
        _ => None,
    }
}

fn apply_transcript_append(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    let Some(object) = payload.as_object() else {
        return Err(WorkerError::InvalidParams);
    };
    if object
        .keys()
        .any(|key| key != "messages" && key != "turn_lease_holder")
    {
        return Err(WorkerError::InvalidParams);
    }
    let Some(messages) = object.get("messages").and_then(Value::as_array) else {
        return Err(WorkerError::InvalidParams);
    };
    if messages.len() > 1000 {
        return Err(WorkerError::InvalidParams);
    }
    if object
        .get("turn_lease_holder")
        .is_some_and(|value| !value.is_null() && text(value).is_none())
    {
        return Err(WorkerError::InvalidParams);
    }
    let allowed_fields = [
        "role",
        "content",
        "tool_calls",
        "tool_call_id",
        "name",
        "reasoning",
        "reasoning_content",
        "reasoning_details",
        "finish_reason",
        "token_count",
        "_row_id",
        "display_kind",
        "display_metadata",
        "display_identity",
    ];
    for message in messages {
        let Some(object) = message.as_object() else {
            return Err(WorkerError::InvalidParams);
        };
        if object
            .keys()
            .any(|key| !allowed_fields.contains(&key.as_str()))
        {
            return Err(WorkerError::InvalidParams);
        }
        if !matches!(
            object.get("role").and_then(Value::as_str),
            Some("user" | "assistant" | "system" | "tool")
        ) {
            return Err(WorkerError::InvalidParams);
        }
        if let Some(row_id) = object.get("_row_id") {
            let Some(row_id) = row_id.as_i64() else {
                return Err(WorkerError::InvalidParams);
            };
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND sequence = ?2)",
                params![session_id, row_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(WorkerError::PermissionDenied);
            }
        }
    }
    crate::initialize_session_schema(transaction)
        .map_err(|error| WorkerError::Store(error.to_string()))?;
    let stamp = now();
    let mut inserted = 0usize;
    let mut tool_calls = 0i64;
    {
        let mut insert = transaction
            .prepare("INSERT INTO messages(session_id, payload, timestamp) VALUES (?1, ?2, ?3)")?;
        for message in messages {
            let encoded = serde_json::to_string(message)
                .map_err(|error| WorkerError::Store(error.to_string()))?;
            insert.execute(params![session_id, encoded, stamp])?;
            inserted += 1;
            if message.get("role").and_then(Value::as_str) == Some("assistant")
                && let Some(calls) = message.get("tool_calls").and_then(Value::as_array)
            {
                tool_calls += calls.len() as i64;
            }
        }
    }
    if inserted > 0 {
        transaction.execute(
            "INSERT INTO session_metadata(session_id, started_at) VALUES (?1, ?2) \
             ON CONFLICT(session_id) DO UPDATE SET started_at = COALESCE(started_at, ?2)",
            params![session_id, stamp],
        )?;
        transaction.execute(
            "UPDATE session_metadata SET message_count = COALESCE(message_count, 0) + ?2, \
             tool_call_count = COALESCE(tool_call_count, 0) + ?3 WHERE session_id = ?1",
            params![session_id, inserted as i64, tool_calls],
        )?;
    }
    Ok(json!({"count": inserted, "annotations": []}))
}

fn apply_session_title(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    let Some(object) = payload.as_object() else {
        return Err(WorkerError::InvalidParams);
    };
    if object.len() != 2 || object.keys().any(|key| key != "title" && key != "source") {
        return Err(WorkerError::InvalidParams);
    }
    let source = object.get("source").and_then(Value::as_str);
    if !matches!(source, Some("user" | "derived" | "llm")) {
        return Err(WorkerError::InvalidParams);
    }
    let title = match object.get("title") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        _ => return Err(WorkerError::InvalidParams),
    };
    if title.as_deref().is_some_and(|title| title.len() > 256) {
        return Err(WorkerError::InvalidParams);
    }
    if let Some(title) = title.as_deref().filter(|title| !title.is_empty()) {
        let conflict: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE title = ?1 AND session_id != ?2)",
            params![title, session_id],
            |row| row.get(0),
        )?;
        if conflict {
            return Ok(json!({
                "value": false,
                "error": "Title unavailable or invalid",
                "title_candidate": title,
            }));
        }
    }
    let title = title.filter(|title| !title.is_empty());
    let changed = transaction.execute(
        "UPDATE session_metadata SET title = ?2, title_source = ?3 WHERE session_id = ?1",
        params![session_id, title, source],
    )?;
    Ok(json!({"value": changed > 0}))
}

fn apply_session_activity(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    let Some(object) = payload.as_object() else {
        return Err(WorkerError::InvalidParams);
    };
    if object.len() != 3
        || object
            .keys()
            .any(|key| !matches!(key.as_str(), "ts" | "description" | "provenance"))
    {
        return Err(WorkerError::InvalidParams);
    }
    let when = match object.get("ts") {
        None | Some(Value::Null) => now(),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or(WorkerError::InvalidParams)?,
        Some(_) => return Err(WorkerError::InvalidParams),
    };
    for key in ["description", "provenance"] {
        match object.get(key) {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            _ => return Err(WorkerError::InvalidParams),
        }
    }
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(|value| value.chars().take(512).collect::<String>());
    let provenance = match object.get("provenance").and_then(Value::as_str) {
        Some("user" | "agent" | "system") => object
            .get("provenance")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => Some("unknown".to_owned()),
    };
    transaction.execute(
        "UPDATE session_metadata SET last_activity_at = ?2, last_activity_description = ?3, \
         last_activity_provenance = ?4 WHERE session_id = ?1 \
         AND (last_activity_at IS NULL OR last_activity_at < ?2)",
        params![session_id, when, description, provenance],
    )?;
    Ok(json!({"value": null}))
}

fn apply_session_end(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    let Some(object) = payload.as_object() else {
        return Err(WorkerError::InvalidParams);
    };
    if object.len() != 1 {
        return Err(WorkerError::InvalidParams);
    }
    let Some(end_reason) = object.get("end_reason").and_then(Value::as_str) else {
        return Err(WorkerError::InvalidParams);
    };
    if end_reason.is_empty() {
        return Err(WorkerError::InvalidParams);
    }
    let changed = transaction.execute(
        "UPDATE session_metadata SET ended_at = ?2, end_reason = ?3, \
         runtime_revision = COALESCE(runtime_revision, 0) + 1 \
         WHERE session_id = ?1 AND ended_at IS NULL",
        params![session_id, now(), end_reason],
    )?;
    let _ = changed;
    Ok(json!({"value": null}))
}

fn apply_session_lifecycle(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    if !payload.as_object().is_some_and(|map| map.is_empty()) {
        return Err(WorkerError::InvalidParams);
    }
    let last: Option<String> = transaction
        .query_row(
            "SELECT payload FROM messages WHERE session_id = ?1 \
             ORDER BY sequence DESC LIMIT 1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    let status = match last
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    {
        None => "empty",
        Some(value) => match value.get("role").and_then(Value::as_str) {
            Some("assistant") => match value.get("finish_reason").and_then(Value::as_str) {
                Some("tool_calls") => "awaiting_tools",
                Some("length") => "incomplete",
                _ => "complete",
            },
            Some("tool") => "awaiting_model",
            Some("user") => "awaiting_model",
            _ => "empty",
        },
    };
    Ok(json!({"value": status}))
}

fn apply_usage(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    payload: &Value,
    auxiliary: bool,
) -> Result<Value, WorkerError> {
    let Some(object) = payload.as_object() else {
        return Err(WorkerError::InvalidParams);
    };
    let allowed = [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "api_call_count",
        "estimated_cost_usd",
        "actual_cost_usd",
        "cost_status",
        "cost_source",
        "billing_provider",
        "billing_base_url",
        "billing_mode",
        "model",
        "task",
        "source",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(WorkerError::InvalidParams);
    }
    if auxiliary
        && object
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|task| !task.is_empty())
            .is_none()
    {
        return Err(WorkerError::InvalidParams);
    }
    let field = |key: &str| -> Result<i64, WorkerError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(0),
            Some(value) => non_negative_int(value).ok_or(WorkerError::InvalidParams),
        }
    };
    let input = field("input_tokens")?;
    let output = field("output_tokens")?;
    let cache_read = field("cache_read_tokens")?;
    let cache_write = field("cache_write_tokens")?;
    let reasoning = field("reasoning_tokens")?;
    let calls = if auxiliary {
        object
            .get("api_call_count")
            .map(|_| field("api_call_count"))
            .transpose()?
            .unwrap_or(1)
    } else {
        field("api_call_count")?
    };
    for key in ["estimated_cost_usd", "actual_cost_usd"] {
        if let Some(value) = object.get(key).filter(|value| !value.is_null())
            && !value
                .as_f64()
                .is_some_and(|number| number.is_finite() && (0.0..=1e12).contains(&number))
        {
            return Err(WorkerError::InvalidParams);
        }
    }
    transaction.execute(
        "INSERT INTO session_metadata(session_id, started_at) VALUES (?1, ?2) \
         ON CONFLICT(session_id) DO UPDATE SET started_at = COALESCE(started_at, ?2)",
        params![session_id, now()],
    )?;
    transaction.execute(
        "UPDATE session_metadata SET input_tokens = COALESCE(input_tokens, 0) + ?2, \
         output_tokens = COALESCE(output_tokens, 0) + ?3, \
         cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?4, \
         cache_write_tokens = COALESCE(cache_write_tokens, 0) + ?5, \
         reasoning_tokens = COALESCE(reasoning_tokens, 0) + ?6, \
         api_call_count = COALESCE(api_call_count, 0) + ?7 \
         WHERE session_id = ?1",
        params![
            session_id,
            input,
            output,
            cache_read,
            cache_write,
            reasoning,
            calls
        ],
    )?;
    Ok(json!({"value": null}))
}

fn apply_operation(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    operation: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    match operation {
        "execution.finish" => {
            if !payload.as_object().is_some_and(|map| map.is_empty()) {
                return Err(WorkerError::InvalidParams);
            }
            Ok(json!({"status": "terminal"}))
        }
        "transcript.append" => apply_transcript_append(transaction, session_id, payload),
        "session.title" => apply_session_title(transaction, session_id, payload),
        "session.activity" => apply_session_activity(transaction, session_id, payload),
        "session.end" => apply_session_end(transaction, session_id, payload),
        "session.lifecycle" => apply_session_lifecycle(transaction, session_id, payload),
        "usage.main" => apply_usage(transaction, session_id, payload, false),
        "usage.auxiliary" => apply_usage(transaction, session_id, payload, true),
        _ => Err(WorkerError::InvalidParams),
    }
}

/// One sequence-fenced, idempotent worker persistence receipt.
#[allow(clippy::too_many_arguments)]
pub fn persist_worker_operation(
    root: &Path,
    epoch: i64,
    execution_id: &str,
    session_id: &str,
    generation: i64,
    sequence: i64,
    operation: &str,
    payload: &Value,
) -> Result<Value, WorkerError> {
    validate_text(execution_id)?;
    validate_text(session_id)?;
    if sequence < 1
        || !payload.is_object()
        || !supported_operation(operation)
        || serde_json::to_vec(payload)
            .map(|bytes| bytes.len() > 4 * 1024 * 1024)
            .unwrap_or(true)
    {
        return Err(WorkerError::InvalidParams);
    }
    let encoded =
        serde_json::to_string(payload).map_err(|error| WorkerError::Store(error.to_string()))?;
    let digest = payload_digest(session_id, operation, &encoded);
    let mut connection = open(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = transaction
        .query_row(
            &format!(
                "SELECT {EXECUTION_COLUMNS} FROM rpc_worker_executions WHERE execution_id = ?1"
            ),
            [execution_id],
            execution_from_row,
        )
        .optional()?
        .ok_or(WorkerError::NotFound)?;
    if row.session_id != session_id {
        return Err(WorkerError::PermissionDenied);
    }
    if row.generation != generation {
        return Err(WorkerError::StaleGeneration);
    }
    if row.owner_epoch != epoch {
        return Err(WorkerError::StaleEpoch);
    }
    let old = transaction
        .query_row(
            "SELECT payload_digest, result_json FROM rpc_worker_receipts \
             WHERE execution_id = ?1 AND sequence = ?2",
            params![execution_id, sequence],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((old_digest, old_result)) = old {
        if old_digest != digest {
            return Err(WorkerError::AdmissionConflict);
        }
        if row.status == "terminal" {
            return Err(WorkerError::StaleGeneration);
        }
        return serde_json::from_str(&old_result)
            .map_err(|error| WorkerError::Store(error.to_string()));
    }
    if !matches!(row.status.as_str(), "registered" | "running") {
        return Err(WorkerError::StaleGeneration);
    }
    if sequence != row.last_sequence + 1 {
        return Err(WorkerError::InvalidParams);
    }
    let result = apply_operation(&transaction, session_id, operation, payload)?;
    let result_json =
        serde_json::to_string(&result).map_err(|error| WorkerError::Store(error.to_string()))?;
    transaction.execute(
        "INSERT INTO rpc_worker_receipts(execution_id, sequence, payload_digest, result_json) \
         VALUES (?1, ?2, ?3, ?4)",
        params![execution_id, sequence, digest, result_json],
    )?;
    let status = if operation == "execution.finish" {
        "terminal"
    } else {
        "running"
    };
    transaction.execute(
        "UPDATE rpc_worker_executions SET last_sequence = ?2, status = ?3 \
         WHERE execution_id = ?1",
        params![execution_id, sequence, status],
    )?;
    if operation != "transcript.append" && operation != "session.activity" {
        transaction.execute(
            "UPDATE session_metadata SET runtime_revision = COALESCE(runtime_revision, 0) + 1 \
             WHERE session_id = ?1",
            [session_id],
        )?;
    }
    transaction.commit()?;
    Ok(result)
}
