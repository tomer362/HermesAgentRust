//! Persistent registry of delivery targets confirmed unreachable (upstream `gateway/dead_targets.py`).
//!
//! Re-sending to a permanently gone chat (deleted group, blocked bot, deactivated user) every cron
//! tick wastes flood-control budget. Delivery short-circuits targets proven dead, and any later
//! successful send clears the flag. Only whole-chat deaths (`forbidden`, chat-level `not_found`) are
//! recorded; adapters self-heal thread/topic-level not-found by retrying without `reply_to`.
//!
//! Storage is a per-profile JSON file (`<profile>/gateway/dead_targets.json`); reads and writes are
//! best-effort so a corrupt or unwritable file degrades to in-memory state instead of failing a send.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Canonical key for a `(platform, chat_id)` pair.
fn normalize_key(platform: &str, chat_id: &str) -> String {
    format!(
        "{}:{}",
        platform.trim().to_ascii_lowercase(),
        chat_id.trim()
    )
}

/// One recorded dead target.
#[derive(Debug, Clone, PartialEq)]
pub struct DeadTargetEntry {
    pub platform: String,
    pub chat_id: String,
    pub reason: String,
    pub marked_at: f64,
}

/// Thread-safe, persistent set of confirmed-dead targets keyed `platform:chat_id`.
#[derive(Debug)]
pub struct DeadTargetRegistry {
    path: Option<PathBuf>,
    inner: Mutex<BTreeMap<String, DeadTargetEntry>>,
}

impl Default for DeadTargetRegistry {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl DeadTargetRegistry {
    /// The profile-local registry at `<profile_root>/gateway/dead_targets.json`.
    pub fn at_profile(profile_root: &Path) -> Self {
        Self::open(profile_root.join("gateway").join("dead_targets.json"))
    }

    /// Open (or start) a registry backed by `path`, loading any well-shaped existing entries.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut entries = BTreeMap::new();
        if let Ok(text) = fs::read_to_string(&path) {
            let text = text.trim_start_matches('\u{feff}');
            if let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(text) {
                for (key, value) in raw {
                    let Some(object) = value.as_object() else {
                        continue;
                    };
                    let platform = object
                        .get("platform")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_else(|| {
                            key.split_once(':')
                                .map(|(platform, _)| platform.trim().to_ascii_lowercase())
                                .unwrap_or_default()
                        });
                    let chat_id = object
                        .get("chat_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            key.split_once(':')
                                .map(|(_, chat)| chat.to_owned())
                                .unwrap_or_default()
                        });
                    if platform.is_empty() || chat_id.trim().is_empty() {
                        continue;
                    }
                    let normalized = normalize_key(&platform, &chat_id);
                    entries.insert(
                        normalized,
                        DeadTargetEntry {
                            platform,
                            chat_id: chat_id.trim().to_owned(),
                            reason: object
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .chars()
                                .take(200)
                                .collect(),
                            marked_at: object
                                .get("marked_at")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0),
                        },
                    );
                }
            }
        }
        Self {
            path: Some(path),
            inner: Mutex::new(entries),
        }
    }

    /// A process-local registry with no persistence.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            inner: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, DeadTargetEntry>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `(platform, chat_id)` is recorded dead.
    pub fn is_dead(&self, platform: &str, chat_id: Option<&str>) -> bool {
        let Some(chat_id) = chat_id.filter(|chat_id| !chat_id.trim().is_empty()) else {
            return false;
        };
        self.lock().contains_key(&normalize_key(platform, chat_id))
    }

    /// The recorded entry for `(platform, chat_id)`, when dead.
    pub fn get(&self, platform: &str, chat_id: Option<&str>) -> Option<DeadTargetEntry> {
        let chat_id = chat_id.filter(|chat_id| !chat_id.trim().is_empty())?;
        self.lock().get(&normalize_key(platform, chat_id)).cloned()
    }

    /// Record a target as confirmed dead. Returns `true` when newly added.
    pub fn mark_dead(&self, platform: &str, chat_id: Option<&str>, reason: &str) -> bool {
        let Some(chat_id) = chat_id.map(str::trim).filter(|chat_id| !chat_id.is_empty()) else {
            return false;
        };
        let platform = platform.trim().to_ascii_lowercase();
        let key = normalize_key(&platform, chat_id);
        let entry = DeadTargetEntry {
            platform,
            chat_id: chat_id.to_owned(),
            reason: reason.chars().take(200).collect(),
            marked_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |elapsed| elapsed.as_secs_f64()),
        };
        let existed = {
            let mut inner = self.lock();
            let existed = inner.contains_key(&key);
            inner.insert(key, entry);
            existed
        };
        self.flush();
        !existed
    }

    /// Remove a target's dead flag (self-healing). Returns `true` when it was set.
    pub fn clear(&self, platform: &str, chat_id: Option<&str>) -> bool {
        let Some(chat_id) = chat_id.map(str::trim).filter(|chat_id| !chat_id.is_empty()) else {
            return false;
        };
        let removed = self
            .lock()
            .remove(&normalize_key(platform, chat_id))
            .is_some();
        if removed {
            self.flush();
        }
        removed
    }

    /// Number of tracked dead targets.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Best-effort atomic snapshot write; failures keep the in-memory state and never break delivery.
    fn flush(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let snapshot = {
            let inner = self.lock();
            inner
                .iter()
                .map(|(key, entry)| {
                    (
                        key.clone(),
                        json!({
                            "platform": entry.platform,
                            "chat_id": entry.chat_id,
                            "reason": entry.reason,
                            "marked_at": entry.marked_at,
                        }),
                    )
                })
                .collect::<serde_json::Map<String, Value>>()
        };
        let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(snapshot)) else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let temporary = path.with_extension("json.tmp");
        if fs::write(&temporary, serialized).is_err() {
            let _ = fs::remove_file(&temporary);
            return;
        }
        if fs::rename(&temporary, path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }
}

