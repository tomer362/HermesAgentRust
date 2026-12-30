//! Durable pending-approval projection (`pending_approvals` in `sessions.sqlite3`).
//!
//! The live waiters stay process-local in `hermes-gateway`; this table is the replay-safe
//! projection upstream keeps beside `gateway/approval_actor.py` + `approval/gate.py`: each
//! registered request is stored with its authority and lifecycle status so a restarted host or
//! diagnostics surface can inspect what was pending, what was answered, and what timed out or
//! was withdrawn. Rows are bounded by a TTL and deleted once terminal history is pruned.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{AdapterError, connect};

pub const MAX_APPROVAL_ROWS: i64 = 2048;
pub const APPROVAL_RETENTION_SECONDS: f64 = 24.0 * 3600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalQueueStatus {
    Pending,
    Resolved,
    TimedOut,
    Cancelled,
}

impl ApprovalQueueStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolved => "resolved",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "resolved" => Self::Resolved,
            "timed_out" => Self::TimedOut,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }
}

/// One projected approval request. `authority_json` stores the requester/approver/admin policy
/// snapshot, and `resolution` carries the chosen scope (`once`/`session`/`always`/`deny`).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApprovalRecord {
    pub request_id: String,
    pub session_key: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub command: String,
    pub description: String,
    pub allow_once: bool,
    pub allow_session: bool,
    pub allow_permanent: bool,
    pub smart_denied: bool,
    pub authority_json: String,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub sequence: i64,
    pub status: ApprovalQueueStatus,
    pub resolution: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
    pub settled_at: Option<f64>,
}

/// Parameters for inserting/refreshing one pending approval row.
#[derive(Clone, Debug, PartialEq)]
pub struct NewPendingApproval {
    pub request_id: String,
    pub session_key: String,
    pub run_id: Option<String>,
    pub tool_name: String,
    pub command: String,
    pub description: String,
    pub allow_once: bool,
    pub allow_session: bool,
    pub allow_permanent: bool,
    pub smart_denied: bool,
    pub authority_json: String,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub sequence: i64,
}

#[derive(Clone, Debug)]
pub struct SqliteApprovalQueue {
    db_path: PathBuf,
}

