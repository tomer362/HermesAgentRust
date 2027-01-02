//! Durable MCP prompt/resource response cache with TTL, fingerprint invalidation and a
//! cross-process write lock.
//!
//! The schema cache holds tool definitions for lazy startup; prompt/resource *responses* are a
//! separate read cache. Entries are keyed by `(kind, server, key)` and checked against the
//! connection config fingerprint and an absolute expiry. Notifications invalidate the matching
//! kind/key (`resources/list_changed`, `prompts/list_changed`, `resources/updated`). The default
//! file store writes one bounded `0600` JSON file under `<profile>/cache/` using an atomic rename
//! and a `create_new` lock file with stale-lock reclaim.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::client::McpNotification;

pub const RESPONSE_CACHE_FILENAME: &str = "mcp_response_cache.json";
pub const RESPONSE_CACHE_LOCK_FILENAME: &str = "mcp_response_cache.lock";
pub const DEFAULT_RESPONSE_CACHE_TTL_SECS: f64 = 60.0;
pub const MAX_RESPONSE_CACHE_ENTRIES: usize = 512;
const MAX_SERVER_NAME_CHARS: usize = 256;
const MAX_KEY_CHARS: usize = 8192;
const MAX_VALUE_CHARS: usize = 512 * 1024;
const DEFAULT_LOCK_STALE_SECS: f64 = 30.0;

/// Which MCP read surface a cached response belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseCacheKind {
    Resource,
    Prompt,
}

impl ResponseCacheKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resource => "resource",
            Self::Prompt => "prompt",
        }
    }
}

/// One persisted cached response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResponseCacheEntry {
    pub kind: ResponseCacheKind,
    pub server: String,
    pub key: String,
    pub fingerprint: String,
    pub value: Value,
    pub written_at: f64,
    pub expires_at: f64,
}

impl ResponseCacheEntry {
    pub fn validate(&self) -> Result<(), String> {
        validate_scope(&self.server, &self.key, &self.fingerprint)?;
        if !self.written_at.is_finite() || self.written_at < 0.0 {
            return Err("written_at must be a finite timestamp".to_owned());
        }
        if !self.expires_at.is_finite() || self.expires_at <= self.written_at {
            return Err("expires_at must be after written_at".to_owned());
        }
        validate_value(&self.value)?;
        Ok(())
    }

    pub fn is_live(&self, now: f64) -> bool {
        self.expires_at > now
    }

    fn slot(&self) -> (ResponseCacheKind, String, String) {
        (self.kind, self.server.clone(), self.key.clone())
    }
}

fn validate_scope(server: &str, key: &str, fingerprint: &str) -> Result<(), String> {
    let server = server.trim();
    if server.is_empty()
        || server.chars().count() > MAX_SERVER_NAME_CHARS
        || server.chars().any(char::is_control)
    {
        return Err("server name is empty or invalid".to_owned());
    }
    let key = key.trim();
    if key.is_empty() || key.chars().count() > MAX_KEY_CHARS || key.chars().any(char::is_control) {
        return Err("cache key is empty or invalid".to_owned());
    }
    if fingerprint.is_empty()
        || fingerprint.chars().count() > 128
        || fingerprint.chars().any(char::is_control)
    {
        return Err("cache fingerprint is empty or invalid".to_owned());
    }
    Ok(())
}

fn validate_value(value: &Value) -> Result<(), String> {
    let encoded = serde_json::to_string(value).map_err(|error| error.to_string())?;
    if encoded.chars().count() > MAX_VALUE_CHARS {
        return Err("cached response exceeds the size bound".to_owned());
    }
    Ok(())
}

fn validate_ttl(now: f64, ttl_secs: f64) -> Result<(), String> {
    if !now.is_finite() || now < 0.0 {
        return Err("cache timestamp must be finite".to_owned());
    }
    if !ttl_secs.is_finite() || ttl_secs < 0.0 {
        return Err("cache ttl must be a finite non-negative number".to_owned());
    }
    Ok(())
}

/// Injectable response-cache seam. Implementations are scoped to one profile.
pub trait McpResponseCache: Send + Sync {
    fn get(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        fingerprint: &str,
        now: f64,
    ) -> Option<Value>;

    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        value: &Value,
        fingerprint: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<(), String>;