/// Record one send outcome against the registry: a success clears a prior dead flag; a whole-chat
/// `forbidden`/chat-level `not_found` error marks the target dead (upstream `record_send_outcome`).
pub fn record_send_outcome(
    registry: &DeadTargetRegistry,
    platform: &str,
    chat_id: &str,
    error: Option<&str>,
) {
    if error.is_none() {
        registry.clear(platform, Some(chat_id));
        return;
    }
    let detail = error.unwrap_or_default();
    if let Some(kind) = crate::delivery::classify_dead_error(detail) {
        registry.mark_dead(
            platform,
            Some(chat_id),
            &format!("{kind}: {}", detail.chars().take(120).collect::<String>()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_is_dead_clear_roundtrip() {
        let registry = DeadTargetRegistry::in_memory();
        assert!(!registry.is_dead("telegram", Some("123")));
        assert!(registry.mark_dead("telegram", Some("123"), "forbidden"));
        assert!(registry.is_dead("TELEGRAM", Some(" 123 ")));
        // Idempotent: a second mark reports it already existed.
        assert!(!registry.mark_dead("telegram", Some("123"), "forbidden"));
        let entry = registry.get("telegram", Some("123")).unwrap();
        assert_eq!(entry.reason, "forbidden");
        assert_eq!(entry.platform, "telegram");
        assert!(registry.clear("telegram", Some("123")));
        assert!(!registry.clear("telegram", Some("123")));
        assert!(!registry.is_dead("telegram", Some("123")));
        assert!(!registry.mark_dead("telegram", None, "forbidden"));
        assert!(!registry.mark_dead("telegram", Some("  "), "forbidden"));
        assert!(!registry.clear("telegram", None));
    }

    #[test]
    fn persists_across_instances_and_ignores_malformed_entries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gateway").join("dead_targets.json");
        let registry = DeadTargetRegistry::open(&path);
        assert!(registry.mark_dead("telegram", Some("999"), "deleted group"));
        let reason = "x".repeat(400);
        assert!(registry.mark_dead("discord", Some("500"), &reason));

        let reopened = DeadTargetRegistry::open(&path);
        assert!(reopened.is_dead("telegram", Some("999")));
        assert_eq!(
            reopened.get("discord", Some("500")).unwrap().reason.len(),
            200
        );
        assert_eq!(reopened.len(), 2);

        // Corrupt files degrade to empty; malformed entries are skipped while valid ones survive.
        fs::write(&path, "{not valid json").unwrap();
        let corrupt = DeadTargetRegistry::open(&path);
        assert!(corrupt.is_empty());

        fs::write(
            &path,
            r#"{
                "telegram:1": {"platform":"telegram","chat_id":"1","reason":"forbidden","marked_at":12.5},
                "bad": {"platform":"telegram"},
                "also_bad": 7
            }"#,
        )
        .unwrap();
        let mixed = DeadTargetRegistry::open(&path);
        assert!(mixed.is_dead("telegram", Some("1")));
        assert_eq!(mixed.get("telegram", Some("1")).unwrap().marked_at, 12.5);
        assert_eq!(mixed.len(), 1);
    }

    #[test]
    fn unwritable_path_keeps_in_memory_state() {
        let directory = tempfile::tempdir().unwrap();
        // A directory at the target path makes persistence fail; delivery state still works.
        let path = directory.path().join("dead_targets.json");
        fs::create_dir_all(&path).unwrap();
        let registry = DeadTargetRegistry::open(&path);
        assert!(registry.mark_dead("telegram", Some("1"), "forbidden"));
        assert!(registry.is_dead("telegram", Some("1")));
        assert!(registry.clear("telegram", Some("1")));
        assert!(!registry.is_dead("telegram", Some("1")));
    }

    #[test]
    fn profile_path_lives_under_gateway_directory() {
        let directory = tempfile::tempdir().unwrap();
        let registry = DeadTargetRegistry::at_profile(directory.path());
        assert_eq!(
            registry.path().unwrap(),
            directory.path().join("gateway").join("dead_targets.json")
        );
    }
}
