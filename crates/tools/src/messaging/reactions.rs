//! Message reaction store seam for `react_to_message`.
//!
//! The production backend is the profile's durable SQLite transcript store
//! (`hermes_sqlite::set_message_reaction`); tests and hosts can supply [`MemoryReactionStore`]
//! or their own [`MessageReactionStore`] implementation without touching disk.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// One stored reaction on a transcript row (`seen` only once announced upstream).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredReaction {
    pub emoji: String,
    pub author: String,
    pub at: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seen: bool,
}

impl From<hermes_sqlite::StoredReaction> for StoredReaction {
    fn from(value: hermes_sqlite::StoredReaction) -> Self {
        Self {
            emoji: value.emoji,
            author: value.author,
            at: value.at,
            seen: value.seen,
        }
    }
}

/// Injectable durable-message reaction store.
pub trait MessageReactionStore: Send + Sync {
    /// Newest active row of `user` (or `assistant`) with text, stepping back `offset` rows.
    fn latest_row_id(
        &self,
        session_id: &str,
        role: &str,
        offset: usize,
    ) -> Result<Option<i64>, String>;
    /// Role of an active row belonging to the session, or `None`.
    fn message_role(&self, session_id: &str, row_id: i64) -> Result<Option<String>, String>;
    /// Set/replace/retract (`None` or same emoji) one author's reaction; returns all reactions on
    /// the row, or `None` when the row is not part of the session.
    fn set_reaction(
        &self,
        session_id: &str,
        row_id: i64,
        emoji: Option<&str>,
        author: &str,
        now: f64,
    ) -> Result<Option<Vec<StoredReaction>>, String>;
}

/// Profile SQLite-backed reaction store.
#[derive(Clone, Debug)]
pub struct SqliteReactionStore {
    profile_root: PathBuf,
}

impl SqliteReactionStore {
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        Self {
            profile_root: profile_root.into(),
        }
    }
}

impl MessageReactionStore for SqliteReactionStore {
    fn latest_row_id(
        &self,
        session_id: &str,
        role: &str,
        offset: usize,
    ) -> Result<Option<i64>, String> {
        hermes_sqlite::latest_message_row_id(&self.profile_root, session_id, role, offset)
    }

    fn message_role(&self, session_id: &str, row_id: i64) -> Result<Option<String>, String> {
        hermes_sqlite::message_role(&self.profile_root, session_id, row_id)
    }

    fn set_reaction(
        &self,
        session_id: &str,
        row_id: i64,
        emoji: Option<&str>,
        author: &str,
        now: f64,
    ) -> Result<Option<Vec<StoredReaction>>, String> {
        Ok(hermes_sqlite::set_message_reaction(
            &self.profile_root,
            session_id,
            row_id,
            emoji,
            author,
            now,
        )?
        .map(|rows| rows.into_iter().map(StoredReaction::from).collect()))
    }
}

#[derive(Clone, Debug)]
struct MemoryRow {
    role: String,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct MemoryInner {
    sessions: BTreeMap<String, BTreeMap<i64, MemoryRow>>,
    reactions: BTreeMap<(String, i64, String), (String, f64, bool)>,
}

/// In-memory reaction store for deterministic tests and hosts without a session store.
#[derive(Clone, Default)]
pub struct MemoryReactionStore {
    inner: Arc<Mutex<MemoryInner>>,
}

impl MemoryReactionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed one transcript row (`sequence` is the row id).
    pub fn add_row(&self, session_id: &str, row_id: i64, role: &str, text: &str) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .entry(session_id.to_owned())
            .or_default()
            .insert(
                row_id,
                MemoryRow {
                    role: role.to_owned(),
                    text: text.to_owned(),
                },
            );
    }
}

impl MessageReactionStore for MemoryReactionStore {
    fn latest_row_id(
        &self,
        session_id: &str,
        role: &str,
        offset: usize,
    ) -> Result<Option<i64>, String> {
        if !matches!(role, "user" | "assistant") {
            return Ok(None);
        }
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(rows) = inner.sessions.get(session_id) else {
            return Ok(None);
        };
        let mut seen = 0usize;
        for (row_id, row) in rows.iter().rev() {
            if row.role == role && !row.text.trim().is_empty() {
                if seen == offset {
                    return Ok(Some(*row_id));
                }
                seen += 1;
            }
        }
        Ok(None)
    }

    fn message_role(&self, session_id: &str, row_id: i64) -> Result<Option<String>, String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(inner
            .sessions
            .get(session_id)
            .and_then(|rows| rows.get(&row_id))
            .map(|row| row.role.clone()))
    }

    fn set_reaction(
        &self,
        session_id: &str,
        row_id: i64,
        emoji: Option<&str>,
        author: &str,
        now: f64,
    ) -> Result<Option<Vec<StoredReaction>>, String> {
        if !matches!(author, "user" | "agent") {
            return Err(format!("invalid reaction author: {author:?}"));
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(rows) = inner.sessions.get(session_id) else {
            return Ok(None);
        };
        if !rows.contains_key(&row_id) {
            return Ok(None);
        }
        let key = (session_id.to_owned(), row_id, author.to_owned());
        let emoji = emoji.map(str::trim).filter(|value| !value.is_empty());
        match (
            emoji,
            inner.reactions.get(&key).map(|(emoji, _, _)| emoji.clone()),
        ) {
            (None, _) => {
                inner.reactions.remove(&key);
            }
            (Some(emoji), Some(existing)) if existing == emoji => {
                inner.reactions.remove(&key);
            }
            (Some(emoji), _) => {
                inner.reactions.insert(key, (emoji.to_owned(), now, false));
            }
        }
        let mut out: Vec<StoredReaction> = inner
            .reactions
            .iter()
            .filter(|((session, row, _), _)| session == session_id && *row == row_id)
            .map(|((_, _, author), (emoji, at, seen))| StoredReaction {
                emoji: emoji.clone(),
                author: author.clone(),
                at: *at,
                seen: *seen,
            })
            .collect();
        out.sort_by(|left, right| {
            left.at
                .total_cmp(&right.at)
                .then_with(|| left.author.cmp(&right.author))
        });
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_matches_tapback_semantics() {
        let store = MemoryReactionStore::new();
        store.add_row("s", 1, "user", "hello");
        store.add_row("s", 2, "assistant", "");
        store.add_row("s", 3, "user", "later");
        assert_eq!(store.latest_row_id("s", "user", 0).unwrap(), Some(3));
        assert_eq!(store.latest_row_id("s", "user", 1).unwrap(), Some(1));
        assert_eq!(
            store.message_role("s", 2).unwrap().as_deref(),
            Some("assistant")
        );
        let first = store
            .set_reaction("s", 1, Some("🔥"), "agent", 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(first[0].emoji, "🔥");
        let replaced = store
            .set_reaction("s", 1, Some("👍"), "agent", 2.0)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].emoji, "👍");
        let cleared = store
            .set_reaction("s", 1, Some("👍"), "agent", 3.0)
            .unwrap()
            .unwrap();
        assert!(cleared.is_empty());
        assert!(
            store
                .set_reaction("other", 1, Some("👍"), "agent", 4.0)
                .unwrap()
                .is_none()
        );
    }
}
