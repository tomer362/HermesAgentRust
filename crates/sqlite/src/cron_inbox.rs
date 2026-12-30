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

/// One filed cron run as the canonical Inbox lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct CronInboxItem {
    pub session_id: String,
    pub job_id: String,
    pub job_name: String,
    pub delivered_at: f64,
    pub preview: String,
    pub unread: bool,
    pub running: bool,
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Newest live Inbox items (`cron_inbox` marker rows), bounded to the newest 200 as upstream
/// `LIST_MAX`, sorted by delivery time. Never creates a missing store.
pub fn list_cron_inbox(
    root: &Path,
    limit: usize,
) -> Result<(Vec<CronInboxItem>, usize), AdapterError> {
    const LIST_MAX: usize = 200;
    let path = db_path(root);
    if !path.is_file() {
        return Ok((Vec::new(), 0));
    }
    let connection: Connection = connect(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok((Vec::new(), 0));
    }
    let mut statement = connection.prepare(
        "SELECT session_id, model_config, last_read_at, ended_at, last_activity_at, started_at \
         FROM session_metadata \
         WHERE json_extract(model_config, '$.cron_inbox') IS NOT NULL \
         AND COALESCE(end_reason, '') != 'compression' \
         ORDER BY started_at DESC LIMIT ?1",
    )?;
    let rows = statement.query_map([LIST_MAX as i64], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<f64>>(2)?,
            row.get::<_, Option<f64>>(3)?,
            row.get::<_, Option<f64>>(4)?,
            row.get::<_, Option<f64>>(5)?,
        ))
    })?;
    let mut items: Vec<CronInboxItem> = Vec::new();
    for row in rows {
        let (session_id, model_config, last_read_at, ended_at, last_activity_at, started_at) = row?;
        let Some(config) = model_config
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_object().cloned())
        else {
            continue;
        };
        let Some(marker) = config.get(INBOX_MARKER).and_then(Value::as_object).cloned() else {
            continue;
        };
        let continued = truthy(config.get(CONTINUED_MARKER));
        let last_active = last_activity_at.or(ended_at).or(started_at).unwrap_or(0.0);
        let unread = if continued {
            last_read_at == Some(0.0)
        } else {
            match last_read_at {
                None => true,
                Some(read) => read == 0.0 || last_active > read,
            }
        };
        let job_id = marker
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let job_name = marker
            .get("job_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| job_id.clone());
        items.push(CronInboxItem {
            session_id,
            job_id,
            job_name,
            delivered_at: marker
                .get("delivered_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            preview: marker
                .get("preview")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            unread,
            running: ended_at.is_none() && !continued,
        });
    }
    items.sort_by(|left, right| right.delivered_at.total_cmp(&left.delivered_at));
    let unread_count = items.iter().filter(|item| item.unread).count();
    items.truncate(limit.min(LIST_MAX));
    Ok((items, unread_count))
}

/// Mark one Inbox item read/unread across its compression lineage (`last_read_at` watermark).
/// Returns `Ok(false)` when `session_id` is not a filed Inbox item.
pub fn mark_cron_inbox_read(
    root: &Path,
    session_id: &str,
    read: bool,
    now: f64,
) -> Result<bool, AdapterError> {
    let path = db_path(root);
    if !path.is_file() {
        return Ok(false);
    }
    let connection: Connection = connect(&path)?;
    let marker: Option<Option<String>> = connection
        .query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .ok();
    let Some(Some(raw)) = marker else {
        return Ok(false);
    };
    let is_item = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .is_some_and(|object| object.get(INBOX_MARKER).is_some_and(Value::is_object));
    if !is_item {
        return Ok(false);
    }
    let watermark = if read { now } else { 0.0 };
    connection.execute(
        "WITH RECURSIVE chain(id) AS (\
             SELECT session_id FROM session_metadata WHERE session_id = ?1 \
             UNION ALL \
             SELECT child.session_id FROM session_metadata child \
             JOIN chain ON child.parent_session_id = chain.id \
             WHERE child.end_reason = 'compression'\
         ) \
         UPDATE session_metadata SET last_read_at = ?2 \
         WHERE session_id IN (SELECT id FROM chain)",
        params![session_id, watermark],
    )?;
    Ok(true)
}

pub const CONTINUED_MARKER: &str = "cron_inbox_continued";
