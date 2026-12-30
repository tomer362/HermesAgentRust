//! Durable RPC prompt-admission ledger (`rpc_prompt_admissions` in `sessions.sqlite3`).
//!
//! Bounded port of upstream's `session_admissions` table for the legacy `tui_gateway` RPC
//! transport: submissions record request identity, payload digest, status
//! (`queued`/`started`/`unknown`/`terminal`), terminal outcome, owning process instance and
//! execution generation so `prompt.receipt`, `prompt.cancel`, `prompt.resolve_unknown` and the
//! queued-row controls survive reconnects and owner restarts. Provider-side queue caps and the
//! newer canonical steering-transfer vocabulary are simplified in the RPC module.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{AdapterError, connect};

pub const PROMPT_ADMISSION_QUEUE_MAX: usize = 32;
pub const MAX_TERMINAL_PROMPT_ADMISSIONS: i64 = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct PromptAdmissionRow {
    pub seq: i64,
    pub admission_id: String,
    pub request_id: String,
    pub session_id: String,
    pub profile_name: String,
    pub payload: String,
    pub payload_digest: String,
    pub status: String,
    pub outcome: Option<String>,
    pub owner_epoch: i64,
    pub owner_instance: Option<String>,
    pub generation: Option<i64>,
    pub result_json: Option<String>,
    pub usage_json: Option<String>,
    pub replaces_admission_id: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, thiserror::Error)]
pub enum PromptAdmissionError {
    #[error("admission_conflict")]
    Conflict,
    #[error("not_found")]
    NotFound,
    #[error("admission_started")]
    AdmissionStarted,
    #[error("queue_full")]
    QueueFull,
    #[error("session_idle")]
    SessionIdle,
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] AdapterError),
}

impl From<rusqlite::Error> for PromptAdmissionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(AdapterError::from(error))
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn digest(payload: &str) -> String {
    Sha256::digest(payload.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS rpc_prompt_admissions (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            admission_id TEXT NOT NULL UNIQUE,
            request_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            profile_name TEXT NOT NULL,
            payload TEXT NOT NULL,
            payload_digest TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('queued','started','unknown','terminal')),
            outcome TEXT,
            owner_epoch INTEGER NOT NULL,
            owner_instance TEXT,
            generation INTEGER,
            result_json TEXT,
            usage_json TEXT,
            replaces_admission_id TEXT,
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL,
            UNIQUE (session_id, request_id)
        );
        CREATE INDEX IF NOT EXISTS rpc_prompt_admissions_session_status
            ON rpc_prompt_admissions(session_id, status, seq);",
    )
}

const COLUMNS: &str = "seq, admission_id, request_id, session_id, profile_name, payload, \
     payload_digest, status, outcome, owner_epoch, owner_instance, generation, result_json, \
     usage_json, replaces_admission_id, created_at, updated_at";

fn row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PromptAdmissionRow> {
    Ok(PromptAdmissionRow {
        seq: row.get(0)?,
        admission_id: row.get(1)?,
        request_id: row.get(2)?,
        session_id: row.get(3)?,
        profile_name: row.get(4)?,
        payload: row.get(5)?,
        payload_digest: row.get(6)?,
        status: row.get(7)?,
        outcome: row.get(8)?,
        owner_epoch: row.get(9)?,
        owner_instance: row.get(10)?,
        generation: row.get(11)?,
        result_json: row.get(12)?,
        usage_json: row.get(13)?,
        replaces_admission_id: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
    })
}

fn open(root: &Path) -> Result<Connection, PromptAdmissionError> {
    let (root, _) = crate::prepare_profile_layout(root).map_err(AdapterError::from)?;
    let connection =
        connect(&root.join("sessions.sqlite3")).map_err(PromptAdmissionError::Store)?;
    schema(&connection)?;
    Ok(connection)
}

fn open_existing(root: &Path) -> Result<Option<Connection>, PromptAdmissionError> {
    let path = root.join("sessions.sqlite3");
    if !path.is_file() {
        return Ok(None);
    }
    let connection = connect(&path).map_err(PromptAdmissionError::Store)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = 'rpc_prompt_admissions')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    Ok(Some(connection))
}

pub fn prompt_admission(
    root: &Path,
    admission_id: &str,
) -> Result<Option<PromptAdmissionRow>, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    Ok(connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM rpc_prompt_admissions WHERE admission_id = ?1"),
            [admission_id],
            row_from_row,
        )
        .optional()?)
}

pub fn find_prompt_admission(
    root: &Path,
    session_id: &str,
    request_id: &str,
) -> Result<Option<PromptAdmissionRow>, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    Ok(connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM rpc_prompt_admissions \
                 WHERE session_id = ?1 AND request_id = ?2"
            ),
            params![session_id, request_id],
            row_from_row,
        )
        .optional()?)
}

pub fn next_prompt_generation(root: &Path, session_id: &str) -> Result<i64, PromptAdmissionError> {
    let connection = open(root)?;
    let max: Option<i64> = connection.query_row(
        "SELECT MAX(generation) FROM rpc_prompt_admissions WHERE session_id = ?1",
        [session_id],
        |row| row.get(0),
    )?;
    Ok(max.unwrap_or(0) + 1)
}

