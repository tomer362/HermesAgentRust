//! Read-only conversation recall over the profile session database.
//!
//! Ports the pinned `tools/session_search_tool.py` and its persistence search layer over the
//! Rust schema: FTS5-ranked message search, lineage projection, anchored windows with
//! hydration bookends, reads, scrolls and search-in-session. Hidden sources are excluded,
//! cron is demoted, rewound rows stay hidden (while compaction-archived rows remain
//! discoverable) and sidecars are refused so a search never mutates the store.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use hermes_runtime::AdapterError;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;

use crate::{check_local_file, sqlite_sidecar};

/// Hidden from browsing/searching: integration and worker sessions are not the user's history.
pub const HIDDEN_SOURCES: [&str; 3] = ["kanban", "subagent", "tool"];
/// Automation source kept searchable but demoted below interactive sessions.
pub const DEMOTED_SOURCES: [&str; 1] = ["cron"];
/// End reasons that mean a transcript left everyone's live context.
pub const BOUNDARY_END_REASONS: [&str; 7] = [
    "session_reset",
    "session_switch",
    "idle",
    "daily",
    "suspended",
    "resume_pending_expired",
    "new_session",
];
const DISCOVER_SCAN_LIMIT: usize = 300;
const SNIPPET_BEFORE: usize = 100;
const SNIPPET_AFTER: usize = 200;
const MAX_FTS_QUERY_CHARS: usize = 2_048;
const FTS_SPECIAL_CHARS: &str = "+{}():\"^@/#&|~[]<>,;!?$=\\'";

/// Visibility of one physical message row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageVisibility {
    Active,
    Rewound,
    CompactionArchived,
}

/// Owning session, visibility and superseded state of one message id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageState {
    pub session_id: String,
    pub visibility: MessageVisibility,
    pub superseded: bool,
}

impl MessageState {
    pub fn is_compacted(&self) -> bool {
        self.visibility == MessageVisibility::CompactionArchived || self.superseded
    }
}

/// Session metadata needed by recall (the Rust store keeps it in `session_metadata`).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMeta {
    pub session_id: String,
    pub title: Option<String>,
    pub source: Option<String>,
    pub model: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub last_activity_at: Option<f64>,
    pub parent_session_id: Option<String>,
    pub end_reason: Option<String>,
    pub model_config_json: Option<String>,
}

impl SessionMeta {
    pub fn last_active(&self) -> f64 {
        self.last_activity_at
            .or(self.ended_at)
            .or(self.started_at)
            .unwrap_or(0.0)
    }

    pub fn source_is_hidden(&self) -> bool {
        self.source
            .as_deref()
            .is_some_and(|source| HIDDEN_SOURCES.contains(&source))
    }

    pub fn source_is_demoted(&self) -> bool {
        self.source
            .as_deref()
            .is_some_and(|source| DEMOTED_SOURCES.contains(&source))
    }
}

/// Deferred FTS rebuild progress read from `state_meta` (upstream `fts_rebuild_status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildStatus {
    pub total: u64,
    pub indexed: u64,
    pub percent: u64,
}

/// One stored message normalized for search, shaping and hydration.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: Value,
    pub content_text: String,
    pub timestamp: f64,
    pub tool_name: Option<String>,
    pub tool_calls: Option<Value>,
    pub tool_call_id: Option<String>,
}

/// A message search hit with the owning session's projected metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageSearchHit {
    pub message_id: i64,
    pub session_id: String,
    pub role: String,
    pub snippet: String,
    pub timestamp: f64,
    pub tool_name: Option<String>,
    pub source: Option<String>,
    pub model: Option<String>,
    pub session_started: Option<f64>,
    pub title: Option<String>,
    pub last_active: f64,
    pub lineage_root: String,
    pub matches: u64,
}

/// Filters/caps shared by every message search route.
#[derive(Clone, Debug, Default)]
pub struct MessageSearchOptions {
    pub roles: Option<Vec<String>>,
    /// `None` = relevance; `"newest"` / `"oldest"` = temporal order.
    pub sort: Option<String>,
    pub after_ts: Option<f64>,
    pub before_ts: Option<f64>,
    pub session_ids: Option<Vec<String>>,
    /// Keep only that session's rows that left its live transcript.
    pub compacted_in_session: Option<String>,
    pub exclude_sources: Option<Vec<String>>,
    pub source_filter: Option<Vec<String>>,
    pub include_inactive: bool,
    pub limit: usize,
    pub offset: usize,
}

/// An anchored window (`get_messages_around`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchoredWindow {
    pub window: Vec<SessionMessage>,
    pub before: usize,
    pub after: usize,
}

/// An anchored window plus first/last bookends (`get_anchored_view`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchoredView {
    pub window: Vec<SessionMessage>,
    pub before: usize,
    pub after: usize,
    pub bookend_start: Vec<SessionMessage>,
    pub bookend_end: Vec<SessionMessage>,
}

/// One ranked discovery hit (legacy public shape).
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

#[derive(Clone, Debug)]
struct StoredRow {
    message: SessionMessage,
    payload: String,
    active: bool,
    compacted: bool,
    message_uid: Option<String>,
    hidden_display: bool,
}

