//! SQLite-backed runtime `state_meta` store (goals, heartbeats and other session metadata).

use std::path::{Path, PathBuf};

use hermes_runtime::state_meta::StateMetaStore;
use rusqlite::params;

use crate::{AdapterError, connect, connect_existing, prepare_profile_layout};

/// Synchronous write of one `state_meta` row (creating the table/database when needed).
pub fn state_meta_set_sync(root: &Path, key: &str, value: &str) -> Result<(), AdapterError> {
    let (root, _) = prepare_profile_layout(root)?;
    let connection = connect(&root.join("sessions.sqlite3"))?;
    connection.execute(
        "CREATE TABLE IF NOT EXISTS state_meta (key TEXT PRIMARY KEY, value TEXT)",
        [],
    )?;
    connection.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Atomic compare-and-set of one `state_meta` row (creating the table when needed).
/// Writes `value` only while the stored row is still exactly `expected` (`None` expects no
/// row); returns whether the write landed.
pub fn state_meta_replace_sync(
    root: &Path,
    key: &str,
    expected: Option<&str>,
    value: &str,
) -> Result<bool, AdapterError> {
    use rusqlite::TransactionBehavior;
    let (root, _) = prepare_profile_layout(root)?;
    let mut connection = connect(&root.join("sessions.sqlite3"))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "CREATE TABLE IF NOT EXISTS state_meta (key TEXT PRIMARY KEY, value TEXT)",
        [],
    )?;
    let current: Option<String> = transaction
        .query_row(
            "SELECT value FROM state_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .ok();
    if current.as_deref() != expected {
        return Ok(false);
    }
    transaction.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    transaction.commit()?;
    Ok(true)
}

/// Point-read one `state_meta` key synchronously.
pub fn state_meta_get_sync(root: &Path, key: &str) -> Result<Option<String>, AdapterError> {
    crate::state_meta_get(root, key)
}

/// Every `state_meta` row whose key starts with `prefix`, ordered by key. Returns `[]` when the
/// database or table does not exist yet (read-only; never creates a store).
pub fn state_meta_list_prefix(
    root: &Path,
    prefix: &str,
) -> Result<Vec<(String, String)>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let path = root.join("sessions.sqlite3");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT key, value FROM state_meta \
         WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
    )?;
    let rows = statement.query_map([prefix], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Profile-rooted `StateMetaStore` implementation over `sessions.sqlite3`.
#[derive(Clone, Debug)]
pub struct SqliteStateMeta {
    root: PathBuf,
}

impl SqliteStateMeta {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl StateMetaStore for SqliteStateMeta {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        state_meta_get_sync(&self.root, key).map_err(|error| error.to_string())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        state_meta_set_sync(&self.root, key, value).map_err(|error| error.to_string())
    }

    fn replace(&self, key: &str, expected: Option<&str>, value: &str) -> Result<bool, String> {
        state_meta_replace_sync(&self.root, key, expected, value).map_err(|error| error.to_string())
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        state_meta_list_prefix(&self.root, prefix).map_err(|error| error.to_string())
    }
}
