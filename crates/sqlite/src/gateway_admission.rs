//! Durable per-session messaging admission FIFO (`gateway_admissions` in `sessions.sqlite3`).
//!
//! Mirrors the bounded Rust subset of upstream's durable `session_admissions` queue: each admitted
//! inbound message is committed in arrival order before a turn starts, so a restart can replay
//! queued and running messages in FIFO order. Duplicate provider message ids replay their active
//! row (same payload) or refuse a conflicting payload, and the per-session queue cap matches
//! upstream's `ADMISSION_QUEUE_MAX`.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::AdapterError;
use crate::session_resources::store_connection;

/// Upstream `ADMISSION_QUEUE_MAX`: queued (not running) rows allowed per session.
pub const ADMISSION_QUEUE_MAX: usize = 32;
/// Terminal rows retained for replay/audit; older rows are pruned as new admissions land.
pub const MAX_TERMINAL_ADMISSIONS: i64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionStatus {
    Queued,
    Running,
    Done,
    Cancelled,
}

impl AdmissionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "done" => Self::Done,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GatewayAdmission {
    pub seq: i64,
    pub session_key: String,
    pub message_id: Option<String>,
    pub payload: String,
    pub status: AdmissionStatus,
    pub outcome: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AdmissionDecision {
    /// Newly queued row, or an exact replay of an active (queued/running) message id.
    Admitted {
        admission: GatewayAdmission,
        created: bool,
    },
    /// The message id is already active in this session with different content.
    Conflict { existing_seq: i64 },
    /// The session's queued backlog is at [`ADMISSION_QUEUE_MAX`].
    QueueFull,
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn payload_hash(payload: &str) -> String {
    Sha256::digest(payload.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ensure_schema(connection: &rusqlite::Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS gateway_admissions (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            session_key TEXT NOT NULL,
            message_id TEXT,
            payload TEXT NOT NULL,
            payload_hash TEXT NOT NULL,
            status TEXT NOT NULL,
            outcome TEXT,
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS gateway_admissions_by_session
            ON gateway_admissions(session_key, seq);
        CREATE INDEX IF NOT EXISTS gateway_admissions_active
            ON gateway_admissions(status, seq);",
    )
}

fn row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GatewayAdmission> {
    let status: String = row.get(4)?;
    Ok(GatewayAdmission {
        seq: row.get(0)?,
        session_key: row.get(1)?,
        message_id: row.get(2)?,
        payload: row.get(3)?,
        status: AdmissionStatus::parse(&status),
        outcome: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

const SELECT_COLUMNS: &str =
    "seq, session_key, message_id, payload, status, outcome, created_at, updated_at";

/// Admit one inbound event into the session's durable FIFO. Deduplicates active `message_id`
/// retries: an identical payload replays its row (`created: false`), a different payload returns
/// `Conflict`. The queued backlog is capped per session at [`ADMISSION_QUEUE_MAX`].
pub fn admit_gateway_admission(
    root: &Path,
    session_key: &str,
    message_id: Option<&str>,
    payload: &str,
) -> Result<AdmissionDecision, AdapterError> {
    let mut connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let message_id = message_id.map(str::trim).filter(|id| !id.is_empty());
    let digest = payload_hash(payload);
    if let Some(message_id) = message_id {
        let existing = transaction
            .query_row(
                "SELECT seq, payload_hash, status, outcome, created_at, updated_at, session_key, payload \
                 FROM gateway_admissions WHERE session_key = ?1 AND message_id = ?2 \
                 AND status IN ('queued', 'running') ORDER BY seq DESC LIMIT 1",
                params![session_key, message_id],
                |row| {
                    let status: String = row.get(2)?;
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        status,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, f64>(4)?,
                        row.get::<_, f64>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                },
            )
            .optional()?;
        if let Some((
            seq,
            existing_hash,
            status,
            outcome,
            created_at,
            updated_at,
            session_key,
            payload,
        )) = existing
        {
            if existing_hash != digest {
                return Ok(AdmissionDecision::Conflict { existing_seq: seq });
            }
            return Ok(AdmissionDecision::Admitted {
                admission: GatewayAdmission {
                    seq,
                    session_key,
                    message_id: Some(message_id.to_owned()),
                    payload,
                    status: AdmissionStatus::parse(&status),
                    outcome,
                    created_at,
                    updated_at,
                },
                created: false,
            });
        }
    }
    let queued: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM gateway_admissions WHERE session_key = ?1 AND status = 'queued'",
        [session_key],
        |row| row.get(0),
    )?;
    if queued >= ADMISSION_QUEUE_MAX as i64 {
        return Ok(AdmissionDecision::QueueFull);
    }
    let stamp = now();
    transaction.execute(
        "INSERT INTO gateway_admissions \
         (session_key, message_id, payload, payload_hash, status, outcome, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 'queued', NULL, ?5, ?5)",
        params![session_key, message_id, payload, digest, stamp],
    )?;
    let seq = transaction.last_insert_rowid();
    // Keep the terminal audit trail bounded without touching active rows.
    transaction.execute(
        "DELETE FROM gateway_admissions WHERE seq IN (\
            SELECT seq FROM gateway_admissions WHERE status IN ('done', 'cancelled') \
            ORDER BY seq DESC LIMIT -1 OFFSET ?1)",
        [MAX_TERMINAL_ADMISSIONS],
    )?;
    let admission = GatewayAdmission {
        seq,
        session_key: session_key.to_owned(),
        message_id: message_id.map(str::to_owned),
        payload: payload.to_owned(),
        status: AdmissionStatus::Queued,
        outcome: None,
        created_at: stamp,
        updated_at: stamp,
    };
    transaction.commit()?;
    Ok(AdmissionDecision::Admitted {
        admission,
        created: true,
    })
}

pub fn gateway_admission_by_seq(
    root: &Path,
    seq: i64,
) -> Result<Option<GatewayAdmission>, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    Ok(connection
        .query_row(
            &format!("SELECT {SELECT_COLUMNS} FROM gateway_admissions WHERE seq = ?1"),
            [seq],
            row_from_row,
        )
        .optional()?)
}

/// Active (`queued`/`running`) admissions in durable FIFO order (globally or for one session).
pub fn pending_gateway_admissions(
    root: &Path,
    session_key: Option<&str>,
) -> Result<Vec<GatewayAdmission>, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let mut statement = if session_key.is_some() {
        connection.prepare(&format!(
            "SELECT {SELECT_COLUMNS} FROM gateway_admissions \
             WHERE status IN ('queued', 'running') AND session_key = ?1 ORDER BY seq"
        ))?
    } else {
        connection.prepare(&format!(
            "SELECT {SELECT_COLUMNS} FROM gateway_admissions \
             WHERE status IN ('queued', 'running') ORDER BY seq"
        ))?
    };
    let rows = match session_key {
        Some(key) => statement
            .query_map([key], row_from_row)?
            .collect::<Result<Vec<_>, _>>()?,
        None => statement
            .query_map([], row_from_row)?
            .collect::<Result<Vec<_>, _>>()?,
    };
    Ok(rows)
}

/// Mark an admission running as its turn starts. Returns whether a row changed.
pub fn mark_gateway_admission_running(root: &Path, seq: i64) -> Result<bool, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let changed = connection.execute(
        "UPDATE gateway_admissions SET status = 'running', updated_at = ?2 \
         WHERE seq = ?1 AND status IN ('queued', 'running')",
        params![seq, now()],
    )?;
    Ok(changed > 0)
}

/// Settle an admission (`done` or `cancelled`). A no-op for a missing row.
pub fn settle_gateway_admission(
    root: &Path,
    seq: i64,
    status: AdmissionStatus,
    outcome: Option<&str>,
) -> Result<bool, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let changed = connection.execute(
        "UPDATE gateway_admissions SET status = ?2, outcome = ?3, updated_at = ?4 WHERE seq = ?1",
        params![seq, status.as_str(), outcome, now()],
    )?;
    Ok(changed > 0)
}

/// Cancel every active admission for `session_key` (`/stop`, `/new`, `/reset`).
pub fn cancel_gateway_admissions(
    root: &Path,
    session_key: &str,
    outcome: &str,
) -> Result<usize, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let changed = connection.execute(
        "UPDATE gateway_admissions SET status = 'cancelled', outcome = ?2, updated_at = ?3 \
         WHERE session_key = ?1 AND status IN ('queued', 'running')",
        params![session_key, outcome, now()],
    )?;
    Ok(changed)
}

/// Promote crash-left `running` rows back to `queued` at startup so boot replay can execute them.
pub fn recover_running_gateway_admissions(root: &Path) -> Result<usize, AdapterError> {
    let connection = store_connection(root)?;
    ensure_schema(&connection)?;
    let changed = connection.execute(
        "UPDATE gateway_admissions SET status = 'queued', updated_at = ?1 WHERE status = 'running'",
        [now()],
    )?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_keys(root: &Path) -> Vec<(i64, String, Option<String>)> {
        pending_gateway_admissions(root, None)
            .unwrap()
            .into_iter()
            .map(|row| (row.seq, row.session_key, row.message_id))
            .collect()
    }

    #[test]
    fn admits_in_global_fifo_order_and_recovers_running_rows() {
        let dir = tempfile::tempdir().unwrap();
        let first = match admit_gateway_admission(dir.path(), "a", Some("m1"), "{\"text\":\"one\"}")
            .unwrap()
        {
            AdmissionDecision::Admitted { admission, created } => {
                assert!(created);
                admission
            }
            other => panic!("unexpected {other:?}"),
        };
        let second =
            match admit_gateway_admission(dir.path(), "b", Some("m2"), "{\"text\":\"two\"}")
                .unwrap()
            {
                AdmissionDecision::Admitted { admission, .. } => admission,
                other => panic!("unexpected {other:?}"),
            };
        assert!(first.seq < second.seq);
        assert_eq!(pending_keys(dir.path()).len(), 2);
        assert!(mark_gateway_admission_running(dir.path(), first.seq).unwrap());
        assert_eq!(
            gateway_admission_by_seq(dir.path(), first.seq)
                .unwrap()
                .unwrap()
                .status,
            AdmissionStatus::Running
        );
        assert_eq!(recover_running_gateway_admissions(dir.path()).unwrap(), 1);
        assert_eq!(
            pending_gateway_admissions(dir.path(), None)
                .unwrap()
                .into_iter()
                .map(|row| row.seq)
                .collect::<Vec<_>>(),
            vec![first.seq, second.seq]
        );
        assert!(
            settle_gateway_admission(
                dir.path(),
                first.seq,
                AdmissionStatus::Done,
                Some("completed")
            )
            .unwrap()
        );
        assert_eq!(
            pending_gateway_admissions(dir.path(), Some("a"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            gateway_admission_by_seq(dir.path(), first.seq)
                .unwrap()
                .unwrap()
                .outcome
                .as_deref(),
            Some("completed")
        );
    }

    #[test]
    fn duplicate_active_message_id_replays_or_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let first = match admit_gateway_admission(dir.path(), "a", Some("m1"), "payload").unwrap() {
            AdmissionDecision::Admitted { admission, .. } => admission,
            other => panic!("unexpected {other:?}"),
        };
        match admit_gateway_admission(dir.path(), "a", Some("m1"), "payload").unwrap() {
            AdmissionDecision::Admitted { admission, created } => {
                assert!(!created);
                assert_eq!(admission.seq, first.seq);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            admit_gateway_admission(dir.path(), "a", Some("m1"), "other payload").unwrap(),
            AdmissionDecision::Conflict {
                existing_seq: first.seq
            }
        );
        // A different session can reuse the message id.
        assert!(matches!(
            admit_gateway_admission(dir.path(), "b", Some("m1"), "payload").unwrap(),
            AdmissionDecision::Admitted { created: true, .. }
        ));
        // Once settled, the id may be admitted again.
        settle_gateway_admission(dir.path(), first.seq, AdmissionStatus::Done, None).unwrap();
        assert!(matches!(
            admit_gateway_admission(dir.path(), "a", Some("m1"), "other payload").unwrap(),
            AdmissionDecision::Admitted { created: true, .. }
        ));
    }

    #[test]
    fn queue_cap_counts_only_queued_rows_and_cancel_frees_slots() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..ADMISSION_QUEUE_MAX {
            assert!(matches!(
                admit_gateway_admission(dir.path(), "a", None, &format!("p{index}")).unwrap(),
                AdmissionDecision::Admitted { .. }
            ));
        }
        assert_eq!(
            admit_gateway_admission(dir.path(), "a", None, "overflow").unwrap(),
            AdmissionDecision::QueueFull
        );
        // Other sessions keep their own budget.
        assert!(matches!(
            admit_gateway_admission(dir.path(), "b", None, "ok").unwrap(),
            AdmissionDecision::Admitted { created: true, .. }
        ));
        assert_eq!(
            cancel_gateway_admissions(dir.path(), "a", "stopped").unwrap(),
            ADMISSION_QUEUE_MAX
        );
        assert!(matches!(
            admit_gateway_admission(dir.path(), "a", None, "after").unwrap(),
            AdmissionDecision::Admitted { created: true, .. }
        ));
        assert_eq!(
            gateway_admission_by_seq(
                dir.path(),
                pending_gateway_admissions(dir.path(), Some("a")).unwrap()[0].seq
            )
            .unwrap()
            .unwrap()
            .outcome
            .as_deref(),
            None
        );
    }
}
