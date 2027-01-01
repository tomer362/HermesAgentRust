//! Session mirroring helpers: locate a chat's active session and append a delivery-mirror
//! message to its transcript (upstream `gateway/mirror.py` persistence half).

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use rusqlite::params;
use serde_json::Value;

use crate::{AdapterError, connect, connect_existing, initialize_session_schema};

#[derive(Debug, Clone)]
struct Candidate {
    session_id: String,
    user_id: String,
    updated_at: f64,
}

fn choose_candidate(candidates: &[Candidate], user_id: Option<&str>) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let mut filtered: Vec<&Candidate> = candidates.iter().collect();
    if let Some(user_id) = user_id.map(str::trim).filter(|value| !value.is_empty()) {
        let exact: Vec<&Candidate> = filtered
            .iter()
            .copied()
            .filter(|candidate| candidate.user_id == user_id)
            .collect();
        if !exact.is_empty() {
            filtered = exact;
        } else if filtered.len() > 1 {
            return None;
        }
    } else if filtered.len() > 1 {
        let users: HashSet<&str> = filtered
            .iter()
            .map(|candidate| candidate.user_id.trim())
            .filter(|value| !value.is_empty())
            .collect();
        if users.len() > 1 {
            return None;
        }
    }
    filtered
        .into_iter()
        .max_by(|left, right| {
            left.updated_at
                .partial_cmp(&right.updated_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|candidate| candidate.session_id.clone())
}

fn origin_probes(chat_id: &str, thread_id: Option<&str>) -> Vec<String> {
    match thread_id {
        Some(thread_id) => vec![thread_id.to_owned()],
        None => vec!["1".to_owned(), String::new(), chat_id.to_owned()],
    }
}

/// Find the active session for a platform origin in `sessions.sqlite3`'s metadata table.
/// Mirrors upstream `mirror._find_session_id` probes: explicit thread, else General (`1`),
/// flat (`""`), then a thread keyed by its own id (`chat_id`).
pub fn find_origin_session(
    root: &Path,
    platform: &str,
    chat_id: &str,
    thread_id: Option<&str>,
    user_id: Option<&str>,
) -> Option<String> {
    let db_path = root.join("sessions.sqlite3");
    let metadata = fs::symlink_metadata(&db_path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let connection = connect_existing(&db_path).ok()?;
    let has_metadata: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if !has_metadata {
        return None;
    }
    let columns: HashSet<String> = connection
        .prepare("PRAGMA table_info(session_metadata)")
        .ok()?
        .query_map([], |row| row.get::<_, String>(1))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    for required in ["session_id", "source", "chat_id", "thread_id", "user_id"] {
        if !columns.contains(required) {
            return None;
        }
    }
    let has_activity = columns.contains("last_activity_at");
    let has_started = columns.contains("started_at");
    let activity = match (has_activity, has_started) {
        (true, true) => "COALESCE(last_activity_at, started_at, 0.0)",
        (true, false) => "COALESCE(last_activity_at, 0.0)",
        (false, true) => "COALESCE(started_at, 0.0)",
        (false, false) => "0.0",
    };
    for probe in origin_probes(chat_id, thread_id) {
        let sql = format!(
            "SELECT session_id, COALESCE(user_id, ''), {activity} FROM session_metadata \
             WHERE LOWER(COALESCE(source, '')) = LOWER(?1) \
               AND COALESCE(chat_id, '') = ?2 \
               AND COALESCE(thread_id, '') = ?3"
        );
        let Ok(mut statement) = connection.prepare(&sql) else {
            continue;
        };
        let rows = statement.query_map(params![platform, chat_id, probe], |row| {
            Ok(Candidate {
                session_id: row.get(0)?,
                user_id: row.get(1)?,
                updated_at: row.get(2)?,
            })
        });
        let Ok(rows) = rows else {
            continue;
        };
        let candidates: Vec<Candidate> = rows.filter_map(Result::ok).collect();
        if let Some(session_id) = choose_candidate(&candidates, user_id) {
            return Some(session_id);
        }
    }
    None
}

/// List `{"origin": {...}, "chat_type": ...}` rows for gateway sessions of `platform` from
/// `sessions.sqlite3` (upstream channel-directory state.db discovery). Tolerates older databases
/// missing routing columns; returns an empty list when the store/schema is unavailable.
pub fn list_gateway_session_origins(root: &Path, platform: &str) -> Vec<Value> {
    let db_path = root.join("sessions.sqlite3");
    let metadata = match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        _ => return Vec::new(),
    };
    let _ = metadata;
    let Ok(connection) = connect_existing(&db_path) else {
        return Vec::new();
    };
    let columns: HashSet<String> = match connection
        .prepare("PRAGMA table_info(session_metadata)")
        .ok()
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
        }) {
        Some(columns) => columns,
        None => return Vec::new(),
    };
    for required in ["session_id", "source", "chat_id"] {
        if !columns.contains(required) {
            return Vec::new();
        }
    }
    let column = |name: &str, fallback: &str| -> String {
        if columns.contains(name) {
            format!("COALESCE({name}, '')")
        } else {
            fallback.to_owned()
        }
    };
    let sql = format!(
        "SELECT {chat_id}, {thread_id}, {user_id}, {chat_type} FROM session_metadata \
         WHERE LOWER(COALESCE(source, '')) = LOWER(?1) ORDER BY session_id ASC",
        chat_id = column("chat_id", "''"),
        thread_id = column("thread_id", "''"),
        user_id = column("user_id", "''"),
        chat_type = column("chat_type", "'dm'"),
    );
    let Ok(mut statement) = connection.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([platform], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut origins = Vec::new();
    for (chat_id, thread_id, user_id, chat_type) in rows.filter_map(Result::ok) {
        if chat_id.trim().is_empty() {
            continue;
        }
        let mut origin = serde_json::Map::new();
        origin.insert(
            "platform".to_owned(),
            Value::String(platform.to_ascii_lowercase()),
        );
        origin.insert("chat_id".to_owned(), Value::String(chat_id));
        if !thread_id.trim().is_empty() {
            origin.insert("thread_id".to_owned(), Value::String(thread_id));
        }
        if !user_id.trim().is_empty() {
            origin.insert("user_name".to_owned(), Value::String(user_id));
        }
        origins.push(serde_json::json!({
            "origin": Value::Object(origin),
            "chat_type": if chat_type.trim().is_empty() { "dm".to_owned() } else { chat_type },
        }));
    }
    origins
}

