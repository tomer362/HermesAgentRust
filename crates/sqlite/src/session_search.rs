//! Read-only conversation recall over the profile session database.
//!
//! Ports the discovery and browse shapes of the pinned `tools/session_search_tool.py` over the
//! Rust schema: a case-insensitive scan of stored message payloads, hidden-source exclusion,
//! cron demotion, role filtering and newest/oldest/relevance ordering. The scroll, read and
//! search-in-session shapes, FTS5 ranking, lineage projection and bookends remain gaps.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

use crate::{check_local_file, sqlite_sidecar};

/// Hidden from browsing/searching: integration and worker sessions are not the user's history.
const HIDDEN_SOURCES: [&str; 3] = ["kanban", "subagent", "tool"];
/// Automation source kept searchable but demoted below interactive sessions.
const DEMOTED_SOURCES: [&str; 1] = ["cron"];
const DISCOVER_SCAN_LIMIT: usize = 300;
const SNIPPET_BEFORE: usize = 100;
const SNIPPET_AFTER: usize = 200;

/// One ranked discovery hit.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub title: Option<String>,
    pub source: Option<String>,
    pub last_active: f64,
    pub message_id: i64,
    pub role: String,
    pub snippet: String,
    /// How many stored messages in this session matched.
    pub matches: u64,
}

fn open_read_only(root: &Path) -> Result<Option<Connection>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !root.is_dir() {
        return Err(std::io::Error::other("profile path must be a directory").into());
    }
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(
                std::io::Error::other("profile session database must be a regular file").into(),
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    check_local_file(&db_path)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        match fs::symlink_metadata(sqlite_sidecar(&db_path, suffix)) {
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "session database has an active SQLite {suffix} sidecar; search requires a clean snapshot"
                ))
                .into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?))
}

fn table_columns(connection: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect()
}

