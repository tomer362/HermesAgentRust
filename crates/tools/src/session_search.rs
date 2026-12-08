//! The model-facing `session_search` tool: conversation recall over the profile store.
//!
//! Ports the discovery and browse shapes of upstream `tools/session_search_tool.py`; the
//! scroll, read and search-in-session shapes, FTS5 ranking, lineage projection and hydration
//! bookends remain recorded gaps.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const TOOL: &str = "session_search";

/// Upstream `SESSION_SEARCH_SCHEMA`, trimmed to the shapes this port implements.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Search past Hermes conversations in the selected profile: discovery (a `query` returns top matching sessions with a snippet) and browse (no args lists recent sessions). Results are actual stored messages, no LLM. Searches conversation history ONLY — when the user gave a direct source (URL, file, contact, live system), inspect that first; never conclude 'not found' from history alone. Scroll, read and search-in-session shapes are not ported yet.",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords or phrases to find in past sessions. Omit to browse recent sessions."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max sessions to return. Discovery defaults to 3; browse defaults to 10.",
                    "maximum": 10
                },
                "sort": {
                    "type": "string",
                    "enum": ["newest", "oldest"],
                    "description": "Discovery only: temporal bias instead of relevance ranking."
                },
                "role_filter": {
                    "type": "string",
                    "description": "Optional comma-separated roles. Discovery defaults to 'user,assistant'; pass 'user,assistant,tool' to include tool output."
                },
                "session_id": {
                    "type": "string",
                    "description": "Read/scroll shape; not ported yet."
                },
                "around_message_id": {
                    "type": "integer",
                    "description": "Scroll shape; not ported yet."
                },
                "window": {
                    "type": "integer",
                    "description": "Scroll shape; not ported yet.",
                    "default": 5,
                    "minimum": 1,
                    "maximum": 20
                }
            },
            "required": []
        }
    })
}

/// The tool instance bound to one profile.
pub struct SessionSearch {
    profile: PathBuf,
}

impl SessionSearch {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
        }
    }

    /// Discovery or browse; read/scroll shapes report that they are not ported.
    pub fn invoke(&self, arguments: &Value) -> String {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let session_id = arguments
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let around = arguments.get("around_message_id").and_then(Value::as_u64);
        if !session_id.is_empty() || around.is_some() {
            return json!({
                "success": false,
                "error": "session_search read/scroll/search-in-session shapes are not ported yet; use discovery (query) or browse (no args)."
            })
            .to_string();
        }
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(if query.is_empty() { 10 } else { 3 })
            .clamp(1, 10) as u32;
        if query.is_empty() {
            return self.browse(limit);
        }
        let newest = match arguments.get("sort").and_then(Value::as_str) {
            Some("newest") => Some(true),
            Some("oldest") => Some(false),
            _ => None,
        };
        let roles = arguments
            .get("role_filter")
            .and_then(Value::as_str)
            .map(|filter| {
                filter
                    .split(',')
                    .map(str::trim)
                    .filter(|role| !role.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| vec!["user", "assistant"]);
        match hermes_sqlite::search_sessions(&self.profile, query, limit, Some(&roles), newest) {
            Ok(hits) => {
                let results = hits
                    .iter()
                    .map(|hit| {
                        json!({
                            "session_id": hit.session_id,
                            "when": when(hit.last_active),
                            "source": hit.source,
                            "title": hit.title,
                            "matched_role": hit.role,
                            "match_message_id": hit.message_id,
                            "snippet": hit.snippet,
                            "matches": hit.matches,
                            "detail": "adaptive"
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "success": true,
                    "mode": "discover",
                    "query": query,
                    "results": results,
                    "count": hits.len()
                })
                .to_string()
            }
            Err(error) => json!({"success": false, "error": error.to_string()}).to_string(),
        }
    }

    fn browse(&self, limit: u32) -> String {
        match hermes_sqlite::list_sessions(
            &self.profile,
            &hermes_sqlite::SessionFilters {
                limit,
                ..Default::default()
            },
        ) {
            Ok(entries) => {
                let sessions = entries
                    .iter()
                    .map(|entry| {
                        json!({
                            "session_id": entry.session_id,
                            "when": when(entry.last_active),
                            "source": entry.source,
                            "title": entry.title,
                            "message_count": entry.message_count
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "success": true,
                    "mode": "browse",
                    "sessions": sessions,
                    "count": entries.len()
                })
                .to_string()
            }
            Err(error) => json!({"success": false, "error": error.to_string()}).to_string(),
        }
    }
}

fn when(timestamp: f64) -> String {
    if timestamp <= 0.0 {
        return "unknown".to_owned();
    }
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    fn database(root: &Path) {
        let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL,
                    active INTEGER NOT NULL DEFAULT 1
                 );
                 CREATE TABLE session_metadata (
                    session_id TEXT PRIMARY KEY, title TEXT, source TEXT,
                    started_at REAL, ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .unwrap();
        for (session, source, last_active) in [("s1", "cli", 300.0), ("s2", "cron", 900.0)] {
            connection
                .execute(
                    "INSERT INTO session_metadata(session_id, title, source, started_at, ended_at, message_count)
                     VALUES(?1, ?2, ?3, ?4, ?4, 1)",
                    params![session, format!("title {session}"), source, last_active],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                    params![
                        session,
                        serde_json::json!({"role": "user", "content": "we discussed rust ownership"}).to_string()
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn discovery_returns_ranked_sessions_with_a_snippet() {
        let temporary = TempDir::new().unwrap();
        database(temporary.path());
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({"query": "rust"}))).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["mode"], "discover");
        assert_eq!(result["count"], 2);
        assert_eq!(result["results"][0]["session_id"], "s1");
        assert_eq!(result["results"][0]["matched_role"], "user");
        assert!(
            result["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains(">>>rust<<<")
        );
        assert_eq!(result["results"][1]["session_id"], "s2");
    }

    #[test]
    fn browse_lists_recent_sessions_and_read_is_refused() {
        let temporary = TempDir::new().unwrap();
        database(temporary.path());
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({}))).unwrap();
        assert_eq!(result["mode"], "browse");
        assert_eq!(result["count"], 1);
        assert_eq!(result["sessions"][0]["session_id"], "s1");

        let refused: Value =
            serde_json::from_str(&tool.invoke(&json!({"session_id": "s1"}))).unwrap();
        assert_eq!(refused["success"], false);
        assert!(refused["error"].as_str().unwrap().contains("not ported"));
    }

    #[test]
    fn missing_store_returns_empty_results() {
        let temporary = TempDir::new().unwrap();
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({"query": "rust"}))).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["count"], 0);
    }
}
