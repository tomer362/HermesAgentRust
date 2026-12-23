//! Filing a completed cron run's session into the profile Inbox (`cron/inbox.py:file_run`).
//!
//! The run session is already the Inbox item: filing merges a `cron_inbox` marker into its
//! `model_config` JSON (job id/name, delivery time, bounded response preview) and clears the
//! session's `last_read_at` watermark so every client lists it as unread.

use std::path::{Path, PathBuf};

use hermes_runtime::AdapterError;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::connect;

pub const INBOX_MARKER: &str = "cron_inbox";
pub const PREVIEW_CHARS: usize = 280;

fn db_path(root: &Path) -> PathBuf {
    root.join("sessions.sqlite3")
}

fn preview(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(PREVIEW_CHARS)
        .collect()
}

/// Merge the `cron_inbox` marker into the session's `model_config` and mark it unread. Returns
/// `Ok(false)` when the session row does not exist (a no_agent or pre-session fire has nothing
/// to file).
pub fn file_cron_inbox(
    root: &Path,
    session_id: &str,
    job_id: &str,
    job_name: &str,
    content: &str,
    delivered_at: f64,
) -> Result<bool, AdapterError> {
    let path = db_path(root);
    if !path.is_file() {
        return Ok(false);
    }
    let connection: Connection = connect(&path)?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id=?1)",
        [session_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    let stored: Option<String> = connection.query_row(
        "SELECT model_config FROM session_metadata WHERE session_id=?1",
        [session_id],
        |row| row.get(0),
    )?;
    let mut object = match stored
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    object.insert(
        INBOX_MARKER.to_owned(),
        serde_json::json!({
            "job_id": job_id,
            "job_name": job_name,
            "delivered_at": delivered_at,
            "preview": preview(content),
        }),
    );
    connection.execute(
        "UPDATE session_metadata SET model_config=?2, last_read_at=NULL WHERE session_id=?1",
        params![session_id, Value::Object(object).to_string()],
    )?;
    Ok(true)
}
