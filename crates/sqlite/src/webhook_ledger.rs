//! Durable webhook state: delivery-id idempotency, rate-limit hits, restart-safe coalescer
//! windows and admission receipts in `<profile>/sessions.sqlite3`. The in-memory maps in the
//! webhook adapter remain the fast path; with a profile root configured every edge decision is
//! committed here so retries and restarts observe the same state.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{AdapterError, connect};

pub const MAX_LEDGER_ROWS: i64 = 4096;
pub const MAX_COALESCE_ROWS: i64 = 1024;
pub const MAX_RATE_ROWS: i64 = 8192;
pub const RATE_ROW_TTL_SECONDS: f64 = 3600.0;

#[derive(Clone, Debug)]
pub struct SqliteWebhookLedger {
    db_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoalescePendingRow {
    pub group_key: String,
    pub event_json: String,
    pub settle_at: f64,
    pub updated_at: f64,
}

/// Outcome of one atomic durable webhook admission claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookAdmissionClaim {
    Claimed,
    Duplicate,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebhookReceipt {
    pub identity: String,
    pub route: String,
    pub profile: Option<String>,
    pub delivery_id: String,
    pub status: String,
    pub created_at: f64,
    pub updated_at: f64,
    /// Admission execution generation: incremented on every durable admission claim so a stale
    /// settlement/recovery cannot finalize a newer run's receipt.
    pub generation: i64,
}

impl SqliteWebhookLedger {
    /// Bind the ledger under `root`. Nothing is created until the first record.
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
            "CREATE TABLE IF NOT EXISTS webhook_deliveries (
                identity TEXT PRIMARY KEY NOT NULL,
                seen_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS webhook_deliveries_seen_at
                ON webhook_deliveries(seen_at);
            CREATE TABLE IF NOT EXISTS webhook_coalesce (
                group_key TEXT PRIMARY KEY NOT NULL,
                event_json TEXT NOT NULL,
                settle_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS webhook_coalesce_settle_at
                ON webhook_coalesce(settle_at);
            CREATE TABLE IF NOT EXISTS webhook_rate_hits (
                route TEXT NOT NULL,
                hit_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS webhook_rate_hits_route
                ON webhook_rate_hits(route, hit_at);
            CREATE TABLE IF NOT EXISTS webhook_receipts (
                identity TEXT PRIMARY KEY NOT NULL,
                route TEXT NOT NULL,
                profile TEXT,
                delivery_id TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                generation INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS webhook_receipts_updated_at
                ON webhook_receipts(updated_at);",
        )?;
        // Migrate receipts created before the generation column existed.
        let has_generation: bool = connection
            .prepare("PRAGMA table_info(webhook_receipts)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == "generation");
        if !has_generation {
            connection.execute(
                "ALTER TABLE webhook_receipts ADD COLUMN generation INTEGER NOT NULL DEFAULT 1",
                [],
            )?;
        }
        Ok(connection)
    }

    /// Record a delivery identity unless a live entry exists. Returns true when this delivery
    /// should be processed (first seen or expired entry replaced).
    pub fn record_delivery(
        &self,
        identity: &str,
        now: f64,
        ttl_seconds: f64,
    ) -> Result<bool, AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<f64> = transaction
            .query_row(
                "SELECT seen_at FROM webhook_deliveries WHERE identity = ?1",
                [identity],
                |row| row.get(0),
            )
            .ok();
        if let Some(seen_at) = existing
            && now - seen_at < ttl_seconds
        {
            return Ok(false);
        }
        transaction.execute(
            "INSERT OR REPLACE INTO webhook_deliveries(identity, seen_at) VALUES (?1, ?2)",
            params![identity, now],
        )?;
        transaction.execute(
            "DELETE FROM webhook_deliveries WHERE seen_at < ?1",
            params![now - ttl_seconds],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_deliveries", [], |row| {
                row.get(0)
            })?;
        if total > MAX_LEDGER_ROWS {
            transaction.execute(
                "DELETE FROM webhook_deliveries WHERE identity IN (
                    SELECT identity FROM webhook_deliveries ORDER BY seen_at ASC LIMIT ?1
                 )",
                [total - MAX_LEDGER_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    /// Forget an identity (admission failed or coalesced dispatch was not admitted).
    pub fn release_delivery(&self, identity: &str) -> Result<(), AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute(
            "DELETE FROM webhook_deliveries WHERE identity = ?1",
            [identity],
        )?;
        Ok(())
    }

    /// Number of live (unexpired) rows, for bounded-state diagnostics/tests.
    pub fn live_count(&self, now: f64, ttl_seconds: f64) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM webhook_deliveries WHERE seen_at >= ?1",
            [now - ttl_seconds],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Atomically claim one agent-route delivery for durable admission: checks the delivery-id
    /// ledger and terminal receipt status in the same transaction, inserts the delivery id and
    /// an `admitting` receipt when free. A duplicate provider retry within TTL answers duplicate
    /// even across process restarts; failed admissions release the delivery id so a retry works.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_admission(
        &self,
        identity: &str,
        route: &str,
        profile: Option<&str>,
        delivery_id: &str,
        now: f64,
        ttl_seconds: f64,
    ) -> Result<WebhookAdmissionClaim, AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seen_at: Option<Option<f64>> = transaction
            .query_row(
                "SELECT seen_at FROM webhook_deliveries WHERE identity = ?1",
                [identity],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(Some(seen_at)) = seen_at
            && now - seen_at < ttl_seconds
        {
            return Ok(WebhookAdmissionClaim::Duplicate);
        }
        let receipt_status: Option<String> = transaction
            .query_row(
                "SELECT status FROM webhook_receipts WHERE identity = ?1",
                [identity],
                |row| row.get(0),
            )
            .optional()?;
        if matches!(
            receipt_status.as_deref(),
            Some("admitting" | "admitted" | "settled" | "delivered" | "coalesced" | "cron_queued")
        ) {
            let updated_at: Option<f64> = transaction
                .query_row(
                    "SELECT updated_at FROM webhook_receipts WHERE identity = ?1",
                    [identity],
                    |row| row.get(0),
                )
                .optional()?;
            if updated_at.is_some_and(|updated_at| now - updated_at < ttl_seconds) {
                return Ok(WebhookAdmissionClaim::Duplicate);
            }
        }
        transaction.execute(
            "INSERT OR REPLACE INTO webhook_deliveries(identity, seen_at) VALUES (?1, ?2)",
            params![identity, now],
        )?;
        let created: Option<(f64, i64)> = transaction
            .query_row(
                "SELECT created_at, generation FROM webhook_receipts WHERE identity = ?1",
                [identity],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let generation = created.map_or(1, |(_, generation)| generation.saturating_add(1));
        let created_at = created.map_or(now, |(created_at, _)| created_at);
        transaction.execute(
            "INSERT OR REPLACE INTO webhook_receipts
             (identity, route, profile, delivery_id, status, created_at, updated_at, generation)
             VALUES (?1, ?2, ?3, ?4, 'admitting', ?5, ?6, ?7)",
            params![
                identity,
                route,
                profile,
                delivery_id,
                created_at,
                now,
                generation
            ],
        )?;
        transaction.execute(
            "DELETE FROM webhook_deliveries WHERE seen_at < ?1",
            params![now - ttl_seconds],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_deliveries", [], |row| {
                row.get(0)
            })?;
        if total > MAX_LEDGER_ROWS {
            transaction.execute(
                "DELETE FROM webhook_deliveries WHERE identity IN (
                    SELECT identity FROM webhook_deliveries ORDER BY seen_at ASC LIMIT ?1
                 )",
                [total - MAX_LEDGER_ROWS],
            )?;
        }
        transaction.execute(
            "DELETE FROM webhook_receipts WHERE updated_at < ?1",
            params![now - ttl_seconds],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_receipts", [], |row| {
                row.get(0)
            })?;
        if total > MAX_LEDGER_ROWS {
            transaction.execute(
                "DELETE FROM webhook_receipts WHERE identity IN (
                    SELECT identity FROM webhook_receipts ORDER BY updated_at ASC LIMIT ?1
                 )",
                [total - MAX_LEDGER_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(WebhookAdmissionClaim::Claimed)
    }

    /// Sliding-window per-route rate limit. Returns true when this hit is admitted after
    /// pruning entries older than `window_seconds`; durable across restarts.
    pub fn record_rate_hit(
        &self,
        route: &str,
        now: f64,
        window_seconds: f64,
        limit: usize,
    ) -> Result<bool, AdapterError> {
        if limit == 0 {
            return Ok(false);
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cutoff = now - window_seconds.max(0.0);
        transaction.execute(
            "DELETE FROM webhook_rate_hits WHERE route = ?1 AND hit_at < ?2",
            params![route, cutoff],
        )?;
        let count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM webhook_rate_hits WHERE route = ?1 AND hit_at >= ?2",
            params![route, cutoff],
            |row| row.get(0),
        )?;
        let allowed = (count as usize) < limit;
        if allowed {
            transaction.execute(
                "INSERT INTO webhook_rate_hits(route, hit_at) VALUES (?1, ?2)",
                params![route, now],
            )?;
        }
        transaction.execute(
            "DELETE FROM webhook_rate_hits WHERE hit_at < ?1",
            params![now - RATE_ROW_TTL_SECONDS.max(window_seconds)],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_rate_hits", [], |row| {
                row.get(0)
            })?;
        if total > MAX_RATE_ROWS {
            transaction.execute(
                "DELETE FROM webhook_rate_hits WHERE rowid IN (
                    SELECT rowid FROM webhook_rate_hits ORDER BY hit_at ASC LIMIT ?1
                 )",
                [total - MAX_RATE_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(allowed)
    }

    /// Number of hits in the sliding window (diagnostics/tests).
    pub fn rate_count(
        &self,
        route: &str,
        now: f64,
        window_seconds: f64,
    ) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM webhook_rate_hits WHERE route = ?1 AND hit_at >= ?2",
            params![route, now - window_seconds.max(0.0)],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn clear_rate_hits(&self, route: &str) -> Result<(), AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute("DELETE FROM webhook_rate_hits WHERE route = ?1", [route])?;
        Ok(())
    }

    /// Persist one pending coalescer group (latest event snapshot + absolute settle epoch).
    pub fn save_coalesce(
        &self,
        group_key: &str,
        event_json: &str,
        settle_at: f64,
        updated_at: f64,
    ) -> Result<(), AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT OR REPLACE INTO webhook_coalesce(group_key, event_json, settle_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![group_key, event_json, settle_at, updated_at],
        )?;
        transaction.execute(
            "DELETE FROM webhook_coalesce WHERE updated_at < ?1",
            params![updated_at - 7.0 * 24.0 * 3600.0],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_coalesce", [], |row| {
                row.get(0)
            })?;
        if total > MAX_COALESCE_ROWS {
            transaction.execute(
                "DELETE FROM webhook_coalesce WHERE group_key IN (
                    SELECT group_key FROM webhook_coalesce ORDER BY settle_at ASC LIMIT ?1
                 )",
                [total - MAX_COALESCE_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn remove_coalesce(&self, group_key: &str) -> Result<(), AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute(
            "DELETE FROM webhook_coalesce WHERE group_key = ?1",
            [group_key],
        )?;
        Ok(())
    }

    /// Pending coalescer groups, oldest settle first.
    pub fn load_coalesce(&self) -> Result<Vec<CoalescePendingRow>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT group_key, event_json, settle_at, updated_at
             FROM webhook_coalesce ORDER BY settle_at ASC",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(CoalescePendingRow {
                    group_key: row.get(0)?,
                    event_json: row.get(1)?,
                    settle_at: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record or update a durable webhook admission receipt. Old receipts are pruned by TTL and
    /// the table is bounded.
    #[allow(clippy::too_many_arguments)]
    pub fn record_receipt(
        &self,
        identity: &str,
        route: &str,
        profile: Option<&str>,
        delivery_id: &str,
        status: &str,
        now: f64,
        ttl_seconds: f64,
    ) -> Result<(), AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(f64, i64)> = transaction
            .query_row(
                "SELECT created_at, generation FROM webhook_receipts WHERE identity = ?1",
                [identity],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let created_at = existing.map_or(now, |(created_at, _)| created_at);
        let generation = existing.map_or(1, |(_, generation)| generation);
        transaction.execute(
            "INSERT OR REPLACE INTO webhook_receipts
             (identity, route, profile, delivery_id, status, created_at, updated_at, generation)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                identity,
                route,
                profile,
                delivery_id,
                status,
                created_at,
                now,
                generation
            ],
        )?;
        transaction.execute(
            "DELETE FROM webhook_receipts WHERE updated_at < ?1",
            params![now - ttl_seconds],
        )?;
        let total: i64 =
            transaction.query_row("SELECT COUNT(*) FROM webhook_receipts", [], |row| {
                row.get(0)
            })?;
        if total > MAX_LEDGER_ROWS {
            transaction.execute(
                "DELETE FROM webhook_receipts WHERE identity IN (
                    SELECT identity FROM webhook_receipts ORDER BY updated_at ASC LIMIT ?1
                 )",
                [total - MAX_LEDGER_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn update_receipt_status(
        &self,
        identity: &str,
        status: &str,
        now: f64,
    ) -> Result<bool, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE webhook_receipts SET status = ?2, updated_at = ?3 WHERE identity = ?1",
            params![identity, status, now],
        )?;
        Ok(changed > 0)
    }

    /// Finalize one run's receipt only when the stored generation matches (a stale generation or
    /// an already-terminal receipt is refused). Returns whether a row changed.
    pub fn finalize_receipt(
        &self,
        identity: &str,
        generation: i64,
        status: &str,
        now: f64,
    ) -> Result<bool, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE webhook_receipts SET status = ?3, updated_at = ?4
             WHERE identity = ?1 AND generation = ?2
               AND status NOT IN ('settled', 'delivered', 'admission_failed', 'delivery_failed')",
            params![identity, generation, status, now],
        )?;
        Ok(changed > 0)
    }

