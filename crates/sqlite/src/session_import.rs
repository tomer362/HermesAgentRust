//! Import a pinned Python Hermes SQLite session snapshot into the Rust profile store.
//!
//! Reads the source through one coherent read transaction over an immutable or private
//! WAL copy, validates all selected sessions and their sidecar rows before touching the
//! destination, acquires destination session locks in a deterministic order, and commits every
//! selected session series atomically with its prompt, usage and lineage state.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use hermes_contracts::{Message, SessionId};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use super::{
    AdapterError, SessionMetadata, acquire_lock_file, connect, initialize_session_schema,
    prepare_profile_layout, session_lock_name, sqlite_sidecar,
};

/// Message-level columns preserved from a Python snapshot. Every field is optional.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageMetadata {
    pub timestamp: Option<f64>,
    pub token_count: Option<i64>,
    pub finish_reason: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_content: Option<String>,
    /// JSON text exactly as stored by Python (validated to parse).
    pub reasoning_details: Option<String>,
    /// JSON array text exactly as stored by Python (Responses reasoning items).
    pub codex_reasoning_items: Option<String>,
    /// JSON array text exactly as stored by Python (Responses assistant message items).
    pub codex_message_items: Option<String>,
    /// JSON array text exactly as stored by Python (ordered Anthropic content blocks).
    pub anthropic_content_blocks: Option<String>,
    /// Raw tool result disposition text as stored by Python.
    pub effect_disposition: Option<String>,
    pub platform_message_id: Option<String>,
    pub observed: Option<bool>,
    pub compressed_summary: Option<bool>,
    pub compacted: Option<bool>,
    pub api_content: Option<String>,
    pub display_kind: Option<String>,
    /// JSON text exactly as stored by Python (validated to parse).
    pub display_metadata: Option<String>,
    pub display_identity: Option<Vec<u8>>,
    pub display_order: Option<i64>,
    pub message_uid: Option<String>,
    /// JSON array text exactly as stored by Python.
    pub absorbed_message_uids: Option<String>,
    /// JSON text exactly as stored by Python.
    pub tool_call_uids: Option<String>,
    pub tool_call_uid: Option<String>,
}

/// Type tag of the private reasoning carrier an import stores on assistant messages.
pub const IMPORTED_REASONING_TYPE: &str = "hermes.imported_reasoning";

/// Columns added to the Rust `messages` table after the initial schema: (name, SQL type).
pub(crate) const EXTRA_MESSAGE_COLUMNS: [(&str, &str); 23] = [
    ("timestamp", "REAL"),
    ("token_count", "INTEGER"),
    ("finish_reason", "TEXT"),
    ("reasoning", "TEXT"),
    ("reasoning_content", "TEXT"),
    ("reasoning_details", "TEXT"),
    ("codex_reasoning_items", "TEXT"),
    ("codex_message_items", "TEXT"),
    ("anthropic_content_blocks", "TEXT"),
    ("effect_disposition", "TEXT"),
    ("platform_message_id", "TEXT"),
    ("observed", "INTEGER"),
    ("_compressed_summary", "INTEGER"),
    ("compacted", "INTEGER"),
    ("api_content", "TEXT"),
    ("display_kind", "TEXT"),
    ("display_metadata", "TEXT"),
    ("display_identity", "BLOB"),
    ("display_order", "INTEGER"),
    ("message_uid", "TEXT"),
    ("absorbed_message_uids", "TEXT"),
    ("tool_call_uids", "TEXT"),
    ("tool_call_uid", "TEXT"),
];

/// Python `messages` payload columns beside `content`, in selection order.
#[derive(Clone, Copy)]
enum MessageColumn {
    Text,
    Real,
    Count,
    Signed,
    Flag,
    Json,
    JsonArray,
    Blob,
}

const PYTHON_MESSAGE_COLUMNS: [(&str, MessageColumn); 22] = [
    ("timestamp", MessageColumn::Real),
    ("token_count", MessageColumn::Count),
    ("finish_reason", MessageColumn::Text),
    ("reasoning", MessageColumn::Text),
    ("reasoning_content", MessageColumn::Text),
    ("reasoning_details", MessageColumn::Json),
    ("codex_reasoning_items", MessageColumn::JsonArray),
    ("codex_message_items", MessageColumn::JsonArray),
    ("anthropic_content_blocks", MessageColumn::JsonArray),
    ("platform_message_id", MessageColumn::Text),
    ("observed", MessageColumn::Flag),
    ("_compressed_summary", MessageColumn::Flag),
    ("compacted", MessageColumn::Flag),
    ("api_content", MessageColumn::Text),
    ("display_kind", MessageColumn::Text),
    ("display_metadata", MessageColumn::Json),
    ("display_identity", MessageColumn::Blob),
    ("display_order", MessageColumn::Signed),
    ("message_uid", MessageColumn::Text),
    ("absorbed_message_uids", MessageColumn::JsonArray),
    ("tool_call_uids", MessageColumn::Json),
    ("tool_call_uid", MessageColumn::Text),
];

/// One row of a Python `session_model_usage` breakdown.
#[derive(Clone, Debug, PartialEq)]
struct ImportedUsageRow {
    model: String,
    billing_provider: String,
    billing_base_url: String,
    billing_mode: String,
    task: String,
    api_call_count: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    reasoning_tokens: i64,
    estimated_cost_usd: f64,
    actual_cost_usd: f64,
    cost_status: Option<String>,
    cost_source: Option<String>,
    first_seen: Option<f64>,
    last_seen: Option<f64>,
}

type ImportedSession = (
    SessionId,
    SessionMetadata,
    Vec<Message>,
    Vec<MessageMetadata>,
    Vec<ImportedUsageRow>,
);

