//! Durable cron failure incidents derived from failed claim outcomes.
//!
//! Upstream `cron/incidents.py` dedups failures by normalized error signature; the Rust port has
//! no execution error ledger, so one incident is keyed by `(job_id, occurrence)` and starts in
//! `detected`. Acking closes it.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, params};

use crate::connect;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronIncident {
    pub id: String,
    pub job_id: String,
    pub occurrence: String,
    pub state: String,
    pub created_at: i64,
    pub acked_at: Option<i64>,
}

/// List incidents, optionally filtered by state, newest first.
pub fn list_incidents(root: &Path, state: Option<&str>) -> Result<Vec<CronIncident>, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection = connect(&db_path)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cron_incidents')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT id, job_id, occurrence, state, created_at, acked_at FROM cron_incidents \
         WHERE (?1 IS NULL OR state = ?1) ORDER BY created_at DESC, id ASC",
    )?;
    let rows = statement.query_map(params![state], |row| {
        Ok(CronIncident {
            id: row.get(0)?,
            job_id: row.get(1)?,
            occurrence: row.get(2)?,
            state: row.get(3)?,
            created_at: row.get(4)?,
            acked_at: row.get(5)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(AdapterError::from)
}

/// Close one incident. Returns false when it does not exist or is already closed.
pub fn ack_incident(root: &Path, id: &str) -> Result<bool, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(false);
    }
    let connection = connect(&db_path)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cron_incidents')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    let changed = connection.execute(
        "UPDATE cron_incidents SET state = 'closed', acked_at = ?2 \
         WHERE id = ?1 AND state != 'closed'",
        params![id, now],
    )?;
    Ok(changed > 0)
}

/// Return one incident by id (read-only helper).
pub fn get_incident(root: &Path, id: &str) -> Result<Option<CronIncident>, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(None);
    }
    let connection = connect(&db_path)?;
    connection
        .query_row(
            "SELECT id, job_id, occurrence, state, created_at, acked_at FROM cron_incidents WHERE id = ?1",
            [id],
            |row| {
                Ok(CronIncident {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    occurrence: row.get(2)?,
                    state: row.get(3)?,
                    created_at: row.get(4)?,
                    acked_at: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(AdapterError::from)
}
