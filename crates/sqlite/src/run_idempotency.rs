//! Durable `/v1/runs` idempotency reservations, run status records and event logs.
//!
//! Mirrors the pinned `gateway/platforms/api_server_run_idempotency.py`: a unique
//! `(scope, key)` row inserted inside `BEGIN IMMEDIATE`, so separate workers cannot
//! both admit one request. Only fingerprints, public run status, retention horizons
//! and the sequenced run event log are stored, never request bodies or credentials.
//! Every method blocks on SQLite: call them from `spawn_blocking` or a dedicated
//! thread, never from the async executor.

use std::collections::HashSet;
use std::{fs, io, path::PathBuf};

use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::connect;

/// Upstream `RunIdempotencyStore.RETENTION_SECONDS`.
pub const RETENTION_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// Upstream `RunIdempotencyStore.ACKNOWLEDGED_RETENTION_SECONDS`.
pub const ACKNOWLEDGED_RETENTION_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// Upstream `hosted_room_peer.MAX_STATUS_GRANT_TTL_SECONDS`: a closed room key stays
/// closed for at least the longest status grant another member could still hold.
pub const MAX_STATUS_GRANT_TTL_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;

/// Upstream `TERMINAL_STATUSES`: only these rows are ever pruned.
const TERMINAL: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];

/// A key closed by `find_or_close`: no request body hashes to it, so it never replays as a run.
const CLOSED_FINGERPRINT: &str = "closed";

/// One stored run: its public status and the process that was driving it.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub run_id: String,
    pub status: Value,
    pub owner_pid: i64,
    /// Opaque start-time fingerprint of the owner process; empty when unknown.
    pub owner_started: String,
    pub updated_at: f64,
}

/// What `reserve` found.
#[derive(Debug, PartialEq)]
pub enum Reservation {
    Created,
    /// The key already names a run with the same fingerprint.
    Reused(RunRecord),
    /// The key names a run with a different fingerprint.
    Conflict(RunRecord),
}

/// What `lookup` found without reserving.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    Missing,
    Reused(RunRecord),
    Conflict(RunRecord),
}

/// What `find_or_close` found.
#[derive(Debug, PartialEq)]
pub enum FindOrClose {
    Found(RunRecord),
    Closed,
}

/// Profile-scoped store beside the session database.
#[derive(Clone, Debug)]
pub struct SqliteRunStore {
    db_path: PathBuf,
    retention: f64,
}

const SELECT_BY_KEY: &str = "SELECT fingerprint, run_id, status_json, owner_pid, owner_started, \
     updated_at FROM run_idempotency WHERE scope = ?1 AND idempotency_key = ?2";
const EXTEND_RETENTION_BY_KEY: &str = "UPDATE run_idempotency SET retention_until = MAX(retention_until, ?1) \
     WHERE scope = ?2 AND idempotency_key = ?3 AND fingerprint = ?4";
const EXTEND_RETENTION_BY_RUN: &str = "UPDATE run_idempotency SET retention_until = MAX(retention_until, ?1) \
     WHERE scope = ?2 AND run_id = ?3";

fn invalid(error: impl std::error::Error + Send + Sync + 'static) -> AdapterError {
    AdapterError::from(io::Error::new(io::ErrorKind::InvalidData, error))
}

fn record(row: &rusqlite::Row<'_>, offset: usize) -> Result<RunRecord, AdapterError> {
    let status: String = row.get(offset + 1)?;
    Ok(RunRecord {
        run_id: row.get(offset)?,
        status: serde_json::from_str(&status).map_err(invalid)?,
        owner_pid: row.get(offset + 2)?,
        owner_started: row.get(offset + 3)?,
        updated_at: row.get(offset + 4)?,
    })
}

