//! Durable session-scoped persistence for Anthropic rejected-thinking suppression
//! (`agent/anthropic_thinking_replay.py`).
//!
//! Only fingerprints of rejected opaque `signature` / `data` values are stored, in the
//! session metadata's `model_config` under `_anthropic_rejected_thinking`, so the suppression
//! survives process restarts and resumes without mutating canonical history. Missing rows are
//! no-ops; persistence failures are silent (the in-memory set stays authoritative).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub const REJECTED_THINKING_MODEL_CONFIG_KEY: &str = "_anthropic_rejected_thinking";

/// Session-scoped store for rejected Anthropic thinking fingerprints.
pub trait RejectedThinkingStore: Send + Sync {
    /// Persisted fingerprints for `session_id` (empty when unavailable or corrupt).
    fn load(&self, session_id: &str) -> Vec<String>;

    /// Persist the complete fingerprint set for `session_id` (unsorted input is normalized).
    fn save(&self, session_id: &str, fingerprints: &[String]);
}

/// SQLite-backed store writing to the profile session's `model_config`.
pub struct ProfileRejectedThinkingStore {
    root: PathBuf,
}

impl ProfileRejectedThinkingStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl RejectedThinkingStore for ProfileRejectedThinkingStore {
    fn load(&self, session_id: &str) -> Vec<String> {
        let Ok(Some(config)) = hermes_sqlite::session_model_config(&self.root, session_id) else {
            return Vec::new();
        };
        config
            .get(REJECTED_THINKING_MODEL_CONFIG_KEY)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn save(&self, session_id: &str, fingerprints: &[String]) {
        let mut sorted: Vec<&str> = fingerprints
            .iter()
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        let mut patch = Map::new();
        patch.insert(REJECTED_THINKING_MODEL_CONFIG_KEY.to_owned(), json!(sorted));
        let _ = hermes_sqlite::merge_session_model_config(&self.root, session_id, &patch);
    }
}

/// Convenience constructor for hosts that know the active profile root.
pub fn profile_rejected_thinking_store(root: &Path) -> std::sync::Arc<dyn RejectedThinkingStore> {
    std::sync::Arc::new(ProfileRejectedThinkingStore::new(root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_sqlite::{NewSession, create_session_api};

    #[test]
    fn profile_store_round_trips_fingerprints_and_is_missing_row_safe() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = ProfileRejectedThinkingStore::new(root);
        assert!(store.load("sess").is_empty());
        store.save("sess", &["fp".into()]);
        assert!(store.load("sess").is_empty(), "missing row is a no-op");

        create_session_api(
            root,
            NewSession {
                id: Some("sess".into()),
                source: "cli".into(),
                model_config: Some(r#"{"cwd":"/work"}"#.into()),
                ..NewSession::default()
            },
        )
        .unwrap();
        store.save("sess", &["fp-b".into(), "fp-a".into(), "fp-b".into()]);
        assert_eq!(store.load("sess"), vec!["fp-a", "fp-b"]);
        let config = hermes_sqlite::session_model_config(root, "sess")
            .unwrap()
            .unwrap();
        assert_eq!(config["cwd"], "/work");
    }
}
