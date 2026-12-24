//! Tapback-style message reactions stored per durable session row.
//!
//! Port of the persistence contract used by `tools/react_to_message_tool.py` and
//! `gateway/session_reactions.py`: one reaction per `(session_id, row_id, author)`; setting the
//! same emoji again (or `None`/empty) retracts it; a different emoji replaces it. Reactions live
//! in the profile's `sessions.sqlite3` beside the transcript rows they annotate.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

fn db_path(root: &Path) -> std::path::PathBuf {
    root.join("sessions.sqlite3")
}

fn open_existing(root: &Path) -> Result<Option<Connection>, String> {
    let path = db_path(root);
    if !path.is_file() {
        return Ok(None);
    }
    Connection::open(&path)
        .map(Some)
        .map_err(|error| format!("open session store: {error}"))
}

fn has_active_column(connection: &Connection) -> bool {
    connection
        .prepare("SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'active')")
        .ok()
        .and_then(|mut statement| statement.query_row([], |row| row.get::<_, bool>(0)).ok())
        .unwrap_or(false)
}

fn ensure_reactions_table(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS message_reactions (
                session_id TEXT NOT NULL,
                row_id INTEGER NOT NULL,
                author TEXT NOT NULL,
                emoji TEXT NOT NULL,
                at REAL NOT NULL,
                seen INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (session_id, row_id, author)
            );",
        )
        .map_err(|error| format!("prepare message reactions: {error}"))
}

/// One stored reaction on a transcript row.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredReaction {
    pub emoji: String,
    pub author: String,
    pub at: f64,
    pub seen: bool,
}

fn payload_text_content(payload: &Value) -> String {
    match payload.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn row_role_and_text(
    connection: &Connection,
    session_id: &str,
    row_id: i64,
) -> Result<Option<(String, String)>, String> {
    let active = if has_active_column(connection) {
        " AND (active IS NULL OR active != 0)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT payload FROM messages WHERE session_id = ?1 AND sequence = ?2{active} LIMIT 1"
    );
    let payload: Option<String> = connection
        .query_row(&sql, params![session_id, row_id], |row| row.get(0))
        .optional()
        .map_err(|error| format!("read message row: {error}"))?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&payload) else {
        return Ok(None);
    };
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(Some((role, payload_text_content(&value))))
}

fn read_reactions(
    connection: &Connection,
    session_id: &str,
    row_id: i64,
) -> Result<Vec<StoredReaction>, String> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='message_reactions')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("inspect message reactions: {error}"))?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare(
            "SELECT emoji, author, at, seen FROM message_reactions \
             WHERE session_id = ?1 AND row_id = ?2 ORDER BY at ASC, author ASC",
        )
        .map_err(|error| format!("read message reactions: {error}"))?;
    let rows = statement
        .query_map(params![session_id, row_id], |row| {
            Ok(StoredReaction {
                emoji: row.get(0)?,
                author: row.get(1)?,
                at: row.get(2)?,
                seen: row.get::<_, i64>(3)? != 0,
            })
        })
        .map_err(|error| format!("read message reactions: {error}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read message reactions: {error}"))
}

