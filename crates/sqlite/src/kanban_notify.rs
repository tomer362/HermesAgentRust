//! Durable Kanban notification subscriptions and per-subscription event cursors
//! (upstream `hermes_cli/kanban_db_notify.py`).

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value};

use crate::kanban::{Event, KanbanError, KanbanResult, KanbanStore, json_text, now_secs};

pub const NOTIFY_DELIVERY_MODES: &[&str] = &["notify", "notify+wake", "wake"];

#[derive(Debug, Clone, PartialEq)]
pub struct NotifySub {
    pub task_id: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: String,
    pub user_id: Option<String>,
    pub user_id_alt: Option<String>,
    pub chat_type: String,
    pub notifier_profile: Option<String>,
    pub delivery_mode: String,
    pub delivery_metadata: Option<Value>,
    pub created_at: i64,
    pub last_event_id: i64,
    pub last_ping_event_id: i64,
}

#[derive(Debug, Clone, Default)]
pub struct NewNotifySub {
    pub task_id: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub user_id: Option<String>,
    pub user_id_alt: Option<String>,
    pub chat_type: Option<String>,
    pub notifier_profile: Option<String>,
    pub delivery_mode: Option<String>,
    pub delivery_metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NotifyEventClaim {
    pub old_cursor: i64,
    pub new_cursor: i64,
    pub events: Vec<Event>,
}

fn decode_metadata(raw: Option<String>) -> Option<Value> {
    raw.and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .map(Value::Object)
}

fn clean_metadata(metadata: Option<&Value>, existing: Option<&Value>) -> Option<String> {
    let mut merged: Map<String, Value> = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(metadata) = metadata.and_then(Value::as_object) {
        for (key, value) in metadata {
            if matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(Value::Object(merged).to_string())
    }
}

fn sub_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotifySub> {
    let raw_metadata: Option<String> = row.get("delivery_metadata")?;
    Ok(NotifySub {
        task_id: row.get("task_id")?,
        platform: row.get("platform")?,
        chat_id: row.get("chat_id")?,
        thread_id: row.get("thread_id")?,
        user_id: row.get("user_id")?,
        user_id_alt: row.get("user_id_alt")?,
        chat_type: row.get("chat_type")?,
        notifier_profile: row.get("notifier_profile")?,
        delivery_mode: row.get("delivery_mode")?,
        delivery_metadata: decode_metadata(raw_metadata),
        created_at: row.get("created_at")?,
        last_event_id: row.get("last_event_id")?,
        last_ping_event_id: row.get("last_ping_event_id")?,
    })
}

fn event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    let raw: Option<String> = row.get("payload")?;
    Ok(Event {
        id: row.get("id")?,
        task_id: row.get("task_id")?,
        run_id: row.get("run_id")?,
        kind: row.get("kind")?,
        payload: raw.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
        created_at: row.get("created_at")?,
    })
}

impl KanbanStore {
    /// Register a terminal-state notification subscription. Idempotent on
    /// `(task_id, platform, chat_id, thread_id)`. New subscriptions start caught up at the
    /// task's current maximum event id so boot never replays history.
    pub fn add_notify_sub(&self, input: &NewNotifySub) -> KanbanResult<NotifySub> {
        let task_id = input.task_id.trim();
        if task_id.is_empty() {
            return Err(KanbanError::Invalid("task_id is required".to_owned()));
        }
        let platform = input.platform.trim().to_ascii_lowercase();
        if platform.is_empty() {
            return Err(KanbanError::Invalid("platform is required".to_owned()));
        }
        let chat_id = input.chat_id.trim();
        if chat_id.is_empty() {
            return Err(KanbanError::Invalid("chat_id is required".to_owned()));
        }
        let thread_id = input
            .thread_id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let valid_mode = input
            .delivery_mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| NOTIFY_DELIVERY_MODES.contains(mode));
        let insert_mode = valid_mode.unwrap_or(if platform == "api_server" {
            "notify+wake"
        } else {
            "notify"
        });
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1)",
            [task_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(KanbanError::NotFound(format!("task {task_id} not found")));
        }
        let existing_metadata: Option<String> = transaction
            .query_row(
                "SELECT delivery_metadata FROM kanban_notify_subs \
                 WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
                params![task_id, platform, chat_id, thread_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let existing_metadata = decode_metadata(existing_metadata);
        let metadata_text =
            clean_metadata(input.delivery_metadata.as_ref(), existing_metadata.as_ref());
        let chat_type = input
            .chat_type
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("dm");
        transaction.execute(
            "INSERT OR IGNORE INTO kanban_notify_subs \
             (task_id, platform, chat_id, thread_id, user_id, user_id_alt, chat_type, \
              notifier_profile, delivery_mode, delivery_metadata, created_at, last_event_id, last_ping_event_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
                     COALESCE((SELECT MAX(id) FROM task_events WHERE task_id = ?1), 0), 0)",
            params![
                task_id,
                platform,
                chat_id,
                thread_id,
                input.user_id,
                input.user_id_alt,
                chat_type,
                input.notifier_profile,
                insert_mode,
                metadata_text,
                now_secs()
            ],
        )?;
        if let Some(mode) = valid_mode {
            transaction.execute(
                "UPDATE kanban_notify_subs SET delivery_mode = ?1 \
                 WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5",
                params![mode, task_id, platform, chat_id, thread_id],
            )?;
        }
        if input
            .chat_type
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            transaction.execute(
                "UPDATE kanban_notify_subs SET chat_type = ?1 \
                 WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5",
                params![chat_type, task_id, platform, chat_id, thread_id],
            )?;
        }
        if metadata_text.is_some() {
            transaction.execute(
                "UPDATE kanban_notify_subs SET delivery_metadata = ?1 \
                 WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5",
                params![metadata_text, task_id, platform, chat_id, thread_id],
            )?;
        }
        for (column, value) in [
            ("user_id", input.user_id.as_deref()),
            ("user_id_alt", input.user_id_alt.as_deref()),
            ("notifier_profile", input.notifier_profile.as_deref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                transaction.execute(
                    &format!(
                        "UPDATE kanban_notify_subs SET {column} = ?1 \
                         WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5 \
                         AND ({column} IS NULL OR {column} = '')"
                    ),
                    params![value, task_id, platform, chat_id, thread_id],
                )?;
            }
        }
        let sub = transaction.query_row(
            "SELECT * FROM kanban_notify_subs \
             WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
            params![task_id, platform, chat_id, thread_id],
            sub_from_row,
        )?;
        transaction.commit()?;
        Ok(sub)
    }

    pub fn list_notify_subs(
        &self,
        task_id: Option<&str>,
        notifier_profiles: Option<&[String]>,
        include_unowned: bool,
    ) -> KanbanResult<Vec<NotifySub>> {
        let connection = self.connection()?;
        let mut sql = String::from("SELECT * FROM kanban_notify_subs");
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(task_id) = task_id {
            values.push(Box::new(task_id.to_owned()));
            clauses.push(format!("task_id = ?{}", values.len()));
        }
        if let Some(profiles) = notifier_profiles {
            let profiles: Vec<String> = profiles
                .iter()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .collect();
            let mut owner: Vec<String> = Vec::new();
            if !profiles.is_empty() {
                let placeholders: Vec<String> = profiles
                    .iter()
                    .map(|profile| {
                        values.push(Box::new(profile.clone()));
                        format!("?{}", values.len())
                    })
                    .collect();
                owner.push(format!("notifier_profile IN ({})", placeholders.join(",")));
            }
            if include_unowned {
                owner.push("notifier_profile IS NULL OR notifier_profile = ''".to_owned());
            }
            if owner.is_empty() {
                return Ok(Vec::new());
            }
            clauses.push(format!("({})", owner.join(" OR ")));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY task_id, platform, chat_id, thread_id");
        let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| &**value).collect();
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params.as_slice(), sub_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn remove_notify_sub(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> KanbanResult<bool> {
        let connection = self.transaction()?;
        let changed = connection.execute(
            "DELETE FROM kanban_notify_subs \
             WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
            params![
                task_id.trim(),
                platform.trim().to_ascii_lowercase(),
                chat_id.trim(),
                thread_id.unwrap_or_default().trim()
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn notify_cursor(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> KanbanResult<Option<i64>> {
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT last_event_id FROM kanban_notify_subs \
                 WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
                params![
                    task_id,
                    platform.trim().to_ascii_lowercase(),
                    chat_id,
                    thread_id.unwrap_or_default()
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Read unseen events after the subscription cursor without advancing it.
    pub fn unseen_events_for_sub(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        kinds: Option<&[&str]>,
    ) -> KanbanResult<(i64, Vec<Event>)> {
        let cursor = self
            .notify_cursor(task_id, platform, chat_id, thread_id)?
            .ok_or_else(|| {
                KanbanError::NotFound("notification subscription not found".to_owned())
            })?;
        let connection = self.connection()?;
        let mut sql = String::from(
            "SELECT id, task_id, run_id, kind, payload, created_at FROM task_events \
             WHERE task_id = ?1 AND id > ?2",
        );
        let mut values: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(task_id.to_owned()), Box::new(cursor)];
        if let Some(kinds) = kinds.filter(|kinds| !kinds.is_empty()) {
            let placeholders: Vec<String> = kinds
                .iter()
                .map(|kind| {
                    values.push(Box::new((*kind).to_owned()));
                    format!("?{}", values.len())
                })
                .collect();
            sql.push_str(&format!(" AND kind IN ({})", placeholders.join(",")));
        }
        sql.push_str(" ORDER BY id ASC");
        let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| &**value).collect();
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params.as_slice(), event_from_row)?;
        let events = rows.collect::<Result<Vec<_>, _>>()?;
        let max_id = events.iter().map(|event| event.id).max().unwrap_or(cursor);
        Ok((max_id.max(cursor), events))
    }

    /// Atomically claim unseen events for one subscription: advances the cursor only when
    /// events exist so concurrent gateway watchers serialize on the SQLite writer lock.
    pub fn claim_unseen_events_for_sub(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        kinds: Option<&[&str]>,
    ) -> KanbanResult<NotifyEventClaim> {
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let platform = platform.trim().to_ascii_lowercase();
        let thread_id = thread_id.unwrap_or_default();
        let old_cursor: Option<i64> = transaction
            .query_row(
                "SELECT last_event_id FROM kanban_notify_subs \
                 WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
                params![task_id, platform, chat_id, thread_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(old_cursor) = old_cursor else {
            return Ok(NotifyEventClaim {
                old_cursor: 0,
                new_cursor: 0,
                events: Vec::new(),
            });
        };
        let mut sql = String::from(
            "SELECT id, task_id, run_id, kind, payload, created_at FROM task_events \
             WHERE task_id = ?1 AND id > ?2",
        );
        let mut values: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(task_id.to_owned()), Box::new(old_cursor)];
        if let Some(kinds) = kinds.filter(|kinds| !kinds.is_empty()) {
            let placeholders: Vec<String> = kinds
                .iter()
                .map(|kind| {
                    values.push(Box::new((*kind).to_owned()));
                    format!("?{}", values.len())
                })
                .collect();
            sql.push_str(&format!(" AND kind IN ({})", placeholders.join(",")));
        }
        sql.push_str(" ORDER BY id ASC");
        let events = {
            let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| &**value).collect();
            let mut statement = transaction.prepare(&sql)?;
            let rows = statement.query_map(params.as_slice(), event_from_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if events.is_empty() {
            return Ok(NotifyEventClaim {
                old_cursor,
                new_cursor: old_cursor,
                events,
            });
        }
        let new_cursor = events
            .iter()
            .map(|event| event.id)
            .max()
            .unwrap_or(old_cursor)
            .max(old_cursor);
        transaction.execute(
            "UPDATE kanban_notify_subs SET last_event_id = ?1 \
             WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5 \
             AND last_event_id = ?6",
            params![
                new_cursor, task_id, platform, chat_id, thread_id, old_cursor
            ],
        )?;
        transaction.commit()?;
        Ok(NotifyEventClaim {
            old_cursor,
            new_cursor,
            events,
        })
    }

    pub fn advance_notify_cursor(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        new_cursor: i64,
    ) -> KanbanResult<()> {
        let connection = self.transaction()?;
        connection.execute(
            "UPDATE kanban_notify_subs SET last_event_id = ?1 \
             WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5",
            params![
                new_cursor,
                task_id,
                platform.trim().to_ascii_lowercase(),
                chat_id,
                thread_id.unwrap_or_default()
            ],
        )?;
        Ok(())
    }

    /// Undo a claim when delivery failed; CAS guards newer progress by a later watcher.
    pub fn rewind_notify_cursor(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        claimed_cursor: i64,
        old_cursor: i64,
    ) -> KanbanResult<bool> {
        let connection = self.transaction()?;
        let changed = connection.execute(
            "UPDATE kanban_notify_subs SET last_event_id = ?1 \
             WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5 \
             AND last_event_id = ?6",
            params![
                old_cursor,
                task_id,
                platform.trim().to_ascii_lowercase(),
                chat_id,
                thread_id.unwrap_or_default(),
                claimed_cursor
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn record_notify_ping(
        &self,
        task_id: &str,
        platform: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        event_id: i64,
    ) -> KanbanResult<()> {
        let connection = self.transaction()?;
        connection.execute(
            "UPDATE kanban_notify_subs \
             SET last_ping_event_id = MAX(last_ping_event_id, ?1) \
             WHERE task_id = ?2 AND platform = ?3 AND chat_id = ?4 AND thread_id = ?5",
            params![
                event_id,
                task_id,
                platform.trim().to_ascii_lowercase(),
                chat_id,
                thread_id.unwrap_or_default()
            ],
        )?;
        Ok(())
    }

    /// Purge subscriptions whose task has sat in done/blocked with no activity for
    /// `max_age_days`; `<= 0` disables. Mirrors upstream's stale-sub GC.
    pub fn purge_stale_done_notify_subs(&self, max_age_days: i64, now: i64) -> KanbanResult<usize> {
        if max_age_days <= 0 {
            return Ok(0);
        }
        let cutoff = now - max_age_days * 86_400;
        let connection = self.transaction()?;
        let purged = connection.execute(
            "DELETE FROM kanban_notify_subs WHERE task_id IN (\
             SELECT t.id FROM tasks t WHERE t.status IN ('done', 'blocked') AND COALESCE(\
             (SELECT MAX(e.created_at) FROM task_events e WHERE e.task_id = t.id),\
             t.completed_at, t.created_at, 0) < ?1)",
            [cutoff],
        )?;
        Ok(purged)
    }

    /// Append a raw event for dispatcher/notifier tests and lifecycle accounting.
    pub fn record_event(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        kind: &str,
        payload: Option<Value>,
    ) -> KanbanResult<i64> {
        let board = crate::kanban::validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let payload_text = json_text(&payload);
        transaction.execute(
            "INSERT INTO task_events(board, task_id, run_id, kind, payload, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![board, task_id, run_id, kind, payload_text, now_secs()],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(id)
    }
}