/// Columns added to `session_metadata` after the lineage slice: (name, SQL type).
pub(crate) const EXTRA_METADATA_COLUMNS: [(&str, &str); 63] = [
    ("source", "TEXT"),
    ("title", "TEXT"),
    ("model", "TEXT"),
    ("end_reason", "TEXT"),
    ("input_tokens", "INTEGER"),
    ("output_tokens", "INTEGER"),
    ("cache_read_tokens", "INTEGER"),
    ("cache_write_tokens", "INTEGER"),
    ("reasoning_tokens", "INTEGER"),
    ("estimated_cost_usd", "REAL"),
    ("actual_cost_usd", "REAL"),
    ("cost_status", "TEXT"),
    ("cost_source", "TEXT"),
    ("pricing_version", "TEXT"),
    ("billing_provider", "TEXT"),
    ("billing_base_url", "TEXT"),
    ("billing_mode", "TEXT"),
    ("api_call_count", "INTEGER"),
    ("cwd", "TEXT"),
    ("git_branch", "TEXT"),
    ("git_repo_root", "TEXT"),
    ("user_id", "TEXT"),
    ("session_key", "TEXT"),
    ("chat_id", "TEXT"),
    ("chat_type", "TEXT"),
    ("thread_id", "TEXT"),
    ("display_name", "TEXT"),
    ("origin_json", "TEXT"),
    ("message_count", "INTEGER"),
    ("tool_call_count", "INTEGER"),
    ("memory_snapshot", "TEXT"),
    ("system_prompt", "TEXT"),
    ("tool_names", "TEXT"),
    ("model_config", "TEXT"),
    ("archived", "INTEGER NOT NULL DEFAULT 0"),
    ("auto_archived", "INTEGER NOT NULL DEFAULT 0"),
    ("pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("rewind_count", "INTEGER NOT NULL DEFAULT 0"),
    ("created_source", "TEXT"),
    ("expiry_finalized", "INTEGER NOT NULL DEFAULT 0"),
    ("runtime_revision", "INTEGER"),
    ("runtime_generation", "INTEGER"),
    ("git_metadata_generation", "INTEGER"),
    ("title_source", "TEXT"),
    ("last_activity_at", "REAL"),
    ("last_activity_description", "TEXT"),
    ("last_activity_provenance", "TEXT"),
    ("handoff_state", "TEXT"),
    ("handoff_platform", "TEXT"),
    ("handoff_error", "TEXT"),
    ("compression_failure_cooldown_until", "REAL"),
    ("compression_failure_error", "TEXT"),
    ("compression_fallback_streak", "INTEGER"),
    ("compression_ineffective_count", "INTEGER"),
    ("compression_recovery_deadline", "REAL"),
    ("compression_overload_streak", "INTEGER"),
    ("profile_name", "TEXT"),
    ("transport_profile", "TEXT"),
    ("hidden", "INTEGER NOT NULL DEFAULT 0"),
    ("last_read_at", "REAL"),
    ("transcript_revision", "INTEGER"),
    ("prompt_cache_clock", "TEXT"),
    ("system_prompt_hash", "TEXT"),
];

/// Read the pinned Python Hermes SQLite session format without opening it for writes.
/// Accept ordered text messages and fully completed adjacent tool-call batches.
pub fn read_python_session(source: &Path, id: &SessionId) -> Result<Vec<Message>, AdapterError> {
    let mut sessions = read_python_sessions(source, std::slice::from_ref(id))?;
    Ok(sessions.remove(0).1)
}

/// Read explicitly selected Python sessions through one coherent SQLite snapshot.
pub fn read_python_sessions(
    source: &Path,
    ids: &[SessionId],
) -> Result<Vec<(SessionId, Vec<Message>)>, AdapterError> {
    read_python_sessions_with_metadata(source, ids).map(|sessions| {
        sessions
            .into_iter()
            .map(|(id, _metadata, messages, _message_metadata, _usage)| (id, messages))
            .collect()
    })
}

fn read_python_sessions_with_metadata(
    source: &Path,
    ids: &[SessionId],
) -> Result<Vec<ImportedSession>, AdapterError> {
    if ids.is_empty() {
        return Err(io::Error::other("at least one Python session ID is required").into());
    }
    let mut selected = std::collections::HashSet::with_capacity(ids.len());
    if ids.iter().any(|id| !selected.insert(id.as_str())) {
        return Err(io::Error::other("duplicate Python session ID selected").into());
    }
    let source = resolved_snapshot_path(source)?;
    let metadata = fs::symlink_metadata(&source)?;
    if !metadata.is_file() {
        return Err(io::Error::other("Python snapshot must be a regular file").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("Python snapshot cannot have hard links").into());
        }
    }
    let journal = sqlite_sidecar(&source, "-journal");
    if fs::symlink_metadata(&journal).is_ok() {
        return Err(io::Error::other(
            "Python source is not a standalone SQLite snapshot: -journal sidecar exists",
        )
        .into());
    }
    // A WAL-mode store can be read as a coherent snapshot only with its committed WAL frames.
    // Copy the main file and sidecars into an isolated temporary directory and read that copy,
    // so SQLite's WAL recovery never writes the user's source files or directory.
    let snapshot = prepare_python_snapshot(&source)?;
    let readable = snapshot.path();
    let mut connection = if snapshot.copied {
        Connection::open_with_flags(
            readable,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
    } else {
        let uri = immutable_sqlite_uri(readable)?;
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let columns = {
        let mut statement = transaction.prepare("PRAGMA table_info(messages)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>()?
    };
    for required in ["id", "session_id", "role", "content"] {
        if !columns.contains(required) {
            return Err(io::Error::other(format!(
                "unsupported Python snapshot schema: messages.{required} is missing"
            ))
            .into());
        }
    }
    let has_sessions: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
        [],
        |row| row.get(0),
    )?;
    if !has_sessions {
        return Err(io::Error::other(
            "unsupported Python snapshot schema: sessions table is missing",
        )
        .into());
    }
    let session_columns = {
        let mut statement = transaction.prepare("PRAGMA table_info(sessions)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>()?
    };
    if !session_columns.contains("id") {
        return Err(
            io::Error::other("unsupported Python snapshot schema: sessions.id is missing").into(),
        );
    }
    let select = |name: &str| {
        if session_columns.contains(name) {
            name.to_owned()
        } else {
            "NULL".to_owned()
        }
    };
    let selected_columns = PYTHON_SESSION_COLUMNS
        .map(|(name, _)| select(name))
        .join(", ");
    let session_sql = format!("SELECT {selected_columns} FROM sessions WHERE id = ?1");
    let mut session_rows = transaction.prepare(&session_sql)?;
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let raw = session_rows
            .query_row([id.as_str()], |row| {
                (0..PYTHON_SESSION_COLUMNS.len())
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect::<Result<Vec<_>, _>>()
            })
            .optional()?;
        let Some(raw) = raw else {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "Python session was not found").into(),
            );
        };
        selected.push((id.clone(), python_session_metadata(id, raw)?));
    }
    drop(session_rows);
    resolve_python_prompts(&transaction, &mut selected)?;
    let mut usage_by_id = read_python_session_usage(&transaction, ids)?;
    let tool_call_id = if columns.contains("tool_call_id") {
        "tool_call_id"
    } else {
        "NULL"
    };
    let tool_calls = if columns.contains("tool_calls") {
        "tool_calls"
    } else {
        "NULL"
    };
    let tool_name = if columns.contains("tool_name") {
        "tool_name"
    } else {
        "NULL"
    };
    let effect_disposition = if columns.contains("effect_disposition") {
        "effect_disposition"
    } else {
        "NULL"
    };
    let active = if columns.contains("active") {
        "active"
    } else {
        "1"
    };
    let message_metadata_columns = PYTHON_MESSAGE_COLUMNS
        .iter()
        .map(|(name, _)| {
            if columns.contains(*name) {
                *name
            } else {
                "NULL"
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    // Python's live transcript excludes soft-deleted rows after /undo or /retry; `active` rides
    // along so malformed values still fail closed before any destination write.
    let sql = format!(
        "SELECT id, role, content, {tool_call_id}, {tool_calls}, {tool_name}, {effect_disposition}, \
         {active}, {message_metadata_columns} \
         FROM messages WHERE session_id = ?1 ORDER BY id"
    );
    let mut message_rows = transaction.prepare(&sql).map_err(|error| {
        io::Error::other(format!("unsupported Python snapshot schema: {error}"))
    })?;
    let mut imported = Vec::with_capacity(ids.len());
    for (id, metadata) in selected {
        let (messages, message_metadata) = read_python_session_messages(&mut message_rows, &id)?;
        let usage = usage_by_id.remove(id.as_str()).unwrap_or_default();
        imported.push((id, metadata, messages, message_metadata, usage));
    }
    drop(message_rows);
    transaction.commit()?;
    Ok(imported)
}

#[derive(Clone, Copy)]
enum SessionColumn {
    Text,
    Real,
    Count,
    JsonObject,
    Flag,
}

/// Python `sessions` columns read for import, in selection order.
const PYTHON_SESSION_COLUMNS: [(&str, SessionColumn); 63] = [
    ("source", SessionColumn::Text),
    ("parent_session_id", SessionColumn::Text),
    ("started_at", SessionColumn::Real),
    ("ended_at", SessionColumn::Real),
    ("title", SessionColumn::Text),
    ("model", SessionColumn::Text),
    ("end_reason", SessionColumn::Text),
    ("input_tokens", SessionColumn::Count),
    ("output_tokens", SessionColumn::Count),
    ("cache_read_tokens", SessionColumn::Count),
    ("cache_write_tokens", SessionColumn::Count),
    ("reasoning_tokens", SessionColumn::Count),
    ("estimated_cost_usd", SessionColumn::Real),
    ("actual_cost_usd", SessionColumn::Real),
    ("cost_status", SessionColumn::Text),
    ("cost_source", SessionColumn::Text),
    ("pricing_version", SessionColumn::Text),
    ("billing_provider", SessionColumn::Text),
    ("billing_base_url", SessionColumn::Text),
    ("billing_mode", SessionColumn::Text),
    ("api_call_count", SessionColumn::Count),
    ("cwd", SessionColumn::Text),
    ("git_branch", SessionColumn::Text),
    ("git_repo_root", SessionColumn::Text),
    ("user_id", SessionColumn::Text),
    ("session_key", SessionColumn::Text),
    ("chat_id", SessionColumn::Text),
    ("chat_type", SessionColumn::Text),
    ("thread_id", SessionColumn::Text),
    ("display_name", SessionColumn::Text),
    ("origin_json", SessionColumn::Text),
    ("system_prompt", SessionColumn::Text),
    ("tool_names", SessionColumn::Text),
    ("model_config", SessionColumn::JsonObject),
    ("archived", SessionColumn::Flag),
    ("auto_archived", SessionColumn::Flag),
    ("pinned", SessionColumn::Flag),
    ("created_source", SessionColumn::Text),
    ("expiry_finalized", SessionColumn::Flag),
    ("runtime_revision", SessionColumn::Count),
    ("runtime_generation", SessionColumn::Count),
    ("git_metadata_generation", SessionColumn::Count),
    ("title_source", SessionColumn::Text),
    ("last_activity_at", SessionColumn::Real),
    ("last_activity_description", SessionColumn::Text),
    ("last_activity_provenance", SessionColumn::Text),
    ("handoff_state", SessionColumn::Text),
    ("handoff_platform", SessionColumn::Text),
    ("handoff_error", SessionColumn::Text),
    ("compression_failure_cooldown_until", SessionColumn::Real),
    ("compression_failure_error", SessionColumn::Text),
    ("compression_fallback_streak", SessionColumn::Count),
    ("compression_ineffective_count", SessionColumn::Count),
    ("compression_recovery_deadline", SessionColumn::Real),
    ("compression_overload_streak", SessionColumn::Count),
    ("profile_name", SessionColumn::Text),
    ("transport_profile", SessionColumn::Text),
    ("rewind_count", SessionColumn::Count),
    ("hidden", SessionColumn::Flag),
    ("last_read_at", SessionColumn::Real),
    ("transcript_revision", SessionColumn::Count),
    ("prompt_cache_clock", SessionColumn::Text),
    ("system_prompt_hash", SessionColumn::Text),
];

fn python_session_metadata(
    id: &SessionId,
    raw: Vec<rusqlite::types::Value>,
) -> io::Result<SessionMetadata> {
    use rusqlite::types::Value;
    let bad = |column: &str, expected: &str| {
        io::Error::other(format!(
            "unsupported Python session metadata: session {:?} column {column} is not {expected}",
            id.as_str()
        ))
    };
    let mut text = std::collections::HashMap::new();
    let mut real = std::collections::HashMap::new();
    let mut count = std::collections::HashMap::new();
    let mut flags = std::collections::HashMap::new();
    for ((name, kind), value) in PYTHON_SESSION_COLUMNS.iter().zip(raw) {
        match (kind, value) {
            (_, Value::Null) => {}
            (SessionColumn::Text, Value::Text(value)) => {
                text.insert(*name, value);
            }
            (SessionColumn::JsonObject, Value::Text(value)) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&value)
                    .map_err(|_| bad(name, "a JSON object"))?;
                if !parsed.is_object() {
                    return Err(bad(name, "a JSON object"));
                }
                text.insert(*name, value);
            }
            (SessionColumn::JsonObject, _) => return Err(bad(name, "a JSON object")),
            (SessionColumn::Text, _) => return Err(bad(name, "text")),
            (SessionColumn::Real, Value::Real(value)) if value.is_finite() => {
                real.insert(*name, value);
            }
            (SessionColumn::Real, Value::Integer(value)) => {
                real.insert(*name, value as f64);
            }
            (SessionColumn::Real, _) => return Err(bad(name, "a finite number")),
            (SessionColumn::Count, Value::Integer(value)) if value >= 0 => {
                count.insert(*name, value);
            }
            (SessionColumn::Count, _) => return Err(bad(name, "a non-negative integer")),
            (SessionColumn::Flag, Value::Integer(value)) if value == 0 || value == 1 => {
                flags.insert(*name, value != 0);
            }
            (SessionColumn::Flag, _) => return Err(bad(name, "0 or 1")),
        }
    }
    if let Some(origin) = text.get("origin_json")
        && serde_json::from_str::<serde_json::Value>(origin).is_err()
    {
        return Err(bad("origin_json", "valid JSON"));
    }
    let parent_session_id = text
        .remove("parent_session_id")
        .map(|parent| parent.trim().to_owned())
        .filter(|parent| !parent.is_empty())
        .map(SessionId::try_from)
        .transpose()
        .map_err(|_| {
            io::Error::other("unsupported Python session metadata: invalid parent_session_id")
        })?;
    Ok(SessionMetadata {
        source: text.remove("source"),
        parent_session_id,
        started_at: real.remove("started_at"),
        ended_at: real.remove("ended_at"),
        title: text.remove("title"),
        model: text.remove("model"),
        end_reason: text.remove("end_reason"),
        input_tokens: count.remove("input_tokens"),
        output_tokens: count.remove("output_tokens"),
        cache_read_tokens: count.remove("cache_read_tokens"),
        cache_write_tokens: count.remove("cache_write_tokens"),
        reasoning_tokens: count.remove("reasoning_tokens"),
        estimated_cost_usd: real.remove("estimated_cost_usd"),
        actual_cost_usd: real.remove("actual_cost_usd"),
        cost_status: text.remove("cost_status"),
        cost_source: text.remove("cost_source"),
        pricing_version: text.remove("pricing_version"),
        billing_provider: text.remove("billing_provider"),
        billing_base_url: text.remove("billing_base_url"),
        billing_mode: text.remove("billing_mode"),
        api_call_count: count.remove("api_call_count"),
        cwd: text.remove("cwd"),
        git_branch: text.remove("git_branch"),
        git_repo_root: text.remove("git_repo_root"),
        user_id: text.remove("user_id"),
        session_key: text.remove("session_key"),
        chat_id: text.remove("chat_id"),
        chat_type: text.remove("chat_type"),
        thread_id: text.remove("thread_id"),
        display_name: text.remove("display_name"),
        origin_json: text.remove("origin_json"),
        system_prompt: text.remove("system_prompt"),
        tool_names: text.remove("tool_names"),
        model_config_json: text.remove("model_config"),
        archived: flags.get("archived").copied().unwrap_or(false),
        auto_archived: flags.get("auto_archived").copied().unwrap_or(false),
        pinned: flags.get("pinned").copied().unwrap_or(false),
        created_source: text.remove("created_source"),
        expiry_finalized: flags.get("expiry_finalized").copied().unwrap_or(false),
        runtime_revision: count.remove("runtime_revision"),
        runtime_generation: count.remove("runtime_generation"),
        git_metadata_generation: count.remove("git_metadata_generation"),
        title_source: text.remove("title_source"),
        last_activity_at: real.remove("last_activity_at"),
        last_activity_description: text.remove("last_activity_description"),
        last_activity_provenance: text.remove("last_activity_provenance"),
        handoff_state: text.remove("handoff_state"),
        handoff_platform: text.remove("handoff_platform"),
        handoff_error: text.remove("handoff_error"),
        compression_failure_cooldown_until: real.remove("compression_failure_cooldown_until"),
        compression_failure_error: text.remove("compression_failure_error"),
        compression_fallback_streak: count.remove("compression_fallback_streak"),
        compression_ineffective_count: count.remove("compression_ineffective_count"),
        compression_recovery_deadline: real.remove("compression_recovery_deadline"),
        compression_overload_streak: count.remove("compression_overload_streak"),
        profile_name: text.remove("profile_name"),
        transport_profile: text.remove("transport_profile"),
        rewind_count: count.remove("rewind_count"),
        hidden: flags.get("hidden").copied().unwrap_or(false),
        last_read_at: real.remove("last_read_at"),
        transcript_revision: count.remove("transcript_revision"),
        prompt_cache_clock: text.remove("prompt_cache_clock"),
        system_prompt_hash: text.remove("system_prompt_hash"),
    })
}

fn python_table_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn python_table_columns(connection: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info('{table}')"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Resolve Python's content-addressed `system_prompt_hash` / `tool_names` pin references from
/// the source `system_prompts` table. Older snapshots stored both inline; a missing table or row
/// leaves the inline value untouched (and the hash is still preserved as metadata).
fn resolve_python_prompts(
    connection: &Connection,
    selected: &mut [(SessionId, SessionMetadata)],
) -> Result<(), AdapterError> {
    if !python_table_exists(connection, "system_prompts")? {
        return Ok(());
    }
    let columns = python_table_columns(connection, "system_prompts")?;
    if !columns.contains("hash") || !columns.contains("prompt") {
        return Ok(());
    }
    let mut statement = connection.prepare("SELECT prompt FROM system_prompts WHERE hash = ?1")?;
    let mut lookup = |hash: &str| -> Result<Option<String>, AdapterError> {
        let raw: Option<rusqlite::types::Value> =
            statement.query_row([hash], |row| row.get(0)).optional()?;
        match raw {
            None | Some(rusqlite::types::Value::Null) => Ok(None),
            Some(rusqlite::types::Value::Text(prompt)) => Ok(Some(prompt)),
            Some(_) => Err(io::Error::other(format!(
                "unsupported Python system prompt: row {hash:?} prompt is not text"
            ))
            .into()),
        }
    };
    for (id, metadata) in selected.iter_mut() {
        if metadata.system_prompt.is_none()
            && let Some(hash) = metadata
                .system_prompt_hash
                .as_deref()
                .map(str::trim)
                .filter(|hash| !hash.is_empty())
            && let Some(prompt) = lookup(hash)?
        {
            metadata.system_prompt = Some(prompt);
        }
        if let Some(pin) = metadata.tool_names.as_deref()
            && is_sha256_hex(pin)
            && let Some(resolved) = lookup(pin)
                .map_err(|error| io::Error::other(format!("session {:?}: {error}", id.as_str())))?
        {
            metadata.tool_names = Some(resolved);
        }
    }
    Ok(())
}

fn python_usage_rows_for_session(
    connection: &Connection,
    columns: &HashSet<String>,
    id: &SessionId,
) -> Result<Vec<ImportedUsageRow>, AdapterError> {
    let pick = |name: &str, default: &str| {
        if columns.contains(name) {
            name.to_owned()
        } else {
            default.to_owned()
        }
    };
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
         FROM session_model_usage WHERE session_id = ?1 ORDER BY rowid",
        pick("model", "NULL"),
        pick("billing_provider", "''"),
        pick("billing_base_url", "''"),
        pick("billing_mode", "''"),
        pick("task", "''"),
        pick("api_call_count", "0"),
        pick("input_tokens", "0"),
        pick("output_tokens", "0"),
        pick("cache_read_tokens", "0"),
        pick("cache_write_tokens", "0"),
        pick("reasoning_tokens", "0"),
        pick("estimated_cost_usd", "0"),
        pick("actual_cost_usd", "0"),
        pick("cost_status", "NULL"),
        pick("cost_source", "NULL"),
        pick("first_seen", "NULL"),
        pick("last_seen", "NULL"),
    );
    let mut statement = connection.prepare(&sql).map_err(|error| {
        io::Error::other(format!(
            "unsupported Python session_model_usage schema: {error}"
        ))
    })?;
    let raw_rows = statement
        .query_map([id.as_str()], |row| {
            (0..17)
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect::<Result<Vec<_>, _>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows = Vec::with_capacity(raw_rows.len());
    for (index, raw) in raw_rows.into_iter().enumerate() {
        let row_number = index + 1;
        let bad = |column: &str, expected: &str| {
            io::Error::other(format!(
                "malformed Python session_model_usage for session {:?} row {row_number}: {column} is not {expected}",
                id.as_str()
            ))
        };
        let text_or =
            |value: &rusqlite::types::Value, column: &str, default: String| -> io::Result<String> {
                match value {
                    rusqlite::types::Value::Null => Ok(default),
                    rusqlite::types::Value::Text(text) => Ok(text.clone()),
                    _ => Err(bad(column, "text")),
                }
            };
        let count_or = |value: &rusqlite::types::Value, column: &str| -> io::Result<i64> {
            match value {
                rusqlite::types::Value::Null => Ok(0),
                rusqlite::types::Value::Integer(number) if *number >= 0 => Ok(*number),
                _ => Err(bad(column, "a non-negative integer")),
            }
        };
        let real_or =
            |value: &rusqlite::types::Value, column: &str, default: f64| -> io::Result<f64> {
                match value {
                    rusqlite::types::Value::Null => Ok(default),
                    rusqlite::types::Value::Real(number) if number.is_finite() => Ok(*number),
                    rusqlite::types::Value::Integer(number) => Ok(*number as f64),
                    _ => Err(bad(column, "a finite number")),
                }
            };
        let optional_text =
            |value: &rusqlite::types::Value, column: &str| -> io::Result<Option<String>> {
                match value {
                    rusqlite::types::Value::Null => Ok(None),
                    rusqlite::types::Value::Text(text) => Ok(Some(text.clone())),
                    _ => Err(bad(column, "text")),
                }
            };
        let optional_real =
            |value: &rusqlite::types::Value, column: &str| -> io::Result<Option<f64>> {
                match value {
                    rusqlite::types::Value::Null => Ok(None),
                    rusqlite::types::Value::Real(number) if number.is_finite() => Ok(Some(*number)),
                    rusqlite::types::Value::Integer(number) => Ok(Some(*number as f64)),
                    _ => Err(bad(column, "a finite number")),
                }
            };
        let model = match &raw[0] {
            rusqlite::types::Value::Text(text) => text.clone(),
            rusqlite::types::Value::Null => "unknown".to_owned(),
            _ => return Err(bad("model", "text").into()),
        };
        rows.push(ImportedUsageRow {
            model,
            billing_provider: text_or(&raw[1], "billing_provider", String::new())?,
            billing_base_url: text_or(&raw[2], "billing_base_url", String::new())?,
            billing_mode: text_or(&raw[3], "billing_mode", String::new())?,
            task: text_or(&raw[4], "task", String::new())?,
            api_call_count: count_or(&raw[5], "api_call_count")?,
            input_tokens: count_or(&raw[6], "input_tokens")?,
            output_tokens: count_or(&raw[7], "output_tokens")?,
            cache_read_tokens: count_or(&raw[8], "cache_read_tokens")?,
            cache_write_tokens: count_or(&raw[9], "cache_write_tokens")?,
            reasoning_tokens: count_or(&raw[10], "reasoning_tokens")?,
            estimated_cost_usd: real_or(&raw[11], "estimated_cost_usd", 0.0)?,
            actual_cost_usd: real_or(&raw[12], "actual_cost_usd", 0.0)?,
            cost_status: optional_text(&raw[13], "cost_status")?,
            cost_source: optional_text(&raw[14], "cost_source")?,
            first_seen: optional_real(&raw[15], "first_seen")?,
            last_seen: optional_real(&raw[16], "last_seen")?,
        });
    }
    Ok(rows)
}

fn read_python_session_usage(
    connection: &Connection,
    ids: &[SessionId],
) -> Result<HashMap<String, Vec<ImportedUsageRow>>, AdapterError> {
    let mut usage = HashMap::new();
    if !python_table_exists(connection, "session_model_usage")? {
        return Ok(usage);
    }
    let columns = python_table_columns(connection, "session_model_usage")?;
    if !columns.contains("session_id") {
        return Ok(usage);
    }
    for id in ids {
        let rows = python_usage_rows_for_session(connection, &columns, id)?;
        if !rows.is_empty() {
            usage.insert(id.as_str().to_owned(), rows);
        }
    }
    Ok(usage)
}

fn read_python_session_messages(
    statement: &mut rusqlite::Statement<'_>,
    id: &SessionId,
) -> Result<(Vec<Message>, Vec<MessageMetadata>), AdapterError> {
    let column_count = 8 + PYTHON_MESSAGE_COLUMNS.len();
    let rows = statement.query_map([id.as_str()], |row| {
        let mut values = Vec::with_capacity(column_count);
        for index in 0..column_count {
            values.push(row.get::<_, rusqlite::types::Value>(index)?);
        }
        Ok(values)
    })?;
    let mut messages = Vec::new();
    let mut message_metadata = Vec::new();
    let mut pending: Option<HashMap<String, String>> = None;
    for row in rows {
        let mut values = row?;
        let raw_metadata = values.split_off(8);
        let raw_active = values.pop().expect("active column");
        let raw_effect = values.pop().expect("effect_disposition column");
        let raw_tool_name = values.pop().expect("tool_name column");
        let raw_calls = values.pop().expect("tool_calls column");
        let raw_call_id = values.pop().expect("tool_call_id column");
        let raw_content = values.pop().expect("content column");
        let raw_role = values.pop().expect("role column");
        let row_id = match values.pop().expect("id column") {
            rusqlite::types::Value::Integer(id) => id,
            _ => {
                return Err(
                    io::Error::other("unsupported Python message: id is not an integer").into(),
                );
            }
        };
        let active = match raw_active {
            rusqlite::types::Value::Null => false,
            rusqlite::types::Value::Integer(0) => false,
            rusqlite::types::Value::Integer(1) => true,
            _ => {
                return Err(io::Error::other(format!(
                    "malformed Python message at row {row_id}: active is not 0 or 1"
                ))
                .into());
            }
        };
        if !active {
            continue;
        }
        let effect_text = match &raw_effect {
            rusqlite::types::Value::Null => None,
            rusqlite::types::Value::Text(text) => Some(text.clone()),
            _ => None,
        };
        let mut metadata = python_message_metadata(raw_metadata, row_id)?;
        metadata.effect_disposition = effect_text;
        message_metadata.push(metadata);
        let role = match raw_role {
            rusqlite::types::Value::Text(role) => role,
            _ => {
                return Err(io::Error::other(format!(
                    "unsupported Python message at row {row_id}: role is not text"
                ))
                .into());
            }
        };
        let tool_call_id = python_optional_text(raw_call_id, "tool_call_id", row_id)?;
        let tool_name = python_optional_text(raw_tool_name, "tool_name", row_id)?;
        let effect = python_effect_disposition(raw_effect, row_id)?;
        let calls = python_tool_calls(raw_calls, row_id)?;

        if let Some(outstanding) = pending.as_mut() {
            if role != "tool" {
                return Err(io::Error::other(format!(
                    "incomplete Python tool-call batch before row {row_id}: expected adjacent tool results"
                ))
                .into());
            }
            if calls.is_some() {
                return Err(io::Error::other(format!(
                    "malformed Python tool result at row {row_id}"
                ))
                .into());
            }
            let call_id = tool_call_id.ok_or_else(|| {
                io::Error::other(format!(
                    "orphaned Python tool result at row {row_id}: tool_call_id is missing"
                ))
            })?;
            let call_name = outstanding.remove(&call_id).ok_or_else(|| {
                io::Error::other(format!(
                    "orphaned or duplicate Python tool result at row {row_id}: unknown tool_call_id {call_id:?}"
                ))
            })?;
            if tool_name.as_deref().is_some_and(|name| name != call_name) {
                return Err(io::Error::other(format!(
                    "malformed Python tool result at row {row_id}: tool_name does not match its call"
                ))
                .into());
            }
            let content = python_text_content(raw_content, row_id)?;
            messages.push(Message::Tool {
                tool_call_id: call_id,
                content,
                effect_disposition: effect,
            });
            if outstanding.is_empty() {
                pending = None;
            }
            continue;
        }

        match role.as_str() {
            "user" => {
                if tool_call_id.is_some()
                    || tool_name.is_some()
                    || calls.is_some()
                    || effect.is_some()
                {
                    return Err(io::Error::other(format!(
                        "malformed Python user message at row {row_id}: unexpected tool fields"
                    ))
                    .into());
                }
                messages.push(Message::User {
                    content: python_text_content(raw_content, row_id)?,
                });
            }
            "assistant" => {
                if tool_call_id.is_some() || tool_name.is_some() || effect.is_some() {
                    return Err(io::Error::other(format!(
                        "malformed Python assistant message at row {row_id}: unexpected tool result fields"
                    ))
                    .into());
                }
                if let Some(calls) = calls {
                    let content = python_optional_message_content(raw_content, row_id)?;
                    let outstanding = calls
                        .iter()
                        .map(|call| (call.id.clone(), call.name.clone()))
                        .collect::<HashMap<_, _>>();
                    messages.push(Message::AssistantToolCalls {
                        calls,
                        content,
                        reasoning: message_metadata
                            .last()
                            .map(imported_reasoning)
                            .unwrap_or_default(),
                    });
                    pending = Some(outstanding);
                } else {
                    messages.push(Message::Assistant {
                        content: python_text_content(raw_content, row_id)?,
                        reasoning: message_metadata
                            .last()
                            .map(imported_reasoning)
                            .unwrap_or_default(),
                    });
                }
            }
            "tool" => {
                return Err(io::Error::other(format!(
                    "orphaned Python tool result at row {row_id}: no adjacent assistant tool-call batch"
                ))
                .into());
            }
            _ => {
                return Err(io::Error::other(format!(
                    "unsupported Python message role {role:?} at row {row_id}; supported roles are user, assistant, and completed tool results"
                ))
                .into());
            }
        }
    }
    if let Some(outstanding) = pending {
        return Err(io::Error::other(format!(
            "pending Python tool-call batch in {:?}: missing results for {} call(s)",
            id.as_str(),
            outstanding.len()
        ))
        .into());
    }
    if messages.is_empty() {
        return Err(io::Error::other("Python session has no messages to import").into());
    }
    Ok((messages, message_metadata))
}

fn python_message_metadata(
    raw: Vec<rusqlite::types::Value>,
    row_id: i64,
) -> io::Result<MessageMetadata> {
    use rusqlite::types::Value;
    let raw = PYTHON_MESSAGE_COLUMNS
        .iter()
        .map(|(name, _)| *name)
        .zip(raw)
        .collect::<HashMap<_, _>>();
    let get = |name: &str| raw.get(name).cloned().unwrap_or(Value::Null);
    let bad = |column: &str, expected: &str| {
        io::Error::other(format!(
            "malformed Python message at row {row_id}: {column} is not {expected}"
        ))
    };
    let timestamp = match get("timestamp") {
        Value::Null => None,
        Value::Real(value) if value.is_finite() => Some(value),
        Value::Integer(value) => Some(value as f64),
        _ => return Err(bad("timestamp", "a finite number")),
    };
    let token_count = match get("token_count") {
        Value::Null => None,
        Value::Integer(value) if value >= 0 => Some(value),
        _ => return Err(bad("token_count", "a non-negative integer")),
    };
    let optional_text = |field: &str| python_optional_text(get(field), field, row_id);
    let optional_flag = |field: &str| match get(field) {
        Value::Null => Ok(None),
        Value::Integer(0) => Ok(Some(false)),
        Value::Integer(1) => Ok(Some(true)),
        _ => Err(bad(field, "0 or 1")),
    };
    let optional_json = |field: &str| {
        let text = python_optional_text(get(field), field, row_id)?;
        if let Some(value) = &text
            && serde_json::from_str::<serde_json::Value>(value).is_err()
        {
            return Err(bad(field, "valid JSON"));
        }
        Ok(text)
    };
    let optional_json_array = |field: &str| {
        let text = python_optional_text(get(field), field, row_id)?;
        if let Some(value) = &text
            && !serde_json::from_str::<serde_json::Value>(value).is_ok_and(|v| v.is_array())
        {
            return Err(bad(field, "a JSON array"));
        }
        Ok(text)
    };
    let display_identity = match get("display_identity") {
        Value::Null => None,
        Value::Blob(bytes) => Some(bytes),
        _ => return Err(bad("display_identity", "a BLOB")),
    };
    let display_order = match get("display_order") {
        Value::Null => None,
        Value::Integer(value) => Some(value),
        _ => return Err(bad("display_order", "an integer")),
    };
    Ok(MessageMetadata {
        timestamp,
        token_count,
        finish_reason: optional_text("finish_reason")?,
        reasoning: optional_text("reasoning")?,
        reasoning_content: optional_text("reasoning_content")?,
        reasoning_details: optional_json("reasoning_details")?,
        codex_reasoning_items: optional_json_array("codex_reasoning_items")?,
        codex_message_items: optional_json_array("codex_message_items")?,
        anthropic_content_blocks: optional_json_array("anthropic_content_blocks")?,
        effect_disposition: None,
        platform_message_id: optional_text("platform_message_id")?,
        observed: optional_flag("observed")?,
        compressed_summary: optional_flag("_compressed_summary")?,
        compacted: optional_flag("compacted")?,
        api_content: optional_text("api_content")?,
        display_kind: optional_text("display_kind")?,
        display_metadata: optional_json("display_metadata")?,
        display_identity,
        display_order,
        message_uid: optional_text("message_uid")?,
        absorbed_message_uids: optional_json_array("absorbed_message_uids")?,
        tool_call_uids: optional_json("tool_call_uids")?,
        tool_call_uid: optional_text("tool_call_uid")?,
    })
}

/// The replay carrier for an imported assistant turn: the Python reasoning columns
/// as one private item (`hermes.imported_reasoning`), followed by the stored Responses
/// reasoning items verbatim. Each model adapter picks what its wire reads.
fn imported_reasoning(meta: &MessageMetadata) -> Vec<serde_json::Value> {
    let mut items = Vec::new();
    let mut carrier = serde_json::Map::new();
    carrier.insert("type".into(), IMPORTED_REASONING_TYPE.into());
    for (key, value) in [
        ("reasoning", &meta.reasoning),
        ("reasoning_content", &meta.reasoning_content),
    ] {
        if let Some(text) = value {
            carrier.insert(key.into(), text.clone().into());
        }
    }
    if let Some(details) = meta
        .reasoning_details
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter(|value| !value.is_null())
    {
        carrier.insert("reasoning_details".into(), details);
    }
    for (key, value) in [
        ("codex_message_items", &meta.codex_message_items),
        ("anthropic_content_blocks", &meta.anthropic_content_blocks),
    ] {
        if let Some(parsed) = value
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|value| !value.is_null())
        {
            carrier.insert(key.into(), parsed);
        }
    }
    if carrier.len() > 1 {
        items.push(serde_json::Value::Object(carrier));
    }
    if let Some(Ok(serde_json::Value::Array(stored))) = meta
        .codex_reasoning_items
        .as_deref()
        .map(serde_json::from_str::<serde_json::Value>)
    {
        items.extend(stored.into_iter().filter(serde_json::Value::is_object));
    }
    items
}

/// Import several explicitly selected sessions atomically into one profile.
pub fn import_python_sessions(
    source: &Path,
    root: &Path,
    ids: &[SessionId],
) -> Result<Vec<(SessionId, usize)>, AdapterError> {
    import_python_sessions_impl(source, root, ids, true)
}

/// Import one Python session while retaining the single-session duplicate error.
pub fn import_python_session(
    source: &Path,
    root: &Path,
    id: &SessionId,
) -> Result<usize, AdapterError> {
    let mut imported = import_python_sessions_impl(source, root, std::slice::from_ref(id), false)?;
    Ok(imported.remove(0).1)
}

fn import_python_sessions_impl(
    source: &Path,
    root: &Path,
    ids: &[SessionId],
    include_duplicate_id: bool,
) -> Result<Vec<(SessionId, usize)>, AdapterError> {
    // Complete all source reads and validation before touching the destination profile.
    let mut sessions = read_python_sessions_with_metadata(source, ids)?;
    let (root, lock_dir) = prepare_profile_layout(root)?;

    // Acquire every selected session lease in one consistent order before the
    // SQLite write transaction. This excludes concurrent single-session opens.
    let mut lock_keys = ids
        .iter()
        .map(|id| (session_lock_name(id.as_str()), id.as_str().to_owned()))
        .collect::<Vec<_>>();
    lock_keys.sort_by(|left, right| left.0.cmp(&right.0));
    if lock_keys.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(io::Error::other("selected sessions have colliding lock keys").into());
    }
    let mut locks = Vec::with_capacity(lock_keys.len());
    for (lock_name, _session_id) in lock_keys {
        locks.push(acquire_lock_file(&lock_dir.join(lock_name))?);
    }

    let db_path = root.join("sessions.sqlite3");
    let mut connection = connect(&db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    for (id, _, _, _, _) in &sessions {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM started_tools WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1)",
            [id.as_str()],
            |row| row.get(0),
        )?;
        if exists {
            let message = if include_duplicate_id {
                format!("session ID already exists: {}", id.as_str())
            } else {
                "session ID already exists".to_owned()
            };
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, message).into());
        }
    }
    // Re-attach imported parent edges without creating a cycle (mirroring upstream's
    // `_attach_import_parents`), while leaving dangling parents untouched for Python lineage fidelity.
    resolve_imported_lineage(&transaction, &mut sessions)?;
    {
        let mut insert_metadata = transaction.prepare(
            "INSERT INTO session_metadata(session_id, source, parent_session_id, started_at, ended_at, \
             title, model, end_reason, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
             cost_status, cost_source, pricing_version, billing_provider, billing_base_url, \
             billing_mode, api_call_count, cwd, git_branch, git_repo_root, user_id, session_key, \
             chat_id, chat_type, thread_id, display_name, origin_json, message_count, \
             tool_call_count, system_prompt, tool_names, model_config, archived, auto_archived, pinned, \
             created_source, expiry_finalized, runtime_revision, runtime_generation, \
             git_metadata_generation, title_source, last_activity_at, last_activity_description, \
             last_activity_provenance, handoff_state, handoff_platform, handoff_error, \
             compression_failure_cooldown_until, compression_failure_error, \
             compression_fallback_streak, compression_ineffective_count, \
             compression_recovery_deadline, compression_overload_streak, profile_name, \
             transport_profile, rewind_count, hidden, last_read_at, \
             transcript_revision, prompt_cache_clock, system_prompt_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, \
             ?40, ?41, ?42, ?43, ?44, ?45, ?46, ?47, ?48, ?49, ?50, ?51, ?52, ?53, ?54, ?55, ?56, ?57, ?58, ?59, ?60, ?61, ?62, ?63, ?64, ?65, ?66)",
        )?;
        for (id, metadata, messages, _, _) in &sessions {
            let tool_calls: usize = messages
                .iter()
                .map(|message| match message {
                    Message::AssistantToolCalls { calls, .. } => calls.len(),
                    _ => 0,
                })
                .sum();
            insert_metadata.execute(params![
                id.as_str(),
                metadata.source.as_deref(),
                metadata.parent_session_id.as_ref().map(SessionId::as_str),
                metadata.started_at,
                metadata.ended_at,
                metadata.title.as_deref(),
                metadata.model.as_deref(),
                metadata.end_reason.as_deref(),
                metadata.input_tokens,
                metadata.output_tokens,
                metadata.cache_read_tokens,
                metadata.cache_write_tokens,
                metadata.reasoning_tokens,
                metadata.estimated_cost_usd,
                metadata.actual_cost_usd,
                metadata.cost_status.as_deref(),
                metadata.cost_source.as_deref(),
                metadata.pricing_version.as_deref(),
                metadata.billing_provider.as_deref(),
                metadata.billing_base_url.as_deref(),
                metadata.billing_mode.as_deref(),
                metadata.api_call_count,
                metadata.cwd.as_deref(),
                metadata.git_branch.as_deref(),
                metadata.git_repo_root.as_deref(),
                metadata.user_id.as_deref(),
                metadata.session_key.as_deref(),
                metadata.chat_id.as_deref(),
                metadata.chat_type.as_deref(),
                metadata.thread_id.as_deref(),
                metadata.display_name.as_deref(),
                metadata.origin_json.as_deref(),
                messages.len() as i64,
                tool_calls as i64,
                metadata.system_prompt.as_deref(),
                metadata.tool_names.as_deref(),
                metadata.model_config_json.as_deref(),
                metadata.archived,
                metadata.auto_archived,
                metadata.pinned,
                metadata.created_source.as_deref(),
                metadata.expiry_finalized,
                metadata.runtime_revision,
                metadata.runtime_generation,
                metadata.git_metadata_generation,
                metadata.title_source.as_deref(),
                metadata.last_activity_at,
                metadata.last_activity_description.as_deref(),
                metadata.last_activity_provenance.as_deref(),
                metadata.handoff_state.as_deref(),
                metadata.handoff_platform.as_deref(),
                metadata.handoff_error.as_deref(),
                metadata.compression_failure_cooldown_until,
                metadata.compression_failure_error.as_deref(),
                metadata.compression_fallback_streak,
                metadata.compression_ineffective_count,
                metadata.compression_recovery_deadline,
                metadata.compression_overload_streak,
                metadata.profile_name.as_deref(),
                metadata.transport_profile.as_deref(),
                metadata.rewind_count.unwrap_or(0),
                metadata.hidden,
                metadata.last_read_at,
                metadata.transcript_revision,
                metadata.prompt_cache_clock.as_deref(),
                metadata.system_prompt_hash.as_deref(),
            ])?;
        }
    }
    {
        let mut insert = transaction.prepare(
            "INSERT INTO messages(session_id, payload, timestamp, token_count, finish_reason, \
             reasoning, reasoning_content, reasoning_details, codex_reasoning_items, \
             codex_message_items, anthropic_content_blocks, effect_disposition, platform_message_id, \
             observed, _compressed_summary, compacted, api_content, display_kind, display_metadata, \
             display_identity, display_order, message_uid, absorbed_message_uids, tool_call_uids, \
             tool_call_uid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
        )?;
        for (id, _, messages, message_metadata, _) in &sessions {
            for (message, meta) in messages.iter().zip(message_metadata) {
                insert.execute(params![
                    id.as_str(),
                    serde_json::to_string(message)?,
                    meta.timestamp,
                    meta.token_count,
                    meta.finish_reason.as_deref(),
                    meta.reasoning.as_deref(),
                    meta.reasoning_content.as_deref(),
                    meta.reasoning_details.as_deref(),
                    meta.codex_reasoning_items.as_deref(),
                    meta.codex_message_items.as_deref(),
                    meta.anthropic_content_blocks.as_deref(),
                    meta.effect_disposition.as_deref(),
                    meta.platform_message_id.as_deref(),
                    meta.observed,
                    meta.compressed_summary,
                    meta.compacted,
                    meta.api_content.as_deref(),
                    meta.display_kind.as_deref(),
                    meta.display_metadata.as_deref(),
                    meta.display_identity.as_deref(),
                    meta.display_order,
                    meta.message_uid.as_deref(),
                    meta.absorbed_message_uids.as_deref(),
                    meta.tool_call_uids.as_deref(),
                    meta.tool_call_uid.as_deref(),
                ])?;
            }
        }
    }
    {
        let mut insert_usage = transaction.prepare(
            "INSERT OR REPLACE INTO session_model_usage(session_id, model, billing_provider, \
             billing_base_url, billing_mode, task, api_call_count, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_tokens, reasoning_tokens, estimated_cost_usd, \
             actual_cost_usd, cost_status, cost_source, first_seen, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        )?;
        for (id, metadata, _, _, usage) in &sessions {
            if usage.is_empty() {
                let has_usage = [
                    metadata.input_tokens,
                    metadata.output_tokens,
                    metadata.cache_read_tokens,
                    metadata.cache_write_tokens,
                    metadata.reasoning_tokens,
                ]
                .into_iter()
                .flatten()
                .any(|count| count > 0)
                    || metadata.api_call_count.unwrap_or(0) > 0;
                if !has_usage {
                    continue;
                }
                insert_usage.execute(params![
                    id.as_str(),
                    metadata.model.as_deref().unwrap_or("unknown"),
                    metadata.billing_provider.as_deref().unwrap_or(""),
                    metadata.billing_base_url.as_deref().unwrap_or(""),
                    metadata.billing_mode.as_deref().unwrap_or(""),
                    "",
                    metadata.api_call_count.unwrap_or(0),
                    metadata.input_tokens.unwrap_or(0),
                    metadata.output_tokens.unwrap_or(0),
                    metadata.cache_read_tokens.unwrap_or(0),
                    metadata.cache_write_tokens.unwrap_or(0),
                    metadata.reasoning_tokens.unwrap_or(0),
                    metadata.estimated_cost_usd.unwrap_or(0.0),
                    metadata.actual_cost_usd.unwrap_or(0.0),
                    metadata.cost_status.as_deref(),
                    metadata.cost_source.as_deref(),
                    metadata.started_at,
                    metadata.ended_at.or(metadata.started_at),
                ])?;
                continue;
            }
            for row in usage {
                insert_usage.execute(params![
                    id.as_str(),
                    row.model,
                    row.billing_provider,
                    row.billing_base_url,
                    row.billing_mode,
                    row.task,
                    row.api_call_count,
                    row.input_tokens,
                    row.output_tokens,
                    row.cache_read_tokens,
                    row.cache_write_tokens,
                    row.reasoning_tokens,
                    row.estimated_cost_usd,
                    row.actual_cost_usd,
                    row.cost_status.as_deref(),
                    row.cost_source.as_deref(),
                    row.first_seen,
                    row.last_seen,
                ])?;
            }
        }
    }
    resolve_python_parent_cycles(&transaction, &mut sessions)?;
    transaction.commit()?;
    drop(locks);
    Ok(sessions
        .into_iter()
        .map(|(id, _, messages, _, _)| (id, messages.len()))
        .collect())
}