fn ensure_columns(connection: &rusqlite::Connection) -> Result<(), AdapterError> {
    let mut statement = connection.prepare("PRAGMA table_info(run_idempotency)")?;
    let columns: HashSet<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<_, _>>()?;
    for (column, ddl) in [
        ("owner_pid", "owner_pid INTEGER NOT NULL DEFAULT 0"),
        ("owner_started", "owner_started TEXT NOT NULL DEFAULT ''"),
        ("retention_until", "retention_until REAL NOT NULL DEFAULT 0"),
        ("acknowledged_at", "acknowledged_at REAL"),
    ] {
        if !columns.contains(column) {
            connection.execute(&format!("ALTER TABLE run_idempotency ADD COLUMN {ddl}"), [])?;
        }
    }
    Ok(())
}

impl SqliteRunStore {
    /// Bind the store under `root` with a retention window. Nothing is created
    /// until the first reservation, so a gateway that never sees a keyed run
    /// leaves no database behind; reads before then find nothing.
    pub fn open(root: PathBuf, retention_seconds: f64) -> Result<Self, AdapterError> {
        let root = root.canonicalize().unwrap_or(root);
        Ok(Self {
            db_path: root.join("sessions.sqlite3"),
            retention: retention_seconds,
        })
    }

    /// Retention window in seconds.
    pub fn retention_seconds(&self) -> f64 {
        self.retention
    }

    /// The connection for a read: `None` while the database does not exist yet.
    fn existing(&self) -> Result<Option<rusqlite::Connection>, AdapterError> {
        if !self.db_path.exists() {
            return Ok(None);
        }
        self.connection().map(Some)
    }

