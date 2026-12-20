//! Operator-requested system prompt refresh epochs (`hermes sessions refresh-prompts`).
//!
//! Ports upstream `persistence/sqlite/conversation/_store/prompt_refresh.py`: a request is an
//! epoch kept in `state_meta` (`prompt_refresh.epoch` profile-wide, or
//! `prompt_refresh.epoch:<session>`), so it survives restarts. A session adopts it on its next
//! turn: its stored prompt is rebuilt once and the epoch is stamped in `model_config`
//! (`prompt_refresh_epoch`, as in `agent/prompt_refresh.py`). `compression_tip` mirrors
//! `get_compression_tip` for resolving a compressed conversation to the session it continues on.

use std::path::{Path, PathBuf};

use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value};

use super::{connect, connect_existing, initialize_session_schema, prepare_profile_layout};

const PROFILE_KEY: &str = "prompt_refresh.epoch";
const SESSION_KEY_PREFIX: &str = "prompt_refresh.epoch:";
const SESSION_EPOCH_KEY: &str = "prompt_refresh_epoch";

const STATE_META: &str = "CREATE TABLE IF NOT EXISTS state_meta (key TEXT PRIMARY KEY, value TEXT)";

fn db(root: &Path) -> PathBuf {
    root.join("sessions.sqlite3")
}

/// Record a refresh request for every session (or just `session_id`); returns the epoch.
pub fn request_prompt_refresh(root: &Path, session_id: Option<&str>) -> Result<i64, AdapterError> {
    let (root, _) = prepare_profile_layout(root)?;
    let mut connection = connect(&db(&root))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    transaction.execute(STATE_META, [])?;
    let mut statement = transaction.prepare(
        "SELECT MAX(CAST(value AS INTEGER)) FROM state_meta \
         WHERE key = ?1 OR substr(key, 1, ?2) = ?3",
    )?;
    let newest: Option<i64> = statement.query_row(
        params![
            PROFILE_KEY,
            SESSION_KEY_PREFIX.len() as i64,
            SESSION_KEY_PREFIX
        ],
        |row| row.get(0),
    )?;
    drop(statement);
    let epoch = newest.unwrap_or(0) + 1;
    let key = match session_id {
        None => PROFILE_KEY.to_owned(),
        Some(id) => format!("{SESSION_KEY_PREFIX}{id}"),
    };
    transaction.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, epoch.to_string()],
    )?;
    transaction.commit()?;
    Ok(epoch)
}

/// The newest refresh epoch that applies to `session_id` (0 = never requested).
pub fn prompt_refresh_epoch(root: &Path, session_id: &str) -> Result<i64, AdapterError> {
    let path = db(root);
    if !path.is_file() {
        return Ok(0);
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let epoch: Option<i64> = connection.query_row(
        "SELECT MAX(CAST(value AS INTEGER)) FROM state_meta WHERE key IN (?1, ?2)",
        params![PROFILE_KEY, format!("{SESSION_KEY_PREFIX}{session_id}")],
        |row| row.get(0),
    )?;
    Ok(epoch.unwrap_or(0))
}

/// The refresh epoch the session's stored prompt already satisfies (`model_config`).
pub fn applied_prompt_epoch(root: &Path, session_id: &str) -> Result<i64, AdapterError> {
    let path = db(root);
    if !path.is_file() {
        return Ok(0);
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let stored: Option<Option<String>> = connection
        .query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|config| config.get(SESSION_EPOCH_KEY).and_then(Value::as_i64))
        .unwrap_or(0))
}

/// Record that the session's prompt satisfies `epoch`; with `prompt`, also replace the stored
/// prompt (the one-time rebuild). Both land in one transaction.
pub fn stamp_prompt_epoch(
    root: &Path,
    session_id: &str,
    epoch: i64,
    prompt: Option<&str>,
) -> Result<(), AdapterError> {
    let (root, _) = prepare_profile_layout(root)?;
    let mut connection = connect(&db(&root))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    transaction.execute(
        "INSERT INTO session_metadata(session_id) VALUES (?1) ON CONFLICT(session_id) DO NOTHING",
        [session_id],
    )?;
    let stored: Option<String> = transaction.query_row(
        "SELECT model_config FROM session_metadata WHERE session_id = ?1",
        [session_id],
        |row| row.get(0),
    )?;
    let mut config = match stored.and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    config.insert(SESSION_EPOCH_KEY.to_owned(), epoch.into());
    transaction.execute(
        "UPDATE session_metadata SET model_config = ?2 WHERE session_id = ?1",
        params![session_id, Value::Object(config).to_string()],
    )?;
    if let Some(prompt) = prompt {
        transaction.execute(
            "UPDATE session_metadata SET system_prompt = ?2 WHERE session_id = ?1",
            params![session_id, prompt],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Sessions whose next turn would replay a stored prompt (the ones a refresh rebuilds).
pub fn count_sessions_with_stored_prompt(root: &Path) -> Result<u64, AdapterError> {
    let path = db(root);
    if !path.is_file() {
        return Ok(0);
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM session_metadata \
         WHERE system_prompt IS NOT NULL AND TRIM(system_prompt) != ''",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as u64)
}

/// Live tip of a compression chain (`get_compression_tip`); the input id when no continuation
/// exists.
pub fn compression_tip(root: &Path, session_id: &str) -> Result<String, AdapterError> {
    let path = db(root);
    if !path.is_file() {
        return Ok(session_id.to_owned());
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(session_id.to_owned());
    }
    let mut current = session_id.to_owned();
    let mut seen = std::collections::BTreeSet::from([current.clone()]);
    loop {
        let next: Option<String> = connection
            .query_row(
                "SELECT child.session_id FROM session_metadata parent \
                 JOIN session_metadata child ON child.parent_session_id = parent.session_id \
                 WHERE parent.session_id = ?1 AND parent.end_reason = 'compression' \
                   AND COALESCE(child.source, '') != 'tool' \
                   AND (child.model_config IS NULL OR NOT json_valid(child.model_config) OR \
                        (json_extract(child.model_config, '$._branched_from') IS NULL AND \
                         json_extract(child.model_config, '$._delegate_from') IS NULL)) \
                 ORDER BY CASE WHEN child.end_reason = 'compression' THEN 0 \
                               WHEN child.ended_at IS NULL THEN 1 ELSE 2 END, \
                          child.started_at DESC, child.session_id DESC LIMIT 1",
                [&current],
                |row| row.get(0),
            )
            .optional()?;
        match next {
            Some(next) if seen.insert(next.clone()) => current = next,
            _ => return Ok(current),
        }
    }
}