/// A parent only participates in cycle detection when it exists as a destination row or in the
/// same selected batch; missing parents stay as stored for lineage fidelity.
fn resolve_imported_lineage(
    transaction: &rusqlite::Transaction<'_>,
    sessions: &mut [ImportedSession],
) -> Result<(), AdapterError> {
    let selected: HashSet<String> = sessions
        .iter()
        .map(|(id, _, _, _, _)| id.as_str().to_owned())
        .collect();
    let mut parents_by_child: HashMap<String, String> = sessions
        .iter()
        .filter_map(|(id, metadata, _, _, _)| {
            metadata
                .parent_session_id
                .as_ref()
                .map(|parent| (id.as_str().to_owned(), parent.as_str().to_owned()))
        })
        .collect();
    let session_exists = |id: &str| -> Result<bool, AdapterError> {
        Ok(transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1)",
            [id],
            |row| row.get(0),
        )?)
    };
    let stored_parent = |id: &str| -> Result<Option<String>, AdapterError> {
        Ok(transaction
            .query_row(
                "SELECT parent_session_id FROM session_metadata WHERE session_id = ?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    };
    fn would_create_cycle(
        child: &str,
        parent: &str,
        parents_by_child: &HashMap<String, String>,
        stored_parent: &dyn Fn(&str) -> Result<Option<String>, AdapterError>,
    ) -> Result<bool, AdapterError> {
        let mut seen = HashSet::new();
        let mut current = parent.to_owned();
        while !current.is_empty() {
            if current == child {
                return Ok(true);
            }
            if !seen.insert(current.clone()) {
                return Ok(true);
            }
            if let Some(next) = parents_by_child.get(&current) {
                current = next.clone();
                continue;
            }
            match stored_parent(&current)? {
                Some(next) if !next.is_empty() => current = next,
                _ => return Ok(false),
            }
        }
        Ok(false)
    }
    for (id, metadata, _, _, _) in sessions.iter_mut() {
        let child = id.as_str().to_owned();
        let Some(parent) = metadata
            .parent_session_id
            .as_ref()
            .map(SessionId::as_str)
            .map(str::to_owned)
        else {
            parents_by_child.remove(&child);
            continue;
        };
        if child == parent {
            metadata.parent_session_id = None;
            parents_by_child.remove(&child);
            continue;
        }
        if !selected.contains(&parent) && !session_exists(&parent)? {
            // Keep a dangling lineage reference; it is not a cycle and Python stores may point at
            // sessions outside the exported snapshot.
            continue;
        }
        if would_create_cycle(&child, &parent, &parents_by_child, &stored_parent)? {
            metadata.parent_session_id = None;
            parents_by_child.remove(&child);
        }
    }
    Ok(())
}

/// Defensive post-insert cycle check (the pre-insert pass already resolved cycles in the batch, but
/// existing destination rows can name a newly imported session as their parent).
fn resolve_python_parent_cycles(
    transaction: &rusqlite::Transaction<'_>,
    sessions: &mut [ImportedSession],
) -> Result<(), AdapterError> {
    for (id, metadata, _, _, _) in sessions.iter_mut() {
        let Some(parent) = metadata
            .parent_session_id
            .as_ref()
            .map(SessionId::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut current = parent.clone();
        let mut cycle = false;
        while !current.is_empty() {
            if current == id.as_str() {
                cycle = true;
                break;
            }
            if !seen.insert(current.clone()) {
                break;
            }
            let next: Option<String> = transaction
                .query_row(
                    "SELECT parent_session_id FROM session_metadata WHERE session_id = ?1",
                    [&current],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            match next {
                Some(next) if !next.is_empty() => current = next,
                _ => break,
            }
        }
        if cycle {
            transaction.execute(
                "UPDATE session_metadata SET parent_session_id = NULL WHERE session_id = ?1",
                [id.as_str()],
            )?;
            metadata.parent_session_id = None;
        }
    }
    Ok(())
}

fn python_optional_text(
    value: rusqlite::types::Value,
    field: &str,
    row_id: i64,
) -> io::Result<Option<String>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        rusqlite::types::Value::Text(value) => Ok(Some(value)),
        _ => Err(io::Error::other(format!(
            "malformed Python message at row {row_id}: {field} is not text"
        ))),
    }
}

fn python_tool_calls(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<Vec<hermes_contracts::ToolCall>>> {
    let raw = match value {
        rusqlite::types::Value::Null => return Ok(None),
        rusqlite::types::Value::Text(value) => value,
        _ => {
            return Err(io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: tool_calls is not JSON text"
            )));
        }
    };
    if raw.trim().is_empty() || raw.trim() == "[]" {
        return Ok(None);
    }
    let entries = serde_json::from_str::<Vec<serde_json::Value>>(&raw).map_err(|error| {
        io::Error::other(format!(
            "malformed Python tool-call batch at row {row_id}: invalid tool_calls JSON: {error}"
        ))
    })?;
    if entries.is_empty() {
        return Ok(None);
    }
    if entries.len() > 256 {
        return Err(io::Error::other(format!(
            "malformed Python tool-call batch at row {row_id}: more than 256 calls"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    let mut calls = Vec::with_capacity(entries.len());
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: call id is missing"
                ))
            })?;
        if !seen.insert(id.to_owned()) {
            return Err(io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: duplicate call id {id:?}"
            )));
        }
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("function") {
            return Err(io::Error::other(format!(
                "unsupported Python tool-call type at row {row_id}"
            )));
        }
        let function = entry
            .get("function")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: function is missing"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: function name is missing"
                ))
            })?;
        let raw_arguments = function.get("arguments").cloned().ok_or_else(|| {
            io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: function arguments are missing"
            ))
        })?;
        let arguments = match raw_arguments {
            serde_json::Value::String(raw) => serde_json::from_str(&raw).map_err(|error| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: invalid arguments JSON: {error}"
                ))
            })?,
            value => value,
        };
        calls.push(hermes_contracts::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        });
    }
    Ok(Some(calls))
}