fn load_gateway_routes(root: &Path) -> Vec<Value> {
    let path = root.join("sessions").join("gateway_routes.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(Value::Object(entries)) =
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    else {
        return Vec::new();
    };
    entries.into_values().collect()
}

fn load_sessions_index(root: &Path) -> Vec<Value> {
    let path = root.join("sessions").join("sessions.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(Value::Object(entries)) =
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|(key, _)| !key.starts_with('_'))
        .map(|(_, value)| value)
        .collect()
}

fn entry_origin(entry: &Value) -> (String, String, String, String) {
    let origin = entry.get("origin").filter(|value| value.is_object());
    let field = |name: &str| -> String {
        origin
            .and_then(|object| object.get(name))
            .or_else(|| entry.get(name))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    (
        field("platform").to_ascii_lowercase(),
        field("chat_id"),
        field("thread_id"),
        field("user_id"),
    )
}

fn find_in_entries(
    entries: &[Value],
    platform: &str,
    chat_id: &str,
    thread_id: Option<&str>,
    user_id: Option<&str>,
) -> Option<String> {
    let platform_lower = platform.to_ascii_lowercase();
    for probe in origin_probes(chat_id, thread_id) {
        let mut candidates = Vec::new();
        for entry in entries {
            let (entry_platform, entry_chat, entry_thread, entry_user) = entry_origin(entry);
            if entry_platform != platform_lower || entry_chat != chat_id || entry_thread != probe {
                continue;
            }
            let Some(session_id) = entry.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            if session_id.is_empty() {
                continue;
            }
            let updated = entry
                .get("updated_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // Reuse the shared chooser via a synthetic numeric rank is unnecessary; sort keys
            // lexicographically after selection below.
            candidates.push((session_id.to_owned(), entry_user, updated));
        }
        if candidates.is_empty() {
            continue;
        }
        let mut filtered: Vec<(String, String, String)> = candidates;
        if let Some(user_id) = user_id.map(str::trim).filter(|value| !value.is_empty()) {
            let exact: Vec<_> = filtered
                .iter()
                .filter(|(_, entry_user, _)| entry_user == user_id)
                .cloned()
                .collect();
            if !exact.is_empty() {
                filtered = exact;
            } else if filtered.len() > 1 {
                continue;
            }
        } else if filtered.len() > 1 {
            let users: HashSet<&str> = filtered
                .iter()
                .map(|(_, entry_user, _)| entry_user.trim())
                .filter(|value| !value.is_empty())
                .collect();
            if users.len() > 1 {
                continue;
            }
        }
        filtered.sort_by(|left, right| left.2.cmp(&right.2));
        if let Some((session_id, _, _)) = filtered.pop() {
            return Some(session_id);
        }
    }
    None
}

/// Session-id lookup across SQLite metadata and the legacy JSON indexes (`gateway_routes.json`
/// and upstream's `sessions.json`), returning the active session for the origin when unambiguous.
pub fn find_session_for_origin(
    root: &Path,
    platform: &str,
    chat_id: &str,
    thread_id: Option<&str>,
    user_id: Option<&str>,
) -> Option<String> {
    if let Some(session_id) = find_origin_session(root, platform, chat_id, thread_id, user_id) {
        return Some(session_id);
    }
    if let Some(session_id) = find_in_entries(
        &load_gateway_routes(root),
        platform,
        chat_id,
        thread_id,
        user_id,
    ) {
        return Some(session_id);
    }
    find_in_entries(
        &load_sessions_index(root),
        platform,
        chat_id,
        thread_id,
        user_id,
    )
}

/// Append one delivery-mirror message (`role` user/assistant) to an existing session transcript.
/// The mirrored text is stored as a regular user/assistant payload so follow-up turns see it;
/// callers pass `role = "user"` for text that is not the target session's agent speaking.
pub fn append_mirror_message(
    root: &Path,
    session_id: &str,
    role: &str,
    content: &str,
) -> Result<(), AdapterError> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "session id is empty").into());
    }
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(io::ErrorKind::NotFound, "session store not found").into());
        }
        Err(error) => return Err(error.into()),
    }
    let mut connection = connect(&db_path)?;
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1) \
         OR EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        [session_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(io::Error::new(io::ErrorKind::NotFound, "session was not found").into());
    }
    let role = match role.trim() {
        "assistant" => "assistant",
        _ => "user",
    };
    let payload = serde_json::json!({"role": role, "content": content}).to_string();
    transaction.execute(
        "INSERT INTO messages(session_id, payload) VALUES (?1, ?2)",
        params![session_id, payload],
    )?;
    crate::bump_session_counters(&transaction, session_id, 1, 0)?;
    transaction.commit()?;
    Ok(())
}

