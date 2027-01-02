//! Session-resource CRUD, listing, messages and fork over the Rust profile session schema.
//!
//! Backs the `/api/sessions` routes. Unlike [`crate::SessionReader`] (read-only search) this
//! module writes to the profile `sessions.sqlite3` under `BEGIN IMMEDIATE`, mirrors the pinned
//! API server's title/retirement rules where the Rust schema permits it, and keeps the public
//! session/message projections free of prompts and model connection snapshots.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::{AdapterError, connect, initialize_session_schema};

/// Upstream `MAX_TITLE_LENGTH`.
pub const MAX_TITLE_LENGTH: usize = 100;
/// Upstream `_MAX_SESSION_HEADER_LEN`.
pub const MAX_SESSION_ID_CHARS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionResourceError {
    NotFound,
    Exists(String),
    Deleted(String),
    TitleConflict(String, String),
    InvalidTitle(String),
    Invalid(String),
    Store(String),
}

impl std::fmt::Display for SessionResourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("session was not found"),
            Self::Exists(id) => write!(f, "Session already exists: {id}"),
            Self::Deleted(id) => {
                write!(f, "Session was deleted; its id cannot be reused: {id}")
            }
            Self::TitleConflict(title, holder) => {
                write!(f, "Title '{title}' is already in use by session {holder}")
            }
            Self::InvalidTitle(message) => f.write_str(message),
            Self::Invalid(message) => f.write_str(message),
            Self::Store(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SessionResourceError {}

impl From<rusqlite::Error> for SessionResourceError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.to_string())
    }
}

impl From<io::Error> for SessionResourceError {
    fn from(error: io::Error) -> Self {
        Self::Store(error.to_string())
    }
}

impl From<AdapterError> for SessionResourceError {
    fn from(error: AdapterError) -> Self {
        Self::Store(error.to_string())
    }
}

type Result<T> = std::result::Result<T, SessionResourceError>;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn store_connection(root: &Path) -> Result<Connection> {
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    let db_path = root.join("sessions.sqlite3");
    let mut connection = connect(&db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_tombstones (
            session_id TEXT PRIMARY KEY NOT NULL,
            retired_at REAL NOT NULL
        );",
    )?;
    transaction.commit()?;
    Ok(connection)
}

fn read_connection(root: &Path) -> Result<Option<Connection>> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(None);
    }
    Ok(Some(store_connection(root)?))
}

/// Client-safe session row, plus the server-side fields the routes inspect.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiSession {
    pub id: String,
    pub source: Option<String>,
    pub user_id: Option<String>,
    pub model: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub end_reason: Option<String>,
    pub message_count: i64,
    pub tool_call_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub estimated_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub api_call_count: i64,
    pub parent_session_id: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub hidden: bool,
    pub last_active: f64,
    pub preview: Option<String>,
    pub lineage_root_id: Option<String>,
    pub model_config: Option<String>,
    pub system_prompt: Option<String>,
}

impl ApiSession {
    pub fn has_system_prompt(&self) -> bool {
        self.system_prompt
            .as_deref()
            .is_some_and(|prompt| !prompt.is_empty())
    }

    pub fn has_model_config(&self) -> bool {
        self.model_config
            .as_deref()
            .is_some_and(|config| !config.trim().is_empty())
    }