#[derive(Default)]
struct ParsedPayload {
    role: String,
    content: Value,
    content_text: String,
    tool_name: Option<String>,
    tool_calls: Option<Value>,
    tool_call_id: Option<String>,
    timestamp: Option<f64>,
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
    check_local_file(&db_path, true)?;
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

fn sql_number(value: Option<SqlValue>) -> Option<f64> {
    match value? {
        SqlValue::Real(number) if number.is_finite() => Some(number),
        SqlValue::Integer(number) => Some(number as f64),
        SqlValue::Text(text) => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn sql_text(value: Option<SqlValue>) -> Option<String> {
    match value? {
        SqlValue::Text(text) => Some(text),
        SqlValue::Integer(number) => Some(number.to_string()),
        SqlValue::Real(number) => Some(number.to_string()),
        _ => None,
    }
}

fn sql_int(value: Option<SqlValue>) -> Option<i64> {
    match value? {
        SqlValue::Integer(number) => Some(number),
        SqlValue::Real(number) => Some(number as i64),
        SqlValue::Text(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn flatten_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str)
                    && part
                        .get("type")
                        .is_none_or(|kind| kind.as_str().is_none_or(|kind| kind == "text"))
                {
                    texts.push(text);
                }
            }
            texts.join(" ")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn normalize_tool_calls(value: &Value) -> Option<Value> {
    let calls = value.as_array()?;
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        if call.get("function").is_some() {
            out.push(call.clone());
            continue;
        }
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let arguments = match call.get("arguments") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
            None => "null".to_owned(),
        };
        out.push(serde_json::json!({
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": arguments}
        }));
    }
    Some(Value::Array(out))
}

fn parse_payload(payload: &str) -> Option<ParsedPayload> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let raw_role = value.get("role")?.as_str()?.to_owned();
    let role = if raw_role == "assistant_tool_calls" {
        "assistant".to_owned()
    } else {
        raw_role.clone()
    };
    let content = value.get("content").cloned().unwrap_or(Value::Null);
    let content_text = flatten_content(&content);
    let tool_calls = value
        .get("tool_calls")
        .filter(|calls| calls.as_array().is_some_and(|calls| !calls.is_empty()))
        .and_then(normalize_tool_calls)
        .or_else(|| {
            if raw_role == "assistant_tool_calls" {
                value.get("calls").and_then(normalize_tool_calls)
            } else {
                None
            }
        });
    Some(ParsedPayload {
        role,
        content,
        content_text,
        tool_name: value
            .get("tool_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        tool_calls,
        tool_call_id: value
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        timestamp: value.get("timestamp").and_then(Value::as_f64),
    })
}

/// A snapshot reader over one profile's session database.
pub struct SessionReader {
    connection: Connection,
    message_columns: HashSet<String>,
    metadata: HashMap<String, SessionMeta>,
    has_messages: bool,
}

impl SessionReader {
    /// Open an existing profile database read-only. A missing store yields `None`.
    pub fn open(root: &Path) -> Result<Option<Self>, AdapterError> {
        let Some(connection) = open_read_only(root)? else {
            return Ok(None);
        };
        let has_table = |name: &str| -> rusqlite::Result<bool> {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [name],
                |row| row.get(0),
            )
        };
        let message_columns: HashSet<String> = if has_table("messages")? {
            table_columns(&connection, "messages")?
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let has_messages = !message_columns.is_empty();
        if has_messages
            && (!message_columns.contains("payload") || !message_columns.contains("session_id"))
        {
            return Err(std::io::Error::other(
                "unsupported session database: messages.payload or messages.session_id is missing",
            )
            .into());
        }
        let metadata_columns: HashSet<String> = if has_table("session_metadata")? {
            table_columns(&connection, "session_metadata")?
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let metadata = load_metadata(&connection, &metadata_columns)?;
        Ok(Some(Self {
            connection,
            message_columns,
            metadata,
            has_messages,
        }))
    }

    pub fn metadata(&self, session_id: &str) -> Option<SessionMeta> {
        self.metadata.get(session_id).cloned()
    }

    pub fn metadata_map(&self) -> &HashMap<String, SessionMeta> {
        &self.metadata
    }

    /// Deferred-rebuild progress `{"total", "indexed", "percent"}`, or `None` when no rebuild
    /// is pending / the database has no `state_meta` table (upstream `fts_rebuild_status`).
    pub fn fts_rebuild_status(&self) -> Option<RebuildStatus> {
        let has_state_meta: bool = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_meta')",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if !has_state_meta {
            return None;
        }
        let mut statement = self
            .connection
            .prepare(
                "SELECT key, value FROM state_meta \
                 WHERE key IN ('fts_rebuild_high_water', 'fts_rebuild_progress')",
            )
            .ok()?;
        let mut high_water: Option<i64> = None;
        let mut progress: Option<i64> = None;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .ok()?;
        for row in rows {
            let (key, value) = row.ok()?;
            let parsed = value.and_then(|value| value.trim().parse::<i64>().ok());
            match key.as_str() {
                "fts_rebuild_high_water" => high_water = parsed,
                "fts_rebuild_progress" => progress = parsed,
                _ => {}
            }
        }
        let total = high_water.filter(|value| *value > 0)?;
        let indexed = progress.unwrap_or(0).max(0);
        let total_u64 = total as u64;
        let indexed_u64 = indexed as u64;
        let percent = indexed_u64
            .saturating_mul(100)
            .checked_div(total_u64)
            .unwrap_or(0)
            .min(100);
        Some(RebuildStatus {
            total: total_u64,
            indexed: indexed_u64,
            percent,
        })
    }

    /// Resolve a session title to a session id, preferring the newest `"<title> #N"`
    /// continuation except for the canonical Bot Chat title (which resolves exactly).
    /// Mirrors `resolve_session_by_title`; unlike the raw SQL LIKE it matches any
    /// `"<title> #"` continuation suffix here, bounded by the loaded metadata map.
    pub fn resolve_by_title(&self, title: &str) -> Option<String> {
        if title.trim().is_empty() {
            return None;
        }
        let exact = self
            .metadata
            .values()
            .find(|meta| meta.title.as_deref() == Some(title))
            .map(|meta| meta.session_id.clone());
        if title == "Bot Chat" {
            return exact;
        }
        let prefix = format!("{title} #");
        self.metadata
            .values()
            .filter(|meta| {
                meta.title
                    .as_deref()
                    .is_some_and(|candidate| candidate.starts_with(&prefix))
            })
            .max_by(|left, right| {
                left.started_at
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&right.started_at.unwrap_or(f64::NEG_INFINITY))
                    .then_with(|| left.session_id.cmp(&right.session_id))
            })
            .map(|meta| meta.session_id.clone())
            .or(exact)
    }

    fn column_expr(&self, name: &str) -> String {
        if self.message_columns.contains(name) {
            format!("m.{name}")
        } else {
            "NULL".to_owned()
        }
    }

    fn select_columns(&self) -> String {
        let mut parts = vec![
            "m.rowid".to_owned(),
            "m.session_id".to_owned(),
            "m.payload".to_owned(),
        ];
        for name in [
            "timestamp",
            "active",
            "compacted",
            "message_uid",
            "tool_name",
            "tool_calls",
            "tool_call_id",
            "display_kind",
        ] {
            parts.push(self.column_expr(name));
        }
        parts.join(", ")
    }

    fn stored_row(row: &Row<'_>) -> rusqlite::Result<StoredRow> {
        let id: i64 = row.get(0)?;
        let session_id: String = row.get(1)?;
        let payload: String = row.get(2)?;
        let timestamp = sql_number(row.get::<_, Option<SqlValue>>(3)?);
        let active = sql_int(row.get::<_, Option<SqlValue>>(4)?).is_none_or(|value| value != 0);
        let compacted = sql_int(row.get::<_, Option<SqlValue>>(5)?).is_some_and(|value| value != 0);
        let message_uid = sql_text(row.get::<_, Option<SqlValue>>(6)?);
        let column_tool_name = sql_text(row.get::<_, Option<SqlValue>>(7)?);
        let column_tool_calls = sql_text(row.get::<_, Option<SqlValue>>(8)?);
        let column_tool_call_id = sql_text(row.get::<_, Option<SqlValue>>(9)?);
        let display_kind = sql_text(row.get::<_, Option<SqlValue>>(10)?);
        let parsed = parse_payload(&payload);
        let (role, content, content_text, tool_name, tool_calls, tool_call_id, payload_ts) =
            match parsed {
                Some(parsed) => (
                    parsed.role,
                    parsed.content,
                    parsed.content_text,
                    parsed.tool_name.or(column_tool_name),
                    parsed.tool_calls.or_else(|| {
                        column_tool_calls
                            .as_deref()
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                            .and_then(|value| normalize_tool_calls(&value))
                    }),
                    parsed.tool_call_id.or(column_tool_call_id),
                    parsed.timestamp,
                ),
                None => (
                    String::new(),
                    Value::Null,
                    String::new(),
                    column_tool_name,
                    column_tool_calls
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .and_then(|value| normalize_tool_calls(&value)),
                    column_tool_call_id,
                    None,
                ),
            };
        let message = SessionMessage {
            id,
            session_id,
            role,
            content,
            content_text,
            timestamp: timestamp.or(payload_ts).unwrap_or(0.0),
            tool_name,
            tool_calls,
            tool_call_id,
        };
        Ok(StoredRow {
            message,
            payload,
            active,
            compacted,
            message_uid,
            hidden_display: display_kind.as_deref() == Some("hidden"),
        })
    }

    fn query_rows(
        &self,
        sql: &str,
        parameters: Vec<SqlValue>,
    ) -> Result<Vec<StoredRow>, AdapterError> {
        if !self.has_messages {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(sql)?;
        let rows = statement.query_map(params_from_iter(parameters), Self::stored_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AdapterError::from)
    }

    fn all_rows(&self) -> Result<Vec<StoredRow>, AdapterError> {
        let sql = format!(
            "SELECT {} FROM messages m ORDER BY m.rowid ASC",
            self.select_columns()
        );
        self.query_rows(&sql, Vec::new())
    }

    fn rows_for_session(
        &self,
        session_id: &str,
        active_only: bool,
    ) -> Result<Vec<StoredRow>, AdapterError> {
        let active_clause = if active_only && self.message_columns.contains("active") {
            " AND m.active = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT {} FROM messages m WHERE m.session_id = ?1{active_clause} ORDER BY m.rowid ASC",
            self.select_columns()
        );
        self.query_rows(&sql, vec![SqlValue::Text(session_id.to_owned())])
    }

    /// Active transcript rows in insertion order (read shape).
    pub fn transcript(&self, session_id: &str) -> Result<Vec<SessionMessage>, AdapterError> {
        Ok(self
            .rows_for_session(session_id, true)?
            .into_iter()
            .map(|row| row.message)
            .collect())
    }

    /// One message row of every visibility, by id.
    pub fn message(&self, message_id: i64) -> Result<Option<SessionMessage>, AdapterError> {
        let sql = format!(
            "SELECT {} FROM messages m WHERE m.rowid = ?1 LIMIT 1",
            self.select_columns()
        );
        Ok(self
            .query_rows(&sql, vec![SqlValue::Integer(message_id)])?
            .into_iter()
            .next()
            .map(|row| row.message))
    }

    /// Owning session and visibility of one message id.
    pub fn message_state(&self, message_id: i64) -> Result<Option<MessageState>, AdapterError> {
        if !self.has_messages {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {} FROM messages m WHERE m.rowid = ?1 LIMIT 1",
            self.select_columns()
        );
        let Some(row) = self
            .query_rows(&sql, vec![SqlValue::Integer(message_id)])?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let visibility = if row.active {
            MessageVisibility::Active
        } else if row.compacted {
            MessageVisibility::CompactionArchived
        } else {
            MessageVisibility::Rewound
        };
        let superseded = if visibility == MessageVisibility::Rewound
            && self.message_columns.contains("message_uid")
            && row.message_uid.is_some()
        {
            let active_col = if self.message_columns.contains("active") {
                "twin.active = 1"
            } else {
                "1"
            };
            let compacted_col = if self.message_columns.contains("compacted") {
                "COALESCE(twin.compacted, 0) = 1"
            } else {
                "0"
            };
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM messages twin WHERE twin.session_id = ?1 \
                 AND twin.message_uid = ?2 AND twin.rowid <> ?3 \
                 AND ({active_col} OR {compacted_col}) AND twin.payload IS NOT ?4)"
            );
            let mut statement = self.connection.prepare(&sql)?;
            let found: bool = statement.query_row(
                params![
                    &row.message.session_id,
                    row.message_uid.as_deref(),
                    row.message.id,
                    &row.payload
                ],
                |row| row.get(0),
            )?;
            found
        } else {
            false
        };
        Ok(Some(MessageState {
            session_id: row.message.session_id,
            visibility,
            superseded,
        }))
    }

