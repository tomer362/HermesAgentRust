//! Durable cron delivery handoff queue (`cron/deliveries.db`), mirroring the store half of
//! upstream `cron/delivery_queue.py`.
//!
//! A row is enqueued once per execution id before any send. A sender claims it atomically
//! (`pending` → `delivering`), attempts the transport at most once, and finishes it as
//! `delivered`, `failed` or `suppressed` under the owner fence. A claimed send whose owner died
//! before recording an outcome is fenced `unknown` and never replayed: losing a delivery is safer
//! than duplicating a possibly-completed send. Terminal payloads are redacted, bounded to
//! [`MAX_TERMINAL_DELIVERIES`] rows per profile, and the excess leaves a tombstone keyed by
//! execution id so an idempotent re-enqueue returns the terminal disposition without resending.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::connect;

/// Upstream `MAX_TERMINAL_DELIVERIES`.
pub const MAX_TERMINAL_DELIVERIES: usize = 1000;
const MAX_ERROR_CHARS: usize = 500;

/// In-process rows currently being delivered (upstream `_ACTIVE_DELIVERIES`): a same-process
/// recovery pass must not fence a live send as abandoned.
static ACTIVE_DELIVERIES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn active_deliveries() -> std::sync::MutexGuard<'static, HashSet<String>> {
    ACTIVE_DELIVERIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn mark_active(execution_id: &str) {
    active_deliveries().insert(execution_id.to_owned());
}

fn unmark_active(execution_id: &str) {
    active_deliveries().remove(execution_id);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryQueueStatus {
    Pending,
    Delivering,
    Delivered,
    Failed,
    Unknown,
    Suppressed,
}

impl DeliveryQueueStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Suppressed => "suppressed",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Delivering)
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "delivering" => Self::Delivering,
            "delivered" => Self::Delivered,
            "failed" => Self::Failed,
            "unknown" => Self::Unknown,
            "suppressed" => Self::Suppressed,
            _ => return None,
        })
    }
}

/// One queue row (or tombstone outcome).
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedDelivery {
    pub execution_id: String,
    pub job_json: String,
    pub content: String,
    pub for_failure: bool,
    pub status: DeliveryQueueStatus,
    pub owner_process_id: Option<String>,
    pub owner_pid: Option<i64>,
    pub owner_started_at: Option<i64>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub error: Option<String>,
    pub tombstone: bool,
}

impl QueuedDelivery {
    pub fn job(&self) -> Value {
        serde_json::from_str(&self.job_json).unwrap_or_else(|_| Value::Object(Default::default()))
    }
}

fn db_path(root: &Path) -> PathBuf {
    root.join("cron").join("deliveries.db")
}

/// Redact credentials in a persisted queue error (upstream `redact_sensitive_text(..., force=True,
/// redact_url_credentials=True)`): query credentials and bearer headers must never survive in
/// `deliveries.error` or job delivery status.
pub fn redact_queue_error(error: &str) -> String {
    static QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(token|access_token|refresh_token|api_key|apikey|key|secret|password|passwd|auth|signature|sig)=([^&\s;#]+)",
        )
        .expect("queue error query redaction regex")
    });
    static BEARER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(Bearer|token)\s+([A-Za-z0-9._~+/=-]{6,})")
            .expect("queue error bearer redaction regex")
    });
    static URL_CREDENTIALS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)([^/\s:@]+):([^/\s@]+)@")
            .expect("queue error URL credential redaction regex")
    });
    static VENDOR_KEY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\b(?:sk|pk|rk)-[A-Za-z0-9_-]{8,}\b")
            .expect("queue error vendor key redaction regex")
    });
    let text = URL_CREDENTIALS.replace_all(error, "${1}***:***@");
    let text = QUERY.replace_all(&text, "${1}=***");
    let text = BEARER.replace_all(&text, "${1} ***");
    VENDOR_KEY.replace_all(&text, "***").into_owned()
}