/// The id (`sequence`) of the newest active row of `role`, `offset` text rows back.
pub fn latest_row_id(
    root: &Path,
    session_id: &str,
    role: &str,
    offset: usize,
) -> Result<Option<i64>, String> {
    if !matches!(role, "user" | "assistant") {
        return Ok(None);
    }
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    let active = if has_active_column(&connection) {
        " AND (active IS NULL OR active != 0)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT sequence, payload FROM messages WHERE session_id = ?1{active} ORDER BY sequence DESC"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| format!("read transcript rows: {error}"))?;
    let rows = statement
        .query_map([session_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| format!("read transcript rows: {error}"))?;
    let mut seen = 0usize;
    for row in rows {
        let (row_id, payload) = row.map_err(|error| format!("read transcript rows: {error}"))?;
        let Ok(value) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if value.get("role").and_then(Value::as_str) != Some(role) {
            continue;
        }
        if payload_text_content(&value).trim().is_empty() {
            continue;
        }
        if seen == offset {
            return Ok(Some(row_id));
        }
        seen += 1;
    }
    Ok(None)
}

/// The role of an active row belonging to `session_id`, or `None` when absent.
pub fn message_role(root: &Path, session_id: &str, row_id: i64) -> Result<Option<String>, String> {
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    Ok(row_role_and_text(&connection, session_id, row_id)?
        .map(|(role, _)| role)
        .filter(|role| !role.is_empty()))
}

/// Set, replace or clear (`None`/same emoji) one author's reaction on a row of the session.
/// Returns the row's reactions after the write, or `None` when the row is not part of the session.
pub fn set_reaction(
    root: &Path,
    session_id: &str,
    row_id: i64,
    emoji: Option<&str>,
    author: &str,
    now: f64,
) -> Result<Option<Vec<StoredReaction>>, String> {
    if !matches!(author, "user" | "agent") {
        return Err(format!("invalid reaction author: {author:?}"));
    }
    let Some(connection) = open_existing(root)? else {
        return Ok(None);
    };
    ensure_reactions_table(&connection)?;
    let Some((_role, _text)) = row_role_and_text(&connection, session_id, row_id)? else {
        return Ok(None);
    };
    let emoji = emoji.map(str::trim).filter(|value| !value.is_empty());
    let existing: Option<String> = connection
        .query_row(
            "SELECT emoji FROM message_reactions WHERE session_id = ?1 AND row_id = ?2 AND author = ?3",
            params![session_id, row_id, author],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("read message reaction: {error}"))?;
    match emoji {
        None => {
            connection
                .execute(
                    "DELETE FROM message_reactions WHERE session_id = ?1 AND row_id = ?2 AND author = ?3",
                    params![session_id, row_id, author],
                )
                .map_err(|error| format!("clear message reaction: {error}"))?;
        }
        Some(emoji) if existing.as_deref() == Some(emoji) => {
            connection
                .execute(
                    "DELETE FROM message_reactions WHERE session_id = ?1 AND row_id = ?2 AND author = ?3",
                    params![session_id, row_id, author],
                )
                .map_err(|error| format!("clear message reaction: {error}"))?;
        }
        Some(emoji) if existing.is_some() => {
            connection
                .execute(
                    "UPDATE message_reactions SET emoji = ?4, at = ?5, seen = 0 \
                     WHERE session_id = ?1 AND row_id = ?2 AND author = ?3",
                    params![session_id, row_id, author, emoji, now],
                )
                .map_err(|error| format!("replace message reaction: {error}"))?;
        }
        Some(emoji) => {
            connection
                .execute(
                    "INSERT INTO message_reactions(session_id, row_id, author, emoji, at, seen) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                    params![session_id, row_id, author, emoji, now],
                )
                .map_err(|error| format!("write message reaction: {error}"))?;
        }
    }
    read_reactions(&connection, session_id, row_id).map(Some)
}

/// Whether any store database exists for the profile.
pub fn store_exists(root: &Path) -> bool {
    let Ok(metadata) = fs::metadata(db_path(root)) else {
        return false;
    };
    metadata.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewSession;

    fn seed_session(root: &Path) -> String {
        let session = crate::create_session_api(
            root,
            NewSession {
                id: None,
                source: "dashboard".to_owned(),
                title: Some("Reaction test".to_owned()),
                system_prompt: None,
                model: None,
                model_config: None,
                hidden: false,
                parent_session_id: None,
            },
        )
        .unwrap();
        let connection = open_existing(root).unwrap().unwrap();
        for (sequence, payload) in [
            (1, serde_json::json!({"role":"user","content":"hello"})),
            (2, serde_json::json!({"role":"assistant","content":"hi"})),
            (3, serde_json::json!({"role":"user","content":"second"})),
        ] {
            connection
                .execute(
                    "INSERT INTO messages(sequence, session_id, payload) VALUES (?1, ?2, ?3)",
                    params![sequence, session.id, payload.to_string()],
                )
                .unwrap();
        }
        session.id
    }

    #[test]
    fn latest_row_skips_empty_and_offset_steps_back() {
        let tmp = tempfile::tempdir().unwrap();
        let id = seed_session(tmp.path());
        assert_eq!(latest_row_id(tmp.path(), &id, "user", 0).unwrap(), Some(3));
        assert_eq!(latest_row_id(tmp.path(), &id, "user", 1).unwrap(), Some(1));
        assert_eq!(latest_row_id(tmp.path(), &id, "user", 2).unwrap(), None);
        assert_eq!(
            latest_row_id(tmp.path(), &id, "assistant", 0).unwrap(),
            Some(2)
        );
        assert_eq!(
            message_role(tmp.path(), &id, 2).unwrap().as_deref(),
            Some("assistant")
        );
        assert_eq!(message_role(tmp.path(), &id, 99).unwrap(), None);
    }

    #[test]
    fn set_replaces_retracts_and_enforces_session_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let id = seed_session(tmp.path());
        let reactions = set_reaction(tmp.path(), &id, 1, Some("🔥"), "agent", 10.0)
            .unwrap()
            .unwrap();
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0].emoji, "🔥");
        assert_eq!(reactions[0].author, "agent");
        let replaced = set_reaction(tmp.path(), &id, 1, Some("👍"), "agent", 11.0)
            .unwrap()
            .unwrap();
        assert_eq!(replaced[0].emoji, "👍");
        let user = set_reaction(tmp.path(), &id, 1, Some("❤️"), "user", 12.0)
            .unwrap()
            .unwrap();
        assert_eq!(user.len(), 2);
        let cleared = set_reaction(tmp.path(), &id, 1, Some("👍"), "agent", 13.0)
            .unwrap()
            .unwrap();
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].author, "user");
        assert!(
            set_reaction(tmp.path(), "other-session", 1, Some("🔥"), "agent", 14.0)
                .unwrap()
                .is_none()
        );
    }
}