    pub fn is_compacted_message(&self, message_id: i64) -> Result<bool, AdapterError> {
        Ok(self
            .message_state(message_id)?
            .is_some_and(|state| state.is_compacted()))
    }

    pub fn resolve_to_parent(&self, session_id: &str) -> (String, bool) {
        let mut visited = HashSet::new();
        let mut current = session_id.to_owned();
        let mut has_compression = false;
        while !current.is_empty() && visited.insert(current.clone()) {
            let Some(meta) = self.metadata.get(&current) else {
                break;
            };
            if meta.end_reason.as_deref() == Some("compression") {
                has_compression = true;
            }
            let Some(parent) = meta
                .parent_session_id
                .as_deref()
                .filter(|parent| !parent.is_empty())
            else {
                break;
            };
            current = parent.to_owned();
        }
        (current, has_compression)
    }

    pub fn resolve_lineage(&self, session_id: &str) -> String {
        self.resolve_to_parent(session_id).0
    }

    pub fn same_lineage(&self, left: &str, right: &str) -> bool {
        let root = self.resolve_lineage(left);
        !root.is_empty() && root == self.resolve_lineage(right)
    }

    /// True when the session's transcript left everyone's live context.
    pub fn session_left_live_context(&self, session_id: &str) -> bool {
        self.metadata
            .get(session_id)
            .and_then(|meta| meta.end_reason.as_deref())
            .is_some_and(|reason| reason == "compression" || BOUNDARY_END_REASONS.contains(&reason))
    }