    fn invalidate_server(&self, server: &str) -> Result<usize, String>;
    fn invalidate_key(&self, kind: ResponseCacheKind, key: &str) -> Result<usize, String>;
    fn invalidate_kind(&self, kind: ResponseCacheKind) -> Result<usize, String>;

    /// Invalidate cached responses for a server notification. Tool-list notifications do not
    /// affect prompts/resources; resource/prompt list changes clear that kind, and a resource
    /// update clears the changed URI. Failures are ignored (the cache is best-effort).
    fn invalidate_notification(&self, notification: &McpNotification) {
        match notification.method.as_str() {
            "notifications/resources/list_changed" => {
                let _ = self.invalidate_kind(ResponseCacheKind::Resource);
            }
            "notifications/prompts/list_changed" => {
                let _ = self.invalidate_kind(ResponseCacheKind::Prompt);
            }
            "notifications/resources/updated" => {
                if let Some(uri) = notification
                    .params
                    .as_ref()
                    .and_then(|params| params.get("uri"))
                    .and_then(Value::as_str)
                    .filter(|uri| !uri.trim().is_empty())
                {
                    let _ = self.invalidate_key(ResponseCacheKind::Resource, uri);
                }
            }
            _ => {}
        }
    }
}

type MemoryCacheKey = (ResponseCacheKind, String, String);
type MemoryCacheMap = BTreeMap<MemoryCacheKey, ResponseCacheEntry>;

/// Bounded in-memory response cache for tests and embedders.
#[derive(Clone, Default)]
pub struct MemoryResponseCache {
    entries: Arc<Mutex<MemoryCacheMap>>,
}

impl MemoryResponseCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> Vec<ResponseCacheEntry> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl McpResponseCache for MemoryResponseCache {
    fn get(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        fingerprint: &str,
        now: f64,
    ) -> Option<Value> {
        if validate_scope(server, key, fingerprint).is_err() {
            return None;
        }
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = (kind, server.to_owned(), key.to_owned());
        let entry = guard.get(&slot)?;
        if entry.fingerprint != fingerprint || !entry.is_live(now) {
            guard.remove(&slot);
            return None;
        }
        Some(entry.value.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        value: &Value,
        fingerprint: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<(), String> {
        validate_scope(server, key, fingerprint)?;
        validate_ttl(now, ttl_secs)?;
        validate_value(value)?;
        if ttl_secs == 0.0 {
            return Ok(());
        }
        let entry = ResponseCacheEntry {
            kind,
            server: server.to_owned(),
            key: key.to_owned(),
            fingerprint: fingerprint.to_owned(),
            value: value.clone(),
            written_at: now,
            expires_at: now + ttl_secs,
        };
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|_, existing| existing.is_live(now));
        guard.insert(entry.slot(), entry);
        while guard.len() > MAX_RESPONSE_CACHE_ENTRIES {
            let oldest = guard
                .values()
                .min_by(|left, right| {
                    left.expires_at
                        .total_cmp(&right.expires_at)
                        .then_with(|| left.written_at.total_cmp(&right.written_at))
                })
                .map(ResponseCacheEntry::slot);
            match oldest {
                Some(slot) => {
                    guard.remove(&slot);
                }
                None => break,
            }
        }
        Ok(())
    }

    fn invalidate_server(&self, server: &str) -> Result<usize, String> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.len();
        guard.retain(|(_, entry_server, _), _| entry_server != server);
        Ok(before - guard.len())
    }

    fn invalidate_key(&self, kind: ResponseCacheKind, key: &str) -> Result<usize, String> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.len();
        guard.retain(|(entry_kind, _, entry_key), _| !(*entry_kind == kind && entry_key == key));
        Ok(before - guard.len())
    }

    fn invalidate_kind(&self, kind: ResponseCacheKind) -> Result<usize, String> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.len();
        guard.retain(|(entry_kind, _, _), _| *entry_kind != kind);
        Ok(before - guard.len())
    }
}

/// Durable per-profile response cache: `<profile>/cache/mcp_response_cache.json`.
#[derive(Clone, Debug)]
pub struct FileResponseCache {
    root: PathBuf,
    lock_stale_secs: f64,
}

