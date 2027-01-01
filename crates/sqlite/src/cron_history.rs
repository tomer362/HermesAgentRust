//! Read-only cron execution history from the profile's claim and outcome tables.
//!
//! Upstream `cron runs` reads a dedicated executions ledger. The Rust port has durable claims
//! (`cron_claims`) and terminal outcomes (`cron_outcomes`), so this view merges them.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronRunRecord {
    pub job_id: String,
    pub occurrence: String,
    pub status: String,
    pub claimed_at: Option<i64>,
    pub reason: Option<String>,
}

/// List claims and terminal outcomes newest-first, optionally filtered by job.
pub fn cron_run_history(
    root: &Path,
    job_filter: Option<&str>,
    limit: u32,
) -> Result<Vec<CronRunRecord>, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection: Connection = crate::connect_existing(&db_path)?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    let mut records = Vec::new();
    if has_table("cron_claims")? {
        let mut statement = connection.prepare(
            "SELECT job_id, occurrence, claimed_at FROM cron_claims ORDER BY occurrence DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(CronRunRecord {
                job_id: row.get(0)?,
                occurrence: row.get(1)?,
                status: "claimed".to_owned(),
                claimed_at: row.get(2)?,
                reason: None,
            })
        })?;
        for row in rows {
            records.push(row?);
        }
    }
    if has_table("cron_outcomes")? {
        let mut statement = connection.prepare(
            "SELECT job_id, occurrence, outcome FROM cron_outcomes ORDER BY occurrence DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(CronRunRecord {
                job_id: row.get(0)?,
                occurrence: row.get(1)?,
                status: row.get(2)?,
                claimed_at: None,
                reason: None,
            })
        })?;
        for row in rows {
            records.push(row?);
        }
    }
    if has_table("cron_cancellations")? {
        let mut statement = connection.prepare(
            "SELECT job_id, occurrence, reason, cancelled_at FROM cron_cancellations ORDER BY occurrence DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(CronRunRecord {
                job_id: row.get(0)?,
                occurrence: row.get(1)?,
                status: "cancelled".to_owned(),
                claimed_at: row.get(3)?,
                reason: row.get(2)?,
            })
        })?;
        for row in rows {
            records.push(row?);
        }
    }
    // Scheduler execution-ledger rows not represented by claims/outcomes (missed bookings and
    // unknown/failed terminal attempts) are joined in so `cron runs` shows skipped slots.
    let executions_db = root.join("cron").join("executions.db");
    if executions_db.is_file() {
        let exec_connection = crate::connect_existing(&executions_db)?;
        let has_executions = exec_connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='executions')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if has_executions {
            let mut statement = exec_connection.prepare(
                "SELECT job_id, COALESCE(scheduled_instant, claimed_at), status, error, \
                        CAST(strftime('%s', claimed_at) AS INTEGER) \
                 FROM executions WHERE status IN ('missed','unknown') \
                 ORDER BY claimed_at DESC",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(CronRunRecord {
                    job_id: row.get(0)?,
                    occurrence: row.get(1)?,
                    status: row.get(2)?,
                    claimed_at: row.get(4)?,
                    reason: row.get(3)?,
                })
            })?;
            for row in rows {
                records.push(row?);
            }
        }
    }
    if let Some(filter) = job_filter
        .map(str::trim)
        .filter(|filter| !filter.is_empty())
    {
        records.retain(|record| record.job_id == filter);
    }
    records.sort_by(|left, right| {
        right
            .occurrence
            .cmp(&left.occurrence)
            .then(left.job_id.cmp(&right.job_id))
    });
    records.truncate(limit as usize);
    Ok(records)
}

/// Whether *job_id* currently holds a durable in-flight claim in the profile's
/// `sessions.sqlite3` (`cron_claims`). Missing stores/tables answer false.
pub fn cron_claim_exists(root: &Path, job_id: &str) -> Result<bool, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(false);
    }
    let connection: Connection = crate::connect_existing(&db_path)?;
    let has_table = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cron_claims')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_table {
        return Ok(false);
    }
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM cron_claims WHERE job_id = ?1)",
        [job_id],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Cancel one job's outstanding durable claim, recording a terminal `cancelled` outcome and the
/// operator reason (`SqliteCronClaims::cancel`, upstream `cron.cancellation.cancel_run`). Returns
/// the fenced claim token when a claim was released; never creates the store or claim tables.
pub fn cancel_cron_run(
    root: &Path,
    job_id: &str,
    reason: Option<&str>,
) -> Result<Option<String>, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(None);
    }
    let mut connection: Connection = crate::connect(&db_path)?;
    let has_table = |connection: &Connection, name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    if !has_table(&connection, "cron_claims")? {
        return Ok(None);
    }
    let has_token = connection
        .prepare("PRAGMA table_info(cron_claims)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|column| column == "token");
    if !has_token {
        return Ok(None);
    }
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let claim: Option<(String, String)> = transaction
        .query_row(
            "SELECT occurrence, token FROM cron_claims WHERE job_id = ?1",
            [job_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((occurrence, token)) = claim else {
        transaction.commit()?;
        return Ok(None);
    };
    let removed = transaction.execute(
        "DELETE FROM cron_claims WHERE job_id = ?1 AND occurrence = ?2 AND token = ?3",
        params![job_id, occurrence, token],
    )?;
    if removed != 1 {
        transaction.commit()?;
        return Ok(None);
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS cron_outcomes (
            job_id TEXT NOT NULL,
            occurrence TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK(outcome IN ('succeeded', 'failed', 'cancelled')),
            PRIMARY KEY(job_id, occurrence)
        );
        CREATE TABLE IF NOT EXISTS cron_cancellations (
            job_id TEXT NOT NULL,
            occurrence TEXT NOT NULL,
            reason TEXT,
            cancelled_at INTEGER NOT NULL,
            PRIMARY KEY(job_id, occurrence)
        );",
    )?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    transaction.execute(
        "INSERT INTO cron_outcomes(job_id, occurrence, outcome) VALUES (?1, ?2, 'cancelled') \
         ON CONFLICT(job_id, occurrence) DO UPDATE SET outcome = 'cancelled'",
        params![job_id, occurrence],
    )?;
    transaction.execute(
        "INSERT INTO cron_cancellations(job_id, occurrence, reason, cancelled_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(job_id, occurrence) DO UPDATE SET reason = excluded.reason, \
         cancelled_at = excluded.cancelled_at",
        params![job_id, occurrence, reason, now],
    )?;
    transaction.commit()?;
    Ok(Some(token))
}