    fn is_explicit_fork_child(&self, meta: &SessionMeta, include_reset: bool) -> bool {
        if meta.source.as_deref() == Some("tool") {
            return true;
        }
        let Some(config) = meta.model_config_json.as_deref() else {
            return false;
        };
        let Ok(Value::Object(config)) = serde_json::from_str::<Value>(config) else {
            return false;
        };
        let mut markers = vec![config.get("_branched_from"), config.get("_delegate_from")];
        if include_reset {
            markers.push(config.get("_reset_from"));
        }
        match meta.parent_session_id.as_deref() {
            Some(parent) => markers
                .iter()
                .any(|marker| marker.and_then(Value::as_str) == Some(parent)),
            None => markers.iter().any(Option::is_some),
        }
    }

    fn is_compression_child(&self, child: &SessionMeta) -> bool {
        let Some(parent) = child.parent_session_id.as_deref() else {
            return false;
        };
        if self.is_explicit_fork_child(child, true) {
            return false;
        }
        self.metadata
            .get(parent)
            .is_some_and(|parent| parent.end_reason.as_deref() == Some("compression"))
    }

    /// Compression lineage holding `session_id`, root first through its oldest continuations.
    pub fn compression_lineage(&self, session_id: &str) -> Vec<String> {
        let Some(session) = self.metadata.get(session_id) else {
            return Vec::new();
        };
        if self.is_explicit_fork_child(session, true) {
            return vec![session_id.to_owned()];
        }
        let mut root = session.clone();
        let mut ancestors = HashSet::from([root.session_id.clone()]);
        while self.is_compression_child(&root) {
            let Some(parent_id) = root.parent_session_id.as_deref() else {
                break;
            };
            let Some(parent) = self.metadata.get(parent_id) else {
                break;
            };
            if !ancestors.insert(parent.session_id.clone()) {
                break;
            }
            root = parent.clone();
        }
        let mut lineage = vec![root.session_id.clone()];
        let mut seen: HashSet<String> = HashSet::from([root.session_id.clone()]);
        let mut current = root;
        while current.end_reason.as_deref() == Some("compression") {
            let mut children: Vec<&SessionMeta> = self
                .metadata
                .values()
                .filter(|candidate| {
                    candidate.parent_session_id.as_deref() == Some(current.session_id.as_str())
                        && !seen.contains(&candidate.session_id)
                        && self.is_compression_child(candidate)
                })
                .collect();
            children.sort_by(|left, right| {
                left.started_at
                    .unwrap_or(0.0)
                    .total_cmp(&right.started_at.unwrap_or(0.0))
                    .then_with(|| left.session_id.cmp(&right.session_id))
            });
            let Some(next) = children.first().copied() else {
                break;
            };
            lineage.push(next.session_id.clone());
            seen.insert(next.session_id.clone());
            current = next.clone();
        }
        if lineage.iter().any(|segment| segment == session_id) {
            lineage
        } else {
            vec![session_id.to_owned()]
        }
    }

    fn anchor_in_live_context(
        &self,
        state: Option<&MessageState>,
        anchor_session: &str,
        current_session: &str,
    ) -> bool {
        if !self.same_lineage(anchor_session, current_session) {
            return false;
        }
        if state.is_some_and(MessageState::is_compacted) {
            return false;
        }
        (state.is_some_and(|state| state.visibility != MessageVisibility::Active))
            || !self.session_left_live_context(anchor_session)
    }

    /// True when a scroll anchor is still in the caller's active context (reject).
    pub fn anchor_in_current_live_context(
        &self,
        message_id: i64,
        anchor_session: &str,
        current_session: &str,
    ) -> Result<bool, AdapterError> {
        let state = self.message_state(message_id)?;
        Ok(self.anchor_in_live_context(state.as_ref(), anchor_session, current_session))
    }

    fn around_from_rows(rows: &[StoredRow], anchor_id: i64, window: usize) -> AnchoredWindow {
        let Some(index) = rows.iter().position(|row| row.message.id == anchor_id) else {
            return AnchoredWindow::default();
        };
        let start = index.saturating_sub(window);
        let end = (index + 1 + window).min(rows.len());
        AnchoredWindow {
            window: rows[start..end]
                .iter()
                .map(|row| row.message.clone())
                .collect(),
            before: index - start,
            after: end - index - 1,
        }
    }

    /// Up to `window` rows of every visibility either side of the anchor, ascending.
    pub fn read_around(
        &self,
        session_id: &str,
        anchor_id: i64,
        window: usize,
    ) -> Result<AnchoredWindow, AdapterError> {
        let rows = self.rows_for_session(session_id, false)?;
        Ok(Self::around_from_rows(&rows, anchor_id, window))
    }

    /// Anchored window filtered to conversation roles (anchor always kept) plus bookends.
    pub fn anchored_view(
        &self,
        session_id: &str,
        anchor_id: i64,
        window: usize,
        bookend: usize,
        keep_roles: Option<&[&str]>,
    ) -> Result<AnchoredView, AdapterError> {
        let rows = self.rows_for_session(session_id, false)?;
        let around = Self::around_from_rows(&rows, anchor_id, window);
        if around.window.is_empty() {
            return Ok(AnchoredView::default());
        }
        let keep = |message: &SessionMessage| -> bool {
            keep_roles.is_none_or(|roles| roles.contains(&message.role.as_str()))
        };
        let filtered_window = around
            .window
            .iter()
            .filter(|message| message.id == anchor_id || keep(message))
            .cloned()
            .collect::<Vec<_>>();
        let first_id = around
            .window
            .first()
            .map(|message| message.id)
            .unwrap_or(anchor_id);
        let last_id = around
            .window
            .last()
            .map(|message| message.id)
            .unwrap_or(anchor_id);
        let non_empty = |message: &SessionMessage| -> bool {
            match &message.content {
                Value::String(text) => !text.is_empty(),
                Value::Null => false,
                _ => !message.content_text.is_empty(),
            }
        };
        let bookend_start = if bookend == 0 {
            Vec::new()
        } else {
            rows.iter()
                .filter(|row| {
                    row.message.id < first_id && keep(&row.message) && non_empty(&row.message)
                })
                .take(bookend)
                .map(|row| row.message.clone())
                .collect()
        };
        let bookend_end = if bookend == 0 {
            Vec::new()
        } else {
            let mut end = rows
                .iter()
                .filter(|row| {
                    row.message.id > last_id && keep(&row.message) && non_empty(&row.message)
                })
                .map(|row| row.message.clone())
                .collect::<Vec<_>>();
            let skip = end.len().saturating_sub(bookend);
            end.drain(..skip);
            end
        };
        Ok(AnchoredView {
            window: filtered_window,
            before: around.before,
            after: around.after,
            bookend_start,
            bookend_end,
        })
    }