fn python_effect_disposition(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<hermes_contracts::EffectDisposition>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        rusqlite::types::Value::Text(value) => {
            serde_json::from_value(serde_json::Value::String(value))
                .map(Some)
                .map_err(|error| {
                    io::Error::other(format!(
                        "unsupported Python effect disposition at row {row_id}: {error}"
                    ))
                })
        }
        _ => Err(io::Error::other(format!(
            "malformed Python message at row {row_id}: effect_disposition is not text"
        ))),
    }
}

fn python_text_content(value: rusqlite::types::Value, row_id: i64) -> io::Result<String> {
    match value {
        rusqlite::types::Value::Text(value) => decode_python_text_content(value, row_id),
        _ => Err(io::Error::other(format!(
            "unsupported Python message at row {row_id}: content is not text"
        ))),
    }
}

fn python_optional_message_content(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<String>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        value => python_text_content(value, row_id).map(Some),
    }
}

fn resolved_snapshot_path(source: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let parent = source
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let filename = source
            .file_name()
            .ok_or_else(|| io::Error::other("Python snapshot path must include a filename"))?;
        Ok(fs::canonicalize(parent)?.join(filename))
    }
    #[cfg(not(unix))]
    {
        Ok(source.to_path_buf())
    }
}

/// A private copy of a WAL-backed Python snapshot. Dropping it removes the copy and any
/// recovered SQLite sidecars; the original source files are only ever read.
struct PreparedPythonSnapshot {
    copied: bool,
    dir: Option<PathBuf>,
    path: PathBuf,
}

