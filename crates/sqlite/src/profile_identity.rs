//! Profile-name-keyed durable state migration for `hermes profile rename`
//! (`hermes_cli/profile_identity.py`, `persistence/sqlite/housekeeping/profile_identity.py`).
//!
//! The profile directory move carries row data, but the profile name is also embedded in the
//! session identity columns (`session_metadata.profile_name`, `session_key`'s `agent:<name>:`
//! namespace, `origin_json.profile`), delivery/admission bookkeeping, and Kanban run/notification
//! profile tags. Those are rewritten in one transaction per store so an inbound event or a board
//! worker does not keep resolving the old name after the rename.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{AdapterError, connect};

/// Rows rewritten by [`rekey_profile_identity`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileRekeyCounts {
    pub sessions_profile_name: usize,
    pub sessions_session_key: usize,
    pub sessions_origin_json: usize,
    pub delivery_ledger_adapter_profile: usize,
    pub delivery_ledger_session_key: usize,
    pub gateway_admissions_session_key: usize,
    pub kanban_task_runs_profile: usize,
    pub kanban_tasks_assignee: usize,
    pub kanban_notify_notifier_profile: usize,
}

fn table_exists(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
}

fn table_columns(
    connection: &Connection,
    table: &str,
) -> rusqlite::Result<std::collections::HashSet<String>> {
    if !table_exists(connection, table)? {
        return Ok(std::collections::HashSet::new());
    }
    let mut statement = connection.prepare(&format!("PRAGMA table_info('{table}')"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn moved_key(key: &str, old_ns: &str, new_ns: &str) -> Option<String> {
    key.strip_prefix(old_ns)
        .map(|rest| format!("{new_ns}{rest}"))
}

fn rekey_json_entry(
    entry: &mut serde_json::Value,
    old_ns: &str,
    new_ns: &str,
    old: &str,
    new: &str,
) -> bool {
    let Some(object) = entry.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(session_key) = object
        .get("session_key")
        .and_then(serde_json::Value::as_str)
        && let Some(moved) = moved_key(session_key, old_ns, new_ns)
    {
        object.insert("session_key".to_owned(), serde_json::Value::String(moved));
        changed = true;
    }
    if let Some(route) = object.get("route").and_then(serde_json::Value::as_str)
        && let Some(moved) = moved_key(route, old_ns, new_ns)
    {
        object.insert("route".to_owned(), serde_json::Value::String(moved));
        changed = true;
    }
    if let Some(origin) = object
        .get_mut("origin")
        .and_then(serde_json::Value::as_object_mut)
        && origin.get("profile").and_then(serde_json::Value::as_str) == Some(old)
    {
        origin.insert(
            "profile".to_owned(),
            serde_json::Value::String(new.to_owned()),
        );
        changed = true;
    }
    changed
}

/// Rewrite one profile's identity in its session store and local Kanban databases.
pub fn rekey_profile_identity(
    root: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<ProfileRekeyCounts, AdapterError> {
    let old = old_name.trim();
    let new = new_name.trim();
    let mut counts = ProfileRekeyCounts::default();
    if old.is_empty() || new.is_empty() || old == new {
        return Ok(counts);
    }
    let old_ns = format!("agent:{old}:");
    let new_ns = format!("agent:{new}:");

    let store = root.join("sessions.sqlite3");
    if store.is_file() {
        let mut connection = connect(&store)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let metadata_columns = table_columns(&transaction, "session_metadata")?;
        if metadata_columns.contains("profile_name") {
            counts.sessions_profile_name = transaction.execute(
                "UPDATE session_metadata SET profile_name = ?2 WHERE profile_name = ?1",
                params![old, new],
            )?;
        }
        if metadata_columns.contains("session_key") {
            counts.sessions_session_key = transaction.execute(
                "UPDATE session_metadata \
                 SET session_key = ?2 || substr(session_key, length(?1) + 1) \
                 WHERE substr(session_key, 1, length(?1)) = ?1",
                params![old_ns, new_ns],
            )?;
        }
        if metadata_columns.contains("origin_json") {
            let rows = {
                let mut statement = transaction.prepare(
                    "SELECT session_id, origin_json FROM session_metadata \
                     WHERE origin_json IS NOT NULL",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for (session_id, raw) in rows {
                let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                let Some(object) = payload.as_object_mut() else {
                    continue;
                };
                if object.get("profile").and_then(serde_json::Value::as_str) != Some(old) {
                    continue;
                }
                object.insert(
                    "profile".to_owned(),
                    serde_json::Value::String(new.to_owned()),
                );
                transaction.execute(
                    "UPDATE session_metadata SET origin_json = ?2 WHERE session_id = ?1",
                    params![session_id, payload.to_string()],
                )?;
                counts.sessions_origin_json += 1;
            }
        }
        let ledger_columns = table_columns(&transaction, "delivery_ledger")?;
        if ledger_columns.contains("adapter_profile") {
            counts.delivery_ledger_adapter_profile = transaction.execute(
                "UPDATE delivery_ledger SET adapter_profile = ?2 WHERE adapter_profile = ?1",
                params![old, new],
            )?;
        }
        if ledger_columns.contains("session_key") {
            counts.delivery_ledger_session_key = transaction.execute(
                "UPDATE delivery_ledger \
                 SET session_key = ?2 || substr(session_key, length(?1) + 1) \
                 WHERE substr(session_key, 1, length(?1)) = ?1",
                params![old_ns, new_ns],
            )?;
        }
        let admission_columns = table_columns(&transaction, "gateway_admissions")?;
        if admission_columns.contains("session_key") {
            counts.gateway_admissions_session_key = transaction.execute(
                "UPDATE gateway_admissions \
                 SET session_key = ?2 || substr(session_key, length(?1) + 1) \
                 WHERE substr(session_key, 1, length(?1)) = ?1",
                params![old_ns, new_ns],
            )?;
        }
        let state_columns = table_columns(&transaction, "state_meta")?;
        if state_columns.contains("key") && state_columns.contains("value") {
            let rows = {
                let mut statement = transaction.prepare(
                    "SELECT key, value FROM state_meta \
                     WHERE key GLOB 'gateway.local_policy.v1:*' \
                        OR key GLOB 'gateway.api_binding.v1:*' \
                        OR key GLOB 'gateway.route.*'",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for (key, raw) in rows {
                let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                let mut changed = false;
                if let Some(object) = payload.as_object_mut() {
                    if let Some(entry) = object.get_mut("entry")
                        && rekey_json_entry(entry, &old_ns, &new_ns, old, new)
                    {
                        changed = true;
                    }
                    if let Some(route) = object.get("route").and_then(serde_json::Value::as_str)
                        && let Some(moved) = moved_key(route, &old_ns, &new_ns)
                    {
                        object.insert("route".to_owned(), serde_json::Value::String(moved));
                        changed = true;
                    }
                    if let Some(session_key) = object
                        .get("session_key")
                        .and_then(serde_json::Value::as_str)
                        && let Some(moved) = moved_key(session_key, &old_ns, &new_ns)
                    {
                        object.insert("session_key".to_owned(), serde_json::Value::String(moved));
                        changed = true;
                    }
                }
                if changed {
                    transaction.execute(
                        "UPDATE state_meta SET value = ?2 WHERE key = ?1",
                        params![key, payload.to_string()],
                    )?;
                }
            }
        }
        transaction.commit()?;
    }

    for db in kanban_databases(root) {
        let mut connection = connect(&db)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run_columns = table_columns(&transaction, "task_runs")?;
        if run_columns.contains("profile") {
            counts.kanban_task_runs_profile += transaction.execute(
                "UPDATE task_runs SET profile = ?2 WHERE profile = ?1",
                params![old, new],
            )?;
        }
        let task_columns = table_columns(&transaction, "tasks")?;
        if task_columns.contains("assignee") {
            counts.kanban_tasks_assignee += transaction.execute(
                "UPDATE tasks SET assignee = ?2 WHERE assignee = ?1",
                params![old, new],
            )?;
        }
        let notify_columns = table_columns(&transaction, "kanban_notify_subs")?;
        if notify_columns.contains("notifier_profile") {
            counts.kanban_notify_notifier_profile += transaction.execute(
                "UPDATE kanban_notify_subs SET notifier_profile = ?2 \
                 WHERE notifier_profile = ?1",
                params![old, new],
            )?;
        }
        transaction.commit()?;
    }
    Ok(counts)
}

/// Rows settled by [`purge_profile_identity`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfilePurgeCounts {
    pub delivery_ledger_abandoned: usize,
    pub gateway_admissions_cancelled: usize,
    pub state_meta_removed: usize,
}

/// Settle a deleted profile's bookkeeping in the shared root store: pending delivery
/// obligations are abandoned, active gateway admissions are cancelled, and routing receipts
/// owned by the old namespace are removed. Session history rows are never touched.
pub fn purge_profile_identity(
    root: &Path,
    profile: &str,
) -> Result<ProfilePurgeCounts, AdapterError> {
    let profile = profile.trim();
    let mut counts = ProfilePurgeCounts::default();
    if profile.is_empty() {
        return Ok(counts);
    }
    let store = root.join("sessions.sqlite3");
    if !store.is_file() {
        return Ok(counts);
    }
    let namespace = format!("agent:{profile}:");
    let mut connection = connect(&store)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ledger_columns = table_columns(&transaction, "delivery_ledger")?;
    if ledger_columns.contains("state") && ledger_columns.contains("session_key") {
        let profile_column = if ledger_columns.contains("adapter_profile") {
            "adapter_profile = ?2 OR "
        } else {
            ""
        };
        let sql = format!(
            "UPDATE delivery_ledger SET state = 'abandoned' \
             WHERE ({profile_column}substr(session_key, 1, length(?1)) = ?1) \
               AND state NOT IN ('delivered', 'abandoned')"
        );
        counts.delivery_ledger_abandoned =
            transaction.execute(&sql, params![namespace, profile])?;
    }
    let admission_columns = table_columns(&transaction, "gateway_admissions")?;
    if admission_columns.contains("session_key") && admission_columns.contains("status") {
        let outcome = if admission_columns.contains("outcome") {
            ", outcome = 'profile deleted'"
        } else {
            ""
        };
        let sql = format!(
            "UPDATE gateway_admissions SET status = 'cancelled'{outcome} \
             WHERE substr(session_key, 1, length(?1)) = ?1 AND status IN ('queued', 'running')"
        );
        counts.gateway_admissions_cancelled = transaction.execute(&sql, params![namespace])?;
    }
    let state_columns = table_columns(&transaction, "state_meta")?;
    if state_columns.contains("key") && state_columns.contains("value") {
        let rows = {
            let mut statement = transaction.prepare(
                "SELECT key, value FROM state_meta \
                 WHERE key GLOB 'gateway.local_policy.v1:*' \
                    OR key GLOB 'gateway.api_binding.v1:*' \
                    OR key GLOB 'gateway.route.*'",
            )?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        for (key, raw) in rows {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let owned = payload
                .get("route")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|route| route.starts_with(&namespace))
                || payload
                    .get("session_key")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|key| key.starts_with(&namespace))
                || payload
                    .pointer("/entry/session_key")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|key| key.starts_with(&namespace))
                || payload
                    .pointer("/entry/origin/profile")
                    .and_then(serde_json::Value::as_str)
                    == Some(profile);
            if owned {
                transaction.execute("DELETE FROM state_meta WHERE key = ?1", [key])?;
                counts.state_meta_removed += 1;
            }
        }
    }
    transaction.commit()?;
    Ok(counts)
}

fn kanban_databases(root: &Path) -> Vec<std::path::PathBuf> {
    let mut databases = Vec::new();
    let default = root.join("kanban.db");
    if default.is_file() {
        databases.push(default);
    }
    let boards = root.join("kanban").join("boards");
    if let Ok(entries) = fs::read_dir(&boards) {
        let mut paths = entries
            .flatten()
            .map(|entry| entry.path().join("kanban.db"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        paths.sort();
        databases.extend(paths);
    }
    databases
}

/// Read-only probe used by tests and callers that need the stored parent identity of a session.
pub fn session_profile_name(root: &Path, session_id: &str) -> Result<Option<String>, AdapterError> {
    let store = root.join("sessions.sqlite3");
    if !store.is_file() {
        return Ok(None);
    }
    let connection = super::connect_existing(&store)?;
    let columns = table_columns(&connection, "session_metadata")?;
    if !columns.contains("profile_name") {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            "SELECT profile_name FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}