fn migrate_legacy_queue(connection: &Connection) -> rusqlite::Result<()> {
    let mut statements = Vec::new();
    for table in ["deliveries", "delivery_tombstones"] {
        let sql: Option<(String,)> = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| Ok((row.get::<_, String>(0)?,)),
            )
            .optional()?;
        if let Some((sql,)) = sql
            && !sql.contains("'suppressed'")
        {
            statements.push((
                table.to_owned(),
                sql.replace("'unknown'", "'unknown','suppressed'"),
            ));
        }
    }
    for (table, updated) in statements {
        connection.execute_batch("SAVEPOINT notification_disposition")?;
        let result = (|| -> rusqlite::Result<()> {
            connection.execute_batch(&format!("ALTER TABLE {table} RENAME TO {table}_old"))?;
            connection.execute_batch(&updated)?;
            connection.execute_batch(&format!(
                "INSERT INTO {table} SELECT * FROM {table}_old; DROP TABLE {table}_old;"
            ))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = connection.execute_batch(
                "ROLLBACK TO notification_disposition; RELEASE notification_disposition;",
            );
            result?;
        } else {
            connection.execute_batch("RELEASE notification_disposition;")?;
        }
    }
    let has_for_failure = connection
        .prepare("PRAGMA table_info(deliveries)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|name| name.is_ok_and(|name| name == "for_failure"));
    if !has_for_failure {
        connection.execute(
            "ALTER TABLE deliveries ADD COLUMN for_failure INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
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
    let connection = connect(&db_path(root))?;
    connection.execute_batch(
        "PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS deliveries (
             execution_id TEXT PRIMARY KEY,
             job_json TEXT NOT NULL,
             content TEXT NOT NULL,
             for_failure INTEGER NOT NULL DEFAULT 0,
             status TEXT NOT NULL CHECK(status IN
               ('pending','delivering','delivered','failed','unknown','suppressed')),
             owner_process_id TEXT,
             owner_pid INTEGER,
             owner_started_at INTEGER,
             created_at TEXT NOT NULL,
             finished_at TEXT,
             error TEXT
         );
         CREATE TABLE IF NOT EXISTS delivery_tombstones (
             execution_id TEXT PRIMARY KEY,
             terminal_status TEXT NOT NULL CHECK(terminal_status IN
               ('delivered','failed','unknown','suppressed')),
             finished_at TEXT
         );",
    )?;
    migrate_legacy_queue(&connection)?;
    Ok(connection)
}

fn instant_sort_key(text: &str) -> (i64, u32, String) {
    match chrono::DateTime::parse_from_rfc3339(text.trim()) {
        Ok(parsed) => {
            let utc = parsed.with_timezone(&chrono::Utc);
            (utc.timestamp(), utc.timestamp_subsec_nanos(), String::new())
        }
        Err(_) => (0, 0, text.to_owned()),
    }
}

fn existing_conn(root: &Path) -> Result<Option<Connection>, AdapterError> {
    let path = db_path(root);
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(connect(&path)?))
}

fn row(record: &rusqlite::Row<'_>) -> rusqlite::Result<QueuedDelivery> {
    let status: String = record.get(4)?;
    let status = DeliveryQueueStatus::parse(&status).ok_or_else(|| {
        rusqlite::Error::InvalidParameterName(format!("unknown delivery queue status: {status}"))
    })?;
    Ok(QueuedDelivery {
        execution_id: record.get(0)?,
        job_json: record.get(1)?,
        content: record.get(2)?,
        for_failure: record.get::<_, i64>(3)? != 0,
        status,
        owner_process_id: record.get(5)?,
        owner_pid: record.get(6)?,
        owner_started_at: record.get(7)?,
        created_at: record.get(8)?,
        finished_at: record.get(9)?,
        error: record.get(10)?,
        tombstone: false,
    })
}

const SELECT: &str = "SELECT execution_id, job_json, content, for_failure, status, \
     owner_process_id, owner_pid, owner_started_at, created_at, finished_at, error FROM deliveries";

/// Profile-scoped delivery queue beside `cron/executions.db`.
#[derive(Clone, Debug)]
pub struct DeliveryQueue {
    root: PathBuf,
    max_terminal: usize,
}

impl DeliveryQueue {
    pub fn open(root: PathBuf) -> Self {
        Self {
            root,
            max_terminal: MAX_TERMINAL_DELIVERIES,
        }
    }

    /// Test seam for the bounded terminal retention/tombstone threshold.
    pub fn open_with_max_terminal(root: PathBuf, max_terminal: usize) -> Self {
        Self { root, max_terminal }
    }

    /// Persist one idempotent delivery request. A tombstoned execution id returns its terminal
    /// outcome without creating a new row; an existing row is returned unchanged.
    pub fn enqueue(
        &self,
        execution_id: &str,
        job: &Value,
        content: &str,
        for_failure: bool,
        now: &str,
    ) -> Result<QueuedDelivery, AdapterError> {
        let mut connection = open_conn(&self.root)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tombstone: Option<(String, Option<String>)> = transaction
            .query_row(
                "SELECT terminal_status, finished_at FROM delivery_tombstones
                 WHERE execution_id=?1",
                [execution_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((status, finished_at)) = tombstone {
            transaction.commit()?;
            let status = DeliveryQueueStatus::parse(&status).unwrap_or(DeliveryQueueStatus::Failed);
            return Ok(QueuedDelivery {
                execution_id: execution_id.to_owned(),
                job_json: "{}".to_owned(),
                content: String::new(),
                for_failure,
                status,
                owner_process_id: None,
                owner_pid: None,
                owner_started_at: None,
                created_at: finished_at.clone().unwrap_or_default(),
                finished_at,
                error: None,
                tombstone: true,
            });
        }
        let job_json = serde_json::to_string(job).unwrap_or_else(|_| "{}".to_owned());
        transaction.execute(
            "INSERT OR IGNORE INTO deliveries(
                execution_id, job_json, content, for_failure, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![execution_id, job_json, content, i64::from(for_failure), now],
        )?;
        let queued = transaction.query_row(
            &format!("{SELECT} WHERE execution_id=?1"),
            [execution_id],
            row,
        )?;
        transaction.commit()?;
        Ok(queued)
    }

    /// Current row or tombstone outcome, without creating the database.
    pub fn get_status(&self, execution_id: &str) -> Result<Option<QueuedDelivery>, AdapterError> {
        let Some(connection) = existing_conn(&self.root)? else {
            return Ok(None);
        };
        let current = connection
            .query_row(
                &format!("{SELECT} WHERE execution_id=?1"),
                [execution_id],
                row,
            )
            .optional()?;
        if current.is_some() {
            return Ok(current);
        }
        let tombstone: Option<(String, Option<String>)> = connection
            .query_row(
                "SELECT terminal_status, finished_at FROM delivery_tombstones
                 WHERE execution_id=?1",
                [execution_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(tombstone.map(|(status, finished_at)| QueuedDelivery {
            execution_id: execution_id.to_owned(),
            job_json: "{}".to_owned(),
            content: String::new(),
            for_failure: false,
            status: DeliveryQueueStatus::parse(&status).unwrap_or(DeliveryQueueStatus::Failed),
            owner_process_id: None,
            owner_pid: None,
            owner_started_at: None,
            created_at: finished_at.clone().unwrap_or_default(),
            finished_at,
            error: None,
            tombstone: true,
        }))
    }

    /// Atomically claim the oldest pending row. Ordering is by parsed instant (created_at carries
    /// DST-varying offsets, so text order is wrong across a fall-back fold).
    pub fn claim_next(
        &self,
        owner_process_id: &str,
        pid: i64,
        owner_started_at: Option<i64>,
        now: &str,
    ) -> Result<Option<QueuedDelivery>, AdapterError> {
        let Some(mut connection) = existing_conn(&self.root)? else {
            return Ok(None);
        };
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut candidates: Vec<(String, String)> = {
            let mut statement = transaction.prepare(
                "SELECT execution_id, created_at FROM deliveries WHERE status='pending'",
            )?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        candidates.sort_by(|left, right| {
            instant_sort_key(&left.1)
                .cmp(&instant_sort_key(&right.1))
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.0.cmp(&right.0))
        });
        let Some((execution_id, _)) = candidates.into_iter().next() else {
            return Ok(None);
        };
        let changed = transaction.execute(
            "UPDATE deliveries SET status='delivering', owner_process_id=?2,
                owner_pid=?3, owner_started_at=?4
             WHERE execution_id=?1 AND status='pending'",
            params![execution_id, owner_process_id, pid, owner_started_at],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        let claimed = transaction.query_row(
            &format!("{SELECT} WHERE execution_id=?1"),
            [&execution_id],
            row,
        )?;
        let _ = now;
        transaction.commit()?;
        mark_active(&claimed.execution_id);
        Ok(Some(claimed))
    }

    /// Claim one named pending row (the firing scheduler's inline handoff).
    pub fn claim_specific(
        &self,
        execution_id: &str,
        owner_process_id: &str,
        pid: i64,
        owner_started_at: Option<i64>,
    ) -> Result<Option<QueuedDelivery>, AdapterError> {
        let Some(mut connection) = existing_conn(&self.root)? else {
            return Ok(None);
        };
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE deliveries SET status='delivering', owner_process_id=?2,
                owner_pid=?3, owner_started_at=?4
             WHERE execution_id=?1 AND status='pending'",
            params![execution_id, owner_process_id, pid, owner_started_at],
        )?;
        if changed != 1 {
            transaction.commit()?;
            return Ok(None);
        }
        let claimed = transaction.query_row(
            &format!("{SELECT} WHERE execution_id=?1"),
            [execution_id],
            row,
        )?;
        transaction.commit()?;
        mark_active(&claimed.execution_id);
        Ok(Some(claimed))
    }

    /// Whether this process currently has the row marked active (a live send may still complete).
    pub fn is_active(&self, execution_id: &str) -> bool {
        active_deliveries().contains(execution_id)
    }

    /// Drop the in-process active marker without touching the row (called in drain finally even
    /// when persisting the outcome failed; recovery then fences it `unknown` without replay).
    pub fn clear_active(&self, execution_id: &str) {
        unmark_active(execution_id);
    }

    /// Rows currently marked `delivering` (candidates for dead-owner fencing).
    pub fn delivering(&self) -> Result<Vec<QueuedDelivery>, AdapterError> {
        let Some(connection) = existing_conn(&self.root)? else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(&format!("{SELECT} WHERE status='delivering'"))?;
        let rows = statement.query_map([], row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AdapterError::from)
    }

    fn terminalize(
        &self,
        execution_id: &str,
        status: DeliveryQueueStatus,
        error: Option<&str>,
        now: &str,
        fence: Option<(&str, i64)>,
    ) -> Result<bool, AdapterError> {
        let Some(mut connection) = existing_conn(&self.root)? else {
            return Ok(false);
        };
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let safe_error = error
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| {
                redact_queue_error(text)
                    .chars()
                    .take(MAX_ERROR_CHARS)
                    .collect::<String>()
            });
        let changed = match fence {
            Some((owner_process_id, pid)) => transaction.execute(
                "UPDATE deliveries SET status=?2, finished_at=?3, error=?4
                 WHERE execution_id=?1 AND status='delivering'
                   AND owner_process_id=?5 AND owner_pid=?6",
                params![
                    execution_id,
                    status.as_str(),
                    now,
                    safe_error,
                    owner_process_id,
                    pid
                ],
            )?,
            None => transaction.execute(
                "UPDATE deliveries SET status=?2, finished_at=?3, error=?4
                 WHERE execution_id=?1 AND status='delivering'",
                params![execution_id, status.as_str(), now, safe_error],
            )?,
        };
        if changed == 1 {
            prune_terminal_unlocked(&transaction, self.max_terminal)?;
        }
        transaction.commit()?;
        if changed == 1 && status.is_terminal() {
            unmark_active(execution_id);
        }
        Ok(changed == 1)
    }

    /// Fence a delivery whose waiter timed out: an unclaimed `pending` row was never attempted, so
    /// it stays queued for the next gateway (deferral, returns `None`); a `delivering` row is
    /// uncertain and becomes `unknown` without retry. Terminal rows return their failure error.
    pub fn terminalize_wait_timeout(
        &self,
        execution_id: &str,
        now: &str,
    ) -> Result<Option<String>, AdapterError> {
        let Some(row) = self.get_status(execution_id)? else {
            return Ok(Some(
                "timed out waiting for live gateway delivery".to_owned(),
            ));
        };
        if row.status == DeliveryQueueStatus::Pending {
            return Ok(None);
        }
        if row.status == DeliveryQueueStatus::Delivering {
            let error = "timed out while gateway delivery was in progress; outcome is unknown and was not retried";
            let _ = self.fence_unknown(execution_id, error, now)?;
            unmark_active(execution_id);
            return Ok(Some(error.to_owned()));
        }
        Ok(match row.status {
            DeliveryQueueStatus::Delivered | DeliveryQueueStatus::Suppressed => None,
            _ => Some(
                row.error
                    .unwrap_or_else(|| format!("delivery {}", row.status.as_str())),
            ),
        })
    }

    /// Queue delivery and wait for a gateway's terminal at-most-once outcome (upstream
    /// `enqueue_and_wait`). A zero timeout is fully deterministic: an unclaimed row defers, a
    /// claimed row is fenced unknown.
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_and_wait(
        &self,
        execution_id: &str,
        job: &Value,
        content: &str,
        for_failure: bool,
        now_iso: &str,
        timeout: Duration,
        poll: Duration,
    ) -> Result<Option<String>, AdapterError> {
        let mut queued = self.enqueue(execution_id, job, content, for_failure, now_iso)?;
        if queued.status.is_terminal() {
            return Ok(match queued.status {
                DeliveryQueueStatus::Delivered | DeliveryQueueStatus::Suppressed => None,
                _ => Some(
                    queued
                        .error
                        .unwrap_or_else(|| format!("delivery {}", queued.status.as_str())),
                ),
            });
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(row) = self.get_status(execution_id)?
                && row.status.is_terminal()
            {
                queued = row;
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return self.terminalize_wait_timeout(execution_id, now_iso);
            }
            let wait = if poll.is_zero() {
                Duration::from_millis(1)
            } else {
                poll
            };
            tokio::time::sleep(
                wait.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
        }
        Ok(match queued.status {
            DeliveryQueueStatus::Delivered | DeliveryQueueStatus::Suppressed => None,
            _ => Some(
                queued
                    .error
                    .unwrap_or_else(|| format!("delivery {}", queued.status.as_str())),
            ),
        })
    }

    /// Finish a claimed send under the owner fence. `suppressed` is used only when no error was
    /// reported.
    pub fn finish(
        &self,
        execution_id: &str,
        owner_process_id: &str,
        pid: i64,
        error: Option<&str>,
        suppressed: bool,
        now: &str,
    ) -> Result<bool, AdapterError> {
        let status = if error.is_some() {
            DeliveryQueueStatus::Failed
        } else if suppressed {
            DeliveryQueueStatus::Suppressed
        } else {
            DeliveryQueueStatus::Delivered
        };
        self.terminalize(
            execution_id,
            status,
            error,
            now,
            Some((owner_process_id, pid)),
        )
    }

    /// Fence an abandoned `delivering` row as `unknown`; never replayed.
    pub fn fence_unknown(
        &self,
        execution_id: &str,
        error: &str,
        now: &str,
    ) -> Result<bool, AdapterError> {
        self.terminalize(
            execution_id,
            DeliveryQueueStatus::Unknown,
            Some(error),
            now,
            None,
        )
    }
}

fn prune_terminal_unlocked(connection: &Connection, max_terminal: usize) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE deliveries SET job_json='{}', content=''
         WHERE status IN ('delivered','failed','unknown','suppressed')
           AND (job_json != '{}' OR content != '')",
        [],
    )?;
    let keep = i64::try_from(max_terminal).unwrap_or(i64::MAX);
    let terminal_count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM deliveries
         WHERE status IN ('delivered','failed','unknown','suppressed')",
        [],
        |row| row.get(0),
    )?;
    let excess = terminal_count - keep;
    if excess > 0 {
        connection.execute(
            "INSERT OR IGNORE INTO delivery_tombstones(execution_id, terminal_status, finished_at)
             SELECT execution_id, status, finished_at FROM deliveries
             WHERE status IN ('delivered','failed','unknown','suppressed')
             ORDER BY finished_at IS NULL, finished_at, created_at, execution_id
             LIMIT ?1",
            [excess],
        )?;
        connection.execute(
            "DELETE FROM deliveries WHERE execution_id IN (
                 SELECT execution_id FROM deliveries
                 WHERE status IN ('delivered','failed','unknown','suppressed')
                 ORDER BY finished_at IS NULL, finished_at, created_at, execution_id
                 LIMIT ?1
             )",
            [excess],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enqueue_claim_finish_and_owner_fence() {
        let dir = tempfile::tempdir().unwrap();
        let queue = DeliveryQueue::open(dir.path().into());
        let job = json!({"id": "j", "deliver": "telegram:1"});
        let queued = queue
            .enqueue("exec-1", &job, "hello", false, "2030-01-01T10:00:00Z")
            .unwrap();
        assert_eq!(queued.status, DeliveryQueueStatus::Pending);
        // Idempotent re-enqueue returns the existing row, not a duplicate.
        let again = queue
            .enqueue("exec-1", &job, "other", false, "2030-01-01T10:00:01Z")
            .unwrap();
        assert_eq!(again.content, "hello");

        let claimed = queue
            .claim_next("proc", 42, Some(99), "2030-01-01T10:00:02Z")
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, DeliveryQueueStatus::Delivering);
        assert!(
            queue
                .claim_next("proc", 42, Some(99), "2030-01-01T10:00:03Z")
                .unwrap()
                .is_none()
        );
        // Wrong owner cannot finish.
        assert!(
            !queue
                .finish(
                    "exec-1",
                    "other",
                    42,
                    Some("boom"),
                    false,
                    "2030-01-01T10:00:04Z"
                )
                .unwrap()
        );
        assert!(
            queue
                .finish("exec-1", "proc", 42, None, false, "2030-01-01T10:00:05Z")
                .unwrap()
        );
        let done = queue.get_status("exec-1").unwrap().unwrap();
        assert_eq!(done.status, DeliveryQueueStatus::Delivered);
        // Terminal payloads are redacted.
        assert_eq!(done.job_json, "{}");
        assert_eq!(done.content, "");
    }

    #[test]
    fn dead_owner_delivery_fences_unknown_and_never_replays() {
        let dir = tempfile::tempdir().unwrap();
        let queue = DeliveryQueue::open(dir.path().into());
        queue
            .enqueue(
                "exec-dead",
                &json!({"id": "j"}),
                "payload",
                false,
                "2030-01-01T10:00:00Z",
            )
            .unwrap();
        queue
            .claim_next("dead-proc", 999_999, Some(1), "2030-01-01T10:00:01Z")
            .unwrap()
            .unwrap();
        let delivering = queue.delivering().unwrap();
        assert_eq!(delivering.len(), 1);
        assert!(
            queue
                .fence_unknown(
                    "exec-dead",
                    "Gateway exited during delivery; send outcome is unknown and was not retried.",
                    "2030-01-01T10:00:02Z",
                )
                .unwrap()
        );
        let row = queue.get_status("exec-dead").unwrap().unwrap();
        assert_eq!(row.status, DeliveryQueueStatus::Unknown);
        assert_eq!(row.content, "");
        assert!(
            !queue
                .claim_next("proc", 42, Some(99), "2030-01-01T10:00:03Z")
                .unwrap()
                .is_some()
        );
        // Re-enqueue of a terminal id returns the terminal row, never a new pending send.
        let again = queue
            .enqueue(
                "exec-dead",
                &json!({"id": "j"}),
                "payload",
                false,
                "2030-01-01T10:00:04Z",
            )
            .unwrap();
        assert_eq!(again.status, DeliveryQueueStatus::Unknown);
        assert!(!again.tombstone);
    }

    /// Create a legacy deliveries table (old CHECK + no `for_failure`) and verify migration.
    #[test]
    fn legacy_queue_schema_migrates_and_redacts_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cron")).unwrap();
        let connection = rusqlite::Connection::open(dir.path().join("cron/deliveries.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE deliveries (
                    execution_id TEXT PRIMARY KEY,
                    job_json TEXT NOT NULL,
                    content TEXT NOT NULL,
                    status TEXT NOT NULL,
                    owner_process_id TEXT,
                    owner_pid INTEGER,
                    owner_started_at INTEGER,
                    created_at TEXT NOT NULL,
                    finished_at TEXT,
                    error TEXT
                 );
                 CREATE TABLE delivery_tombstones (
                    execution_id TEXT PRIMARY KEY,
                    terminal_status TEXT NOT NULL,
                    finished_at TEXT
                 );",
            )
            .unwrap();
        drop(connection);
        let queue = DeliveryQueue::open(dir.path().into());
        queue
            .enqueue(
                "legacy-1",
                &json!({"id": "j"}),
                "brief",
                true,
                "2030-01-01T10:00:00Z",
            )
            .unwrap();
        let claimed = queue
            .claim_specific("legacy-1", "proc", 42, Some(99))
            .unwrap()
            .unwrap();
        assert!(claimed.for_failure);
        queue
            .finish(
                "legacy-1",
                "proc",
                42,
                Some("request failed: https://example.test/?token=TOKEN123"),
                false,
                "2030-01-01T10:00:01Z",
            )
            .unwrap();
        let row = queue.get_status("legacy-1").unwrap().unwrap();
        assert_eq!(row.status, DeliveryQueueStatus::Failed);
        let error = row.error.unwrap();
        assert!(error.contains("token=***"), "{error}");
        assert!(!error.contains("TOKEN123"), "{error}");
        assert_eq!(
            redact_queue_error("Bearer abcdefgh and https://user:pass@host/x"),
            "Bearer *** and https://***:***@host/x"
        );
    }

    #[test]
    fn pending_rows_claim_in_instant_order_across_dst_fold() {
        let dir = tempfile::tempdir().unwrap();
        let queue = DeliveryQueue::open(dir.path().into());
        queue
            .enqueue(
                "late-sorts-first",
                &json!({"id": "a"}),
                "first",
                false,
                "2026-11-01T01:50:00-04:00",
            )
            .unwrap();
        queue
            .enqueue(
                "early-sorts-second",
                &json!({"id": "b"}),
                "second",
                false,
                "2026-11-01T01:10:00-05:00",
            )
            .unwrap();
        let first = queue
            .claim_next("proc", 42, Some(99), "2026-11-01T06:00:00Z")
            .unwrap()
            .unwrap();
        assert_eq!(first.execution_id, "late-sorts-first");
        let second = queue
            .claim_next("proc", 42, Some(99), "2026-11-01T06:00:01Z")
            .unwrap()
            .unwrap();
        assert_eq!(second.execution_id, "early-sorts-second");
        queue
            .finish(
                "late-sorts-first",
                "proc",
                42,
                None,
                false,
                "2026-11-01T06:00:02Z",
            )
            .unwrap();
        queue
            .finish(
                "early-sorts-second",
                "proc",
                42,
                None,
                false,
                "2026-11-01T06:00:03Z",
            )
            .unwrap();
    }

    #[tokio::test]
    async fn wait_timeout_defers_pending_and_fences_delivering_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let queue = DeliveryQueue::open(dir.path().into());
        let job = json!({"id": "j"});
        let error = queue
            .enqueue_and_wait(
                "pending-1",
                &job,
                "quiet",
                false,
                "2030-01-01T10:00:00Z",
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(error, None);
        assert_eq!(
            queue.get_status("pending-1").unwrap().unwrap().status,
            DeliveryQueueStatus::Pending
        );

        queue
            .enqueue("inflight-1", &job, "result", false, "2030-01-01T10:00:00Z")
            .unwrap();
        queue
            .claim_next("proc", 42, Some(99), "2030-01-01T10:00:01Z")
            .unwrap()
            .unwrap();
        let error = queue
            .enqueue_and_wait(
                "inflight-1",
                &job,
                "result",
                false,
                "2030-01-01T10:00:02Z",
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(error.contains("outcome is unknown"), "{error}");
        assert_eq!(
            queue.get_status("inflight-1").unwrap().unwrap().status,
            DeliveryQueueStatus::Unknown
        );
    }

    #[test]
    fn terminal_retention_moves_excess_rows_to_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let queue = DeliveryQueue::open_with_max_terminal(dir.path().into(), 2);
        for index in 0..3 {
            let id = format!("exec-{index}");
            queue
                .enqueue(
                    &id,
                    &json!({"id": "j"}),
                    &format!("payload-{index}"),
                    false,
                    "2030-01-01T10:00:00Z",
                )
                .unwrap();
            let claimed = queue
                .claim_specific(&id, "proc", 42, Some(99))
                .unwrap()
                .unwrap();
            assert_eq!(claimed.status, DeliveryQueueStatus::Delivering);
            queue
                .finish(
                    &id,
                    "proc",
                    42,
                    None,
                    false,
                    &format!("2030-01-01T10:00:0{index}Z"),
                )
                .unwrap();
        }
        // Oldest terminal row (exec-0) moved to the tombstone table.
        let tomb = queue.get_status("exec-0").unwrap().unwrap();
        assert!(tomb.tombstone);
        assert_eq!(tomb.status, DeliveryQueueStatus::Delivered);
        assert!(!queue.get_status("exec-1").unwrap().unwrap().tombstone);
        assert!(!queue.get_status("exec-2").unwrap().unwrap().tombstone);
        // Enqueueing the tombstoned id returns the terminal result without a pending row.
        let again = queue
            .enqueue(
                "exec-0",
                &json!({"id": "j"}),
                "again",
                false,
                "2030-01-01T10:00:09Z",
            )
            .unwrap();
        assert!(again.tombstone);
        assert_eq!(again.status, DeliveryQueueStatus::Delivered);
        assert!(
            queue
                .claim_next("proc", 42, Some(99), "2030-01-01T10:00:10Z")
                .unwrap()
                .is_none()
        );
    }
}