    /// Recover non-terminal receipts left behind by a crashed/stopped process: only receipts
    /// older than `stale_after_seconds` are marked `admission_failed` and their durable delivery
    /// ids released so the provider retry is processed again. Returns the recovered identities.
    pub fn recover_stale_receipts(
        &self,
        now: f64,
        stale_after_seconds: f64,
        ttl_seconds: f64,
    ) -> Result<Vec<String>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut statement = transaction.prepare(
            "SELECT identity FROM webhook_receipts
             WHERE status IN ('admitting', 'admitted') AND updated_at <= ?1
             ORDER BY updated_at ASC LIMIT ?2",
        )?;
        let cutoff = now - stale_after_seconds.max(0.0);
        let recovered: Vec<String> = statement
            .query_map(params![cutoff, MAX_LEDGER_ROWS], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for identity in &recovered {
            transaction.execute(
                "UPDATE webhook_receipts SET status = 'admission_failed', updated_at = ?2 WHERE identity = ?1",
                params![identity, now],
            )?;
            transaction.execute(
                "DELETE FROM webhook_deliveries WHERE identity = ?1",
                [identity],
            )?;
        }
        transaction.execute(
            "DELETE FROM webhook_receipts WHERE updated_at < ?1",
            params![now - ttl_seconds],
        )?;
        transaction.commit()?;
        Ok(recovered)
    }

