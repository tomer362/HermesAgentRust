//! Shared cross-process Skills Hub index cache (`tools/skills_hub.py::_read_index_cache` /
//! `_write_index_cache` and `tools/skills_hub_models.py::{_cached_metas,_cache_metas,_memo_json}`).
//!
//! Cache files live under `<profile>/skills/.hub/index-cache/<key>.json`, carry an mtime TTL,
//! are written atomically under a sibling file lock so two CLI processes cannot observe a
//! partial JSON document, and place a `.ignore` guard in `.hub/` because cached community text
//! may contain prompt-injection payloads.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Upstream `INDEX_CACHE_TTL` (1 hour).
pub const DEFAULT_INDEX_CACHE_TTL_SECS: u64 = 3600;
const MAX_KEY_PREFIX: usize = 80;

#[derive(Clone, Debug)]
pub struct IndexCache {
    dir: PathBuf,
    ttl: Duration,
}

impl IndexCache {
    pub fn new(dir: impl Into<PathBuf>, ttl: Duration) -> Self {
        Self {
            dir: dir.into(),
            ttl,
        }
    }

    pub fn with_default_ttl(dir: impl Into<PathBuf>) -> Self {
        Self::new(dir, Duration::from_secs(DEFAULT_INDEX_CACHE_TTL_SECS))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    fn path_for(&self, key: &str) -> PathBuf {
        let safe: String = key
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                    ch
                } else {
                    '_'
                }
            })
            .take(MAX_KEY_PREFIX)
            .collect();
        let digest = Sha256::digest(key.as_bytes());
        let suffix: String = digest
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let stem = if safe.is_empty() {
            suffix
        } else {
            format!("{safe}-{suffix}")
        };
        self.dir.join(format!("{stem}.json"))
    }

    fn read_at(path: &Path, max_age: Option<Duration>) -> Option<Value> {
        let metadata = fs::metadata(path).ok()?;
        if let Some(max_age) = max_age {
            let modified = metadata.modified().ok()?;
            let age = SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default();
            if age > max_age {
                return None;
            }
        }
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// Fresh (within TTL) cached JSON value, or `None` on miss/expiry/corruption.
    pub fn read_json(&self, key: &str) -> Option<Value> {
        Self::read_at(&self.path_for(key), Some(self.ttl))
    }

    /// Cached JSON value regardless of TTL (stale fallback on fetch failure).
    pub fn read_json_stale(&self, key: &str) -> Option<Value> {
        Self::read_at(&self.path_for(key), None)
    }

    /// Persist `data` atomically under `<dir>/<key>.json`. Best-effort: failures are ignored, like
    /// upstream `_write_index_cache`.
    pub fn write_json(&self, key: &str, data: &Value) {
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        // Cached community text is untrusted: keep ripgrep/.ignore-aware tools out of `.hub/`.
        if self.dir.file_name().and_then(|name| name.to_str()) == Some("index-cache")
            && let Some(hub) = self.dir.parent()
        {
            let ignore = hub.join(".ignore");
            if !ignore.exists() {
                let _ = fs::write(ignore, "# Exclude hub internals from search tools\n*\n");
            }
        }
        let path = self.path_for(key);
        let lock = path.with_extension("lock");
        let _held = hermes_config::file_lock::FileLock::acquire(&lock).ok();
        let Ok(rendered) = serde_json::to_string(data) else {
            return;
        };
        let Ok(mut temp) = tempfile::NamedTempFile::new_in(&self.dir) else {
            return;
        };
        if temp
            .write_all(rendered.as_bytes())
            .and_then(|()| temp.write_all(b"\n"))
            .is_ok()
        {
            let _ = temp.persist(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cache_round_trips_across_instances_and_honors_ttl() {
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("skills/.hub");
        let dir = hub.join("index-cache");
        let writer = IndexCache::with_default_ttl(&dir);
        writer.write_json("clawhub_catalog_v1", &json!({"items": [1, 2]}));
        // A separate instance (cross-process stand-in) sees the same file.
        let reader = IndexCache::with_default_ttl(&dir);
        assert_eq!(
            reader.read_json("clawhub_catalog_v1").unwrap(),
            json!({"items": [1, 2]})
        );
        assert!(hub.join(".ignore").is_file());

        // Expire the entry through its mtime without sleeping.
        let entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("clawhub_catalog_v1-") && n.ends_with(".json"))
            })
            .collect();
        assert_eq!(entries.len(), 1);
        let handle = std::fs::OpenOptions::new()
            .write(true)
            .open(&entries[0])
            .unwrap();
        handle.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        assert!(reader.read_json("clawhub_catalog_v1").is_none());
        assert_eq!(
            reader.read_json_stale("clawhub_catalog_v1").unwrap(),
            json!({"items": [1, 2]})
        );
    }
}
