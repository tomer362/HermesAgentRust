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
