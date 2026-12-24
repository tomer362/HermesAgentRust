//! Durable webhook delivery-id ledger: lets webhook retries deduplicate across platform
//! restarts (the in-memory cache remains the fast path) and releases ids when admission fails
//! so a retry of the same provider delivery can be processed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior, params};

use crate::{AdapterError, connect};

pub const MAX_LEDGER_ROWS: i64 = 4096;

#[derive(Clone, Debug)]
pub struct SqliteWebhookLedger {
    db_path: PathBuf,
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
                ON webhook_deliveries(seen_at);",
        )?;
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
}