pub struct NewPromptAdmission<'a> {
    pub admission_id: &'a str,
    pub request_id: &'a str,
    pub session_id: &'a str,
    pub profile_name: &'a str,
    pub payload: &'a str,
    pub status: &'a str,
    pub outcome: Option<&'a str>,
    pub owner_epoch: i64,
    pub owner_instance: Option<&'a str>,
    pub generation: Option<i64>,
    pub replaces_admission_id: Option<&'a str>,
}

/// Insert one admission row. An exact `(session_id, request_id)` retry with the same payload
/// returns the existing row (`created = false`); a different payload is `admission_conflict`.
/// A replacement cancels the still-queued old row and admits the new row in one transaction.
pub fn admit_prompt(
    root: &Path,
    new: NewPromptAdmission<'_>,
) -> Result<(PromptAdmissionRow, bool), PromptAdmissionError> {
    let mut connection = open(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let payload_digest = digest(new.payload);
    let existing = transaction
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM rpc_prompt_admissions \
                 WHERE session_id = ?1 AND request_id = ?2"
            ),
            params![new.session_id, new.request_id],
            row_from_row,
        )
        .optional()?;
    if let Some(existing) = existing {
        if existing.payload_digest != payload_digest {
            return Err(PromptAdmissionError::Conflict);
        }
        if let Some(replaces) = new.replaces_admission_id {
            if existing.replaces_admission_id.as_deref() != Some(replaces) {
                return Err(PromptAdmissionError::Conflict);
            }
            let old = transaction
                .query_row(
                    &format!("SELECT {COLUMNS} FROM rpc_prompt_admissions WHERE admission_id = ?1"),
                    [replaces],
                    row_from_row,
                )
                .optional()?;
            if !old.is_some_and(|old| {
                old.status == "terminal" && old.outcome.as_deref() == Some("cancelled")
            }) {
                return Err(PromptAdmissionError::Conflict);
            }
        }
        return Ok((existing, false));
    }
    if let Some(replaces) = new.replaces_admission_id {
        let old = transaction
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM rpc_prompt_admissions \
                     WHERE admission_id = ?1 AND session_id = ?2"
                ),
                params![replaces, new.session_id],
                row_from_row,
            )
            .optional()?;
        let Some(old) = old else {
            return Err(PromptAdmissionError::NotFound);
        };
        if old.status != "queued" {
            return Err(PromptAdmissionError::AdmissionStarted);
        }
        transaction.execute(
            "UPDATE rpc_prompt_admissions SET status = 'terminal', outcome = 'cancelled', \
             updated_at = ?2 WHERE admission_id = ?1 AND status = 'queued'",
            params![replaces, now()],
        )?;
    }
    let queued: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM rpc_prompt_admissions \
         WHERE session_id = ?1 AND status = 'queued'",
        [new.session_id],
        |row| row.get(0),
    )?;
    if queued >= PROMPT_ADMISSION_QUEUE_MAX as i64 {
        return Err(PromptAdmissionError::QueueFull);
    }
    let stamp = now();
    transaction.execute(
        "INSERT INTO rpc_prompt_admissions(admission_id, request_id, session_id, profile_name, \
         payload, payload_digest, status, outcome, owner_epoch, owner_instance, generation, \
         replaces_admission_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
        params![
            new.admission_id,
            new.request_id,
            new.session_id,
            new.profile_name,
            new.payload,
            payload_digest,
            new.status,
            new.outcome,
            new.owner_epoch,
            new.owner_instance,
            new.generation,
            new.replaces_admission_id,
            stamp,
        ],
    )?;
    let seq = transaction.last_insert_rowid();
    transaction.execute(
        "DELETE FROM rpc_prompt_admissions WHERE seq IN (\
             SELECT seq FROM rpc_prompt_admissions \
             WHERE session_id = ?1 AND status = 'terminal' \
             ORDER BY seq DESC LIMIT -1 OFFSET ?2)",
        params![new.session_id, MAX_TERMINAL_PROMPT_ADMISSIONS],
    )?;
    let row = transaction.query_row(
        &format!("SELECT {COLUMNS} FROM rpc_prompt_admissions WHERE seq = ?1"),
        [seq],
        row_from_row,
    )?;
    transaction.commit()?;
    Ok((row, true))
}

