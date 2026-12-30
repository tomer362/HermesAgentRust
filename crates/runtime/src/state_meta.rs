//! Small persistence seam shared by runtime-owned session state (`goal:*`, `heartbeat:*`).
//!
//! The trait matches upstream `state_meta` rows: a string key/value store per profile. The
//! SQLite implementation lives in `hermes-sqlite` so this crate stays storage-agnostic.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// A per-profile string key/value store backed by the session database's `state_meta` table.
pub trait StateMetaStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;

    /// Compare-and-set one row: write `value` only while the stored row is still exactly
    /// `expected` (`None` expects no row). Returns whether this call wrote. Mirrors upstream
    /// `state_meta.replace`, used by loop tick claims, heartbeat fires and other serialized
    /// automation so a stop/replace from another manager wins over a stale local snapshot.
    fn replace(&self, key: &str, expected: Option<&str>, value: &str) -> Result<bool, String> {
        let current = self.get(key)?;
        if current.as_deref() != expected {
            return Ok(false);
        }
        self.set(key, value)?;
        Ok(true)
    }

    /// Every `(key, value)` whose key starts with `prefix`, ordered by key.
    fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let all = self.get(prefix)?;
        Ok(all
            .into_iter()
            .map(|value| (prefix.to_owned(), value))
            .collect())
    }
}

/// In-memory store for tests and embedders without a session database.
#[derive(Default)]
pub struct MemoryStateMeta {
    entries: Mutex<BTreeMap<String, String>>,
}

impl MemoryStateMeta {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> BTreeMap<String, String> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl StateMetaStore for MemoryStateMeta {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn replace(&self, key: &str, expected: Option<&str>, value: &str) -> Result<bool, String> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.get(key).map(String::as_str) != expected {
            return Ok(false);
        }
        entries.insert(key.to_owned(), value.to_owned());
        Ok(true)
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect())
    }
}