    fn first_message_after(
        &self,
        session_id: &str,
        after_id: i64,
    ) -> Result<Option<i64>, AdapterError> {
        if !self.has_messages {
            return Ok(None);
        }
        let mut statement = self.connection.prepare(
            "SELECT m.rowid FROM messages m WHERE m.session_id = ?1 AND m.rowid > ?2 \
             ORDER BY m.rowid ASC LIMIT 1",
        )?;
        Ok(statement
            .query_row(params![session_id, after_id], |row| row.get(0))
            .optional()?)
    }

    fn latest_message_id(&self, session_id: &str) -> Result<Option<i64>, AdapterError> {
        if !self.has_messages {
            return Ok(None);
        }
        let mut statement = self.connection.prepare(
            "SELECT m.rowid FROM messages m WHERE m.session_id = ?1 \
             ORDER BY m.rowid DESC LIMIT 1",
        )?;
        Ok(statement
            .query_row([session_id], |row| row.get(0))
            .optional()?)
    }

    /// Nearest message for an anchor id missing from `session_id`: first id after it, else latest.
    pub fn snap_to_nearest(
        &self,
        session_id: &str,
        anchor_id: i64,
        window: usize,
        current_session_id: Option<&str>,
    ) -> Result<Option<(i64, AnchoredWindow)>, AdapterError> {
        let nearest = match self.first_message_after(session_id, anchor_id)? {
            Some(id) => Some(id),
            None => self.latest_message_id(session_id)?,
        };
        let Some(nearest) = nearest else {
            return Ok(None);
        };
        if let Some(current) = current_session_id
            && self.anchor_in_current_live_context(nearest, session_id, current)?
        {
            return Ok(None);
        }
        let view = self.read_around(session_id, nearest, window)?;
        if view.window.is_empty() {
            return Ok(None);
        }
        Ok(Some((nearest, view)))
    }

    /// Search stored messages with FTS5 ranking (or temporal ordering), applying filters in SQL.
    pub fn search_messages(
        &self,
        query: &str,
        options: &MessageSearchOptions,
    ) -> Result<Vec<MessageSearchHit>, AdapterError> {
        if query.trim().is_empty() || options.limit == 0 || !self.has_messages {
            return Ok(Vec::new());
        }
        let sanitized = sanitize_fts_query(query);
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.all_rows()?;
        let superseded = compute_superseded(&rows);
        let mut eligible: Vec<(usize, &StoredRow)> = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            if row.message.role.is_empty() || row.hidden_display {
                continue;
            }
            if let Some(session_id) = options.compacted_in_session.as_deref() {
                if row.message.session_id != session_id {
                    continue;
                }
                if !(row.compacted || superseded.contains(&row.message.id)) {
                    continue;
                }
            } else if !options.include_inactive && !(row.active || row.compacted) {
                continue;
            }
            let meta = self.metadata.get(&row.message.session_id);
            if let Some(sources) = options.source_filter.as_deref()
                && (sources.is_empty()
                    || !meta
                        .and_then(|meta| meta.source.as_deref())
                        .is_some_and(|source| sources.iter().any(|candidate| candidate == source)))
            {
                continue;
            }
            if let Some(excluded) = options.exclude_sources.as_deref()
                && meta
                    .and_then(|meta| meta.source.as_deref())
                    .is_some_and(|source| excluded.iter().any(|candidate| candidate == source))
            {
                continue;
            }
            if let Some(session_ids) = options.session_ids.as_deref()
                && (session_ids.is_empty()
                    || !session_ids.iter().any(|id| id == &row.message.session_id))
            {
                continue;
            }
            if let Some(roles) = options.roles.as_deref()
                && !roles.is_empty()
                && !roles.iter().any(|role| role == &row.message.role)
            {
                continue;
            }
            if options.after_ts.is_some() || options.before_ts.is_some() {
                let started = meta.and_then(|meta| meta.started_at);
                let Some(started) = started else {
                    continue;
                };
                if options.after_ts.is_some_and(|bound| started < bound)
                    || options.before_ts.is_some_and(|bound| started >= bound)
                {
                    continue;
                }
            }
            eligible.push((index, row));
        }
        if eligible.is_empty() {
            return Ok(Vec::new());
        }
        if contains_cjk(&sanitized) {
            return Ok(self.search_cjk(query, &rows, &eligible, options));
        }