impl FileResponseCache {
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        Self {
            root: profile_root.into(),
            lock_stale_secs: DEFAULT_LOCK_STALE_SECS,
        }
    }

    /// Override how old a lock file timestamp must be before another writer may reclaim it.
    pub fn with_lock_stale_secs(mut self, stale_secs: f64) -> Self {
        self.lock_stale_secs = stale_secs.max(0.0);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cache_path(&self) -> PathBuf {
        self.root.join("cache").join(RESPONSE_CACHE_FILENAME)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("cache").join(RESPONSE_CACHE_LOCK_FILENAME)
    }

    pub fn entries(&self) -> Vec<ResponseCacheEntry> {
        load_entries(&self.cache_path())
    }
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    ensure_private_dir(parent)?;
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
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    ensure_private_dir(parent)?;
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
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn load_entries(path: &Path) -> Vec<ResponseCacheEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    value
        .get("entries")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let entry = serde_json::from_value::<ResponseCacheEntry>(item.clone()).ok()?;
                    entry.validate().ok()?;
                    Some(entry)
                })
                .take(MAX_RESPONSE_CACHE_ENTRIES)
                .collect()
        })
        .unwrap_or_default()
}

fn save_entries(path: &Path, entries: &[ResponseCacheEntry]) -> io::Result<()> {
    let value = json!({"version": 1, "entries": entries});
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_private(path, &bytes)
}

struct FileLockGuard {
    path: PathBuf,
    held: bool,
}

