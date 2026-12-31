//! Shared two-layer fetch cache substrate for external secret sources (upstream
//! `agent/secret_sources/_cache.py`).
//!
//! L1 is an in-process map; L2 is one JSON file at `<profile>/<basename>` written atomically at
//! `0600` under a `0700` parent. A TTL of zero disables both layers symmetrically. Cache problems
//! are best-effort and never block startup; values are never logged.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// SHA-256 prefix used as a cache key — never logged or displayed.
pub fn fingerprint(material: &str) -> String {
    let digest = Sha256::digest(material.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedFetch {
    pub secrets: BTreeMap<String, String>,
    pub fetched_at: f64,
}

impl CachedFetch {
    pub fn is_fresh(&self, ttl_seconds: f64, now_unix: f64) -> bool {
        ttl_seconds > 0.0 && (now_unix - self.fetched_at) < ttl_seconds
    }
}

pub fn entry_from_payload(payload: &Value) -> Option<CachedFetch> {
    let object = payload.as_object()?;
    let secrets = object.get("secrets")?.as_object()?;
    let fetched_at = object.get("fetched_at")?.as_f64()?;
    let typed = secrets
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect();
    Some(CachedFetch {
        secrets: typed,
        fetched_at,
    })
}

#[cfg(unix)]
fn tighten_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    tighten_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cache"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    fs::rename(&temp, path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    tighten_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("cache"),
        std::process::id()
    ));
    let mut file = fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path)
}

/// `<home>/<basename>`. A copy at `<home>/cache/<basename>` (where earlier releases kept the
/// secret caches) is deleted first without being read: the agent can write that folder.
pub fn current_cache_path(home_path: &Path, basename: &str) -> PathBuf {
    let legacy = home_path.join("cache").join(basename);
    let _ = fs::remove_file(legacy);
    home_path.join(basename)
}

/// Delete `<home>/<basename>` and an old `<home>/cache/<basename>` copy if present (idempotent).
pub fn remove_cache_file(home_path: &Path, basename: &str) {
    let _ = fs::remove_file(home_path.join(basename));
    let _ = fs::remove_file(home_path.join("cache").join(basename));
}

/// Atomic owner-only cache write (best-effort callers decide whether errors matter).
pub fn write_cache_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private(path, bytes)
}

/// Best-effort, profile-aware on-disk cache for fetched secret values.
#[derive(Clone, Debug)]
pub struct DiskCache {
    basename: String,
}

impl DiskCache {
    pub fn new(basename: impl Into<String>) -> Self {
        Self {
            basename: basename.into(),
        }
    }

    pub fn path(&self, home_path: &Path) -> PathBuf {
        current_cache_path(home_path, &self.basename)
    }

    pub fn read(
        &self,
        key: &str,
        ttl_seconds: f64,
        now_unix: f64,
        home_path: &Path,
    ) -> Option<CachedFetch> {
        if ttl_seconds <= 0.0 {
            return None;
        }
        let text = fs::read_to_string(self.path(home_path)).ok()?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let payload: Value = serde_json::from_str(text).ok()?;
        if payload.get("key").and_then(Value::as_str) != Some(key) {
            return None;
        }
        let entry = entry_from_payload(&payload)?;
        entry.is_fresh(ttl_seconds, now_unix).then_some(entry)
    }

    pub fn write(&self, key: &str, entry: &CachedFetch, ttl_seconds: f64, home_path: &Path) {
        if ttl_seconds <= 0.0 {
            return;
        }
        let payload = json!({
            "key": key,
            "secrets": entry.secrets,
            "fetched_at": entry.fetched_at,
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = write_private(&self.path(home_path), &bytes);
        }
    }

    pub fn clear(&self, home_path: &Path) {
        remove_cache_file(home_path, &self.basename);
    }
}

/// Two-layer cache: in-process map (L1) over a [`DiskCache`] (L2).
#[derive(Clone, Debug)]
pub struct SecretCache {
    memory: BTreeMap<String, CachedFetch>,
    disk: DiskCache,
}

impl SecretCache {
    pub fn new(basename: impl Into<String>) -> Self {
        let basename = basename.into();
        Self {
            memory: BTreeMap::new(),
            disk: DiskCache::new(basename),
        }
    }

    pub fn memory_lookup(&self, key: &str, ttl_seconds: f64, now_unix: f64) -> Option<CachedFetch> {
        self.memory
            .get(key)
            .filter(|cached| cached.is_fresh(ttl_seconds, now_unix))
            .cloned()
    }

    pub fn memory_store(&mut self, key: &str, entry: CachedFetch) {
        self.memory.insert(key.to_owned(), entry);
    }

    pub fn lookup(
        &mut self,
        key: &str,
        ttl_seconds: f64,
        now_unix: f64,
        home_path: &Path,
    ) -> Option<CachedFetch> {
        if let Some(cached) = self.memory_lookup(key, ttl_seconds, now_unix) {
            return Some(cached);
        }
        let disk = self.disk.read(key, ttl_seconds, now_unix, home_path)?;
        self.memory.insert(key.to_owned(), disk.clone());
        Some(disk)
    }

    pub fn store(
        &mut self,
        key: &str,
        entry: CachedFetch,
        ttl_seconds: f64,
        home_path: &Path,
        write_disk: bool,
    ) {
        self.memory.insert(key.to_owned(), entry.clone());
        if write_disk {
            self.disk.write(key, &entry, ttl_seconds, home_path);
        }
    }

    pub fn read_disk(
        &self,
        key: &str,
        ttl_seconds: f64,
        now_unix: f64,
        home_path: &Path,
    ) -> Option<CachedFetch> {
        self.disk.read(key, ttl_seconds, now_unix, home_path)
    }

    pub fn clear(&mut self, home_path: &Path) {
        self.memory.clear();
        self.disk.clear(home_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_respects_key_ttl_and_symmetry() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = SecretCache::new("bws_cache.json");
        let entry = CachedFetch {
            secrets: BTreeMap::from([("KEY".to_owned(), "value-123".to_owned())]),
            fetched_at: 100.0,
        };
        cache.store("k1", entry.clone(), 60.0, temp.path(), true);
        assert!(cache.lookup("k1", 60.0, 150.0, temp.path()).is_some());
        assert!(cache.lookup("k2", 60.0, 150.0, temp.path()).is_none());
        assert!(cache.lookup("k1", 60.0, 161.0, temp.path()).is_none());
        let path = temp.path().join("bws_cache.json");
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // TTL 0 disables both layers and writes nothing.
        cache.store("zero", entry.clone(), 0.0, temp.path(), true);
        assert!(cache.lookup("zero", 0.0, 100.0, temp.path()).is_none());
        cache.clear(temp.path());
        assert!(!path.exists());
    }

    #[test]
    fn legacy_cache_path_is_removed_not_read() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join("cache");
        fs::create_dir_all(&legacy).unwrap();
        let planted = legacy.join("bws_cache.json");
        fs::write(
            &planted,
            r#"{"key":"k1","secrets":{"KEY":"planted"},"fetched_at":100.0}"#,
        )
        .unwrap();
        let mut cache = SecretCache::new("bws_cache.json");
        assert!(cache.lookup("k1", 60.0, 110.0, temp.path()).is_none());
        assert!(!planted.exists());
    }
}