        let mut fts = Connection::open_in_memory()?;
        fts.execute_batch(
            "CREATE VIRTUAL TABLE messages_fts USING fts5(\
             content, tool_name, tool_calls, timestamp UNINDEXED, session_id UNINDEXED, role UNINDEXED, \
             tokenize='unicode61 remove_diacritics 2')",
        )?;
        {
            let transaction = fts.transaction()?;
            {
                let mut insert = transaction.prepare(
                    "INSERT INTO messages_fts(rowid, content, tool_name, tool_calls, timestamp, session_id, role) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?;
                for (_, row) in &eligible {
                    let tool_calls = row
                        .message
                        .tool_calls
                        .as_ref()
                        .and_then(|calls| serde_json::to_string(calls).ok())
                        .unwrap_or_default();
                    insert.execute(params![
                        row.message.id,
                        &row.message.content_text,
                        row.message.tool_name.as_deref().unwrap_or(""),
                        tool_calls,
                        row.message.timestamp,
                        &row.message.session_id,
                        &row.message.role,
                    ])?;
                }
            }
            transaction.commit()?;
        }
        let date_sort = matches!(options.sort.as_deref(), Some("newest" | "oldest"));
        let mut matched = match run_fts(&fts, &sanitized, options, date_sort) {
            Ok(rows) => rows,
            // FTS5 syntax errors surface as SqliteFailure after sanitization; match nothing.
            Err(rusqlite::Error::SqliteFailure(_, _)) => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        if matched.is_empty()
            && let Some(relaxed) = or_relaxed_query(&sanitized)
        {
            matched = match run_fts(&fts, &relaxed, options, date_sort) {
                Ok(rows) => rows,
                Err(rusqlite::Error::SqliteFailure(_, _)) => Vec::new(),
                Err(error) => return Err(error.into()),
            };
        }
        let mut ordered: Vec<(usize, Option<String>)> = matched
            .into_iter()
            .filter_map(|(message_id, snippet)| {
                let (index, _) = eligible
                    .iter()
                    .find(|(_, row)| row.message.id == message_id)?;
                Some((*index, snippet))
            })
            .collect();
        if date_sort {
            let newest = options.sort.as_deref() == Some("newest");
            ordered.sort_by(|left, right| {
                let left_row = &rows[left.0];
                let right_row = &rows[right.0];
                let left_key = effective_timestamp(left_row, &self.metadata);
                let right_key = effective_timestamp(right_row, &self.metadata);
                let order = left_key.total_cmp(&right_key);
                let order = if newest { order.reverse() } else { order };
                order.then_with(|| left_row.message.id.cmp(&right_row.message.id))
            });
            ordered = ordered
                .into_iter()
                .skip(options.offset)
                .take(options.limit)
                .collect();
        }
        let matches = self.lineage_match_counts(&ordered, &rows);
        let mut hits = Vec::with_capacity(ordered.len());
        for (index, snippet) in ordered {
            let row = &rows[index];
            let meta = self.metadata.get(&row.message.session_id);
            let lineage_root = self.resolve_lineage(&row.message.session_id);
            hits.push(MessageSearchHit {
                message_id: row.message.id,
                session_id: row.message.session_id.clone(),
                role: row.message.role.clone(),
                snippet: snippet.unwrap_or_default(),
                timestamp: row.message.timestamp,
                tool_name: row.message.tool_name.clone(),
                source: meta.and_then(|meta| meta.source.clone()),
                model: meta.and_then(|meta| meta.model.clone()),
                session_started: meta.and_then(|meta| meta.started_at),
                title: meta.and_then(|meta| meta.title.clone()),
                last_active: meta.map(SessionMeta::last_active).unwrap_or(0.0),
                matches: matches.get(&lineage_root).copied().unwrap_or(0),
                lineage_root,
            });
        }
        Ok(hits)
    }

    fn lineage_match_counts(
        &self,
        ordered: &[(usize, Option<String>)],
        rows: &[StoredRow],
    ) -> HashMap<String, u64> {
        let mut counts = HashMap::new();
        for (index, _) in ordered {
            let session_id = &rows[*index].message.session_id;
            let root = self.resolve_lineage(session_id);
            *counts.entry(root).or_insert(0) += 1;
        }
        counts
    }

    fn search_cjk(
        &self,
        query: &str,
        rows: &[StoredRow],
        eligible: &[(usize, &StoredRow)],
        options: &MessageSearchOptions,
    ) -> Vec<MessageSearchHit> {
        let terms = cjk_terms(query);
        let mut matched: Vec<(usize, String)> = Vec::new();
        for (index, row) in eligible {
            let haystack = format!(
                "{}\n{}\n{}",
                row.message.content_text,
                row.message.tool_name.as_deref().unwrap_or(""),
                row.message
                    .tool_calls
                    .as_ref()
                    .and_then(|calls| serde_json::to_string(calls).ok())
                    .unwrap_or_default()
            )
            .to_lowercase();
            if terms
                .iter()
                .any(|term| haystack.contains(&term.to_lowercase()))
            {
                let snippet = terms
                    .first()
                    .and_then(|term| snippet(&row.message.content_text, term))
                    .unwrap_or_default();
                matched.push((*index, snippet));
            }
        }
        matched.sort_by(|left, right| {
            effective_timestamp(&rows[right.0], &self.metadata)
                .total_cmp(&effective_timestamp(&rows[left.0], &self.metadata))
                .then_with(|| rows[left.0].message.id.cmp(&rows[right.0].message.id))
        });
        matched = matched
            .into_iter()
            .skip(options.offset)
            .take(options.limit)
            .collect();
        let mut hits = Vec::new();
        for (index, snippet) in matched {
            let row = &rows[index];
            let meta = self.metadata.get(&row.message.session_id);
            hits.push(MessageSearchHit {
                message_id: row.message.id,
                session_id: row.message.session_id.clone(),
                role: row.message.role.clone(),
                snippet,
                timestamp: row.message.timestamp,
                tool_name: row.message.tool_name.clone(),
                source: meta.and_then(|meta| meta.source.clone()),
                model: meta.and_then(|meta| meta.model.clone()),
                session_started: meta.and_then(|meta| meta.started_at),
                title: meta.and_then(|meta| meta.title.clone()),
                last_active: meta.map(SessionMeta::last_active).unwrap_or(0.0),
                lineage_root: self.resolve_lineage(&row.message.session_id),
                matches: 1,
            });
        }
        hits
    }
}

fn load_metadata(
    connection: &Connection,
    columns: &HashSet<String>,
) -> Result<HashMap<String, SessionMeta>, AdapterError> {
    if columns.is_empty() {
        return Ok(HashMap::new());
    }
    let expr = |name: &str| {
        if columns.contains(name) {
            format!("sm.{name}")
        } else {
            "NULL".to_owned()
        }
    };
    let sql = format!(
        "SELECT sm.session_id, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM session_metadata sm",
        expr("title"),
        expr("source"),
        expr("model"),
        expr("started_at"),
        expr("ended_at"),
        expr("last_activity_at"),
        expr("parent_session_id"),
        expr("end_reason"),
        expr("model_config"),
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok(SessionMeta {
            session_id: row.get(0)?,
            title: row.get(1)?,
            source: row.get(2)?,
            model: row.get(3)?,
            started_at: sql_number(row.get::<_, Option<SqlValue>>(4)?),
            ended_at: sql_number(row.get::<_, Option<SqlValue>>(5)?),
            last_activity_at: sql_number(row.get::<_, Option<SqlValue>>(6)?),
            parent_session_id: row.get(7)?,
            end_reason: row.get(8)?,
            model_config_json: sql_text(row.get::<_, Option<SqlValue>>(9)?),
        })
    })?;
    let mut metadata = HashMap::new();
    for row in rows {
        let row = row?;
        metadata.insert(row.session_id.clone(), row);
    }
    Ok(metadata)
}

fn compute_superseded(rows: &[StoredRow]) -> HashSet<i64> {
    let mut by_uid: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(uid) = row.message_uid.as_deref() {
            by_uid
                .entry((row.message.session_id.clone(), uid.to_owned()))
                .or_default()
                .push(index);
        }
    }
    let mut superseded = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        if row.active || row.compacted {
            continue;
        }
        let Some(uid) = row.message_uid.as_deref() else {
            continue;
        };
        let Some(twins) = by_uid.get(&(row.message.session_id.clone(), uid.to_owned())) else {
            continue;
        };
        if twins.iter().any(|twin_index| {
            let twin = &rows[*twin_index];
            *twin_index != index
                && (twin.active || twin.compacted)
                && twin.message.content != row.message.content
        }) {
            superseded.insert(row.message.id);
        }
    }
    superseded
}

fn effective_timestamp(row: &StoredRow, metadata: &HashMap<String, SessionMeta>) -> f64 {
    if row.message.timestamp != 0.0 {
        row.message.timestamp
    } else {
        metadata
            .get(&row.message.session_id)
            .map(SessionMeta::last_active)
            .unwrap_or(0.0)
    }
}