    pub fn is_internal_child(&self) -> bool {
        self.model_config
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .is_some_and(|value| {
                value.as_object().is_some_and(|object| {
                    object.get("_delegate_from").is_some_and(|v| !v.is_null())
                })
            })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "source": self.source,
            "user_id": self.user_id,
            "model": self.model,
            "title": self.title,
            "started_at": self.started_at,
            "ended_at": self.ended_at,
            "end_reason": self.end_reason,
            "message_count": self.message_count,
            "tool_call_count": self.tool_call_count,
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_read_tokens": self.cache_read_tokens,
            "cache_write_tokens": self.cache_write_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "estimated_cost_usd": self.estimated_cost_usd,
            "actual_cost_usd": self.actual_cost_usd,
            "api_call_count": self.api_call_count,
            "parent_session_id": self.parent_session_id,
            "last_active": self.last_active,
            "preview": self.preview,
            "_lineage_root_id": self.lineage_root_id,
            "pinned": self.pinned,
            "archived": self.archived,
            "hidden": self.hidden,
            "has_system_prompt": self.has_system_prompt(),
            "has_model_config": self.has_model_config(),
            "is_internal_child": self.is_internal_child(),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionListQuery {
    pub limit: usize,
    pub offset: usize,
    pub source: Option<String>,
    pub title: Option<String>,
    pub include_children: bool,
    pub include_hidden: bool,
}

#[derive(Clone, Debug)]
pub struct SessionPage {
    pub sessions: Vec<ApiSession>,
    pub has_more: bool,
}

type SessionMetaTriple = (Option<String>, Option<String>, Option<String>);

fn metadata_by_id(connection: &Connection, id: &str) -> Result<Option<SessionMetaTriple>> {
    Ok(connection
        .query_row(
            "SELECT parent_session_id, end_reason, model_config FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?)
}

fn is_explicit_fork(model_config: Option<&str>, parent_id: Option<&str>) -> bool {
    let Some(config) = model_config.and_then(|raw| serde_json::from_str::<Value>(raw).ok()) else {
        return false;
    };
    let Some(object) = config.as_object() else {
        return false;
    };
    ["_branched_from", "_delegate_from", "_reset_from"]
        .iter()
        .any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|marker| match parent_id {
                    Some(parent) => marker == parent,
                    None => true,
                })
        })
}

fn compression_chain(connection: &Connection, id: &str) -> Result<Vec<String>> {
    let mut chain = vec![id.to_owned()];
    let mut current = id.to_owned();
    let mut seen = std::collections::HashSet::from([current.clone()]);
    while let Some((parent, end_reason, model_config)) = metadata_by_id(connection, &current)? {
        let Some(parent) = parent.filter(|parent| !parent.is_empty()) else {
            break;
        };
        if is_explicit_fork(model_config.as_deref(), Some(&parent)) {
            break;
        }
        let Some((_, parent_reason, _)) = metadata_by_id(connection, &parent)? else {
            break;
        };
        if parent_reason.as_deref() != Some("compression") || !seen.insert(parent.clone()) {
            break;
        }
        let _ = end_reason;
        chain.push(parent.clone());
        current = parent;
    }
    chain.reverse();
    Ok(chain)
}

fn lineage_root(connection: &Connection, id: &str) -> Option<String> {
    let chain = compression_chain(connection, id).ok()?;
    chain.first().cloned()
}

fn flatten_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .map(str::to_owned)
                    .or_else(|| part.get("text").and_then(Value::as_str).map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn first_user_preview(connection: &Connection, id: &str) -> Result<Option<String>> {
    let mut statement = connection.prepare(
        "SELECT payload FROM messages WHERE session_id = ?1 \
         AND (active IS NULL OR active != 0) ORDER BY sequence ASC",
    )?;
    let payloads = statement
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for payload in payloads {
        let Ok(value) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if value.get("role").and_then(Value::as_str) == Some("user") {
            let text = flatten_content(value.get("content").unwrap_or(&Value::Null));
            if !text.is_empty() {
                let short: String = text.chars().take(200).collect();
                return Ok(Some(short));
            }
        }
    }
    Ok(None)
}

const SESSION_COLUMNS: &str = "session_id, source, user_id, model, title, started_at, ended_at, \
    end_reason, message_count, tool_call_count, input_tokens, output_tokens, cache_read_tokens, \
    cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, api_call_count, \
    parent_session_id, pinned, archived, hidden, last_activity_at, model_config, system_prompt";

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiSession> {
    let id: String = row.get(0)?;
    let started_at: Option<f64> = row.get(5)?;
    let ended_at: Option<f64> = row.get(6)?;
    let last_activity_at: Option<f64> = row.get(22)?;
    let last_active = last_activity_at.or(ended_at).or(started_at).unwrap_or(0.0);
    Ok(ApiSession {
        id,
        source: row.get(1)?,
        user_id: row.get(2)?,
        model: row.get(3)?,
        title: row.get(4)?,
        started_at,
        ended_at,
        end_reason: row.get(7)?,
        message_count: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
        tool_call_count: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
        input_tokens: row.get::<_, Option<i64>>(10)?.unwrap_or(0),
        output_tokens: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
        cache_read_tokens: row.get::<_, Option<i64>>(12)?.unwrap_or(0),
        cache_write_tokens: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
        reasoning_tokens: row.get::<_, Option<i64>>(14)?.unwrap_or(0),
        estimated_cost_usd: row.get(15)?,
        actual_cost_usd: row.get(16)?,
        api_call_count: row.get::<_, Option<i64>>(17)?.unwrap_or(0),
        parent_session_id: row.get(18)?,
        pinned: row.get::<_, Option<i64>>(19)?.unwrap_or(0) != 0,
        archived: row.get::<_, Option<i64>>(20)?.unwrap_or(0) != 0,
        hidden: row.get::<_, Option<i64>>(21)?.unwrap_or(0) != 0,
        last_active,
        preview: None,
        lineage_root_id: None,
        model_config: row.get(23)?,
        system_prompt: row.get(24)?,
    })
}

pub(crate) fn load_session(connection: &Connection, id: &str) -> Result<Option<ApiSession>> {
    let mut session = connection
        .query_row(
            &format!("SELECT {SESSION_COLUMNS} FROM session_metadata WHERE session_id = ?1"),
            [id],
            session_from_row,
        )
        .optional()?;
    if let Some(session) = &mut session {
        session.preview = first_user_preview(connection, id)?;
        session.lineage_root_id = lineage_root(connection, id);
    }
    Ok(session)
}

/// `GET /api/sessions`.
pub fn list_sessions_api(root: &Path, query: &SessionListQuery) -> Result<SessionPage> {
    let Some(connection) = read_connection(root)? else {
        return Ok(SessionPage {
            sessions: Vec::new(),
            has_more: false,
        });
    };
    if query.limit == 0 {
        return Ok(SessionPage {
            sessions: Vec::new(),
            has_more: false,
        });
    }
    let mut statement = connection.prepare(&format!(
        "SELECT {SESSION_COLUMNS} FROM session_metadata ORDER BY \
         COALESCE(last_activity_at, ended_at, started_at, 0) DESC, session_id ASC"
    ))?;
    let mut rows = statement
        .query_map([], session_from_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.retain(|session| {
        if !query.include_hidden && session.hidden {
            return false;
        }
        if !query.include_children && session.is_internal_child() {
            return false;
        }
        if let Some(source) = query.source.as_deref()
            && session.source.as_deref() != Some(source)
        {
            return false;
        }
        if let Some(title) = query.title.as_deref()
            && session.title.as_deref().map(str::trim) != Some(title)
        {
            return false;
        }
        true
    });
    for session in &mut rows {
        session.preview = first_user_preview(&connection, &session.id)?;
        session.lineage_root_id = lineage_root(&connection, &session.id);
    }
    let pinned: Vec<ApiSession> = rows
        .iter()
        .filter(|session| session.pinned)
        .cloned()
        .collect();
    let unpinned: Vec<ApiSession> = rows.into_iter().filter(|session| !session.pinned).collect();
    let mut sessions: Vec<ApiSession> = unpinned
        .iter()
        .skip(query.offset)
        .take(query.limit)
        .cloned()
        .collect();
    let has_more = unpinned.len() > query.offset.saturating_add(query.limit);
    // Pinned rows are back-filled past the recency window without consuming it, matching
    // upstream's include_pinned=True listing.
    for pinned_session in pinned {
        if !sessions
            .iter()
            .any(|session| session.id == pinned_session.id)
        {
            sessions.push(pinned_session);
        }
    }
    for session in &mut sessions {
        session.preview = first_user_preview(&connection, &session.id)?;
        session.lineage_root_id = lineage_root(&connection, &session.id);
    }
    Ok(SessionPage { sessions, has_more })
}

/// Exact-title lookup used by the `?title=` listing route.
pub fn session_by_title(
    root: &Path,
    title: &str,
    include_hidden: bool,
) -> Result<Option<ApiSession>> {
    let Some(connection) = read_connection(root)? else {
        return Ok(None);
    };
    let mut statement = connection.prepare(&format!(
        "SELECT {SESSION_COLUMNS} FROM session_metadata WHERE title = ?1 LIMIT 1"
    ))?;
    let found = statement.query_row([title], session_from_row).optional()?;
    if let Some(session) = found {
        if session.hidden && !include_hidden {
            return Ok(None);
        }
        return Ok(Some(session));
    }
    Ok(None)
}

/// `GET /api/sessions/{id}`.
pub fn get_session_api(root: &Path, id: &str) -> Result<Option<ApiSession>> {
    let Some(connection) = read_connection(root)? else {
        return Ok(None);
    };
    load_session(&connection, id)
}

/// Stored workspace cwd for a session (`session_metadata.cwd`), trimmed; `None` when the store
/// or row is absent or the column is blank. Used to pin project-local skill discovery to the
/// session workspace instead of the gateway process cwd.
pub fn session_stored_cwd(root: &Path, id: &str) -> Result<Option<String>> {
    let Some(connection) = read_connection(root)? else {
        return Ok(None);
    };
    let cwd: Option<String> = connection
        .query_row(
            "SELECT NULLIF(TRIM(cwd), '') FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(cwd)
}

pub fn session_tombstoned(root: &Path, id: &str) -> Result<bool> {
    let Some(connection) = read_connection(root)? else {
        return Ok(false);
    };
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_tombstones WHERE session_id = ?1)",
        [id],
        |row| row.get(0),
    )?)
}

/// Remove the retired-id fence (used by explicit housekeeping/tests, not the API routes).
pub fn clear_session_tombstone(root: &Path, id: &str) -> Result<bool> {
    let connection = store_connection(root)?;
    Ok(connection.execute("DELETE FROM session_tombstones WHERE session_id = ?1", [id])? > 0)
}

/// Upstream `sanitize_title`: strip ASCII controls/invisible chars, collapse whitespace, cap length.
pub fn sanitize_title(title: &str) -> Result<Option<String>> {
    let mut cleaned = String::with_capacity(title.len());
    for ch in title.chars() {
        let code = ch as u32;
        let invisible = matches!(code, 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x2069 | 0xfeff | 0xfffc | 0xfff9..=0xfffb);
        let control = matches!(code, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f);
        if invisible || control {
            continue;
        }
        cleaned.push(ch);
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Ok(None);
    }
    if collapsed.chars().count() > MAX_TITLE_LENGTH {
        return Err(SessionResourceError::InvalidTitle(format!(
            "Title too long ({} chars, max {MAX_TITLE_LENGTH})",
            collapsed.chars().count()
        )));
    }
    Ok(Some(collapsed))
}

pub(crate) fn resolve_title_conflict(
    connection: &Connection,
    session_id: &str,
    title: &str,
) -> Result<()> {
    let conflict: Option<(String, Option<String>, i64, i64, i64, i64)> = connection
        .query_row(
            "SELECT session_id, end_reason, COALESCE(message_count, 0), COALESCE(archived, 0), \
             COALESCE(hidden, 0), \
             (SELECT EXISTS(SELECT 1 FROM messages WHERE messages.session_id = session_metadata.session_id)) \
             FROM session_metadata WHERE title = ?1 AND session_id != ?2 LIMIT 1",
            params![title, session_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((holder, end_reason, message_count, archived, hidden, has_messages)) = conflict else {
        return Ok(());
    };
    let ghost = message_count == 0
        && end_reason.is_some()
        && end_reason.as_deref() != Some("compression")
        && archived == 0
        && hidden == 0
        && has_messages == 0;
    if ghost {
        connection.execute(
            "UPDATE session_metadata SET title = NULL, title_source = NULL WHERE session_id = ?1",
            [holder],
        )?;
        return Ok(());
    }
    Err(SessionResourceError::TitleConflict(
        title.to_owned(),
        holder,
    ))
}

fn strict_session_id(id: &str) -> Result<()> {
    let bytes = id.as_bytes();
    let drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if id.is_empty() || id.chars().count() > MAX_SESSION_ID_CHARS {
        return Err(SessionResourceError::Invalid(if id.is_empty() {
            "Invalid session ID".to_owned()
        } else {
            "Session ID too long".to_owned()
        }));
    }
    if bytes.iter().any(|byte| byte.is_ascii_control())
        || id.contains("..")
        || id.contains(['/', '\\'])
        || drive_prefix
    {
        return Err(SessionResourceError::Invalid(
            "Invalid session ID".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct NewSession {
    pub id: Option<String>,
    pub source: String,
    pub title: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub model_config: Option<String>,
    pub hidden: bool,
    pub parent_session_id: Option<String>,
}

/// `POST /api/sessions`.
pub fn create_session_api(root: &Path, input: NewSession) -> Result<ApiSession> {
    let id = match input.id {
        Some(id) => id,
        None => format!(
            "api_{}_{}",
            now() as i64,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ),
    };
    strict_session_id(&id)?;
    let title = match input.title.as_deref() {
        Some(title) => sanitize_title(title)?,
        None => None,
    };
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    if transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1) \
         OR EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        [&id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(SessionResourceError::Exists(id));
    }
    if transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_tombstones WHERE session_id = ?1)",
        [&id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(SessionResourceError::Deleted(id));
    }
    if let Some(title) = title.as_deref() {
        resolve_title_conflict(&transaction, &id, title)?;
    }
    let started = now();
    transaction.execute(
        "INSERT INTO session_metadata(session_id, source, parent_session_id, started_at, title, \
         model, model_config, system_prompt, hidden, message_count, tool_call_count) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0)",
        params![
            &id,
            &input.source,
            input.parent_session_id,
            started,
            title,
            input.model,
            input.model_config,
            input.system_prompt,
            if input.hidden { 1 } else { 0 },
        ],
    )?;
    let session = load_session(&transaction, &id)?.ok_or(SessionResourceError::NotFound)?;
    transaction.commit()?;
    Ok(session)
}

/// Platform routing identity recorded for a gateway session. Shared session keys are persisted on
/// the session row so API/dashboard and messaging surfaces can attribute interchangeable routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatewaySessionIdentity {
    pub session_key: String,
    pub platform: String,
    pub chat_id: String,
    pub chat_type: String,
    pub thread_id: Option<String>,
    pub user_id: Option<String>,
    pub profile: Option<String>,
}

/// Record (or refresh) the gateway route identity on `session_metadata`. Existing source/title/
/// model fields are preserved; routing columns are updated idempotently.
pub fn record_gateway_session_identity(
    root: &Path,
    session_id: &str,
    identity: &GatewaySessionIdentity,
) -> Result<()> {
    strict_session_id(session_id)?;
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let now = now();
    transaction.execute(
        "INSERT INTO session_metadata(session_id, source, started_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(session_id) DO NOTHING",
        params![session_id, identity.platform, now],
    )?;
    transaction.execute(
        "UPDATE session_metadata SET \
         source = COALESCE(NULLIF(source, ''), ?2), \
         session_key = ?3, chat_id = ?4, chat_type = ?5, thread_id = ?6, user_id = COALESCE(?7, user_id), \
         profile_name = COALESCE(?8, profile_name), last_activity_at = ?9 \
         WHERE session_id = ?1",
        params![
            session_id,
            identity.platform,
            identity.session_key,
            identity.chat_id,
            identity.chat_type,
            identity.thread_id,
            identity.user_id,
            identity.profile,
            now,
        ],
    )?;
    transaction.commit()?;
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct SessionPatch {
    pub title: Option<Option<String>>,
    pub end_reason: Option<String>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub hidden: Option<bool>,
    pub read: Option<bool>,
}

/// Reopen a session row ended by a previous adapter process (ACP `session/load`/`session/resume`):
/// clears the durable end stamp so ended-session maintenance does not treat it as closed.
pub fn reopen_session(root: &Path, id: &str) -> Result<()> {
    let connection = store_connection(root)?;
    connection.execute(
        "UPDATE session_metadata SET ended_at = NULL, end_reason = NULL WHERE session_id = ?1",
        [id],
    )?;
    Ok(())
}

/// `PATCH /api/sessions/{id}`.
pub fn patch_session_api(root: &Path, id: &str, patch: SessionPatch) -> Result<ApiSession> {
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let existing = load_session(&transaction, id)?.ok_or(SessionResourceError::NotFound)?;
    let existing_title = existing.title.clone();
    let title = match patch.title {
        Some(Some(title)) => sanitize_title(&title)?,
        Some(None) => None,
        None => existing.title,
    };
    if let Some(title) = title.as_deref()
        && Some(title) != existing_title.as_deref()
    {
        resolve_title_conflict(&transaction, id, title)?;
    }
    let archived = patch.archived.unwrap_or(existing.archived);
    let mut hidden = patch.hidden.unwrap_or(existing.hidden);
    let pinned = patch.pinned.unwrap_or(existing.pinned);
    // Upstream sets pinned last: a pin clears hidden in the same request.
    if patch.pinned == Some(true) {
        hidden = false;
    }
    let ended_at_update = match patch.end_reason.as_deref() {
        Some(reason) if !reason.trim().is_empty() => Some(now()),
        _ => None,
    };
    let end_reason = match patch.end_reason {
        Some(reason) if !reason.trim().is_empty() => Some(reason),
        _ => existing.end_reason,
    };
    let last_read_update = patch.read.map(|read| if read { Some(now()) } else { None });
    transaction.execute(
        "UPDATE session_metadata SET title = ?2, archived = ?3, hidden = ?4, pinned = ?5, \
         end_reason = ?6, ended_at = COALESCE(?7, ended_at), last_read_at = CASE WHEN ?8 THEN ?9 ELSE last_read_at END \
         WHERE session_id = ?1",
        params![
            id,
            title,
            if archived { 1 } else { 0 },
            if hidden { 1 } else { 0 },
            if pinned { 1 } else { 0 },
            end_reason,
            ended_at_update,
            last_read_update.is_some(),
            last_read_update.flatten(),
        ],
    )?;
    let session = load_session(&transaction, id)?.ok_or(SessionResourceError::NotFound)?;
    transaction.commit()?;
    Ok(session)
}

/// `DELETE /api/sessions/{id}`: hard delete rows and publish the retirement fence.
pub fn delete_session_api(root: &Path, id: &str) -> Result<bool> {
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let exists = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1) \
         OR EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        [id],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Ok(false);
    }
    for table in [
        "messages",
        "compactions",
        "compaction_guards",
        "started_tools",
        "session_metadata",
        "session_model_usage",
    ] {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if exists {
            transaction.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [id])?;
        }
    }
    transaction.execute(
        "UPDATE session_metadata SET parent_session_id = NULL WHERE parent_session_id = ?1",
        [id],
    )?;
    transaction.execute(
        "INSERT INTO session_tombstones(session_id, retired_at) VALUES (?1, ?2) \
         ON CONFLICT(session_id) DO UPDATE SET retired_at = excluded.retired_at",
        params![id, now()],
    )?;
    transaction.commit()?;
    Ok(true)
}

#[derive(Clone, Debug, Default)]
pub struct ForkSession {
    pub id: Option<String>,
    pub title: Option<String>,
}

/// `POST /api/sessions/{id}/fork`.
pub fn fork_session_api(root: &Path, source_id: &str, input: ForkSession) -> Result<ApiSession> {
    let fork_id = match input.id {
        Some(id) => id,
        None => format!(
            "api_{}_{}",
            now() as i64,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ),
    };
    strict_session_id(&fork_id)?;
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let source = load_session(&transaction, source_id)?.ok_or(SessionResourceError::NotFound)?;
    let fork_exists = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1) \
         OR EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        [&fork_id],
        |row| row.get::<_, bool>(0),
    )?;
    if fork_exists {
        return Err(SessionResourceError::Exists(fork_id));
    }
    if transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_tombstones WHERE session_id = ?1)",
        [&fork_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(SessionResourceError::Deleted(fork_id));
    }
    let title = match input.title {
        Some(title) => sanitize_title(&title)?,
        None => {
            let base = source
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or("fork");
            let base = format!("{base} fork");
            let mut candidate = base.clone();
            let mut attempt = 2;
            while transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE title = ?1)",
                [&candidate],
                |row| row.get::<_, bool>(0),
            )? {
                candidate = format!("{base} {attempt}");
                attempt += 1;
            }
            sanitize_title(&candidate)?
        }
    };
    if let Some(title) = title.as_deref() {
        resolve_title_conflict(&transaction, &fork_id, title)?;
    }
    let now_ts = now();
    let model_config = json!({"_branched_from": source_id}).to_string();
    transaction.execute(
        "INSERT INTO session_metadata(session_id, source, parent_session_id, started_at, title, \
         model, model_config, system_prompt, message_count, tool_call_count, input_tokens, \
         output_tokens) VALUES (?1, 'api_server', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            &fork_id,
            source_id,
            now_ts,
            title,
            source.model,
            model_config,
            source.system_prompt,
            source.message_count,
            source.tool_call_count,
            source.input_tokens,
            source.output_tokens,
        ],
    )?;
    // Copy the source's active transcript rows, preserving extra columns when present.
    let message_columns: Vec<String> = transaction
        .prepare("PRAGMA table_info(messages)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let copy_cols: Vec<String> = message_columns
        .into_iter()
        .filter(|column| !matches!(column.as_str(), "sequence" | "session_id" | "message_uid"))
        .collect();
    if !copy_cols.is_empty() {
        let active_filter = if copy_cols.iter().any(|column| column == "active") {
            " AND (active IS NULL OR active != 0)"
        } else {
            ""
        };
        let cols = copy_cols
            .iter()
            .map(|column| format!("\"{}\"", column.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "INSERT INTO messages(session_id, {cols}) SELECT ?1, {cols} FROM messages \
             WHERE session_id = ?2{active_filter} ORDER BY sequence ASC"
        );
        transaction.execute(&sql, params![&fork_id, source_id])?;
    }
    transaction.execute(
        "UPDATE session_metadata SET end_reason = 'branched', ended_at = ?2 WHERE session_id = ?1",
        params![source_id, now_ts],
    )?;
    let fork = load_session(&transaction, &fork_id)?.ok_or(SessionResourceError::NotFound)?;
    transaction.commit()?;
    Ok(fork)
}

#[derive(Clone, Debug, Default)]
pub struct LockUpdate {
    pub model: Option<String>,
    pub browser_model_lock: Option<Value>,
}

/// Persist a confirmed Browser model lock on an existing session (merge into `model_config`).
pub fn set_session_lock_api(root: &Path, id: &str, lock: LockUpdate) -> Result<ApiSession> {
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let existing = load_session(&transaction, id)?.ok_or(SessionResourceError::NotFound)?;
    let mut config = existing
        .model_config
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(lock) = lock.browser_model_lock {
        config.insert("browser_model_lock".to_owned(), lock);
    }
    let model_config = (!config.is_empty()).then(|| Value::Object(config).to_string());
    transaction.execute(
        "UPDATE session_metadata SET model = COALESCE(?2, model), model_config = ?3 WHERE session_id = ?1",
        params![id, lock.model, model_config],
    )?;
    let session = load_session(&transaction, id)?.ok_or(SessionResourceError::NotFound)?;
    transaction.commit()?;
    Ok(session)
}

#[derive(Clone, Debug)]
pub struct MessagePage {
    pub session_id: String,
    pub messages: Vec<Value>,
    pub limit: usize,
    pub offset: usize,
    pub order: String,
}

fn normalize_tool_calls(value: &Value) -> Option<Value> {
    let calls = value.as_array()?;
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        if call.get("function").is_some() {
            out.push(call.clone());
            continue;
        }
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let arguments = match call.get("arguments") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "null".to_owned(),
        };
        out.push(json!({
            "id": id,
            "type": "function",
            "function": {"name": name, "arguments": arguments}
        }));
    }
    Some(Value::Array(out))
}