    pub fn receipt(&self, identity: &str) -> Result<Option<WebhookReceipt>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(None);
        }
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT identity, route, profile, delivery_id, status, created_at, updated_at, generation
                 FROM webhook_receipts WHERE identity = ?1",
                [identity],
                |row| {
                    Ok(WebhookReceipt {
                        identity: row.get(0)?,
                        route: row.get(1)?,
                        profile: row.get(2)?,
                        delivery_id: row.get(3)?,
                        status: row.get(4)?,
                        created_at: row.get(5)?,
                        updated_at: row.get(6)?,
                        generation: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_dedupes_releases_and_survives_new_handles() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let ledger = SqliteWebhookLedger::open(root);
        assert!(
            ledger
                .record_delivery("default|r|d1", 100.0, 3600.0)
                .unwrap()
        );
        assert!(
            !ledger
                .record_delivery("default|r|d1", 101.0, 3600.0)
                .unwrap()
        );
        let reopened = SqliteWebhookLedger::open(root);
        assert!(
            !reopened
                .record_delivery("default|r|d1", 102.0, 3600.0)
                .unwrap()
        );
        reopened.release_delivery("default|r|d1").unwrap();
        assert!(
            reopened
                .record_delivery("default|r|d1", 103.0, 3600.0)
                .unwrap()
        );
        assert!(
            reopened
                .record_delivery("default|r|d1", 4000.0, 3600.0)
                .unwrap()
        );
        assert_eq!(reopened.live_count(4000.0, 3600.0).unwrap(), 1);
    }

    #[test]
    fn rate_hits_persist_across_handles_and_window_expires() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteWebhookLedger::open(directory.path());
        assert!(ledger.record_rate_hit("route", 100.0, 60.0, 2).unwrap());
        assert!(ledger.record_rate_hit("route", 110.0, 60.0, 2).unwrap());
        assert!(!ledger.record_rate_hit("route", 120.0, 60.0, 2).unwrap());
        let reopened = SqliteWebhookLedger::open(directory.path());
        assert!(!reopened.record_rate_hit("route", 121.0, 60.0, 2).unwrap());
        assert_eq!(reopened.rate_count("route", 121.0, 60.0).unwrap(), 2);
        // The first hit (t=100) expires at t=161; the t=110 hit is still in window.
        assert!(reopened.record_rate_hit("route", 161.0, 60.0, 2).unwrap());
        assert_eq!(reopened.rate_count("route", 161.0, 60.0).unwrap(), 2);
        assert!(reopened.record_rate_hit("other", 161.0, 60.0, 1).unwrap());
        assert!(!reopened.record_rate_hit("other", 162.0, 60.0, 1).unwrap());
    }

    #[test]
    fn coalesce_snapshot_round_trips_and_removes() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteWebhookLedger::open(directory.path());
        ledger
            .save_coalesce("deploy|api", r#"{"delivery_id":"d2"}"#, 170.0, 160.0)
            .unwrap();
        ledger
            .save_coalesce("deploy|web", r#"{"delivery_id":"d1"}"#, 140.0, 130.0)
            .unwrap();
        let rows = SqliteWebhookLedger::open(directory.path())
            .load_coalesce()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].group_key, "deploy|web");
        assert_eq!(rows[1].event_json, r#"{"delivery_id":"d2"}"#);
        ledger.remove_coalesce("deploy|web").unwrap();
        let rows = ledger.load_coalesce().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].settle_at, 170.0);
    }

    #[test]
    fn receipts_update_status_and_preserve_creation_time() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteWebhookLedger::open(directory.path());
        ledger
            .record_receipt("default|r|d1", "r", None, "d1", "coalesced", 100.0, 3600.0)
            .unwrap();
        ledger
            .record_receipt(
                "default|r|d1",
                "r",
                Some("work"),
                "d1",
                "admitted",
                110.0,
                3600.0,
            )
            .unwrap();
        let receipt = SqliteWebhookLedger::open(directory.path())
            .receipt("default|r|d1")
            .unwrap()
            .unwrap();
        assert_eq!(receipt.status, "admitted");
        assert_eq!(receipt.profile.as_deref(), Some("work"));
        assert_eq!(receipt.created_at, 100.0);
        assert_eq!(receipt.updated_at, 110.0);
        assert!(
            ledger
                .update_receipt_status("default|r|d1", "settled", 120.0)
                .unwrap()
        );
        assert_eq!(
            ledger.receipt("default|r|d1").unwrap().unwrap().status,
            "settled"
        );
        assert!(
            !ledger
                .update_receipt_status("missing", "settled", 120.0)
                .unwrap()
        );
    }

    #[test]
    fn admission_claim_is_atomic_across_restarts_and_releases_after_failure() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteWebhookLedger::open(directory.path());
        assert_eq!(
            ledger
                .claim_admission("default|deploy|d1", "deploy", None, "d1", 100.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        assert_eq!(
            SqliteWebhookLedger::open(directory.path())
                .claim_admission("default|deploy|d1", "deploy", None, "d1", 101.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Duplicate
        );
        // Failed admission releases the delivery id, allowing a provider retry.
        ledger.release_delivery("default|deploy|d1").unwrap();
        ledger
            .record_receipt(
                "default|deploy|d1",
                "deploy",
                None,
                "d1",
                "admission_failed",
                102.0,
                3600.0,
            )
            .unwrap();
        assert_eq!(
            ledger
                .claim_admission("default|deploy|d1", "deploy", None, "d1", 103.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        let receipt = ledger.receipt("default|deploy|d1").unwrap().unwrap();
        assert_eq!(receipt.status, "admitting");
        assert_eq!(receipt.created_at, 100.0);
        // Another delivery id is independent.
        assert_eq!(
            ledger
                .claim_admission("default|deploy|d2", "deploy", None, "d2", 104.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        // A new generation was minted for the retried admission while preserving creation time.
        assert_eq!(receipt.generation, 2);
        assert_eq!(receipt.created_at, 100.0);
    }

    #[test]
    fn receipt_generation_finalization_and_stale_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = SqliteWebhookLedger::open(directory.path());
        assert_eq!(
            ledger
                .claim_admission("default|r|d1", "r", None, "d1", 100.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        ledger
            .record_receipt("default|r|d1", "r", None, "d1", "admitted", 101.0, 3600.0)
            .unwrap();
        let receipt = ledger.receipt("default|r|d1").unwrap().unwrap();
        assert_eq!(receipt.generation, 1);
        // Stale generation cannot finalize; matching generation settles once.
        assert!(
            !ledger
                .finalize_receipt("default|r|d1", 2, "settled", 102.0)
                .unwrap()
        );
        assert!(
            ledger
                .finalize_receipt("default|r|d1", 1, "settled", 103.0)
                .unwrap()
        );
        assert!(
            !ledger
                .finalize_receipt("default|r|d1", 1, "delivery_failed", 104.0)
                .unwrap()
        );
        assert_eq!(
            ledger.receipt("default|r|d1").unwrap().unwrap().status,
            "settled"
        );

        // Stale admitted receipts recover: marked admission_failed and delivery id released.
        assert_eq!(
            ledger
                .claim_admission("default|r|d2", "r", None, "d2", 200.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        ledger
            .record_receipt("default|r|d2", "r", None, "d2", "admitted", 201.0, 3600.0)
            .unwrap();
        // Fresh receipts are not recovered.
        assert!(
            ledger
                .recover_stale_receipts(250.0, 600.0, 3600.0)
                .unwrap()
                .is_empty()
        );
        let recovered = ledger
            .recover_stale_receipts(1000.0, 600.0, 3600.0)
            .unwrap();
        assert_eq!(recovered, vec!["default|r|d2".to_owned()]);
        let receipt = ledger.receipt("default|r|d2").unwrap().unwrap();
        assert_eq!(receipt.status, "admission_failed");
        // The provider retry can claim the delivery again with a new generation.
        assert_eq!(
            ledger
                .claim_admission("default|r|d2", "r", None, "d2", 1001.0, 3600.0)
                .unwrap(),
            WebhookAdmissionClaim::Claimed
        );
        assert_eq!(
            ledger.receipt("default|r|d2").unwrap().unwrap().generation,
            2
        );
    }

    #[test]
    fn legacy_receipts_table_migrates_with_generation_column() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("sessions.sqlite3");
        {
            let connection = Connection::open(&db_path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE webhook_receipts (
                        identity TEXT PRIMARY KEY NOT NULL,
                        route TEXT NOT NULL,
                        profile TEXT,
                        delivery_id TEXT NOT NULL,
                        status TEXT NOT NULL,
                        created_at REAL NOT NULL,
                        updated_at REAL NOT NULL
                    );",
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO webhook_receipts(identity, route, profile, delivery_id, status, created_at, updated_at)
                     VALUES ('default|r|old', 'r', NULL, 'old', 'admitting', 1.0, 2.0)",
                    [],
                )
                .unwrap();
        }
        let ledger = SqliteWebhookLedger::open(directory.path());
        let receipt = ledger.receipt("default|r|old").unwrap().unwrap();
        assert_eq!(receipt.generation, 1);
        assert_eq!(receipt.status, "admitting");
    }
}
