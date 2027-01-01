//! Durable background-subagent status, transcript-tail and lineage-status records.
//!
//! The existing profile schema already holds arbitrary `state_meta` rows and the
//! `session_metadata.model_config` lineage markers stamped by `set_delegation_lineage`, so this
//! bounded extension stores status/tail records under `subagent.status.<id>` keys and mirrors the
//! terminal status onto the child session's `_delegate_status` marker. No new tables are needed.

use std::io;
use std::path::{Path, PathBuf};

use hermes_runtime::subagent::{SubagentCompletionRecord, SubagentJournal, SubagentStatusRecord};
use rusqlite::{TransactionBehavior, params};

use crate::{
    AdapterError, connect, state_meta_get_sync, state_meta_list_prefix, state_meta_set_sync,
};

pub const SUBAGENT_STATUS_PREFIX: &str = "subagent.status.";
pub const SUBAGENT_COMPLETION_PREFIX: &str = "subagent.completion.";
pub const SUBAGENT_LINEAGE_STATUS_KEY: &str = "_delegate_status";

pub fn status_key(subagent_id: &str) -> String {
    format!("{SUBAGENT_STATUS_PREFIX}{subagent_id}")
}

pub fn completion_key(delegation_id: &str) -> String {
    format!("{SUBAGENT_COMPLETION_PREFIX}{delegation_id}")
}

/// Persist one status record into the profile's existing `state_meta` table.
pub fn save_subagent_status(
    root: &Path,
    record: &SubagentStatusRecord,
) -> Result<(), AdapterError> {
    let value = serde_json::to_string(record).map_err(io::Error::other)?;
    state_meta_set_sync(root, &status_key(&record.subagent_id), &value)
}

/// Load one status record. Missing rows return `Ok(None)`.
pub fn load_subagent_status(
    root: &Path,
    subagent_id: &str,
) -> Result<Option<SubagentStatusRecord>, AdapterError> {
    let Some(raw) = state_meta_get_sync(root, &status_key(subagent_id))? else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(record) => Ok(Some(record)),
        Err(error) => Err(io::Error::other(format!(
            "invalid persisted subagent status for {subagent_id}: {error}"
        ))
        .into()),
    }
}

/// List every persisted subagent status record ordered by start time/id.
pub fn list_subagent_statuses(root: &Path) -> Result<Vec<SubagentStatusRecord>, AdapterError> {
    let rows = state_meta_list_prefix(root, SUBAGENT_STATUS_PREFIX)?;
    let mut records = Vec::with_capacity(rows.len());
    for (key, raw) in rows {
        match serde_json::from_str::<SubagentStatusRecord>(&raw) {
            Ok(record) => records.push(record),
            Err(_) => {
                // A malformed row must not break the roster/status surface for valid rows.
                let _ = key;
            }
        }
    }
    records.sort_by(|left, right| {
        left.started_at
            .total_cmp(&right.started_at)
            .then_with(|| left.subagent_id.cmp(&right.subagent_id))
    });
    Ok(records)
}

/// Persist one durable completion-delivery row under `subagent.completion.<delegation_id>`.
pub fn save_subagent_completion(
    root: &Path,
    record: &SubagentCompletionRecord,
) -> Result<(), AdapterError> {
    let value = serde_json::to_string(record).map_err(io::Error::other)?;
    state_meta_set_sync(root, &completion_key(&record.delegation_id), &value)
}

pub fn load_subagent_completion(
    root: &Path,
    delegation_id: &str,
) -> Result<Option<SubagentCompletionRecord>, AdapterError> {
    let Some(raw) = state_meta_get_sync(root, &completion_key(delegation_id))? else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(record) => Ok(Some(record)),
        Err(error) => Err(io::Error::other(format!(
            "invalid persisted subagent completion for {delegation_id}: {error}"
        ))
        .into()),
    }
}

/// List every durable completion-delivery row; malformed rows are ignored for replay safety.
pub fn list_subagent_completions(
    root: &Path,
) -> Result<Vec<SubagentCompletionRecord>, AdapterError> {
    let rows = state_meta_list_prefix(root, SUBAGENT_COMPLETION_PREFIX)?;
    let mut records = Vec::with_capacity(rows.len());
    for (_, raw) in rows {
        if let Ok(record) = serde_json::from_str::<SubagentCompletionRecord>(&raw) {
            records.push(record);
        }
    }
    records.sort_by(|left, right| {
        left.created_at
            .total_cmp(&right.created_at)
            .then_with(|| left.delegation_id.cmp(&right.delegation_id))
    });
    Ok(records)
}

/// Mirror `status` onto the child session's `model_config._delegate_status` lineage marker.
pub fn update_subagent_lineage_status(
    root: &Path,
    child_session_id: &str,
    status: &str,
) -> Result<(), AdapterError> {
    if child_session_id.trim().is_empty() {
        return Ok(());
    }
    let root = root.to_path_buf();
    let child_session_id = child_session_id.to_owned();
    let status = status.to_owned();
    (|| -> Result<(), AdapterError> {
        let (root, _) = crate::prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::initialize_session_schema(&transaction)?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT model_config FROM session_metadata WHERE session_id = ?1",
                [&child_session_id],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        let Some(stored) = stored else {
            return Ok(());
        };
        let mut config = match serde_json::from_str::<serde_json::Value>(&stored) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        config.insert(
            SUBAGENT_LINEAGE_STATUS_KEY.to_owned(),
            serde_json::Value::String(status.clone()),
        );
        let config_text = serde_json::Value::Object(config).to_string();
        transaction.execute(
            "UPDATE session_metadata SET model_config = ?2 WHERE session_id = ?1",
            params![child_session_id, config_text],
        )?;
        transaction.commit()?;
        Ok(())
    })()
}

/// Journal adapter persisting status/tail records and lineage status for the tools/RPC/CLI hosts.
#[derive(Clone, Debug)]
pub struct SqliteSubagentJournal {
    root: PathBuf,
}

impl SqliteSubagentJournal {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl SubagentJournal for SqliteSubagentJournal {
    fn record(&self, record: &SubagentStatusRecord) {
        let _ = save_subagent_status(&self.root, record);
        if let Some(child_session_id) = record.child_session_id.as_deref() {
            let _ = update_subagent_lineage_status(&self.root, child_session_id, &record.status);
        }
    }

    fn load(&self, subagent_id: &str) -> Option<SubagentStatusRecord> {
        load_subagent_status(&self.root, subagent_id).ok().flatten()
    }

    fn list(&self) -> Vec<SubagentStatusRecord> {
        list_subagent_statuses(&self.root).unwrap_or_default()
    }

    fn record_completion(&self, record: &SubagentCompletionRecord) {
        let _ = save_subagent_completion(&self.root, record);
    }

    fn load_completion(&self, delegation_id: &str) -> Option<SubagentCompletionRecord> {
        load_subagent_completion(&self.root, delegation_id)
            .ok()
            .flatten()
    }

    fn list_completions(&self) -> Vec<SubagentCompletionRecord> {
        list_subagent_completions(&self.root).unwrap_or_default()
    }
}