impl FileLockGuard {
    fn acquire(lock_path: &Path, now: f64, stale_secs: f64) -> Result<Self, String> {
        let parent = lock_path
            .parent()
            .ok_or_else(|| "response cache lock path has no parent".to_owned())?;
        ensure_private_dir(parent).map_err(|error| error.to_string())?;
        for _ in 0..2 {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(lock_path) {
                Ok(mut file) => {
                    let stamp = if now.is_finite() && now >= 0.0 {
                        now
                    } else {
                        0.0
                    };
                    let _ = write!(file, "{stamp}");
                    let _ = file.sync_all();
                    return Ok(Self {
                        path: lock_path.to_path_buf(),
                        held: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let stamp = fs::read_to_string(lock_path)
                        .ok()
                        .and_then(|text| text.trim().parse::<f64>().ok());
                    let stale = match stamp {
                        Some(stamp) => !stamp.is_finite() || now - stamp > stale_secs,
                        // Corrupt lock contents are treated as stale so they cannot wedge writers.
                        None => true,
                    };
                    if !stale {
                        return Err("response cache lock is busy".to_owned());
                    }
                    match fs::remove_file(lock_path) {
                        Ok(()) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("response cache lock is busy".to_owned())
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if self.held {
            self.held = false;
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl McpResponseCache for FileResponseCache {
    fn get(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        fingerprint: &str,
        now: f64,
    ) -> Option<Value> {
        if validate_scope(server, key, fingerprint).is_err() {
            return None;
        }
        load_entries(&self.cache_path())
            .into_iter()
            .find_map(|entry| {
                (entry.kind == kind
                    && entry.server == server
                    && entry.key == key
                    && entry.fingerprint == fingerprint
                    && entry.is_live(now))
                .then_some(entry.value)
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        kind: ResponseCacheKind,
        server: &str,
        key: &str,
        value: &Value,
        fingerprint: &str,
        now: f64,
        ttl_secs: f64,
    ) -> Result<(), String> {
        validate_scope(server, key, fingerprint)?;
        validate_ttl(now, ttl_secs)?;
        validate_value(value)?;
        if ttl_secs == 0.0 {
            return Ok(());
        }
        let _guard = FileLockGuard::acquire(&self.lock_path(), now, self.lock_stale_secs)?;
        let entry = ResponseCacheEntry {
            kind,
            server: server.to_owned(),
            key: key.to_owned(),
            fingerprint: fingerprint.to_owned(),
            value: value.clone(),
            written_at: now,
            expires_at: now + ttl_secs,
        };
        let path = self.cache_path();
        let mut entries: Vec<ResponseCacheEntry> = load_entries(&path)
            .into_iter()
            .filter(|existing| existing.slot() != entry.slot() && existing.is_live(now))
            .collect();
        entries.push(entry);
        if entries.len() > MAX_RESPONSE_CACHE_ENTRIES {
            entries.sort_by(|left, right| {
                left.expires_at
                    .total_cmp(&right.expires_at)
                    .then_with(|| left.written_at.total_cmp(&right.written_at))
            });
            let overflow = entries.len() - MAX_RESPONSE_CACHE_ENTRIES;
            entries.drain(0..overflow);
        }
        save_entries(&path, &entries).map_err(|error| error.to_string())
    }

    fn invalidate_server(&self, server: &str) -> Result<usize, String> {
        self.retain(|entry| entry.server != server)
    }

    fn invalidate_key(&self, kind: ResponseCacheKind, key: &str) -> Result<usize, String> {
        self.retain(|entry| !(entry.kind == kind && entry.key == key))
    }

    fn invalidate_kind(&self, kind: ResponseCacheKind) -> Result<usize, String> {
        self.retain(|entry| entry.kind != kind)
    }
}

impl FileResponseCache {
    fn retain(&self, keep: impl Fn(&ResponseCacheEntry) -> bool) -> Result<usize, String> {
        let _guard = FileLockGuard::acquire(
            &self.lock_path(),
            super::oauth::now_unix(),
            self.lock_stale_secs,
        )?;
        let path = self.cache_path();
        let entries = load_entries(&path);
        let before = entries.len();
        let kept: Vec<ResponseCacheEntry> =
            entries.into_iter().filter(|entry| keep(entry)).collect();
        let removed = before - kept.len();
        if removed > 0 || path.exists() {
            save_entries(&path, &kept).map_err(|error| error.to_string())?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(method: &str, params: Option<Value>) -> McpNotification {
        McpNotification {
            method: method.to_owned(),
            params,
        }
    }

    #[test]
    fn memory_cache_ttl_fingerprint_invalidation_and_bounds() {
        let cache = MemoryResponseCache::new();
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "file://a",
                &json!({"contents": []}),
                "fp1",
                100.0,
                10.0,
            )
            .unwrap();
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://a", "fp1", 105.0)
                .is_some()
        );
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://a", "fp2", 105.0)
                .is_none()
        );
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "file://a",
                &json!({"contents": []}),
                "fp1",
                100.0,
                5.0,
            )
            .unwrap();
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://a", "fp1", 106.0)
                .is_none()
        );
        cache
            .put(
                ResponseCacheKind::Prompt,
                "srv",
                "greet",
                &json!({"messages": []}),
                "fp1",
                100.0,
                60.0,
            )
            .unwrap();
        // Resource update only clears the matching resource key.
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "file://b",
                &json!({"contents": []}),
                "fp1",
                100.0,
                60.0,
            )
            .unwrap();
        cache.invalidate_notification(&notification(
            "notifications/resources/updated",
            Some(json!({"uri": "file://a"})),
        ));
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://a", "fp1", 101.0)
                .is_none()
        );
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://b", "fp1", 101.0)
                .is_some()
        );
        // list_changed clears only its kind.
        cache.invalidate_notification(&notification("notifications/prompts/list_changed", None));
        assert!(
            cache
                .get(ResponseCacheKind::Prompt, "srv", "greet", "fp1", 101.0)
                .is_none()
        );
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "file://b", "fp1", 101.0)
                .is_some()
        );
        cache.invalidate_notification(&notification("notifications/resources/list_changed", None));
        assert!(cache.is_empty());
        // TTL zero skips storing; oversized values are rejected.
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "k",
                &json!({}),
                "fp",
                1.0,
                0.0,
            )
            .unwrap();
        assert!(cache.is_empty());
        let huge = Value::String("x".repeat(MAX_VALUE_CHARS + 1));
        assert!(
            cache
                .put(
                    ResponseCacheKind::Resource,
                    "srv",
                    "k",
                    &huge,
                    "fp",
                    1.0,
                    10.0
                )
                .is_err()
        );
        // Bounds: inserting more than the cap evicts oldest-expiry entries.
        for index in 0..=MAX_RESPONSE_CACHE_ENTRIES {
            cache
                .put(
                    ResponseCacheKind::Prompt,
                    "srv",
                    &format!("k{index}"),
                    &json!({}),
                    "fp",
                    1.0,
                    (index + 1) as f64,
                )
                .unwrap();
        }
        assert_eq!(cache.len(), MAX_RESPONSE_CACHE_ENTRIES);
        assert!(
            cache
                .get(ResponseCacheKind::Prompt, "srv", "k0", "fp", 2.0)
                .is_none()
        );
    }

    #[test]
    fn file_cache_persists_private_atomic_entries_with_ttl_and_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let cache = FileResponseCache::new(dir.path());
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "file://doc",
                &json!({"contents": [{"text": "hello"}]}),
                "fp1",
                100.0,
                30.0,
            )
            .unwrap();
        let path = cache.cache_path();
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // A fresh cache instance over the same profile persists the entry.
        let reopened = FileResponseCache::new(dir.path());
        assert_eq!(
            reopened
                .get(
                    ResponseCacheKind::Resource,
                    "srv",
                    "file://doc",
                    "fp1",
                    110.0
                )
                .unwrap(),
            json!({"contents": [{"text": "hello"}]})
        );
        // Expired, wrong fingerprint and wrong key miss.
        assert!(
            reopened
                .get(
                    ResponseCacheKind::Resource,
                    "srv",
                    "file://doc",
                    "fp1",
                    131.0
                )
                .is_none()
        );
        assert!(
            reopened
                .get(
                    ResponseCacheKind::Resource,
                    "srv",
                    "file://doc",
                    "fp2",
                    110.0
                )
                .is_none()
        );
        assert!(
            reopened
                .get(ResponseCacheKind::Prompt, "srv", "file://doc", "fp1", 110.0)
                .is_none()
        );
        // New writes prune expired entries and are visible to a third instance.
        reopened
            .put(
                ResponseCacheKind::Prompt,
                "srv",
                "greet",
                &json!({"messages": []}),
                "fp2",
                140.0,
                60.0,
            )
            .unwrap();
        let third = FileResponseCache::new(dir.path());
        assert!(
            third
                .entries()
                .iter()
                .all(|entry| entry.key != "file://doc")
        );
        assert!(
            third
                .get(ResponseCacheKind::Prompt, "srv", "greet", "fp2", 150.0)
                .is_some()
        );
        // Invalidation is durable.
        assert_eq!(third.invalidate_kind(ResponseCacheKind::Prompt).unwrap(), 1);
        assert!(FileResponseCache::new(dir.path()).entries().is_empty());
        // Corrupt cache file is tolerated as empty.
        fs::write(&path, b"{not json").unwrap();
        assert!(
            third
                .get(ResponseCacheKind::Prompt, "srv", "greet", "fp2", 150.0)
                .is_none()
        );
        third
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "new",
                &json!({}),
                "fp",
                10.0,
                60.0,
            )
            .unwrap();
        assert!(
            third
                .get(ResponseCacheKind::Resource, "srv", "new", "fp", 11.0)
                .is_some()
        );
    }

    #[test]
    fn file_cache_lock_blocks_concurrent_writers_and_reclaims_stale_locks() {
        let dir = tempfile::tempdir().unwrap();
        let cache = FileResponseCache::new(dir.path());
        // A fresh lock held by another process blocks writes and invalidations.
        let lock_path = cache.lock_path();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let fresh = super::super::oauth::now_unix();
        fs::write(&lock_path, format!("{fresh}")).unwrap();
        let error = cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "k",
                &json!({}),
                "fp",
                fresh + 10.0,
                60.0,
            )
            .unwrap_err();
        assert!(error.contains("lock"), "{error}");
        assert!(cache.invalidate_kind(ResponseCacheKind::Resource).is_err());
        assert!(lock_path.exists());
        // After the stale window (or with an old timestamp) the lock is reclaimed.
        fs::write(&lock_path, "1000").unwrap();
        cache
            .put(
                ResponseCacheKind::Resource,
                "srv",
                "k",
                &json!({}),
                "fp",
                1100.0,
                60.0,
            )
            .unwrap();
        assert!(!lock_path.exists());
        assert!(
            cache
                .get(ResponseCacheKind::Resource, "srv", "k", "fp", 1101.0)
                .is_some()
        );
        // Corrupt lock contents are treated as stale.
        fs::write(&lock_path, "not-a-timestamp").unwrap();
        cache.invalidate_server("srv").unwrap();
        assert!(!lock_path.exists());
        // Writes release the lock on drop and leave no temp files.
        let files: Vec<String> = fs::read_dir(dir.path().join("cache"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            files.iter().all(|name| !name.ends_with(".tmp")),
            "{files:?}"
        );
    }
}
