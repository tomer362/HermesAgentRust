//! Durable cron execution ledger (`cron/executions.db`), reduced from upstream
//! `cron/executions.py`. Every dispatch attempt is recorded before side effects so stale-owner
//! recovery, missed-occurrence booking and delivery outcomes survive a restart.

use std::fs;
use std::path::{Path, PathBuf};

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OptionalExtension, params};

use crate::connect;

pub const MAX_TERMINAL_EXECUTIONS: i64 = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExecution {
    pub id: String,
    pub job_id: String,
    pub source: String,
    pub process_id: String,
    pub pid: i64,
    pub process_started_at: Option<i64>,
    pub status: String,
    pub claimed_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: Option<String>,
    pub delivery_outcome: Option<String>,
    pub scheduled_instant: Option<String>,
    pub progress_at: Option<String>,
}

fn db_path(root: &Path) -> PathBuf {
    root.join("cron").join("executions.db")
}

fn open_conn(root: &Path) -> Result<Connection, AdapterError> {
    let cron = root.join("cron");
    fs::create_dir_all(&cron)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&cron)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(0o700);
            fs::set_permissions(&cron, permissions)?;
        }
    }
    let path = db_path(root);
    let connection = connect(&path)?;
    connection.execute_batch(
        "PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS executions (
             id TEXT PRIMARY KEY,
             job_id TEXT NOT NULL,
             source TEXT NOT NULL,
             process_id TEXT NOT NULL,
             pid INTEGER NOT NULL,
             process_started_at INTEGER,
             status TEXT NOT NULL CHECK(status IN
               ('claimed','running','completed','failed','unknown','cancelled','missed')),
             handoff_pending INTEGER NOT NULL DEFAULT 0,
             handoff_started_at REAL,
             claimed_at TEXT NOT NULL,
             started_at TEXT,
             finished_at TEXT,
             error TEXT,
             delivery_outcome TEXT,
             scheduled_instant TEXT,
             progress_at TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_executions_job_claimed
             ON executions(job_id, claimed_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_executions_status_claimed
             ON executions(status, claimed_at DESC, id DESC);",
    )?;
    Ok(connection)
}

fn row(record: &rusqlite::Row<'_>) -> rusqlite::Result<CronExecution> {
    Ok(CronExecution {
        id: record.get(0)?,
        job_id: record.get(1)?,
        source: record.get(2)?,
        process_id: record.get(3)?,
        pid: record.get(4)?,
        process_started_at: record.get(5)?,
        status: record.get(6)?,
        claimed_at: record.get(7)?,
        started_at: record.get(8)?,
        finished_at: record.get(9)?,
        error: record.get(10)?,
        delivery_outcome: record.get(11)?,
        scheduled_instant: record.get(12)?,
        progress_at: record.get(13)?,
    })
}

const SELECT: &str = "SELECT id, job_id, source, process_id, pid, process_started_at, status, \
     claimed_at, started_at, finished_at, error, delivery_outcome, scheduled_instant, progress_at \
     FROM executions";

fn prune(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute(
        "DELETE FROM executions WHERE id IN (
             SELECT id FROM executions
             WHERE status IN ('completed','failed','unknown','cancelled','missed')
             ORDER BY claimed_at DESC, id DESC LIMIT -1 OFFSET ?1
         )",
        [MAX_TERMINAL_EXECUTIONS],
    )?;
    Ok(())
}

/// Profile-scoped durable execution ledger. Timestamps are caller-supplied so fake clocks are
/// deterministic.
#[derive(Clone, Debug)]
pub struct CronExecutions {
    root: PathBuf,
}

impl CronExecutions {
    pub fn open(root: PathBuf) -> Result<Self, AdapterError> {
        open_conn(&root)?;
        Ok(Self { root })
    }