fn message_to_client(
    rowid: i64,
    session_id: &str,
    payload: &str,
    tool_names: &mut std::collections::HashMap<String, String>,
) -> Value {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return json!({"id": rowid, "session_id": session_id, "role": "", "content": ""});
    };
    let raw_role = value.get("role").and_then(Value::as_str).unwrap_or("");
    let (role, content, tool_calls, tool_call_id, reasoning) = match raw_role {
        "assistant_tool_calls" => {
            let calls = value
                .get("calls")
                .and_then(normalize_tool_calls)
                .unwrap_or(Value::Null);
            let content = value.get("content").cloned().unwrap_or(Value::Null);
            let reasoning = collect_reasoning(&value);
            (
                "assistant".to_owned(),
                content,
                Some(calls),
                None,
                reasoning,
            )
        }
        _ => {
            let mut tool_calls = value
                .get("tool_calls")
                .filter(|calls| calls.as_array().is_some_and(|calls| !calls.is_empty()))
                .and_then(normalize_tool_calls);
            if raw_role == "assistant"
                && let Some(Value::Array(calls)) = tool_calls.as_mut()
            {
                // no-op, calls already normalized
                let _ = calls;
            }
            let tool_call_id = value
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let reasoning = collect_reasoning(&value);
            (
                raw_role.to_owned(),
                value.get("content").cloned().unwrap_or(Value::Null),
                tool_calls.take(),
                tool_call_id,
                reasoning,
            )
        }
    };
    let mut message = Map::new();
    message.insert("id".to_owned(), json!(rowid));
    message.insert("session_id".to_owned(), json!(session_id));
    message.insert("role".to_owned(), json!(role));
    message.insert("content".to_owned(), content);
    if let Some(calls) = tool_calls {
        if let Some(items) = calls.as_array() {
            for call in items {
                if let (Some(id), Some(name)) = (
                    call.get("id").and_then(Value::as_str),
                    call.pointer("/function/name").and_then(Value::as_str),
                ) {
                    tool_names.insert(id.to_owned(), name.to_owned());
                }
            }
        }
        message.insert("tool_calls".to_owned(), calls);
    }
    if let Some(tool_call_id) = &tool_call_id {
        message.insert("tool_call_id".to_owned(), json!(tool_call_id));
        if let Some(name) = tool_names.get(tool_call_id) {
            message.insert("tool_name".to_owned(), json!(name));
        }
    }
    if let Some(reasoning) = reasoning {
        message.insert("reasoning".to_owned(), json!(reasoning));
    }
    if let Some(timestamp) = value.get("timestamp").and_then(Value::as_f64) {
        message.insert("timestamp".to_owned(), json!(timestamp));
    }
    if let Some(finish_reason) = value.get("finish_reason").and_then(Value::as_str) {
        message.insert("finish_reason".to_owned(), json!(finish_reason));
    }
    if let Some(display_kind) = value.get("display_kind").and_then(Value::as_str) {
        message.insert("display_kind".to_owned(), json!(display_kind));
    }
    Value::Object(message)
}