    fn connection(&self) -> Result<rusqlite::Connection, AdapterError> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(&self.db_path)?;
        // Schema creation takes a write lock. Only issue the DDL when the tables are absent
        // so hot read/write paths do not contend with each other on every connection.
        let initialized: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='run_idempotency') \
             AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='run_events')",
            [],
            |row| row.get(0),
        )?;
        if !initialized {
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS run_idempotency (
                    scope TEXT NOT NULL,
                    idempotency_key TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    status_json TEXT NOT NULL,
                    owner_pid INTEGER NOT NULL DEFAULT 0,
                    owner_started TEXT NOT NULL DEFAULT '',
                    retention_until REAL NOT NULL DEFAULT 0,
                    acknowledged_at REAL,
                    created_at REAL NOT NULL,
                    updated_at REAL NOT NULL,
                    PRIMARY KEY (scope, idempotency_key)
                );
                CREATE UNIQUE INDEX IF NOT EXISTS run_idempotency_run_id
                    ON run_idempotency(run_id);
                CREATE TABLE IF NOT EXISTS run_events (
                    run_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    event_json TEXT,
                    created_at REAL NOT NULL,
                    PRIMARY KEY (run_id, seq)
                );",
            )?;
        }
        ensure_columns(&connection)?;
        Ok(connection)
    }

    /// Upstream `_prune_stale_terminal_locked`: aged rows go only once their run
    /// is terminal, since a long turn may outlive the retention window. A row
    /// acknowledged by a client retains for `ACKNOWLEDGED_RETENTION_SECONDS`
    /// (unless a room horizon extends it).
    fn prune(&self, connection: &rusqlite::Connection, now: f64) -> Result<(), AdapterError> {
        let mut statement = connection.prepare(
            "SELECT scope, idempotency_key, status_json, run_id FROM run_idempotency
             WHERE acknowledged_at <= ?1
                OR (retention_until > 0 AND retention_until <= ?2)
                OR (retention_until <= 0 AND updated_at < ?3)",
        )?;
        let stale = statement
            .query_map(
                params![
                    now - ACKNOWLEDGED_RETENTION_SECONDS,
                    now,
                    now - self.retention
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (scope, key, status, run_id) in stale {
            let terminal = serde_json::from_str::<Value>(&status)
                .ok()
                .and_then(|status| status["status"].as_str().map(|s| TERMINAL.contains(&s)))
                .unwrap_or(false);
            if terminal {
                connection.execute(
                    "DELETE FROM run_idempotency WHERE scope = ?1 AND idempotency_key = ?2",
                    params![scope, key],
                )?;
                connection.execute("DELETE FROM run_events WHERE run_id = ?1", params![run_id])?;
            }
        }
        Ok(())
    }

    /// Atomically reserve a `(scope, key, fingerprint)` for a new run.
    pub fn reserve(
        &self,
        key: (&str, &str, &str),
        run_id: &str,
        status: &Value,
        owner: (i64, &str),
        now: f64,
    ) -> Result<Reservation, AdapterError> {
        self.reserve_with_retention(key, run_id, status, owner, now, 0.0)
    }

    /// `reserve` with a room-grant recovery horizon: when non-zero the horizon
    /// keeps the terminal receipt alive past the default retention window.
    pub fn reserve_with_retention(
        &self,
        (scope, key, fingerprint): (&str, &str, &str),
        run_id: &str,
        status: &Value,
        owner: (i64, &str),
        now: f64,
        retention_until: f64,
    ) -> Result<Reservation, AdapterError> {
        let retention_until = retention_until.max(0.0);
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.prune(&transaction, now)?;
        let existing = transaction
            .query_row(SELECT_BY_KEY, params![scope, key], |row| {
                Ok((row.get::<_, String>(0)?, record(row, 1)))
            })
            .optional()?;
        if let Some((stored, found)) = existing {
            if retention_until > 0.0 {
                transaction.execute(
                    EXTEND_RETENTION_BY_KEY,
                    params![retention_until, scope, key, fingerprint],
                )?;
            }
            transaction.commit()?;
            let found = found?;
            return Ok(if stored == fingerprint {
                Reservation::Reused(found)
            } else {
                Reservation::Conflict(found)
            });
        }
        transaction.execute(
            "INSERT INTO run_idempotency(scope, idempotency_key, fingerprint, run_id,
                 status_json, owner_pid, owner_started, retention_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                scope,
                key,
                fingerprint,
                run_id,
                status.to_string(),
                owner.0,
                owner.1,
                retention_until,
                now
            ],
        )?;
        transaction.commit()?;
        Ok(Reservation::Created)
    }

    /// Classify a key against a fingerprint without reserving.
    pub fn lookup(
        &self,
        scope: &str,
        key: &str,
        fingerprint: &str,
        now: f64,
    ) -> Result<Lookup, AdapterError> {
        self.lookup_with_retention(scope, key, fingerprint, now, 0.0)
    }

    /// `lookup` that also extends the stored grant horizon, as upstream does even
    /// when the key has no row yet.
    pub fn lookup_with_retention(
        &self,
        scope: &str,
        key: &str,
        fingerprint: &str,
        now: f64,
        retention_until: f64,
    ) -> Result<Lookup, AdapterError> {
        let retention_until = retention_until.max(0.0);
        let Some(mut connection) = self.existing()? else {
            return Ok(Lookup::Missing);
        };
        let transaction = if retention_until > 0.0 {
            connection.transaction_with_behavior(TransactionBehavior::Immediate)?
        } else {
            connection.transaction_with_behavior(TransactionBehavior::Deferred)?
        };
        if retention_until > 0.0 {
            transaction.execute(
                EXTEND_RETENTION_BY_KEY,
                params![retention_until, scope, key, fingerprint],
            )?;
        }
        self.prune(&transaction, now)?;
        let existing = transaction
            .query_row(SELECT_BY_KEY, params![scope, key], |row| {
                Ok((row.get::<_, String>(0)?, record(row, 1)))
            })
            .optional()?;
        transaction.commit()?;
        Ok(match existing {
            None => Lookup::Missing,
            Some((stored, found)) if stored == fingerprint => Lookup::Reused(found?),
            Some((_, found)) => Lookup::Conflict(found?),
        })
    }

    /// Find the run a key admitted, or durably close the key so a later POST can
    /// never start one under it. A closed key answers a fingerprint conflict and
    /// expires after the longest status grant another member could still hold.
    pub fn find_or_close(
        &self,
        scope: &str,
        key: &str,
        now: f64,
    ) -> Result<FindOrClose, AdapterError> {
        let retention_until = now + MAX_STATUS_GRANT_TTL_SECONDS;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.prune(&transaction, now)?;
        let existing = transaction
            .query_row(SELECT_BY_KEY, params![scope, key], |row| {
                Ok((row.get::<_, String>(0)?, record(row, 1)))
            })
            .optional()?;
        if let Some((stored, found)) = existing {
            if stored == CLOSED_FINGERPRINT {
                transaction.execute(
                    EXTEND_RETENTION_BY_KEY,
                    params![retention_until, scope, key, CLOSED_FINGERPRINT],
                )?;
                transaction.commit()?;
                return Ok(FindOrClose::Closed);
            }
            transaction.commit()?;
            return Ok(FindOrClose::Found(found?));
        }
        let run_id = format!("closed_{}", uuid::Uuid::new_v4().simple());
        transaction.execute(
            "INSERT INTO run_idempotency(scope, idempotency_key, fingerprint, run_id,
                 status_json, retention_until, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                scope,
                key,
                CLOSED_FINGERPRINT,
                run_id,
                serde_json::json!({"status": "cancelled"}).to_string(),
                retention_until,
                now
            ],
        )?;
        transaction.commit()?;
        Ok(FindOrClose::Closed)
    }

    /// One durable run inside its authenticated scope.
    pub fn status_for_run(
        &self,
        scope: &str,
        run_id: &str,
    ) -> Result<Option<RunRecord>, AdapterError> {
        self.status_for_run_with_retention(scope, run_id, 0.0)
    }

    /// `status_for_run` that extends the stored grant horizon first.
    pub fn status_for_run_with_retention(
        &self,
        scope: &str,
        run_id: &str,
        retention_until: f64,
    ) -> Result<Option<RunRecord>, AdapterError> {
        let retention_until = retention_until.max(0.0);
        let Some(connection) = self.existing()? else {
            return Ok(None);
        };
        if retention_until > 0.0 {
            connection.execute(
                EXTEND_RETENTION_BY_RUN,
                params![retention_until, scope, run_id],
            )?;
        }
        connection
            .query_row(
                "SELECT run_id, status_json, owner_pid, owner_started, updated_at
                 FROM run_idempotency WHERE scope = ?1 AND run_id = ?2",
                params![scope, run_id],
                |row| Ok(record(row, 0)),
            )
            .optional()?
            .transpose()
    }

    /// Persist the latest verified recovery horizon for an active grant.
    pub fn extend_retention(
        &self,
        scope: &str,
        run_id: &str,
        until: f64,
    ) -> Result<bool, AdapterError> {
        let checked_until = until.max(0.0);
        if checked_until == 0.0 {
            return Ok(false);
        }
        let Some(connection) = self.existing()? else {
            return Ok(false);
        };
        let changed = connection.execute(
            EXTEND_RETENTION_BY_RUN,
            params![checked_until, scope, run_id],
        )?;
        Ok(changed == 1)
    }

    /// Record that a client observed this run's terminal receipt: upstream's
    /// `acknowledged_at` column prunes it after `ACKNOWLEDGED_RETENTION_SECONDS`.
    pub fn acknowledge(&self, scope: &str, run_id: &str, now: f64) -> Result<bool, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(false);
        };
        let changed = connection.execute(
            "UPDATE run_idempotency SET acknowledged_at = ?1 WHERE scope = ?2 AND run_id = ?3",
            params![now, scope, run_id],
        )?;
        Ok(changed == 1)
    }

    pub fn owns_run(&self, scope: &str, run_id: &str) -> Result<bool, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(false);
        };
        Ok(connection
            .query_row(
                "SELECT 1 FROM run_idempotency WHERE scope = ?1 AND run_id = ?2",
                params![scope, run_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn update_status(
        &self,
        run_id: &str,
        status: &Value,
        now: f64,
    ) -> Result<(), AdapterError> {
        self.connection()?.execute(
            "UPDATE run_idempotency SET status_json = ?1, updated_at = ?2 WHERE run_id = ?3",
            params![status.to_string(), now, run_id],
        )?;
        Ok(())
    }

    /// Append one sequenced run event; `None` is the stream-closed sentinel.
    pub fn append_event(
        &self,
        run_id: &str,
        seq: u64,
        event: Option<&Value>,
        now: f64,
    ) -> Result<(), AdapterError> {
        let seq = i64::try_from(seq).map_err(invalid)?;
        let event = event.map(Value::to_string);
        self.connection()?.execute(
            "INSERT OR REPLACE INTO run_events(run_id, seq, event_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![run_id, seq, event, now],
        )?;
        Ok(())
    }

    /// Every retained event of one run in sequence order, including the
    /// `None` stream-closed sentinel.
    pub fn events_for_run(&self, run_id: &str) -> Result<Vec<(u64, Option<Value>)>, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare("SELECT seq, event_json FROM run_events WHERE run_id = ?1 ORDER BY seq")?;
        let rows = statement
            .query_map(params![run_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut events = Vec::with_capacity(rows.len());
        for (seq, raw) in rows {
            let seq = u64::try_from(seq).map_err(invalid)?;
            let event = raw
                .map(|text| serde_json::from_str::<Value>(&text).map_err(invalid))
                .transpose()?;
            events.push((seq, event));
        }
        Ok(events)
    }

    /// Persist the initial status of an ephemeral session-chat-stream run so it is
    /// pollable through `GET /v1/runs/{run_id}` and recovers as `interrupted` after a restart.
    pub fn save_stream_status(
        &self,
        scope: &str,
        run_id: &str,
        status: &Value,
        owner: (i64, &str),
        now: f64,
    ) -> Result<(), AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.prune(&transaction, now)?;
        let key = format!("session-stream:{run_id}");
        transaction.execute(
            "INSERT OR REPLACE INTO run_idempotency(scope, idempotency_key, fingerprint, run_id,
                 status_json, owner_pid, owner_started, retention_until, created_at, updated_at)
             VALUES (?1, ?2, 'session-stream', ?3, ?4, ?5, ?6, 0, ?7, ?7)",
            params![
                scope,
                key,
                run_id,
                status.to_string(),
                owner.0,
                owner.1,
                now
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Release a reservation whose run was refused before it existed.
    pub fn forget(&self, scope: &str, key: &str) -> Result<(), AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(());
        };
        connection.execute(
            "DELETE FROM run_idempotency WHERE scope = ?1 AND idempotency_key = ?2",
            params![scope, key],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn store(retention: f64) -> (tempfile::TempDir, SqliteRunStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteRunStore::open(dir.path().to_path_buf(), retention).unwrap();
        (dir, store)
    }

    fn reserve(
        store: &SqliteRunStore,
        key: &str,
        fingerprint: &str,
        run: &str,
        now: f64,
    ) -> Reservation {
        store
            .reserve(
                ("scope", key, fingerprint),
                run,
                &json!({"status": "queued"}),
                (7, "t"),
                now,
            )
            .unwrap()
    }

    #[test]
    fn a_key_reserves_once_and_survives_reopening() {
        let (dir, store) = store(100.0);
        assert_eq!(
            reserve(&store, "k", "fp", "run_1", 10.0),
            Reservation::Created
        );
        let reopened = SqliteRunStore::open(dir.path().to_path_buf(), 100.0).unwrap();
        let Reservation::Reused(found) = reserve(&reopened, "k", "fp", "run_2", 11.0) else {
            panic!("expected a replay");
        };
        assert_eq!(found.run_id, "run_1");
        assert_eq!((found.owner_pid, found.owner_started.as_str()), (7, "t"));
        assert!(matches!(
            reserve(&reopened, "k", "other", "run_3", 12.0),
            Reservation::Conflict(_)
        ));
        assert_eq!(
            reopened.lookup("scope", "k", "fp", 12.0).unwrap(),
            Lookup::Reused(found)
        );
        assert_eq!(
            reopened.lookup("scope", "nope", "fp", 12.0).unwrap(),
            Lookup::Missing
        );
        assert_eq!(
            reopened.lookup("elsewhere", "k", "fp", 12.0).unwrap(),
            Lookup::Missing
        );
    }

    #[test]
    fn only_terminal_rows_expire() {
        let (_dir, store) = store(100.0);
        reserve(&store, "live", "fp", "run_live", 0.0);
        reserve(&store, "done", "fp", "run_done", 0.0);
        store
            .update_status("run_done", &json!({"status": "completed"}), 1.0)
            .unwrap();
        // Inside the window both still replay.
        assert!(matches!(
            store.lookup("scope", "done", "fp", 100.0).unwrap(),
            Lookup::Reused(_)
        ));
        // Past it the terminal row is gone and the key admits a new run; the
        // unfinished run keeps its reservation.
        assert_eq!(
            store.lookup("scope", "done", "fp", 102.0).unwrap(),
            Lookup::Missing
        );
        assert!(matches!(
            store.lookup("scope", "live", "fp", 500.0).unwrap(),
            Lookup::Reused(_)
        ));
        assert_eq!(
            reserve(&store, "done", "fp2", "run_new", 103.0),
            Reservation::Created
        );
    }

    #[test]
    fn room_horizon_keeps_terminal_receipts_until_the_grant_expires() {
        let (_dir, store) = store(RETENTION_SECONDS);
        let horizon = 100.0 + MAX_STATUS_GRANT_TTL_SECONDS;
        assert_eq!(
            store
                .reserve_with_retention(
                    ("room", "room:task-1:1", "fp"),
                    "run_room",
                    &json!({"run_id": "run_room", "status": "completed"}),
                    (0, ""),
                    100.0,
                    horizon,
                )
                .unwrap(),
            Reservation::Created
        );
        // Past the ordinary window, another scope's write prunes normally but
        // the room receipt survives until its grant horizon.
        reserve(
            &store,
            "other",
            "fp",
            "run_other",
            100.0 + RETENTION_SECONDS + 1.0,
        );
        let Lookup::Reused(found) = store
            .lookup(
                "room",
                "room:task-1:1",
                "fp",
                100.0 + RETENTION_SECONDS + 2.0,
            )
            .unwrap()
        else {
            panic!("room receipt expired before its horizon");
        };
        assert_eq!(found.run_id, "run_room");
        // A matching lookup can extend the horizon again.
        let later = horizon + 500.0;
        assert!(matches!(
            store
                .lookup_with_retention("room", "room:task-1:1", "fp", later, later + 100.0)
                .unwrap(),
            Lookup::Reused(_)
        ));
        // Past the extended horizon the terminal row ages out.
        assert_eq!(
            store
                .lookup("room", "room:task-1:1", "fp", later + 101.0)
                .unwrap(),
            Lookup::Missing
        );
    }

    #[test]
    fn acknowledged_terminal_rows_expire_after_ack_retention() {
        let (_dir, store) = store(1_000_000.0);
        store
            .reserve(
                ("scope", "ack", "fp"),
                "run_ack",
                &json!({"status": "completed"}),
                (7, "t"),
                10.0,
            )
            .unwrap();
        assert!(store.acknowledge("scope", "run_ack", 20.0).unwrap());
        assert!(matches!(
            store.lookup("scope", "ack", "fp", 20.0).unwrap(),
            Lookup::Reused(_)
        ));
        // The acknowledgement window expires terminal rows before the ordinary
        // 24h window, and before a long room horizon.
        let after_ack = 20.0 + ACKNOWLEDGED_RETENTION_SECONDS + 1.0;
        assert_eq!(
            store.lookup("scope", "ack", "fp", after_ack).unwrap(),
            Lookup::Missing
        );
        // An unfinished acknowledged row is never pruned.
        store
            .reserve(
                ("scope", "live", "fp"),
                "run_live",
                &json!({"status": "running"}),
                (7, "t"),
                10.0,
            )
            .unwrap();
        assert!(store.acknowledge("scope", "run_live", 20.0).unwrap());
        assert!(matches!(
            store.lookup("scope", "live", "fp", after_ack).unwrap(),
            Lookup::Reused(_)
        ));
    }

    #[test]
    fn retention_extends_by_run_and_by_key() {
        let (_dir, store) = store(100.0);
        store
            .reserve(
                ("scope", "key", "fp"),
                "run_1",
                &json!({"status": "running"}),
                (7, "t"),
                10.0,
            )
            .unwrap();
        assert!(store.extend_retention("scope", "run_1", 1000.0).unwrap());
        assert!(!store.extend_retention("scope", "run_1", 0.0).unwrap());
        assert!(!store.extend_retention("scope", "missing", 1000.0).unwrap());
        store
            .update_status("run_1", &json!({"status": "completed"}), 11.0)
            .unwrap();
        // Default updated_at would have expired at 112; retention_until holds it.
        assert!(matches!(
            store.lookup("scope", "key", "fp", 500.0).unwrap(),
            Lookup::Reused(_)
        ));
        // status_for_run_with_retention extends before reading.
        assert!(
            store
                .status_for_run_with_retention("scope", "run_1", 2000.0)
                .unwrap()
                .is_some()
        );
        assert!(store.status_for_run("scope", "run_1").unwrap().is_some());
        // Extending on a mismatched lookup fingerprint does not change the row.
        assert!(matches!(
            store.lookup_with_retention("scope", "key", "not-fp", 1200.0, 5000.0),
            Ok(Lookup::Conflict(_))
        ));
        assert_eq!(
            store.lookup("scope", "key", "fp", 2001.0).unwrap(),
            Lookup::Missing
        );
    }

    #[test]
    fn closed_keys_conflict_until_the_issuer_horizon() {
        let (_dir, store) = store(100.0);
        assert_eq!(
            store.find_or_close("member", "attempt", 100.0).unwrap(),
            FindOrClose::Closed
        );
        let just_before = 100.0 + MAX_STATUS_GRANT_TTL_SECONDS - 1.0;
        assert!(matches!(
            store
                .lookup("member", "attempt", "delayed", just_before)
                .unwrap(),
            Lookup::Conflict(_)
        ));
        assert_eq!(
            store
                .find_or_close("member", "attempt", just_before)
                .unwrap(),
            FindOrClose::Closed
        );
        let after_reclose_horizon = just_before + MAX_STATUS_GRANT_TTL_SECONDS - 2.0;
        assert!(matches!(
            store
                .lookup("member", "attempt", "newer", after_reclose_horizon)
                .unwrap(),
            Lookup::Conflict(_)
        ));
        // A closed key with an existing run is found, not closed again.
        reserve(&store, "live-key", "fp", "run_live", 100.0);
        let FindOrClose::Found(found) = store.find_or_close("scope", "live-key", 100.0).unwrap()
        else {
            panic!("expected the admitted run");
        };
        assert_eq!(found.run_id, "run_live");
        // Past the full horizon the closed key expires and admits again.
        assert_eq!(
            store
                .lookup("member", "attempt", "fresh", after_reclose_horizon + 2.0)
                .unwrap(),
            Lookup::Missing
        );
    }

    #[test]
    fn status_and_ownership_are_scoped_and_forgettable() {
        let (_dir, store) = store(100.0);
        reserve(&store, "k", "fp", "run_1", 0.0);
        assert!(store.owns_run("scope", "run_1").unwrap());
        assert!(!store.owns_run("other", "run_1").unwrap());
        assert!(store.status_for_run("other", "run_1").unwrap().is_none());
        store
            .update_status("run_1", &json!({"status": "running"}), 5.0)
            .unwrap();
        let found = store.status_for_run("scope", "run_1").unwrap().unwrap();
        assert_eq!(found.status["status"], "running");
        assert_eq!(found.updated_at, 5.0);
        store.forget("scope", "k").unwrap();
        assert!(store.status_for_run("scope", "run_1").unwrap().is_none());
    }

    #[test]
    fn events_persist_in_sequence_and_prune_with_their_run() {
        let (dir, store) = store(100.0);
        store
            .reserve(
                ("scope", "k", "fp"),
                "run_1",
                &json!({"status": "completed"}),
                (7, "t"),
                0.0,
            )
            .unwrap();
        store
            .append_event(
                "run_1",
                0,
                Some(&json!({"event": "message.delta", "seq": 0})),
                1.0,
            )
            .unwrap();
        store
            .append_event(
                "run_1",
                1,
                Some(&json!({"event": "run.completed", "seq": 1})),
                1.0,
            )
            .unwrap();
        store.append_event("run_1", 2, None, 1.0).unwrap();
        store
            .append_event("other_run", 0, Some(&json!({"event": "x"})), 1.0)
            .unwrap();
        let reopened = SqliteRunStore::open(dir.path().to_path_buf(), 100.0).unwrap();
        assert_eq!(
            reopened.events_for_run("run_1").unwrap(),
            vec![
                (0, Some(json!({"event": "message.delta", "seq": 0}))),
                (1, Some(json!({"event": "run.completed", "seq": 1}))),
                (2, None),
            ]
        );
        // Pruning the terminal run removes its event backlog.
        assert_eq!(
            reopened.lookup("scope", "k", "fp", 200.0).unwrap(),
            Lookup::Missing
        );
        assert!(reopened.events_for_run("run_1").unwrap().is_empty());
        assert_eq!(reopened.events_for_run("other_run").unwrap().len(), 1);
    }

    #[test]
    fn old_run_idempotency_tables_gain_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE run_idempotency (
                        scope TEXT NOT NULL,
                        idempotency_key TEXT NOT NULL,
                        fingerprint TEXT NOT NULL,
                        run_id TEXT NOT NULL,
                        status_json TEXT NOT NULL,
                        owner_pid INTEGER NOT NULL DEFAULT 0,
                        owner_started TEXT NOT NULL DEFAULT '',
                        created_at REAL NOT NULL,
                        updated_at REAL NOT NULL,
                        PRIMARY KEY (scope, idempotency_key)
                    );
                    INSERT INTO run_idempotency VALUES
                        ('scope', 'key', 'fp', 'run_old', '{\"status\":\"completed\"}', 7, 't', 0, 0);",
                )
                .unwrap();
        }
        let store = SqliteRunStore::open(dir.path().to_path_buf(), 100.0).unwrap();
        let Lookup::Reused(found) = store.lookup("scope", "key", "fp", 1.0).unwrap() else {
            panic!("old row did not replay");
        };
        assert_eq!(found.run_id, "run_old");
        assert!(store.extend_retention("scope", "run_old", 1000.0).unwrap());
        assert!(store.acknowledge("scope", "run_old", 2.0).unwrap());
        let connection = rusqlite::Connection::open(&path).unwrap();
        let mut statement = connection
            .prepare("PRAGMA table_info(run_idempotency)")
            .unwrap();
        let columns: HashSet<String> = statement
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for column in ["retention_until", "acknowledged_at"] {
            assert!(columns.contains(column), "missing {column}: {columns:?}");
        }
    }
}