fn escape_like(query: &str) -> String {
    query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The message content text searched for one payload; tool calls are not searched yet.
fn message_text(payload: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let role = value.get("role")?.as_str()?.to_owned();
    let content = value.get("content")?.as_str()?.to_owned();
    Some((role, content))
}

fn snippet(content: &str, query: &str) -> Option<String> {
    // Lowercasing can change a character's length (`İ` -> `i̇`), so match in the folded text
    // and map the hit back to the source characters instead of reusing folded offsets.
    let chars: Vec<char> = content.chars().collect();
    let mut lowered = String::with_capacity(content.len());
    let mut origin = Vec::with_capacity(chars.len());
    for (index, character) in chars.iter().enumerate() {
        for folded in character.to_lowercase() {
            lowered.push(folded);
            origin.push(index);
        }
    }
    let needle: String = query.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() {
        return None;
    }
    let byte = lowered.find(&needle)?;
    let folded_start = lowered[..byte].chars().count();
    let folded_end = folded_start + needle.chars().count();
    let position = origin[folded_start];
    let match_end = origin[folded_end - 1] + 1;
    let start = position.saturating_sub(SNIPPET_BEFORE);
    let end = (match_end + SNIPPET_AFTER).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.extend(chars[start..position].iter());
    out.push_str(">>>");
    out.extend(chars[position..match_end].iter());
    out.push_str("<<<");
    out.extend(chars[match_end..end].iter());
    if end < chars.len() {
        out.push_str("...");
    }
    Some(out)
}

/// Search stored messages for `query`, one ranked hit per session.
///
/// `roles` defaults to user and assistant. `newest` selects newest/oldest ordering; otherwise
/// interactive sessions rank before demoted cron sessions, then by match count and activity.
pub fn search_sessions(
    root: &Path,
    query: &str,
    limit: u32,
    roles: Option<&[&str]>,
    newest: Option<bool>,
) -> Result<Vec<SessionSearchHit>, AdapterError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(std::io::Error::other("session search query must be non-empty").into());
    }
    let limit = limit.clamp(1, 10);
    let Some(connection) = open_read_only(root)? else {
        return Ok(Vec::new());
    };
    let message_columns = table_columns(&connection, "messages")?;
    let metadata_columns = table_columns(&connection, "session_metadata").unwrap_or_default();
    if !message_columns.iter().any(|column| column == "payload")
        || !message_columns.iter().any(|column| column == "session_id")
    {
        return Err(std::io::Error::other(
            "unsupported session database: messages.payload or messages.session_id is missing",
        )
        .into());
    }
    let title = if metadata_columns.iter().any(|column| column == "title") {
        "sm.title"
    } else {
        "NULL"
    };
    let source = if metadata_columns.iter().any(|column| column == "source") {
        "sm.source"
    } else {
        "NULL"
    };
    let last_active = if metadata_columns.iter().any(|column| column == "ended_at")
        && metadata_columns.iter().any(|column| column == "started_at")
    {
        "COALESCE(sm.ended_at, sm.started_at, 0)"
    } else {
        "0"
    };
    let active_filter = if message_columns.iter().any(|column| column == "active") {
        " AND m.active = 1"
    } else {
        ""
    };
    let pattern = format!("%{}%", escape_like(query));
    let mut statement = connection.prepare(&format!(
        "SELECT m.rowid, m.session_id, m.payload, {title}, {source}, {last_active} AS last_active \
         FROM messages m LEFT JOIN session_metadata sm ON sm.session_id = m.session_id \
         WHERE m.payload LIKE ?1 ESCAPE '\\'{active_filter} ORDER BY m.rowid DESC LIMIT ?2"
    ))?;
    let rows = statement.query_map(params![pattern, DISCOVER_SCAN_LIMIT as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, f64>(5)?,
        ))
    })?;

    let mut hits: HashMap<String, SessionSearchHit> = HashMap::new();
    for row in rows {
        let (message_id, session_id, payload, title, source, last_active) = row?;
        if source
            .as_deref()
            .is_some_and(|source| HIDDEN_SOURCES.contains(&source))
        {
            continue;
        }
        let Some((role, content)) = message_text(&payload) else {
            continue;
        };
        if let Some(roles) = roles
            && !roles.contains(&role.as_str())
        {
            continue;
        }
        let Some(snippet) = snippet(&content, query) else {
            continue;
        };
        match hits.get_mut(&session_id) {
            Some(hit) => hit.matches += 1,
            None => {
                hits.insert(
                    session_id.clone(),
                    SessionSearchHit {
                        session_id,
                        title,
                        source,
                        last_active,
                        message_id,
                        role,
                        snippet,
                        matches: 1,
                    },
                );
            }
        }
    }
    let mut hits: Vec<SessionSearchHit> = hits.into_values().collect();
    hits.sort_by(|left, right| {
        if let Some(newest) = newest {
            return if newest {
                right.last_active.total_cmp(&left.last_active)
            } else {
                left.last_active.total_cmp(&right.last_active)
            };
        }
        let left_demoted = left
            .source
            .as_deref()
            .is_some_and(|source| DEMOTED_SOURCES.contains(&source));
        let right_demoted = right
            .source
            .as_deref()
            .is_some_and(|source| DEMOTED_SOURCES.contains(&source));
        left_demoted
            .cmp(&right_demoted)
            .then_with(|| right.matches.cmp(&left.matches))
            .then_with(|| right.last_active.total_cmp(&left.last_active))
    });
    hits.truncate(limit as usize);
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn database(root: &Path, rows: &[(&str, &str, &str, f64)]) {
        let path = root.join("sessions.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL,
                    active INTEGER NOT NULL DEFAULT 1
                 );
                 CREATE TABLE session_metadata (
                    session_id TEXT PRIMARY KEY, title TEXT, source TEXT,
                    started_at REAL, ended_at REAL
                 );",
            )
            .unwrap();
        for (id, session_id, source, last_active) in rows {
            connection
                .execute(
                    "INSERT INTO session_metadata(session_id, title, source, started_at, ended_at)
                     VALUES(?1, ?2, ?3, ?4, ?4)",
                    params![
                        session_id,
                        format!("title {session_id}"),
                        source,
                        last_active
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                    params![
                        session_id,
                        serde_json::json!({"role": "user", "content": format!("note {id} about rust")}).to_string()
                    ],
                )
                .unwrap();
        }
    }

    fn search(root: &Path, query: &str, limit: u32, newest: Option<bool>) -> Vec<SessionSearchHit> {
        search_sessions(root, query, limit, None, newest).unwrap()
    }

    #[test]
    fn finds_sessions_and_marks_the_snippet() {
        let temporary = TempDir::new().unwrap();
        database(
            temporary.path(),
            &[
                ("one", "s1", "cli", 300.0),
                ("two", "s2", "telegram", 200.0),
                ("three", "s3", "cli", 100.0),
            ],
        );
        let hits = search(temporary.path(), "rust", 10, None);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].session_id, "s1");
        assert_eq!(hits[0].title.as_deref(), Some("title s1"));
        assert!(
            hits[0].snippet.contains(">>>rust<<<"),
            "{}",
            hits[0].snippet
        );
        assert_eq!(hits[0].matches, 1);
    }

    #[test]
    fn newest_and_oldest_override_relevance() {
        let temporary = TempDir::new().unwrap();
        database(
            temporary.path(),
            &[("one", "s1", "cli", 300.0), ("two", "s2", "cli", 100.0)],
        );
        let newest = search(temporary.path(), "rust", 10, Some(true));
        assert_eq!(newest[0].session_id, "s1");
        let oldest = search(temporary.path(), "rust", 10, Some(false));
        assert_eq!(oldest[0].session_id, "s2");
    }

    #[test]
    fn hidden_sources_are_excluded_and_cron_is_demoted() {
        let temporary = TempDir::new().unwrap();
        database(
            temporary.path(),
            &[
                ("cron", "cron", "cron", 900.0),
                ("interactive", "cli", "cli", 100.0),
                ("worker", "worker", "subagent", 800.0),
            ],
        );
        let hits = search(temporary.path(), "rust", 10, None);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].session_id, "cli");
        assert_eq!(hits[1].session_id, "cron");
        assert!(!hits.iter().any(|hit| hit.session_id == "worker"));
    }

    #[test]
    fn a_missing_database_is_empty_and_a_missing_query_is_rejected() {
        let temporary = TempDir::new().unwrap();
        assert!(search(temporary.path(), "rust", 10, None).is_empty());
        let error = search_sessions(temporary.path(), "", 10, None, None).unwrap_err();
        assert!(error.to_string().contains("non-empty"));
    }

    #[test]
    fn searches_the_real_session_schema() {
        // The store's own schema keys messages by `sequence`, not `id`.
        let temporary = TempDir::new().unwrap();
        let mut connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        let transaction = connection.transaction().unwrap();
        crate::initialize_session_schema(&transaction).unwrap();
        transaction.commit().unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata(session_id, source, started_at) VALUES('s1', 'cli', 5)",
                [],
            )
            .unwrap();
        for (content, active) in [("an older rust note", 1), ("rewound rust reply", 0)] {
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload, active) VALUES('s1', ?1, ?2)",
                    params![
                        serde_json::json!({"role": "user", "content": content}).to_string(),
                        active
                    ],
                )
                .unwrap();
        }
        drop(connection);
        let hits = search(temporary.path(), "rust", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "s1");
        assert_eq!(hits[0].matches, 1, "rewound rows are not searched");
        assert!(
            hits[0].snippet.contains(">>>rust<<<"),
            "{}",
            hits[0].snippet
        );
        assert_eq!(hits[0].message_id, 1);
    }

    #[test]
    fn snippets_survive_case_folding_that_changes_length() {
        let content = format!("{}needle and more", "İ".repeat(150));
        let marked = snippet(&content, "NEEDLE").unwrap();
        assert!(marked.contains(">>>needle<<<"), "{marked}");
        let marked = snippet("İİ RUST notes", "rust").unwrap();
        assert_eq!(marked, "İİ >>>RUST<<< notes");
    }

    #[test]
    fn a_sidecar_is_refused() {
        let temporary = TempDir::new().unwrap();
        let _path: PathBuf = temporary.path().join("sessions.sqlite3");
        database(temporary.path(), &[("one", "s1", "cli", 100.0)]);
        fs::write(temporary.path().join("sessions.sqlite3-wal"), b"marker").unwrap();
        let error = search_sessions(temporary.path(), "rust", 10, None, None).unwrap_err();
        assert!(error.to_string().contains("sidecar"));
    }
}