fn collect_reasoning(value: &Value) -> Option<String> {
    if let Some(text) = value.get("reasoning_content").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    match value.get("reasoning") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(items)) if !items.is_empty() => Some(
            items
                .iter()
                .filter_map(|item| {
                    item.as_str().map(str::to_owned).or_else(|| {
                        item.get("text")
                            .or_else(|| item.get("summary"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// `GET /api/sessions/{id}/messages` transcript read over active rows (compression lineage
/// root→tip when the session is a continuation).
pub fn session_messages_api(
    root: &Path,
    session_id: &str,
    limit: usize,
    offset: usize,
    order: Option<&str>,
    include_compacted: bool,
    latest_default: bool,
) -> Result<MessagePage> {
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let exists = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1) \
         OR EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
        [session_id],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Err(SessionResourceError::NotFound);
    }
    let chain = compression_chain(&transaction, session_id)?;
    let message_columns: Vec<String> = transaction
        .prepare("PRAGMA table_info(messages)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let has_timestamp = message_columns.iter().any(|column| column == "timestamp");
    let has_active = message_columns.iter().any(|column| column == "active");
    let mut rows: Vec<(i64, String, String, Option<f64>)> = Vec::new();
    for segment in chain {
        let sql = format!(
            "SELECT rowid, session_id, payload, {} FROM messages WHERE session_id = ?1{} ORDER BY sequence ASC",
            if has_timestamp { "timestamp" } else { "NULL" },
            if !include_compacted && has_active {
                " AND (active IS NULL OR active != 0)"
            } else {
                ""
            }
        );
        let mut statement = transaction.prepare(&sql)?;
        let segment_rows = statement
            .query_map([&segment], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (rowid, sid, payload, _timestamp) in segment_rows {
            rows.push((rowid, sid, payload, _timestamp));
        }
    }
    let order_text = order.unwrap_or(if latest_default { "latest" } else { "oldest" });
    let selected: Vec<_> = if order_text == "latest" {
        let end = rows.len().saturating_sub(offset);
        let start = end.saturating_sub(limit);
        rows[start..end].to_vec()
    } else {
        rows.into_iter().skip(offset).take(limit).collect()
    };
    let mut tool_names = std::collections::HashMap::new();
    let messages = selected
        .into_iter()
        .map(|(rowid, sid, payload, _)| message_to_client(rowid, &sid, &payload, &mut tool_names))
        .collect();
    transaction.commit()?;
    Ok(MessagePage {
        session_id: session_id.to_owned(),
        messages,
        limit,
        offset,
        order: order_text.to_owned(),
    })
}

/// Load a session's stored active OpenAI-shaped messages for `/api/sessions/{id}/chat` history.
pub fn session_history_messages(root: &Path, session_id: &str) -> Result<Vec<Value>> {
    let Some(connection) = read_connection(root)? else {
        return Ok(Vec::new());
    };
    let chain = compression_chain(&connection, session_id)?;
    let mut out = Vec::new();
    for segment in chain {
        let mut statement = connection.prepare(
            "SELECT payload FROM messages WHERE session_id = ?1 \
             AND (active IS NULL OR active != 0) ORDER BY sequence ASC",
        )?;
        let payloads = statement
            .query_map([&segment], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for payload in payloads {
            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                out.push(value);
            }
        }
    }
    Ok(out)
}

/// Read a session's `model_config` JSON object (for the browser model lock).
pub fn session_model_config(root: &Path, id: &str) -> Result<Option<Value>> {
    let Some(session) = get_session_api(root, id)? else {
        return Ok(None);
    };
    Ok(session
        .model_config
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_object))
}

/// Session ids whose `model_config` JSON object carries `key` (non-null), newest first.
pub fn session_ids_with_model_config_key(root: &Path, key: &str) -> Result<Vec<String>> {
    let Some(connection) = read_connection(root)? else {
        return Ok(Vec::new());
    };
    let path = format!("$.{key}");
    let mut statement = connection.prepare(
        "SELECT session_id FROM session_metadata \
         WHERE json_valid(model_config) AND json_extract(model_config, ?1) IS NOT NULL \
         ORDER BY COALESCE(started_at, 0) DESC, session_id DESC",
    )?;
    let rows = statement.query_map([path], |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

/// Merge top-level keys into an existing session's `model_config` JSON object.
///
/// Missing rows are left untouched (empty editor/session drafts stay ephemeral until a turn writes
/// history). Callers own their namespaced section; existing keys are preserved.
pub fn merge_session_model_config(root: &Path, id: &str, patch: &Map<String, Value>) -> Result<()> {
    strict_session_id(id)?;
    let connection = store_connection(root)?;
    let transaction = connection.unchecked_transaction()?;
    let stored: Option<Option<String>> = transaction
        .query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let mut config = match stored.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (key, value) in patch {
        config.insert(key.clone(), value.clone());
    }
    transaction.execute(
        "UPDATE session_metadata SET model_config = ?2 WHERE session_id = ?1",
        params![id, Value::Object(config).to_string()],
    )?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn create_patch_list_delete_and_tombstone_round_trip() {
        let directory = temp_root();
        let root = directory.path();
        let created = create_session_api(
            root,
            NewSession {
                id: Some("sess-1".into()),
                source: "hermes_browser".into(),
                title: Some("  Hello   world  ".into()),
                model: Some("gpt-x".into()),
                system_prompt: Some("prompt".into()),
                ..NewSession::default()
            },
        )
        .unwrap();
        assert_eq!(created.id, "sess-1");
        assert_eq!(created.title.as_deref(), Some("Hello world"));
        assert_eq!(created.source.as_deref(), Some("hermes_browser"));
        assert!(created.has_system_prompt());

        let page = list_sessions_api(
            root,
            &SessionListQuery {
                limit: 50,
                ..SessionListQuery::default()
            },
        )
        .unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert!(!page.sessions[0].is_internal_child());

        let patched = patch_session_api(
            root,
            "sess-1",
            SessionPatch {
                pinned: Some(true),
                hidden: Some(true),
                read: Some(false),
                ..SessionPatch::default()
            },
        )
        .unwrap();
        assert!(patched.pinned);
        assert!(!patched.hidden, "pin clears hidden");
        // Pin then list includes it.
        let page = list_sessions_api(
            root,
            &SessionListQuery {
                limit: 50,
                ..SessionListQuery::default()
            },
        )
        .unwrap();
        assert_eq!(page.sessions.len(), 1);

        assert!(delete_session_api(root, "sess-1").unwrap());
        assert!(get_session_api(root, "sess-1").unwrap().is_none());
        assert!(session_tombstoned(root, "sess-1").unwrap());
        let refused = create_session_api(
            root,
            NewSession {
                id: Some("sess-1".into()),
                source: "api_server".into(),
                ..NewSession::default()
            },
        )
        .unwrap_err();
        assert!(matches!(refused, SessionResourceError::Deleted(_)));
    }

    #[test]
    fn title_conflicts_yield_for_ended_empty_ghosts_only() {
        let directory = temp_root();
        let root = directory.path();
        create_session_api(
            root,
            NewSession {
                id: Some("holder".into()),
                source: "desktop".into(),
                title: Some("Taken".into()),
                ..NewSession::default()
            },
        )
        .unwrap();
        let conflict = create_session_api(
            root,
            NewSession {
                id: Some("dup".into()),
                source: "api_server".into(),
                title: Some("Taken".into()),
                ..NewSession::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            conflict,
            SessionResourceError::TitleConflict(_, _)
        ));
        assert!(get_session_api(root, "dup").unwrap().is_none());

        // End the empty session: it becomes a ghost and the title transfers.
        patch_session_api(
            root,
            "holder",
            SessionPatch {
                end_reason: Some("user_exit".into()),
                ..SessionPatch::default()
            },
        )
        .unwrap();
        let created = create_session_api(
            root,
            NewSession {
                id: Some("replacement".into()),
                source: "hermes_browser".into(),
                title: Some("Taken".into()),
                ..NewSession::default()
            },
        )
        .unwrap();
        assert_eq!(created.title.as_deref(), Some("Taken"));
        assert!(
            get_session_api(root, "holder")
                .unwrap()
                .unwrap()
                .title
                .is_none()
        );
    }

    #[test]
    fn fork_copies_transcript_and_marks_parent_branched() {
        let directory = temp_root();
        let root = directory.path();
        create_session_api(
            root,
            NewSession {
                id: Some("parent".into()),
                source: "api_server".into(),
                ..NewSession::default()
            },
        )
        .unwrap();
        {
            let connection = store_connection(root).unwrap();
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload) VALUES (?1, ?2)",
                    params!["parent", r#"{"role":"user","content":"hello"}"#],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE session_metadata SET message_count = 1 WHERE session_id = 'parent'",
                    [],
                )
                .unwrap();
        }
        let fork = fork_session_api(
            root,
            "parent",
            ForkSession {
                id: Some("child".into()),
                title: None,
            },
        )
        .unwrap();
        assert_eq!(fork.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(fork.title.as_deref(), Some("fork fork"));
        let parent = get_session_api(root, "parent").unwrap().unwrap();
        assert_eq!(parent.end_reason.as_deref(), Some("branched"));
        let page = session_messages_api(root, "child", 500, 0, None, false, true).unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0]["content"], "hello");
    }

    #[test]
    fn merge_session_model_config_preserves_existing_keys_and_ignores_missing_rows() {
        let directory = temp_root();
        let root = directory.path();
        create_session_api(
            root,
            NewSession {
                id: Some("settings".into()),
                source: "acp".into(),
                model: Some("m".into()),
                model_config: Some(r#"{"cwd":"/work","provider":"openai"}"#.into()),
                ..NewSession::default()
            },
        )
        .unwrap();
        let mut patch = Map::new();
        patch.insert(
            "acp".into(),
            json!({"mode": "accept_edits", "config": {"reasoning_effort": "high"}}),
        );
        merge_session_model_config(root, "settings", &patch).unwrap();
        let stored = session_model_config(root, "settings").unwrap().unwrap();
        assert_eq!(stored["provider"], "openai");
        assert_eq!(stored["cwd"], "/work");
        assert_eq!(stored["acp"]["mode"], "accept_edits");
        assert_eq!(stored["acp"]["config"]["reasoning_effort"], "high");

        merge_session_model_config(root, "missing", &patch).unwrap();
        assert!(get_session_api(root, "missing").unwrap().is_none());
    }
}
