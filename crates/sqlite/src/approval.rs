use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use hermes_runtime::AdapterError;
use hermes_runtime::approval::PermanentApprovals;
use rusqlite::Connection;

use crate::connect;
use crate::connect_existing;

/// Read permanent grants from an existing profile store without creating the database or table.
/// Used by read-only surfaces such as `hermes approvals test`; a missing store/table is empty.
pub fn read_permanent_approvals(root: &Path) -> Result<Vec<(String, String)>, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection = connect_existing(&db_path)?;
    let has_table: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'permanent_approvals')",
        [],
        |row| row.get(0),
    )?;
    if has_table == 0 {
        return Ok(Vec::new());
    }
    let mut statement =
        connection.prepare("SELECT tool, rule FROM permanent_approvals ORDER BY tool, rule")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub struct SqliteApprovalGrants {
    db_path: PathBuf,
}

impl SqliteApprovalGrants {
    /// Open grants in the state directory of an already resolved profile.
    pub async fn open(root: PathBuf) -> Result<Self, AdapterError> {
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&root)?;
            let db_path = root.canonicalize()?.join("sessions.sqlite3");
            connect(&db_path)?.execute_batch(
                "CREATE TABLE IF NOT EXISTS permanent_approvals (
                    tool TEXT NOT NULL CHECK(length(tool) > 0),
                    rule TEXT NOT NULL CHECK(length(rule) > 0),
                    PRIMARY KEY (tool, rule)
                );",
            )?;
            Ok(Self { db_path })
        })
        .await?
    }

    pub async fn list(&self) -> Result<Vec<(String, String)>, AdapterError> {
        self.query(|connection| {
            let mut statement = connection
                .prepare("SELECT tool, rule FROM permanent_approvals ORDER BY tool, rule")?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Add all grants in one transaction and return how many were new.
    pub async fn import(&self, grants: Vec<(String, String)>) -> Result<usize, AdapterError> {
        self.query(move |mut connection| {
            let transaction = connection.transaction()?;
            let mut added = 0;
            {
                let mut insert = transaction.prepare(
                    "INSERT INTO permanent_approvals(tool, rule) VALUES (?1, ?2)
                     ON CONFLICT(tool, rule) DO NOTHING",
                )?;
                for (tool, rule) in &grants {
                    added += insert.execute([tool, rule])?;
                }
            }
            transaction.commit()?;
            Ok(added)
        })
        .await
    }

    pub async fn revoke(&self, tool: &str, rule: &str) -> Result<(), AdapterError> {
        let key = [tool.to_owned(), rule.to_owned()];
        self.query(move |connection| {
            connection.execute(
                "DELETE FROM permanent_approvals WHERE tool = ?1 AND rule = ?2",
                key,
            )?;
            Ok(())
        })
        .await
    }

    async fn query<T: Send + 'static>(
        &self,
        operation: impl FnOnce(Connection) -> Result<T, AdapterError> + Send + 'static,
    ) -> Result<T, AdapterError> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || operation(connect(&path)?)).await?
    }
}

#[async_trait]
impl PermanentApprovals for SqliteApprovalGrants {
    async fn contains(&self, tool: &str, rule: &str) -> Result<bool, AdapterError> {
        let key = [tool.to_owned(), rule.to_owned()];
        self.query(move |connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM permanent_approvals WHERE tool = ?1 AND rule = ?2)",
                key,
                |row| row.get(0),
            )?)
        })
        .await
    }

    async fn grant(&self, tool: &str, rule: &str) -> Result<(), AdapterError> {
        let key = [tool.to_owned(), rule.to_owned()];
        self.query(move |connection| {
            connection.execute(
                "INSERT INTO permanent_approvals(tool, rule) VALUES (?1, ?2)
                 ON CONFLICT(tool, rule) DO NOTHING",
                key,
            )?;
            Ok(())
        })
        .await
    }
}