/// Read back the stored payload rows for one session (used by mirror tests and callers that
/// need a session's transcript without opening a leasing `SqliteSession`).
pub fn session_mirror_messages(root: &Path, session_id: &str) -> Vec<Value> {
    let db_path = root.join("sessions.sqlite3");
    let Ok(connection) = connect_existing(&db_path) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare(
        "SELECT payload FROM messages WHERE session_id = ?1 AND (active IS NULL OR active != 0) \
         ORDER BY sequence ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = statement.query_map([session_id], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok)
        .filter_map(|payload| serde_json::from_str(&payload).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_resources::{
        GatewaySessionIdentity, NewSession, create_session_api, record_gateway_session_identity,
    };

    #[test]
    fn finds_metadata_origin_and_appends_user_mirror() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        create_session_api(
            root,
            NewSession {
                id: Some("dm-work".into()),
                source: "telegram".into(),
                ..NewSession::default()
            },
        )
        .unwrap();
        record_gateway_session_identity(
            root,
            "dm-work",
            &GatewaySessionIdentity {
                session_key: "agent:work:telegram:dm:5135545282".into(),
                platform: "telegram".into(),
                chat_id: "5135545282".into(),
                chat_type: "dm".into(),
                thread_id: None,
                user_id: Some("5135545282".into()),
                profile: Some("work".into()),
            },
        )
        .unwrap();
        assert_eq!(
            find_session_for_origin(root, "telegram", "5135545282", None, None).as_deref(),
            Some("dm-work")
        );
        append_mirror_message(root, "dm-work", "user", "hello").unwrap();
        let rows = session_mirror_messages(root, "dm-work");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(rows[0]["content"], "hello");
    }

    #[test]
    fn falls_back_to_legacy_sessions_index_and_rejects_ambiguous_users() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::write(
            root.join("sessions/gateway_routes.json"),
            serde_json::json!({
                "agent:main:telegram:dm:42": {
                    "session_id": "s-old",
                    "platform": "telegram",
                    "chat_id": "42",
                    "thread_id": null,
                    "user_id": "42",
                    "updated_at": "2026-01-01T00:00:00Z"
                },
                "agent:main:telegram:dm:42:b": {
                    "session_id": "s-new",
                    "platform": "telegram",
                    "chat_id": "42",
                    "thread_id": null,
                    "user_id": "42",
                    "updated_at": "2026-01-02T00:00:00Z"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            find_session_for_origin(root, "telegram", "42", None, Some("42")).as_deref(),
            Some("s-new")
        );
        // An unmatched explicit user is ambiguous when several candidates share the chat.
        assert!(find_session_for_origin(root, "telegram", "42", None, Some("other")).is_none());

        fs::write(
            root.join("sessions/sessions.json"),
            serde_json::json!({
                "_README": {"note": "metadata"},
                "a": {"session_id": "s-1", "origin": {"platform": "slack", "chat_id": "C1"}, "user_id": "U1", "updated_at": "t1"},
                "b": {"session_id": "s-2", "origin": {"platform": "slack", "chat_id": "C1"}, "user_id": "U2", "updated_at": "t2"}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            find_session_for_origin(root, "slack", "C1", None, None),
            None
        );
        assert_eq!(
            find_session_for_origin(root, "slack", "C1", None, Some("U1")).as_deref(),
            Some("s-1")
        );
    }
}