fn run_fts(
    connection: &Connection,
    match_query: &str,
    options: &MessageSearchOptions,
    date_sort: bool,
) -> rusqlite::Result<Vec<(i64, Option<String>)>> {
    let order = match options.sort.as_deref() {
        Some("newest") if date_sort => "ORDER BY rank, rowid ASC",
        Some("oldest") if date_sort => "ORDER BY rank, rowid ASC",
        _ => "ORDER BY rank, rowid ASC",
    };
    let sql = if date_sort {
        format!(
            "SELECT rowid, snippet(messages_fts, -1, '>>>', '<<<', '...', 40) \
             FROM messages_fts WHERE messages_fts MATCH ?1 {order}"
        )
    } else {
        format!(
            "SELECT rowid, snippet(messages_fts, -1, '>>>', '<<<', '...', 40) \
             FROM messages_fts WHERE messages_fts MATCH ?1 {order} LIMIT ?2 OFFSET ?3"
        )
    };
    let mut statement = connection.prepare(&sql)?;
    let rows = if date_sort {
        statement
            .query_map(params![match_query], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        statement
            .query_map(
                params![match_query, options.limit as i64, options.offset as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(rows)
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

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(
            character as u32,
            0x4E00..=0x9FFF
                | 0x3400..=0x4DBF
                | 0x20000..=0x2A6DF
                | 0x3000..=0x303F
                | 0x3040..=0x309F
                | 0x30A0..=0x30FF
                | 0xAC00..=0xD7AF
        )
    })
}

fn cjk_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|token| token.trim_matches('"').trim_end_matches('*').trim())
        .filter(|token| {
            !token.is_empty()
                && !token.eq_ignore_ascii_case("AND")
                && !token.eq_ignore_ascii_case("OR")
                && !token.eq_ignore_ascii_case("NOT")
        })
        .map(str::to_owned)
        .collect()
}

/// Sanitize user input for FTS5 MATCH, preserving paired quoted phrases and quoting terms
/// joined by `.`, `_` or `-` so they match as phrases.
pub fn sanitize_fts_query(query: &str) -> String {
    let query: String = query.chars().take(MAX_FTS_QUERY_CHARS).collect();
    let chars: Vec<char> = query.chars().collect();
    let mut held: Vec<String> = Vec::new();
    let mut without_quoted = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '"'
            && let Some(end) = (index + 1..chars.len()).find(|candidate| chars[*candidate] == '"')
        {
            let phrase: String = chars[index..=end].iter().collect();
            let placeholder = format!("\u{0}Q{}\u{0}", held.len());
            held.push(phrase);
            without_quoted.push_str(&placeholder);
            index = end + 1;
            continue;
        }
        without_quoted.push(chars[index]);
        index += 1;
    }
    let cjk = contains_cjk(&without_quoted);
    let mut cleaned = String::with_capacity(without_quoted.len());
    for character in without_quoted.chars() {
        if character == '"' || (character == '%' && !cjk) || FTS_SPECIAL_CHARS.contains(character) {
            cleaned.push(' ');
        } else {
            cleaned.push(character);
        }
    }
    // Collapse repeated `*` and drop leading `*` tokens (prefix needs a character).
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut previous_star = false;
    for character in cleaned.chars() {
        if character == '*' {
            if !previous_star {
                collapsed.push('*');
            }
            previous_star = true;
        } else {
            previous_star = false;
            collapsed.push(character);
        }
    }
    let mut tokens: Vec<String> = collapsed
        .split_whitespace()
        .map(|token| {
            let token = token.trim_start_matches('*');
            if token.contains(['.', '_', '-'])
                && !token.starts_with('\u{0}')
                && token.chars().any(|c| c.is_alphanumeric() || c == '_')
            {
                format!("\"{}\"", token.replace('"', "\"\""))
            } else {
                token.to_owned()
            }
        })
        .filter(|token| !token.is_empty())
        .collect();
    while tokens
        .first()
        .is_some_and(|token| matches!(token.to_ascii_uppercase().as_str(), "AND" | "OR" | "NOT"))
    {
        tokens.remove(0);
    }
    while tokens
        .last()
        .is_some_and(|token| matches!(token.to_ascii_uppercase().as_str(), "AND" | "OR" | "NOT"))
    {
        tokens.pop();
    }
    let mut sanitized = tokens.join(" ");
    for (index, phrase) in held.iter().enumerate() {
        sanitized = sanitized.replace(&format!("\u{0}Q{index}\u{0}"), phrase);
    }
    sanitized.trim().to_owned()
}

fn query_units(query: &str) -> Vec<String> {
    let mut units = Vec::new();
    let chars: Vec<char> = query.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_whitespace() {
            index += 1;
            continue;
        }
        if chars[index] == '"' {
            let start = index;
            index += 1;
            while index < chars.len() && chars[index] != '"' {
                index += 1;
            }
            if index < chars.len() {
                index += 1;
            }
            units.push(chars[start..index].iter().collect());
            continue;
        }
        let start = index;
        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }
        units.push(chars[start..index].iter().collect());
    }
    units
}

/// The sanitized implicit-AND query rewritten as an any-term OR query, or `None` when
/// relaxation does not apply.
pub fn or_relaxed_query(query: &str) -> Option<String> {
    let units = query_units(query);
    let mut kept = Vec::new();
    for unit in units {
        let upper = unit.to_ascii_uppercase();
        if upper == "OR" || upper == "NOT" {
            return None;
        }
        if upper != "AND" {
            kept.push(unit);
        }
    }
    (kept.len() >= 2).then(|| kept.join(" OR "))
}

/// The any-term retry for a raw query (sanitize first), or `None` when it does not apply.
pub fn any_term_query(query: &str) -> Option<String> {
    or_relaxed_query(&sanitize_fts_query(query))
}

