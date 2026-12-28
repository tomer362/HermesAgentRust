//! Read-only session-store health check used by `hermes sessions repair --check-only`.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

/// Return `None` when the store opens cleanly, or a human-readable reason otherwise.
pub fn session_store_health(path: &Path) -> Result<Option<String>, AdapterError> {
    let connection = match Connection::open_with_flags(
        crate::resolve_parent(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) {
        Ok(connection) => connection,
        Err(error) => return Ok(Some(error.to_string())),
    };
    let integrity: String =
        match connection.query_row("PRAGMA integrity_check", [], |row| row.get(0)) {
            Ok(value) => value,
            Err(error) => return Ok(Some(error.to_string())),
        };
    if !integrity.eq_ignore_ascii_case("ok") {
        return Ok(Some(integrity));
    }
    for table in ["messages", "session_metadata"] {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(Some(format!("missing {table} table")));
        }
    }
    match connection
        .query_row("SELECT 1 FROM messages LIMIT 1", [], |row| {
            row.get::<_, i64>(0)
        })
        .optional()
    {
        Ok(_) => Ok(None),
        Err(error) => Ok(Some(error.to_string())),
    }
}

/// Offline inspection of a canonical session database for `sessions recover --inspect-only`.
#[derive(Clone, Debug, PartialEq)]
pub struct RecoveryInspection {
    pub recoverable: bool,
    pub error: Option<String>,
    pub tables: Vec<(String, u64)>,
}

pub fn inspect_session_database(path: &Path) -> Result<RecoveryInspection, AdapterError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Ok(RecoveryInspection {
            recoverable: false,
            error: Some("source is not a regular file".to_owned()),
            tables: Vec::new(),
        });
    }
    if let Some(reason) = session_store_health(path)? {
        return Ok(RecoveryInspection {
            recoverable: false,
            error: Some(reason),
            tables: Vec::new(),
        });
    }
    let connection = Connection::open_with_flags(
        crate::resolve_parent(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let mut tables = Vec::new();
    for table in [
        "messages",
        "session_metadata",
        "session_model_usage",
        "compactions",
        "started_tools",
        "permanent_approvals",
        "cron_claims",
    ] {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            continue;
        }
        let count: i64 =
            connection.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })?;
        tables.push((table.to_owned(), count.max(0) as u64));
    }
    Ok(RecoveryInspection {
        recoverable: true,
        error: None,
        tables,
    })
}

/// Whether the store has no expanded FTS index tables (the port never creates them).
pub fn fts_storage_compact(path: &Path) -> Result<bool, AdapterError> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let expanded: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND (name LIKE 'fts_v22_trash_%' OR name = 'messages_fts')",
        [],
        |row| row.get(0),
    )?;
    Ok(expanded == 0)
}
