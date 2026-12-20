//! Per-session `tools[]` freeze pins stored in `session_metadata.tool_names`.
//!
//! Upstream keeps the JSON-serializable pin (`{"version", "tools"[, "delegation_backend"]}` or
//! a legacy name list) on the session row so a resumed or fresh-per-turn agent sends the same
//! wire array. This store keeps the pin inline in the metadata column; an unparseable value or
//! a hash whose content-addressed row was swept reads as absent and is re-pinned.

use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use super::{connect, connect_existing, initialize_session_schema, prepare_profile_layout};

fn db(root: &Path) -> std::path::PathBuf {
    root.join("sessions.sqlite3")
}

/// The persisted pin value, or `None` when the row/column is missing or unusable.
pub fn stored_tool_pin(root: &Path, session_id: &str) -> Result<Option<Value>, AdapterError> {
    let path = db(root);
    if !path.is_file() {
        return Ok(None);
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    let has_column: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_metadata') \
         WHERE name = 'tool_names')",
        [],
        |row| row.get(0),
    )?;
    if !has_column {
        return Ok(None);
    }
    let raw: Option<Option<String>> = connection
        .query_row(
            "SELECT tool_names FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw.flatten().filter(|text| !text.trim().is_empty()) else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(|value| value.is_object() || value.is_array()))
}

/// Persist the session's `tools[]` pin, creating a bare metadata row when needed.
pub fn write_tool_pin(root: &Path, session_id: &str, pin: &Value) -> Result<(), AdapterError> {
    let (root, _) = prepare_profile_layout(root)?;
    let mut connection = connect(&db(&root))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    transaction.execute(
        "INSERT INTO session_metadata(session_id) VALUES (?1) ON CONFLICT(session_id) DO NOTHING",
        [session_id],
    )?;
    let payload = serde_json::to_string(pin)?;
    transaction.execute(
        "UPDATE session_metadata SET tool_names = ?2 WHERE session_id = ?1",
        params![session_id, payload],
    )?;
    transaction.commit()?;
    Ok(())
}