impl PreparedPythonSnapshot {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PreparedPythonSnapshot {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn validate_python_sidecar(path: &Path, suffix: &str) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err(io::Error::other(format!(
                        "Python snapshot sidecar {suffix} cannot have hard links"
                    )));
                }
            }
            Ok(true)
        }
        Ok(_) => Err(io::Error::other(format!(
            "Python snapshot sidecar {suffix} must be a regular file"
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unique_snapshot_dir() -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let base = fs::canonicalize(&base).unwrap_or(base);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for _ in 0..128 {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "hermes-python-snapshot-{}-{nanos}-{serial}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "could not allocate a temporary Python snapshot directory",
    ))
}

fn prepare_python_snapshot(source: &Path) -> io::Result<PreparedPythonSnapshot> {
    let wal = sqlite_sidecar(source, "-wal");
    let shm = sqlite_sidecar(source, "-shm");
    let has_wal = validate_python_sidecar(&wal, "-wal")?;
    let has_shm = validate_python_sidecar(&shm, "-shm")?;
    if !has_wal && !has_shm {
        return Ok(PreparedPythonSnapshot {
            copied: false,
            dir: None,
            path: source.to_path_buf(),
        });
    }
    let dir = unique_snapshot_dir()?;
    let snapshot = PreparedPythonSnapshot {
        copied: true,
        dir: Some(dir.clone()),
        path: dir.join("snapshot.sqlite3"),
    };
    fs::copy(source, &snapshot.path)?;
    if has_wal {
        fs::copy(&wal, sqlite_sidecar(&snapshot.path, "-wal"))?;
    }
    if has_shm {
        fs::copy(&shm, sqlite_sidecar(&snapshot.path, "-shm"))?;
    }
    Ok(snapshot)
}

fn immutable_sqlite_uri(source: &Path) -> io::Result<String> {
    let path = if source.is_absolute() {
        source.to_path_buf()
    } else {
        std::env::current_dir()?.join(source)
    };
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path
        .to_str()
        .ok_or_else(|| io::Error::other("Python snapshot path is not valid Unicode"))?
        .replace('\\', "/")
        .into_bytes();
    let mut uri = String::from("file:");
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut uri, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

fn decode_python_text_content(content: String, row_id: i64) -> io::Result<String> {
    const PREFIX: &str = "\0json:";
    let Some(encoded) = content.strip_prefix(PREFIX) else {
        return Ok(content);
    };
    match serde_json::from_str::<serde_json::Value>(encoded) {
        Ok(serde_json::Value::String(text)) => Ok(text),
        Ok(value) => render_python_structured_content(&value).map_err(|error| {
            io::Error::other(format!(
                "unsupported Python message at row {row_id}: structured content {error}"
            ))
        }),
        // Match Python Hermes' fail-closed decoder: malformed sentinel-prefixed legacy text
        // remains a literal string.
        Err(_) => Ok(content),
    }
}

/// Render Python's sentinel-encoded multimodal content into the text-only transcript shape the
/// Rust store persists: text blocks survive, non-text blocks become stable placeholders, and the
/// `_multimodal` tool-result envelope keeps its `text_summary` (or text parts / fallback marker).
fn render_python_structured_content(value: &Value) -> io::Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Null => Ok(String::new()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Array(items) => render_python_content_parts(items),
        Value::Object(map) => render_python_content_object(map),
    }
}

fn render_python_content_object(map: &serde_json::Map<String, Value>) -> io::Result<String> {
    if map.get("_multimodal").and_then(Value::as_bool) == Some(true) {
        if let Some(summary) = map
            .get("text_summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|summary| !summary.is_empty())
        {
            return Ok(summary.to_owned());
        }
        if let Some(Value::Array(items)) = map.get("content") {
            let parts = items
                .iter()
                .filter_map(|part| match part {
                    Value::String(text) => Some(text.clone()),
                    Value::Object(part)
                        if part.get("type").and_then(Value::as_str) == Some("text") =>
                    {
                        part.get("text").and_then(Value::as_str).map(str::to_owned)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let joined = parts.join("\n");
            return Ok(if joined.trim().is_empty() {
                "[multimodal tool result]".to_owned()
            } else {
                joined
            });
        }
        return Ok("[multimodal tool result]".to_owned());
    }
    if let Some(text) = map.get("text").and_then(Value::as_str) {
        return Ok(text.to_owned());
    }
    if let Some(content) = map.get("content") {
        let text = render_python_structured_content(content)?;
        if !text.is_empty() {
            return Ok(text);
        }
    }
    let kind = map
        .get("type")
        .and_then(Value::as_str)
        .map(|kind| kind.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !kind.is_empty() {
        return Ok(python_content_placeholder(&kind));
    }
    Ok("[structured content]".to_owned())
}

fn python_content_placeholder(kind: &str) -> String {
    match kind {
        "text" | "input_text" | "output_text" | "summary_text" => String::new(),
        "image" | "image_url" | "input_image" | "image_ref" | "screenshot" => "[image]".to_owned(),
        "audio" | "input_audio" => "[audio]".to_owned(),
        "document" | "input_file" | "file" | "pdf" => "[document]".to_owned(),
        "video" | "video_url" | "input_video" => "[video]".to_owned(),
        other => format!("[{other}]"),
    }
}

fn render_python_content_parts(items: &[Value]) -> io::Result<String> {
    let mut rendered = Vec::with_capacity(items.len());
    for item in items {
        let text = match item {
            Value::String(text) => text.clone(),
            Value::Object(map) => {
                let kind = map
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|kind| kind.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if kind.is_empty() || map.get("_multimodal").and_then(Value::as_bool) == Some(true)
                {
                    render_python_content_object(map)?
                } else if matches!(
                    kind.as_str(),
                    "text" | "input_text" | "output_text" | "summary_text"
                ) {
                    map.get("text")
                        .or_else(|| map.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    python_content_placeholder(&kind)
                }
            }
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            rendered.push(trimmed.to_owned());
        }
    }
    Ok(rendered.join("\n"))
}