/// Search stored messages for `query`, one ranked hit per session.
///
/// `roles` defaults to user and assistant. `newest` selects newest/oldest ordering; otherwise
/// interactive sessions rank before demoted cron sessions, then by activity.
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
    let limit = limit.clamp(1, 10) as usize;
    let Some(reader) = SessionReader::open(root)? else {
        return Ok(Vec::new());
    };
    let role_filter = roles
        .map(|roles| {
            roles
                .iter()
                .map(|role| (*role).to_owned())
                .collect::<Vec<_>>()
        })
        .or_else(|| Some(vec!["user".to_owned(), "assistant".to_owned()]));
    let options = MessageSearchOptions {
        roles: role_filter,
        sort: newest.map(|newest| if newest { "newest" } else { "oldest" }.to_owned()),
        exclude_sources: Some(
            HIDDEN_SOURCES
                .iter()
                .map(|source| (*source).to_owned())
                .collect(),
        ),
        limit: DISCOVER_SCAN_LIMIT,
        offset: 0,
        ..Default::default()
    };
    let mut raw = reader.search_messages(query, &options)?;
    // Demote cron rows before dedup so interactive matches are not starved out.
    raw.sort_by_key(|hit| {
        hit.source
            .as_deref()
            .is_some_and(|source| DEMOTED_SOURCES.contains(&source))
    });
    let mut seen: HashSet<String> = HashSet::new();
    let mut hits = Vec::new();
    for hit in raw {
        if hits.len() >= limit {
            break;
        }
        if !seen.insert(hit.lineage_root.clone()) {
            continue;
        }
        hits.push(SessionSearchHit {
            session_id: hit.session_id,
            title: hit.title,
            source: hit.source,
            last_active: hit.last_active,
            message_id: hit.message_id,
            role: hit.role,
            snippet: hit.snippet,
            matches: hit.matches.max(1),
        });
    }
    if let Some(newest) = newest {
        hits.sort_by(|left, right| {
            if newest {
                right.last_active.total_cmp(&left.last_active)
            } else {
                left.last_active.total_cmp(&right.last_active)
            }
        });
    }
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

    #[test]
    fn sanitize_preserves_phrases_and_quotes_dotted_terms() {
        assert_eq!(sanitize_fts_query("alpha OR beta"), "alpha OR beta");
        assert_eq!(sanitize_fts_query("AND alpha beta NOT"), "alpha beta");
        assert_eq!(
            sanitize_fts_query("chat-send P2.2"),
            "\"chat-send\" \"P2.2\""
        );
        assert_eq!(
            sanitize_fts_query("\"docker networking\" tls"),
            "\"docker networking\" tls"
        );
        assert_eq!(
            any_term_query("alpha beta"),
            Some("alpha OR beta".to_owned())
        );
        assert_eq!(any_term_query("alpha OR beta"), None);
    }

    #[test]
    fn fts_ranking_prefers_denser_matches_and_supports_boolean_prefix_queries() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    payload TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT,
                    started_at REAL, ended_at REAL);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata VALUES('dense','Dense','cli',20,20),
                 ('sparse','Sparse','cli',10,10)",
                [],
            )
            .unwrap();
        for (session, content) in [
            ("dense", "rust rust rust deploying"),
            ("sparse", "rust once in passing"),
        ] {
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                    params![
                        session,
                        serde_json::json!({"role": "user", "content": content}).to_string()
                    ],
                )
                .unwrap();
        }
        drop(connection);
        let ranked = search(temporary.path(), "rust", 10, None);
        assert_eq!(ranked[0].session_id, "dense");
        let prefix = search(temporary.path(), "deploy*", 10, None);
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix[0].session_id, "dense");
        let either = search(temporary.path(), "deploying OR passing", 10, None);
        assert_eq!(either.len(), 2);
        let relaxed = search(temporary.path(), "deploying missingword", 10, None);
        assert_eq!(relaxed.len(), 1, "OR-relaxed retry still finds any term");
        assert_eq!(relaxed[0].session_id, "dense");
    }

    #[test]
    fn resolve_by_title_prefers_the_newest_numbered_continuation() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    payload TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT,
                    started_at REAL, ended_at REAL);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata VALUES('plain','Modpack','cli',10,10),
                 ('numbered','Modpack #2','cli',20,20),
                 ('bot','Bot Chat','cli',30,30),
                 ('bot2','Bot Chat #2','cli',40,40)",
                [],
            )
            .unwrap();
        drop(connection);
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(
            reader.resolve_by_title("Modpack").as_deref(),
            Some("numbered")
        );
        assert_eq!(
            reader.resolve_by_title("Modpack #2").as_deref(),
            Some("numbered")
        );
        assert_eq!(reader.resolve_by_title("Bot Chat").as_deref(), Some("bot"));
        assert_eq!(reader.resolve_by_title("missing"), None);
        assert_eq!(reader.resolve_by_title("  "), None);
    }

    #[test]
    fn searches_tool_calls_and_cron_demotion_by_lineage() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                    payload TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT,
                    parent_session_id TEXT, started_at REAL, end_reason TEXT);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata VALUES('p','Parent','cli',NULL,10,'compression'),
                 ('c1','Child one','cli','p',20,NULL),
                 ('c2','Child two','cli','p',30,NULL)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                params![
                    "c1",
                    serde_json::json!({"role": "assistant_tool_calls",
                        "calls":[{"id":"x","name":"terminal","arguments":{"command":"deploy zebra"}}]})
                    .to_string()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                params![
                    "c2",
                    serde_json::json!({"role": "user", "content": "zebra follow-up"}).to_string()
                ],
            )
            .unwrap();
        drop(connection);
        let tool_hits = search(temporary.path(), "deploy", 10, None);
        assert_eq!(
            tool_hits.len(),
            1,
            "tool-call arguments are searchable: {tool_hits:?}"
        );
        assert_eq!(tool_hits[0].session_id, "c1");
        let hits = search(temporary.path(), "zebra", 10, None);
        assert_eq!(hits.len(), 1, "lineage dedup keeps one hit: {hits:?}");
        assert!(matches!(hits[0].session_id.as_str(), "c1" | "c2"));
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        let root = reader.resolve_lineage("c2");
        assert_eq!(root, "p");
        assert_eq!(reader.compression_lineage("c1"), vec!["p", "c1"]);
    }

    #[test]
    fn reports_deferred_fts_rebuild_progress_from_state_meta() {
        let temporary = TempDir::new().unwrap();
        database(temporary.path(), &[("one", "s1", "cli", 300.0)]);
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(reader.fts_rebuild_status(), None, "missing table is quiet");
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch("CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(reader.fts_rebuild_status(), None, "no row is quiet");
        connection
            .execute(
                "INSERT INTO state_meta(key, value) VALUES('fts_rebuild_high_water', '0')",
                [],
            )
            .unwrap();
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(
            reader.fts_rebuild_status(),
            None,
            "zero high-water is quiet"
        );
        connection
            .execute(
                "UPDATE state_meta SET value = '200' WHERE key = 'fts_rebuild_high_water'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO state_meta(key, value) VALUES('fts_rebuild_progress', '50')",
                [],
            )
            .unwrap();
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(
            reader.fts_rebuild_status(),
            Some(RebuildStatus {
                total: 200,
                indexed: 50,
                percent: 25
            })
        );
        connection
            .execute(
                "UPDATE state_meta SET value = '999' WHERE key = 'fts_rebuild_progress'",
                [],
            )
            .unwrap();
        let reader = SessionReader::open(temporary.path()).unwrap().unwrap();
        assert_eq!(
            reader.fts_rebuild_status().map(|status| status.percent),
            Some(100)
        );
    }
}