impl SqliteApprovalQueue {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            db_path: root.join("sessions.sqlite3"),
        }
    }

    fn connection(&self) -> Result<Connection, AdapterError> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(&self.db_path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS pending_approvals (
                request_id TEXT PRIMARY KEY NOT NULL,
                session_key TEXT NOT NULL,
                run_id TEXT,
                tool_name TEXT NOT NULL,
                command TEXT NOT NULL,
                description TEXT NOT NULL,
                allow_once INTEGER NOT NULL,
                allow_session INTEGER NOT NULL,
                allow_permanent INTEGER NOT NULL,
                smart_denied INTEGER NOT NULL,
                authority_json TEXT NOT NULL,
                platform TEXT,
                chat_id TEXT,
                thread_id TEXT,
                sequence INTEGER NOT NULL,
                status TEXT NOT NULL,
                resolution TEXT,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                settled_at REAL
            );
            CREATE INDEX IF NOT EXISTS pending_approvals_session
                ON pending_approvals(session_key, sequence);
            CREATE INDEX IF NOT EXISTS pending_approvals_run
                ON pending_approvals(run_id, sequence);
            CREATE INDEX IF NOT EXISTS pending_approvals_updated
                ON pending_approvals(updated_at);",
        )?;
        Ok(connection)
    }

    /// Insert a pending projection row, keeping the original `created_at` if the id is retried.
    pub fn record_pending(
        &self,
        approval: &NewPendingApproval,
        now: f64,
    ) -> Result<(), AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created_at: Option<f64> = transaction
            .query_row(
                "SELECT created_at FROM pending_approvals WHERE request_id = ?1",
                [&approval.request_id],
                |row| row.get(0),
            )
            .optional()?;
        transaction.execute(
            "INSERT INTO pending_approvals(
                request_id, session_key, run_id, tool_name, command, description,
                allow_once, allow_session, allow_permanent, smart_denied, authority_json,
                platform, chat_id, thread_id, sequence, status, resolution,
                created_at, updated_at, settled_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                       'pending', NULL, ?16, ?16, NULL)
             ON CONFLICT(request_id) DO UPDATE SET
                session_key = excluded.session_key, run_id = excluded.run_id,
                tool_name = excluded.tool_name, command = excluded.command,
                description = excluded.description, allow_once = excluded.allow_once,
                allow_session = excluded.allow_session,
                allow_permanent = excluded.allow_permanent,
                smart_denied = excluded.smart_denied, authority_json = excluded.authority_json,
                platform = excluded.platform, chat_id = excluded.chat_id,
                thread_id = excluded.thread_id, sequence = excluded.sequence,
                status = 'pending', resolution = NULL, updated_at = excluded.updated_at,
                settled_at = NULL",
            params![
                approval.request_id,
                approval.session_key,
                approval.run_id,
                approval.tool_name,
                approval.command,
                approval.description,
                i64::from(approval.allow_once),
                i64::from(approval.allow_session),
                i64::from(approval.allow_permanent),
                i64::from(approval.smart_denied),
                approval.authority_json,
                approval.platform,
                approval.chat_id,
                approval.thread_id,
                approval.sequence,
                created_at.unwrap_or(now),
            ],
        )?;
        transaction.execute(
            "DELETE FROM pending_approvals
             WHERE status != 'pending' AND updated_at < ?1",
            params![now - APPROVAL_RETENTION_SECONDS],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })?;
        if total > MAX_APPROVAL_ROWS {
            transaction.execute(
                "DELETE FROM pending_approvals WHERE request_id IN (
                    SELECT request_id FROM pending_approvals
                    WHERE status != 'pending'
                    ORDER BY updated_at ASC LIMIT ?1
                 )",
                [total - MAX_APPROVAL_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Settle one pending projection with a terminal status and optional resolution scope.
    pub fn settle(
        &self,
        request_id: &str,
        status: ApprovalQueueStatus,
        resolution: Option<&str>,
        now: f64,
    ) -> Result<bool, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE pending_approvals SET status = ?2, resolution = ?3,
             updated_at = ?4, settled_at = ?4
             WHERE request_id = ?1 AND status = 'pending'",
            params![request_id, status.as_str(), resolution, now],
        )?;
        Ok(changed > 0)
    }

    /// Settle every pending projection for a session/run (clear_session, turn end, shutdown).
    pub fn settle_scope(
        &self,
        session_key: Option<&str>,
        run_id: Option<&str>,
        status: ApprovalQueueStatus,
        now: f64,
    ) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let changed = match (session_key, run_id) {
            (Some(session_key), _) => connection.execute(
                "UPDATE pending_approvals SET status = ?2, updated_at = ?3, settled_at = ?3
                 WHERE session_key = ?1 AND status = 'pending'",
                params![session_key, status.as_str(), now],
            )?,
            (None, Some(run_id)) => connection.execute(
                "UPDATE pending_approvals SET status = ?2, updated_at = ?3, settled_at = ?3
                 WHERE run_id = ?1 AND status = 'pending'",
                params![run_id, status.as_str(), now],
            )?,
            (None, None) => connection.execute(
                "UPDATE pending_approvals SET status = ?1, updated_at = ?2, settled_at = ?2
                 WHERE status = 'pending'",
                params![status.as_str(), now],
            )?,
        };
        Ok(changed)
    }

    pub fn get(&self, request_id: &str) -> Result<Option<PendingApprovalRecord>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(None);
        }
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                &format!("{SELECT_APPROVAL} WHERE request_id = ?1"),
                [request_id],
                approval_from_row,
            )
            .optional()?)
    }

    pub fn pending_for_session(
        &self,
        session_key: &str,
    ) -> Result<Vec<PendingApprovalRecord>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{SELECT_APPROVAL} WHERE session_key = ?1 AND status = 'pending' \
             ORDER BY sequence ASC"
        ))?;
        let rows = statement.query_map([session_key], approval_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn pending_for_run(
        &self,
        run_id: &str,
    ) -> Result<Vec<PendingApprovalRecord>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{SELECT_APPROVAL} WHERE run_id = ?1 AND status = 'pending' \
             ORDER BY sequence ASC"
        ))?;
        let rows = statement.query_map([run_id], approval_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn list(&self) -> Result<Vec<PendingApprovalRecord>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{SELECT_APPROVAL} ORDER BY sequence ASC, request_id ASC"
        ))?;
        let rows = statement.query_map([], approval_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn pending_count(&self) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM pending_approvals WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Prune terminal rows older than the retention window; pending rows stay.
    pub fn prune(&self, now: f64) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let changed = connection.execute(
            "DELETE FROM pending_approvals
             WHERE status != 'pending' AND updated_at < ?1",
            params![now - APPROVAL_RETENTION_SECONDS],
        )?;
        Ok(changed)
    }
}

const SELECT_APPROVAL: &str = "SELECT request_id, session_key, run_id, tool_name, command, \
    description, allow_once, allow_session, allow_permanent, smart_denied, authority_json, \
    platform, chat_id, thread_id, sequence, status, resolution, created_at, updated_at, \
    settled_at FROM pending_approvals";

