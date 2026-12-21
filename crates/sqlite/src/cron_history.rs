//! Read-only cron execution history from the profile's claim and outcome tables.
//!
//! Upstream `cron runs` reads a dedicated executions ledger. The Rust port has durable claims
//! (`cron_claims`) and terminal outcomes (`cron_outcomes`), so this view merges them.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::Connection;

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