/// Move a queued admission to `started` with its execution generation.
pub fn start_prompt_admission(
    root: &Path,
    admission_id: &str,
    generation: i64,
    owner_epoch: i64,
    owner_instance: &str,
) -> Result<Option<PromptAdmissionRow>, PromptAdmissionError> {
    let connection = open(root)?;
    let changed = connection.execute(
        "UPDATE rpc_prompt_admissions SET status = 'started', generation = ?2, \
         owner_epoch = ?3, owner_instance = ?4, updated_at = ?5 \
         WHERE admission_id = ?1 AND status = 'queued'",
        params![admission_id, generation, owner_epoch, owner_instance, now()],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    prompt_admission(root, admission_id)
}

/// Settle one admission to terminal. No-op (`false`) when the row is already terminal.
pub fn settle_prompt_admission(
    root: &Path,
    admission_id: &str,
    outcome: &str,
    result_json: Option<&str>,
    usage_json: Option<&str>,
) -> Result<bool, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(false);
    };
    let changed = connection.execute(
        "UPDATE rpc_prompt_admissions SET status = 'terminal', outcome = ?2, \
         result_json = COALESCE(?3, result_json), usage_json = COALESCE(?4, usage_json), \
         updated_at = ?5 WHERE admission_id = ?1 AND status != 'terminal'",
        params![admission_id, outcome, result_json, usage_json, now()],
    )?;
    Ok(changed > 0)
}

/// Cancel a queued admission if still queued; returns the row after the write.
pub fn cancel_prompt_admission(
    root: &Path,
    admission_id: &str,
) -> Result<Option<PromptAdmissionRow>, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    connection.execute(
        "UPDATE rpc_prompt_admissions SET status = 'terminal', outcome = 'cancelled', \
         updated_at = ?2 WHERE admission_id = ?1 AND status = 'queued'",
        params![admission_id, now()],
    )?;
    drop(connection);
    prompt_admission(root, admission_id)
}

/// A `started` row stamped by another owner process becomes `unknown` after restart, matching
/// upstream recovery (never replayed automatically).
pub fn mark_prompt_admission_unknown_if_foreign(
    root: &Path,
    admission_id: &str,
    current_instance: &str,
) -> Result<Option<PromptAdmissionRow>, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    connection.execute(
        "UPDATE rpc_prompt_admissions SET status = 'unknown', updated_at = ?3 \
         WHERE admission_id = ?1 AND status = 'started' \
         AND (owner_instance IS NULL OR owner_instance != ?2)",
        params![admission_id, current_instance, now()],
    )?;
    drop(connection);
    prompt_admission(root, admission_id)
}

/// Hand a still-queued admission to the running turn's generation as a steer transfer. The row
/// reads terminal/`steering` until the turn settles it to `steered` or `interrupted`; an exact
/// retry of a committed transfer replays the row (`fresh = false`).
pub fn steer_prompt_admission(
    root: &Path,
    admission_id: &str,
    generation: i64,
    owner_epoch: i64,
    owner_instance: &str,
) -> Result<(PromptAdmissionRow, bool), PromptAdmissionError> {
    let mut connection = open(root)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = transaction
        .query_row(
            &format!("SELECT {COLUMNS} FROM rpc_prompt_admissions WHERE admission_id = ?1"),
            [admission_id],
            row_from_row,
        )
        .optional()?
        .ok_or(PromptAdmissionError::NotFound)?;
    if row.status == "terminal" && matches!(row.outcome.as_deref(), Some("steering" | "steered")) {
        return Ok((row, false));
    }
    if row.status != "queued" {
        return Err(PromptAdmissionError::AdmissionStarted);
    }
    let active: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM rpc_prompt_admissions \
         WHERE session_id = ?1 AND status = 'started' AND generation = ?2 \
         AND owner_instance = ?3)",
        params![row.session_id, generation, owner_instance],
        |row| row.get(0),
    )?;
    if !active {
        return Err(PromptAdmissionError::SessionIdle);
    }
    let changed = transaction.execute(
        "UPDATE rpc_prompt_admissions SET status = 'terminal', outcome = 'steering', \
         generation = ?2, owner_epoch = ?3, owner_instance = ?4, updated_at = ?5 \
         WHERE admission_id = ?1 AND status = 'queued'",
        params![admission_id, generation, owner_epoch, owner_instance, now()],
    )?;
    if changed != 1 {
        return Err(PromptAdmissionError::AdmissionStarted);
    }
    let updated = transaction.query_row(
        &format!("SELECT {COLUMNS} FROM rpc_prompt_admissions WHERE admission_id = ?1"),
        [admission_id],
        row_from_row,
    )?;
    transaction.commit()?;
    Ok((updated, true))
}

/// Settle steer transfers bound to a finished turn generation (`steered` when the turn
/// completed with the text, `interrupted` otherwise). Bounded: a transfer settles with its
/// receiving turn rather than returning to the FIFO when it was not consumed.
pub fn settle_prompt_steers(
    root: &Path,
    session_id: &str,
    generation: i64,
    completed: bool,
) -> Result<usize, PromptAdmissionError> {
    let Some(connection) = open_existing(root)? else {
        return Ok(0);
    };
    let outcome = if completed { "steered" } else { "interrupted" };
    let changed = connection.execute(
        "UPDATE rpc_prompt_admissions SET outcome = ?3, updated_at = ?4 \
         WHERE session_id = ?1 AND generation = ?2 AND status = 'terminal' \
         AND outcome = 'steering'",
        params![session_id, generation, outcome, now()],
    )?;
    Ok(changed)
}