fn approval_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingApprovalRecord> {
    let status_raw: String = row.get(15)?;
    Ok(PendingApprovalRecord {
        request_id: row.get(0)?,
        session_key: row.get(1)?,
        run_id: row.get(2)?,
        tool_name: row.get(3)?,
        command: row.get(4)?,
        description: row.get(5)?,
        allow_once: row.get::<_, i64>(6)? != 0,
        allow_session: row.get::<_, i64>(7)? != 0,
        allow_permanent: row.get::<_, i64>(8)? != 0,
        smart_denied: row.get::<_, i64>(9)? != 0,
        authority_json: row.get(10)?,
        platform: row.get(11)?,
        chat_id: row.get(12)?,
        thread_id: row.get(13)?,
        sequence: row.get(14)?,
        status: ApprovalQueueStatus::parse(&status_raw).unwrap_or(ApprovalQueueStatus::Cancelled),
        resolution: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        settled_at: row.get(19)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_pending(id: &str, session: &str, sequence: i64) -> NewPendingApproval {
        NewPendingApproval {
            request_id: id.to_owned(),
            session_key: session.to_owned(),
            run_id: None,
            tool_name: "terminal".to_owned(),
            command: "rm -rf /tmp/x".to_owned(),
            description: "remove temp tree".to_owned(),
            allow_once: true,
            allow_session: true,
            allow_permanent: true,
            smart_denied: false,
            authority_json: r#"{"requester_id":"1","approvers":["*"]}"#.to_owned(),
            platform: Some("telegram".to_owned()),
            chat_id: Some("42".to_owned()),
            thread_id: None,
            sequence,
        }
    }

    #[test]
    fn records_lists_and_settles_pending_without_losing_creation_time() {
        let dir = tempfile::tempdir().unwrap();
        let queue = SqliteApprovalQueue::open(dir.path());
        queue
            .record_pending(&new_pending("r1", "s1", 1), 100.0)
            .unwrap();
        queue
            .record_pending(&new_pending("r2", "s1", 2), 101.0)
            .unwrap();
        let pending = SqliteApprovalQueue::open(dir.path())
            .pending_for_session("s1")
            .unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].request_id, "r1");
        assert_eq!(pending[0].status, ApprovalQueueStatus::Pending);
        assert_eq!(
            pending[0].authority_json,
            r#"{"requester_id":"1","approvers":["*"]}"#
        );
        assert_eq!(pending[0].created_at, 100.0);
        assert!(
            queue
                .settle("r1", ApprovalQueueStatus::Resolved, Some("session"), 110.0)
                .unwrap()
        );
        assert!(
            !queue
                .settle("r1", ApprovalQueueStatus::Cancelled, None, 111.0)
                .unwrap()
        );
        let stored = queue.get("r1").unwrap().unwrap();
        assert_eq!(stored.status, ApprovalQueueStatus::Resolved);
        assert_eq!(stored.resolution.as_deref(), Some("session"));
        assert_eq!(stored.created_at, 100.0);
        assert_eq!(stored.settled_at, Some(110.0));
        assert_eq!(queue.pending_count().unwrap(), 1);
        assert_eq!(queue.pending_for_session("s1").unwrap()[0].request_id, "r2");
        assert_eq!(
            queue
                .settle_scope(Some("s1"), None, ApprovalQueueStatus::Cancelled, 120.0)
                .unwrap(),
            1
        );
        assert_eq!(queue.pending_count().unwrap(), 0);
        assert_eq!(
            queue.get("r2").unwrap().unwrap().status,
            ApprovalQueueStatus::Cancelled
        );
    }

    #[test]
    fn run_scoped_rows_settle_by_run_and_terminal_rows_prune() {
        let dir = tempfile::tempdir().unwrap();
        let queue = SqliteApprovalQueue::open(dir.path());
        let mut approval = new_pending("run-req", "run-1", 1);
        approval.run_id = Some("run-1".to_owned());
        queue.record_pending(&approval, 100.0).unwrap();
        let pending = queue.pending_for_run("run-1").unwrap();
        assert_eq!(pending.len(), 1);
        assert!(
            queue
                .settle_scope(None, Some("run-1"), ApprovalQueueStatus::Cancelled, 110.0)
                .unwrap()
                == 1
        );
        assert!(queue.pending_for_run("run-1").unwrap().is_empty());
        assert_eq!(
            queue
                .prune(110.0 + APPROVAL_RETENTION_SECONDS + 1.0)
                .unwrap(),
            1
        );
        assert!(queue.get("run-req").unwrap().is_none());
    }
}
