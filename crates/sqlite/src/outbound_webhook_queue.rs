//! Durable outbound webhook delivery queue (`outbound_webhook_queue` in `sessions.sqlite3`).
//! Runtime lifecycle webhooks are enqueued to SQLite before entering the in-process channel so
//! a process restart drains undelivered events; secrets are never stored in the queue (the
//! dispatcher re-resolves them from the profile hook config when draining).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior, params};

use crate::{AdapterError, connect};

pub const MAX_OUTBOUND_QUEUE_ROWS: i64 = 256;

#[derive(Clone, Debug)]
pub struct SqliteOutboundWebhookQueue {
    db_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutboundQueuedDelivery {
    pub id: i64,
    pub url: String,
    pub label: String,
    pub event: String,
    pub body: Vec<u8>,
    pub timeout: u64,
    pub created_at: f64,
}

impl SqliteOutboundWebhookQueue {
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
            "CREATE TABLE IF NOT EXISTS outbound_webhook_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                url TEXT NOT NULL,
                label TEXT NOT NULL,
                event TEXT NOT NULL,
                body BLOB NOT NULL,
                timeout INTEGER NOT NULL,
                created_at REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS outbound_webhook_queue_created_at
                ON outbound_webhook_queue(created_at);",
        )?;
        Ok(connection)
    }

    pub fn enqueue(
        &self,
        url: &str,
        label: &str,
        event: &str,
        body: &[u8],
        timeout: u64,
        now: f64,
    ) -> Result<i64, AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO outbound_webhook_queue(url, label, event, body, timeout, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![url, label, event, body, timeout as i64, now],
        )?;
        let id = transaction.last_insert_rowid();
        let total: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM outbound_webhook_queue",
            [],
            |row| row.get(0),
        )?;
        if total > MAX_OUTBOUND_QUEUE_ROWS {
            transaction.execute(
                "DELETE FROM outbound_webhook_queue WHERE id IN (
                    SELECT id FROM outbound_webhook_queue ORDER BY id ASC LIMIT ?1
                 )",
                [total - MAX_OUTBOUND_QUEUE_ROWS],
            )?;
        }
        transaction.commit()?;
        Ok(id)
    }

    pub fn delete(&self, id: i64) -> Result<(), AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute("DELETE FROM outbound_webhook_queue WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn rows(&self) -> Result<Vec<OutboundQueuedDelivery>, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, url, label, event, body, timeout, created_at
             FROM outbound_webhook_queue ORDER BY id ASC",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(OutboundQueuedDelivery {
                    id: row.get(0)?,
                    url: row.get(1)?,
                    label: row.get(2)?,
                    event: row.get(3)?,
                    body: row.get(4)?,
                    timeout: row.get::<_, i64>(5)?.max(1) as u64,
                    created_at: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count(&self) -> Result<usize, AdapterError> {
        if !Path::new(&self.db_path).exists() {
            return Ok(0);
        }
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM outbound_webhook_queue",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_round_trips_deletes_and_bounds_rows() {
        let directory = tempfile::tempdir().unwrap();
        let queue = SqliteOutboundWebhookQueue::open(directory.path());
        let id = queue
            .enqueue(
                "http://127.0.0.1/hook",
                "audit",
                "post_tool_call",
                b"{\"a\":1}",
                10,
                100.0,
            )
            .unwrap();
        let rows = SqliteOutboundWebhookQueue::open(directory.path())
            .rows()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].body, b"{\"a\":1}");
        queue.delete(id).unwrap();
        assert_eq!(queue.count().unwrap(), 0);
        for index in 0..(MAX_OUTBOUND_QUEUE_ROWS + 5) {
            queue
                .enqueue(
                    "http://127.0.0.1/hook",
                    "audit",
                    "on_session_end",
                    format!("body-{index}").as_bytes(),
                    10,
                    100.0 + index as f64,
                )
                .unwrap();
        }
        let rows = queue.rows().unwrap();
        assert_eq!(rows.len() as i64, MAX_OUTBOUND_QUEUE_ROWS);
        assert_eq!(rows[0].body, b"body-5");
    }
}