    /// Persist a claimed attempt before executor/provider dispatch.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        job_id: &str,
        source: &str,
        scheduled_instant: Option<&str>,
        process_id: &str,
        pid: i64,
        process_started_at: Option<i64>,
        now: &str,
    ) -> Result<CronExecution, AdapterError> {
        let id = uuid::Uuid::new_v4().to_string();
        let connection = open_conn(&self.root)?;
        connection.execute(
            "INSERT INTO executions(
                id, job_id, source, process_id, pid, process_started_at,
                status, claimed_at, scheduled_instant)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'claimed', ?7, ?8)",
            params![
                id,
                job_id,
                source,
                process_id,
                pid,
                process_started_at,
                now,
                scheduled_instant
            ],
        )?;
        Ok(self.get(&id)?.unwrap_or(CronExecution {
            id,
            job_id: job_id.to_owned(),
            source: source.to_owned(),
            process_id: process_id.to_owned(),
            pid,
            process_started_at,
            status: "claimed".to_owned(),
            claimed_at: now.to_owned(),
            started_at: None,
            finished_at: None,
            error: None,
            delivery_outcome: None,
            scheduled_instant: scheduled_instant.map(str::to_owned),
            progress_at: None,
        }))
    }

    /// `claimed` -> `running` under the owning process fence.
    pub fn mark_running(
        &self,
        id: &str,
        process_id: &str,
        pid: i64,
        now: &str,
    ) -> Result<Option<CronExecution>, AdapterError> {
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET status='running', started_at=?
             WHERE id=? AND status='claimed' AND process_id=? AND pid=?",
            params![now, id, process_id, pid],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        self.get(id)
    }

    /// Record the attempt's terminal state once. Terminal rows are immutable.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &self,
        id: &str,
        process_id: &str,
        pid: i64,
        success: bool,
        error: Option<&str>,
        cancelled: bool,
        delivery_outcome: Option<&str>,
        now: &str,
    ) -> Result<Option<CronExecution>, AdapterError> {
        let status = if cancelled {
            "cancelled"
        } else if success {
            "completed"
        } else {
            "failed"
        };
        let detail = if success {
            None
        } else {
            Some(
                error
                    .unwrap_or("unknown failure")
                    .chars()
                    .take(500)
                    .collect::<String>(),
            )
        };
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET status=?, finished_at=?, error=?, delivery_outcome=?
             WHERE id=? AND status IN ('claimed','running') AND process_id=? AND pid=?",
            params![status, now, detail, delivery_outcome, id, process_id, pid],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        prune(&connection)?;
        self.get(id)
    }

    /// Book a skipped occurrence (`missed xN`). Never started, so no owner fence applies.
    #[allow(clippy::too_many_arguments)]
    pub fn record_missed(
        &self,
        job_id: &str,
        count: i64,
        first_instant: Option<&str>,
        detail: &str,
        process_id: &str,
        pid: i64,
        process_started_at: Option<i64>,
        now: &str,
    ) -> Result<Option<CronExecution>, AdapterError> {
        if count < 1 {
            return Ok(None);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let error = format!("missed \u{00d7}{count} ({detail})");
        let connection = open_conn(&self.root)?;
        connection.execute(
            "INSERT INTO executions(
                id, job_id, source, process_id, pid, process_started_at,
                status, claimed_at, finished_at, error, scheduled_instant)
             VALUES (?1, ?2, 'scheduler', ?3, ?4, ?5, 'missed', ?6, ?6, ?7, ?8)",
            params![
                id,
                job_id,
                process_id,
                pid,
                process_started_at,
                now,
                error,
                first_instant
            ],
        )?;
        prune(&connection)?;
        self.get(&id)
    }

    pub fn get(&self, id: &str) -> Result<Option<CronExecution>, AdapterError> {
        let connection = open_conn(&self.root)?;
        Ok(connection
            .query_row(&format!("{SELECT} WHERE id=?1"), [id], row)
            .optional()?)
    }

    pub fn latest(&self, job_id: &str) -> Result<Option<CronExecution>, AdapterError> {
        let connection = open_conn(&self.root)?;
        Ok(connection
            .query_row(
                &format!("{SELECT} WHERE job_id=?1 ORDER BY claimed_at DESC, id DESC LIMIT 1"),
                [job_id],
                row,
            )
            .optional()?)
    }

    pub fn list(
        &self,
        job_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<CronExecution>, AdapterError> {
        let connection = open_conn(&self.root)?;
        let limit = i64::from(limit.clamp(1, 500));
        let mut out = Vec::new();
        if let Some(job_id) = job_id {
            let mut statement = connection.prepare(&format!(
                "{SELECT} WHERE job_id=?1 ORDER BY claimed_at DESC, id DESC LIMIT ?2"
            ))?;
            let rows = statement.query_map(params![job_id, limit], row)?;
            for entry in rows {
                out.push(entry?);
            }
        } else {
            let mut statement = connection.prepare(&format!(
                "{SELECT} ORDER BY claimed_at DESC, id DESC LIMIT ?1"
            ))?;
            let rows = statement.query_map([limit], row)?;
            for entry in rows {
                out.push(entry?);
            }
        }
        Ok(out)
    }

    /// Every attempt still marked claimed/running (candidates for stale-owner recovery).
    pub fn inflight(&self) -> Result<Vec<CronExecution>, AdapterError> {
        let connection = open_conn(&self.root)?;
        let mut statement = connection.prepare(&format!(
            "{SELECT} WHERE status IN ('claimed','running') ORDER BY claimed_at ASC"
        ))?;
        let rows = statement.query_map([], row)?;
        let mut out = Vec::new();
        for entry in rows {
            out.push(entry?);
        }
        Ok(out)
    }

    /// Fence an abandoned attempt as `unknown` (never replayed automatically).
    pub fn terminalize(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
        now: &str,
    ) -> Result<bool, AdapterError> {
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET status=?, finished_at=?, error=?
             WHERE id=? AND status IN ('claimed','running')",
            params![status, now, error, id],
        )?;
        Ok(changed == 1)
    }

    /// Replace a terminal attempt's `queued` delivery outcome with the real result. A crashed
    /// attempt terminalized as `unknown` with no outcome also accepts the queue's failed result.
    pub fn settle_delivery_outcome(&self, id: &str, outcome: &str) -> Result<bool, AdapterError> {
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET delivery_outcome=?
             WHERE id=? AND (delivery_outcome='queued'
                              OR (delivery_outcome IS NULL AND status='unknown'))
               AND status IN ('completed','failed','unknown')",
            params![outcome, id],
        )?;
        Ok(changed == 1)
    }

    /// Rewrite an earlier inline delivery failure when a ledger retry later succeeds (or fails
    /// terminally). Only `queued`/`failed` outcomes of a terminal attempt are eligible.
    pub fn settle_delivery_retry_outcome(
        &self,
        id: &str,
        outcome: &str,
    ) -> Result<bool, AdapterError> {
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET delivery_outcome=?
             WHERE id=? AND delivery_outcome IN ('queued','failed')
               AND status IN ('completed','failed','unknown')",
            params![outcome, id],
        )?;
        Ok(changed == 1)
    }

    /// Touch the progress stamp of a running attempt owned by this process.
    pub fn touch_progress(
        &self,
        id: &str,
        process_id: &str,
        pid: i64,
        now: &str,
    ) -> Result<bool, AdapterError> {
        let connection = open_conn(&self.root)?;
        let changed = connection.execute(
            "UPDATE executions SET progress_at=?
             WHERE id=? AND status IN ('claimed','running') AND process_id=? AND pid=?",
            params![now, id, process_id, pid],
        )?;
        Ok(changed == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_are_durable_and_terminal_rows_are_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let store = CronExecutions::open(dir.path().into()).unwrap();
        let claimed = store
            .create(
                "job",
                "test",
                Some("2030-01-01T10:00:00Z"),
                "proc",
                42,
                Some(99),
                "2030-01-01T10:00:00Z",
            )
            .unwrap();
        assert_eq!(claimed.status, "claimed");
        let running = store
            .mark_running(&claimed.id, "proc", 42, "2030-01-01T10:00:01Z")
            .unwrap()
            .unwrap();
        assert_eq!(running.status, "running");
        assert!(
            store
                .mark_running(&claimed.id, "other", 42, "2030-01-01T10:00:02Z")
                .unwrap()
                .is_none()
        );
        let done = store
            .finish(
                &claimed.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("delivered"),
                "2030-01-01T10:00:03Z",
            )
            .unwrap()
            .unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(done.delivery_outcome.as_deref(), Some("delivered"));
        assert!(
            store
                .finish(
                    &claimed.id,
                    "proc",
                    42,
                    false,
                    Some("late"),
                    false,
                    None,
                    "2030-01-01T10:00:04Z"
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(store.latest("job").unwrap().unwrap(), done);
    }

    #[test]
    fn missed_rows_and_delivery_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let store = CronExecutions::open(dir.path().into()).unwrap();
        let missed = store
            .record_missed(
                "job",
                3,
                Some("2030-01-01T10:00:00Z"),
                "slept",
                "proc",
                42,
                None,
                "2030-01-01T11:00:00Z",
            )
            .unwrap()
            .unwrap();
        assert_eq!(missed.status, "missed");
        assert!(missed.error.unwrap().contains("missed \u{00d7}3"));
        let claimed = store
            .create(
                "job",
                "test",
                None,
                "proc",
                42,
                None,
                "2030-01-01T11:00:00Z",
            )
            .unwrap();
        store
            .finish(
                &claimed.id,
                "proc",
                42,
                true,
                None,
                false,
                Some("queued"),
                "2030-01-01T11:00:01Z",
            )
            .unwrap();
        assert!(
            store
                .settle_delivery_outcome(&claimed.id, "failed")
                .unwrap()
        );
        assert!(
            !store
                .settle_delivery_outcome(&claimed.id, "delivered")
                .unwrap()
        );
        assert_eq!(
            store
                .get(&claimed.id)
                .unwrap()
                .unwrap()
                .delivery_outcome
                .as_deref(),
            Some("failed")
        );
    }
}
