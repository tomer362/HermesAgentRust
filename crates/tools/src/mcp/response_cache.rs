//! Bounded prompt/resource text response cache for MCP utility calls.
//!
//! `read_resource` and `get_prompt` results are pure reads, so an opt-in
//! `mcp_servers.<name>.response_cache: true` connection caches successful result JSON behind an
//! injectable [`McpResponseCache`] seam. The default [`MemoryResponseCache`] bounds entries,
//! per-value size and TTL with an injectable clock; notifications
//! (`notifications/resources/list_changed`, `notifications/resources/updated`,
//! `notifications/prompts/list_changed`), subscriptions and transport shutdown invalidate the
//! affected entries.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const RESPONSE_CACHE_FILENAME: &str = "mcp_response_cache.json";
pub const RESPONSE_CACHE_LOCK_FILENAME: &str = "mcp_response_cache.lock";

pub const DEFAULT_RESPONSE_CACHE_TTL_SECS: f64 = 60.0;
pub const DEFAULT_RESPONSE_CACHE_MAX_ENTRIES: usize = 64;
pub const DEFAULT_RESPONSE_CACHE_MAX_VALUE_CHARS: usize = 128 * 1024;

/// Bounded cache policy. Non-finite/negative values disable the cache safely.
#[derive(Clone, Debug, PartialEq)]
pub struct ResponseCacheConfig {
    pub ttl_secs: f64,
    pub max_entries: usize,
    pub max_value_chars: usize,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        Self {
            ttl_secs: DEFAULT_RESPONSE_CACHE_TTL_SECS,
            max_entries: DEFAULT_RESPONSE_CACHE_MAX_ENTRIES,
            max_value_chars: DEFAULT_RESPONSE_CACHE_MAX_VALUE_CHARS,
        }
    }
}

impl ResponseCacheConfig {
    fn enabled(&self) -> bool {
        self.ttl_secs.is_finite()
            && self.ttl_secs > 0.0
            && self.max_entries > 0
            && self.max_value_chars > 0
    }

    /// Parse an `mcp.response_cache` mapping (or per-server `response_cache` mapping) over the
    /// defaults. Valid fields are clamped to safe bounds; malformed/unknown fields are ignored
    /// (matching the config loader's tolerant scalar parsing).
    pub fn from_json(value: &Value) -> Self {
        let mut config = Self::default();
        if let Some(map) = value.as_object() {
            config.apply_json_fields(map);
        }
        config
    }

    fn apply_json_fields(&mut self, map: &serde_json::Map<String, Value>) {
        let number = |key: &str| -> Option<f64> {
            let value = map.get(key)?;
            match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            }
        };
        if let Some(ttl) = number("ttl_secs").or_else(|| number("ttl_seconds"))
            && ttl.is_finite()
            && ttl > 0.0
        {
            self.ttl_secs = ttl.min(MAX_RESPONSE_CACHE_TTL_SECS);
        }
        if let Some(entries) = number("max_entries")
            && entries.is_finite()
            && entries >= 1.0
        {
            self.max_entries = (entries as usize).clamp(1, MAX_RESPONSE_CACHE_MAX_ENTRIES);
        }
        if let Some(chars) = number("max_value_chars")
            && chars.is_finite()
            && chars >= 1.0
        {
            self.max_value_chars = (chars as usize).clamp(1, MAX_RESPONSE_CACHE_VALUE_CHARS);
        }
    }
}

const MAX_RESPONSE_CACHE_TTL_SECS: f64 = 86_400.0;
const MAX_RESPONSE_CACHE_MAX_ENTRIES: usize = 1024;
const MAX_RESPONSE_CACHE_VALUE_CHARS: usize = 8 * 1024 * 1024;

/// Parse `mcp_servers.<name>.response_cache`: a bool enables/disables with default bounds, a
/// mapping supports `enabled` (default true) plus the TTL/max-entry/value-size bounds.
pub fn parse_response_cache_setting(value: Option<&Value>) -> (bool, Option<ResponseCacheConfig>) {
    match value {
        None | Some(Value::Null) => (false, None),
        Some(Value::Bool(enabled)) => (*enabled, None),
        Some(Value::Object(map)) => {
            let enabled = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let mut config = ResponseCacheConfig::default();
            config.apply_json_fields(map);
            (enabled, Some(config))
        }
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => (true, None),
            _ => (false, None),
        },
        Some(Value::Number(number)) => (number.as_f64().is_some_and(|value| value != 0.0), None),
        Some(_) => (false, None),
    }
}

/// Read the top-level `mcp.response_cache` cache defaults from a profile config document.
pub fn response_cache_config_from_yaml(source: &str) -> ResponseCacheConfig {
    let Ok(document) = hermes_config::document::parse_document(source) else {
        return ResponseCacheConfig::default();
    };
    match hermes_config::document::get_path(&document, "mcp.response_cache") {
        Ok(Some(value)) => ResponseCacheConfig::from_json(value),
        _ => ResponseCacheConfig::default(),
    }
}

/// Read the profile's `mcp.response_cache` defaults (falling back to built-in defaults).
pub fn response_cache_config_for_profile(profile: &Path) -> ResponseCacheConfig {
    let Ok(source) = crate::profile_config::read_config(profile) else {
        return ResponseCacheConfig::default();
    };
    response_cache_config_from_yaml(&source)
}

/// Resolve the effective cache config for one server: a per-server mapping overrides the
/// profile defaults; a plain `response_cache: true` uses the profile defaults.
pub fn response_cache_config_for_server(
    profile: &Path,
    server: &super::config::ServerConfig,
) -> ResponseCacheConfig {
    server
        .response_cache_config
        .clone()
        .unwrap_or_else(|| response_cache_config_for_profile(profile))
}

/// Injectable wall clock returning unix seconds (fake clocks make TTL tests deterministic).
pub type ResponseCacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn system_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Injectable cache seam used by [`super::client::McpClient`].
pub trait McpResponseCache: Send + Sync {
    fn get_resource(&self, server_name: &str, uri: &str) -> Option<Value>;
    fn put_resource(&self, server_name: &str, uri: &str, result: Value);
    fn get_prompt(&self, server_name: &str, name: &str, arguments: &Value) -> Option<Value>;
    fn put_prompt(&self, server_name: &str, name: &str, arguments: &Value, result: Value);
    /// Invalidate every cached resource with this exact URI (all servers).
    fn invalidate_resource(&self, uri: &str);
    fn invalidate_resources(&self);
    fn invalidate_prompts(&self);
    fn invalidate_all(&self);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CacheKind {
    Resource,
    Prompt,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    kind: CacheKind,
    server: String,
    id: String,
}

#[derive(Clone, Debug)]
struct CacheEntry {
    value: Value,
    stored_at: f64,
    expires_at: f64,
}

#[derive(Default)]
struct CacheInner {
    entries: BTreeMap<CacheKey, CacheEntry>,
}

/// Bounded in-memory response cache with TTL and injectable clock.
pub struct MemoryResponseCache {
    config: ResponseCacheConfig,
    clock: ResponseCacheClock,
    inner: Mutex<CacheInner>,
}

impl std::fmt::Debug for MemoryResponseCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryResponseCache")
            .field("config", &self.config)
            .field("entries", &self.len())
            .finish()
    }
}

impl MemoryResponseCache {
    pub fn new(config: ResponseCacheConfig) -> Self {
        Self::with_clock(config, Arc::new(system_clock))
    }

    pub fn with_clock(config: ResponseCacheConfig, clock: ResponseCacheClock) -> Self {
        Self {
            config,
            clock,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    pub fn config(&self) -> &ResponseCacheConfig {
        &self.config
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn key_resource(server_name: &str, uri: &str) -> CacheKey {
        CacheKey {
            kind: CacheKind::Resource,
            server: server_name.to_owned(),
            id: uri.to_owned(),
        }
    }

    fn key_prompt(server_name: &str, name: &str, arguments: &Value) -> CacheKey {
        let mut canonical = String::new();
        canonical_json(arguments, &mut canonical);
        let digest = Sha256::digest(canonical.as_bytes());
        let hash: String = digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        CacheKey {
            kind: CacheKind::Prompt,
            server: server_name.to_owned(),
            id: format!("{name}:{hash}"),
        }
    }

    fn get_key(&self, key: &CacheKey) -> Option<Value> {
        if !self.config.enabled() {
            return None;
        }
        let now = self.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_expired(&mut inner, now);
        inner
            .entries
            .get(key)
            .filter(|entry| now < entry.expires_at)
            .map(|entry| entry.value.clone())
    }

    fn put_key(&self, key: CacheKey, value: Value) {
        if !self.config.enabled() {
            return;
        }
        let size = serde_json::to_string(&value)
            .map(|text| text.chars().count())
            .unwrap_or(usize::MAX);
        if size > self.config.max_value_chars {
            return;
        }
        let now = self.now();
        let entry = CacheEntry {
            value,
            stored_at: now,
            expires_at: now + self.config.ttl_secs,
        };
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_expired(&mut inner, now);
        inner.entries.insert(key, entry);
        while inner.entries.len() > self.config.max_entries {
            let oldest = inner
                .entries
                .iter()
                .min_by(|left, right| {
                    left.1
                        .stored_at
                        .total_cmp(&right.1.stored_at)
                        .then_with(|| left.0.cmp(right.0))
                })
                .map(|(key, _)| key.clone());
            match oldest {
                Some(oldest) => {
                    inner.entries.remove(&oldest);
                }
                None => break,
            }
        }
    }
}

fn prune_expired(inner: &mut CacheInner, now: f64) {
    inner.entries.retain(|_, entry| now < entry.expires_at);
}

fn canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical_json(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        _ => out.push_str(&value.to_string()),
    }
}

impl McpResponseCache for MemoryResponseCache {
    fn get_resource(&self, server_name: &str, uri: &str) -> Option<Value> {
        self.get_key(&Self::key_resource(server_name, uri))
    }

    fn put_resource(&self, server_name: &str, uri: &str, result: Value) {
        self.put_key(Self::key_resource(server_name, uri), result);
    }

    fn get_prompt(&self, server_name: &str, name: &str, arguments: &Value) -> Option<Value> {
        self.get_key(&Self::key_prompt(server_name, name, arguments))
    }

    fn put_prompt(&self, server_name: &str, name: &str, arguments: &Value, result: Value) {
        self.put_key(Self::key_prompt(server_name, name, arguments), result);
    }

    fn invalidate_resource(&self, uri: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .entries
            .retain(|key, _| !(key.kind == CacheKind::Resource && key.id == uri));
    }

    fn invalidate_resources(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .entries
            .retain(|key, _| key.kind != CacheKind::Resource);
    }

    fn invalidate_prompts(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.entries.retain(|key, _| key.kind != CacheKind::Prompt);
    }

    fn invalidate_all(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .clear();
    }

    fn len(&self) -> usize {
        if !self.config.enabled() {
            return 0;
        }
        let now = self.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune_expired(&mut inner, now);
        inner.entries.len()
    }
}

/// Durable per-profile response cache backed by
/// `<profile>/cache/mcp_response_cache.json` (`0600`, atomic writes) with a cross-process
/// `create_new` write lock (`mcp_response_cache.lock`, stale/corrupt reclaim). Uses the same
/// bounded TTL policy, canonical prompt keys and invalidation contract as
/// [`MemoryResponseCache`], so cached responses survive process restarts and two processes
/// sharing one profile do not clobber each other's writes.
pub struct FileResponseCache {
    root: PathBuf,
    config: ResponseCacheConfig,
    clock: ResponseCacheClock,
    lock_stale_secs: f64,
}

impl std::fmt::Debug for FileResponseCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileResponseCache")
            .field("root", &self.root)
            .field("config", &self.config)
            .field("entries", &self.len())
            .finish()
    }
}

fn kind_label(kind: CacheKind) -> &'static str {
    match kind {
        CacheKind::Resource => "resource",
        CacheKind::Prompt => "prompt",
    }
}

fn parse_kind(value: &str) -> Option<CacheKind> {
    match value {
        "resource" => Some(CacheKind::Resource),
        "prompt" => Some(CacheKind::Prompt),
        _ => None,
    }
}

fn cache_field_ok(value: &str, max_chars: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && value.chars().count() <= max_chars
        && !value.chars().any(char::is_control)
}

#[cfg(unix)]
fn ensure_private_cache_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_cache_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private_cache(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    ensure_private_cache_dir(parent)?;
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
fn write_private_cache(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    ensure_private_cache_dir(parent)?;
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

struct CacheFileLock {
    path: PathBuf,
    held: bool,
}

impl CacheFileLock {
    fn acquire(lock_path: &Path, now: f64, stale_secs: f64) -> Option<Self> {
        if let Some(parent) = lock_path.parent() {
            let _ = ensure_private_cache_dir(parent);
        }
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
                    return Some(Self {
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
                        None => true,
                    };
                    if !stale {
                        return None;
                    }
                    match fs::remove_file(lock_path) {
                        Ok(()) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(_) => return None,
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for CacheFileLock {
    fn drop(&mut self) {
        if self.held {
            self.held = false;
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl FileResponseCache {
    pub fn new(profile_root: impl Into<PathBuf>, config: ResponseCacheConfig) -> Self {
        Self {
            root: profile_root.into(),
            config,
            clock: Arc::new(system_clock),
            lock_stale_secs: 30.0,
        }
    }

    pub fn with_clock(mut self, clock: ResponseCacheClock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_lock_stale_secs(mut self, stale_secs: f64) -> Self {
        self.lock_stale_secs = stale_secs.max(0.0);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &ResponseCacheConfig {
        &self.config
    }

    pub fn cache_path(&self) -> PathBuf {
        self.root.join("cache").join(RESPONSE_CACHE_FILENAME)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("cache").join(RESPONSE_CACHE_LOCK_FILENAME)
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn load(&self) -> CacheInner {
        let Ok(text) = fs::read_to_string(self.cache_path()) else {
            return CacheInner::default();
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return CacheInner::default();
        };
        let mut inner = CacheInner::default();
        for item in value
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(object) = item.as_object() else {
                continue;
            };
            let Some(kind) = object
                .get("kind")
                .and_then(Value::as_str)
                .and_then(parse_kind)
            else {
                continue;
            };
            let Some(server) = object.get("server").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = object.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !cache_field_ok(server, 256) || !cache_field_ok(id, 8192) {
                continue;
            }
            let Some(value) = object.get("value").cloned() else {
                continue;
            };
            let Some(stored_at) = object
                .get("stored_at")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
            else {
                continue;
            };
            let Some(expires_at) = object
                .get("expires_at")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
            else {
                continue;
            };
            if expires_at <= stored_at {
                continue;
            }
            inner.entries.insert(
                CacheKey {
                    kind,
                    server: server.to_owned(),
                    id: id.to_owned(),
                },
                CacheEntry {
                    value,
                    stored_at,
                    expires_at,
                },
            );
        }
        inner
    }

    fn save(&self, inner: &CacheInner) -> Result<(), String> {
        let path = self.cache_path();
        let entries: Vec<Value> = inner
            .entries
            .iter()
            .map(|(key, entry)| {
                json!({
                    "kind": kind_label(key.kind),
                    "server": key.server,
                    "id": key.id,
                    "value": entry.value,
                    "stored_at": entry.stored_at,
                    "expires_at": entry.expires_at,
                })
            })
            .collect();
        let bytes = serde_json::to_vec(&json!({"version": 1, "entries": entries}))
            .map_err(|error| error.to_string())?;
        write_private_cache(&path, &bytes).map_err(|error| error.to_string())
    }

    fn mutate(&self, change: impl FnOnce(&mut CacheInner) -> bool) {
        let now = self.now();
        let Some(_lock) = CacheFileLock::acquire(&self.lock_path(), now, self.lock_stale_secs)
        else {
            return;
        };
        let mut inner = self.load();
        if change(&mut inner) {
            let _ = self.save(&inner);
        }
    }

    fn get_key(&self, key: &CacheKey) -> Option<Value> {
        if !self.config.enabled() {
            return None;
        }
        let now = self.now();
        self.load()
            .entries
            .get(key)
            .filter(|entry| now < entry.expires_at)
            .map(|entry| entry.value.clone())
    }

    fn put_key(&self, key: CacheKey, value: Value) {
        if !self.config.enabled() {
            return;
        }
        let size = serde_json::to_string(&value)
            .map(|text| text.chars().count())
            .unwrap_or(usize::MAX);
        if size > self.config.max_value_chars {
            return;
        }
        let now = self.now();
        let Some(_lock) = CacheFileLock::acquire(&self.lock_path(), now, self.lock_stale_secs)
        else {
            return;
        };
        let mut inner = self.load();
        prune_expired(&mut inner, now);
        inner.entries.insert(
            key,
            CacheEntry {
                value,
                stored_at: now,
                expires_at: now + self.config.ttl_secs,
            },
        );
        while inner.entries.len() > self.config.max_entries {
            let oldest = inner
                .entries
                .iter()
                .min_by(|left, right| {
                    left.1
                        .stored_at
                        .total_cmp(&right.1.stored_at)
                        .then_with(|| left.0.cmp(right.0))
                })
                .map(|(key, _)| key.clone());
            match oldest {
                Some(oldest) => {
                    inner.entries.remove(&oldest);
                }
                None => break,
            }
        }
        let _ = self.save(&inner);
    }

    /// Invalidate every cached response for one server (for server removal/config changes).
    pub fn invalidate_server(&self, server_name: &str) {
        self.mutate(|inner| {
            let before = inner.entries.len();
            inner.entries.retain(|key, _| key.server != server_name);
            before != inner.entries.len()
        });
    }
}

impl McpResponseCache for FileResponseCache {
    fn get_resource(&self, server_name: &str, uri: &str) -> Option<Value> {
        self.get_key(&CacheKey {
            kind: CacheKind::Resource,
            server: server_name.to_owned(),
            id: uri.to_owned(),
        })
    }

    fn put_resource(&self, server_name: &str, uri: &str, result: Value) {
        self.put_key(
            CacheKey {
                kind: CacheKind::Resource,
                server: server_name.to_owned(),
                id: uri.to_owned(),
            },
            result,
        );
    }

    fn get_prompt(&self, server_name: &str, name: &str, arguments: &Value) -> Option<Value> {
        self.get_key(&key_prompt_for(server_name, name, arguments))
    }

    fn put_prompt(&self, server_name: &str, name: &str, arguments: &Value, result: Value) {
        self.put_key(key_prompt_for(server_name, name, arguments), result);
    }

    fn invalidate_resource(&self, uri: &str) {
        self.mutate(|inner| {
            let before = inner.entries.len();
            inner
                .entries
                .retain(|key, _| !(key.kind == CacheKind::Resource && key.id == uri));
            before != inner.entries.len()
        });
    }

    fn invalidate_resources(&self) {
        self.mutate(|inner| {
            let before = inner.entries.len();
            inner
                .entries
                .retain(|key, _| key.kind != CacheKind::Resource);
            before != inner.entries.len()
        });
    }

    fn invalidate_prompts(&self) {
        self.mutate(|inner| {
            let before = inner.entries.len();
            inner.entries.retain(|key, _| key.kind != CacheKind::Prompt);
            before != inner.entries.len()
        });
    }

    fn invalidate_all(&self) {
        self.mutate(|inner| {
            if inner.entries.is_empty() {
                return false;
            }
            inner.entries.clear();
            true
        });
    }

    fn len(&self) -> usize {
        if !self.config.enabled() {
            return 0;
        }
        let now = self.now();
        let mut inner = self.load();
        prune_expired(&mut inner, now);
        inner.entries.len()
    }
}

fn key_prompt_for(server_name: &str, name: &str, arguments: &Value) -> CacheKey {
    let mut canonical = String::new();
    canonical_json(arguments, &mut canonical);
    let digest = Sha256::digest(canonical.as_bytes());
    let hash: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    CacheKey {
        kind: CacheKind::Prompt,
        server: server_name.to_owned(),
        id: format!("{name}:{hash}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::parse_servers;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fake_clock(initial: f64) -> (Arc<AtomicU64>, ResponseCacheClock) {
        let millis = Arc::new(AtomicU64::new((initial * 1000.0) as u64));
        let clock_source = Arc::clone(&millis);
        (
            millis,
            Arc::new(move || clock_source.load(Ordering::SeqCst) as f64 / 1000.0),
        )
    }

    fn set_clock(millis: &AtomicU64, seconds: f64) {
        millis.store((seconds * 1000.0) as u64, Ordering::SeqCst);
    }

    #[test]
    fn caches_hits_ttl_expiry_and_key_isolation() {
        let (clock, clock_fn) = fake_clock(100.0);
        let cache = MemoryResponseCache::with_clock(
            ResponseCacheConfig {
                ttl_secs: 10.0,
                ..ResponseCacheConfig::default()
            },
            clock_fn,
        );
        let resource = json!({"contents": [{"uri": "file:///a", "text": "hello"}]});
        cache.put_resource("srv", "file:///a", resource.clone());
        assert_eq!(
            cache.get_resource("srv", "file:///a"),
            Some(resource.clone())
        );
        assert!(cache.get_resource("srv", "file:///b").is_none());
        assert!(cache.get_resource("other", "file:///a").is_none());
        assert_eq!(cache.len(), 1);

        // Prompt arguments are canonicalized, so key order does not split the entry.
        let prompt = json!({"messages": [{"role": "user", "content": "hi"}]});
        cache.put_prompt("srv", "greet", &json!({"a": 1, "b": 2}), prompt.clone());
        assert_eq!(
            cache.get_prompt("srv", "greet", &json!({"b": 2, "a": 1})),
            Some(prompt.clone())
        );
        assert!(cache.get_prompt("srv", "greet", &json!({"a": 1})).is_none());
        assert_eq!(cache.len(), 2);

        // TTL expiry is driven by the injected clock (no real sleeps).
        set_clock(&clock, 109.5);
        assert!(cache.get_resource("srv", "file:///a").is_some());
        set_clock(&clock, 110.0);
        assert!(cache.get_resource("srv", "file:///a").is_none());
        assert!(
            cache
                .get_prompt("srv", "greet", &json!({"a": 1, "b": 2}))
                .is_none()
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn entry_and_value_bounds_and_invalidation() {
        let (clock, clock_fn) = fake_clock(100.0);
        let cache = MemoryResponseCache::with_clock(
            ResponseCacheConfig {
                ttl_secs: 60.0,
                max_entries: 2,
                max_value_chars: 64,
            },
            clock_fn,
        );
        cache.put_resource("srv", "u1", json!({"contents": []}));
        set_clock(&clock, 101.0);
        cache.put_resource("srv", "u2", json!({"contents": []}));
        set_clock(&clock, 102.0);
        cache.put_resource("srv", "u3", json!({"contents": []}));
        // Oldest entry was evicted.
        assert!(cache.get_resource("srv", "u1").is_none());
        assert!(cache.get_resource("srv", "u2").is_some());
        assert!(cache.get_resource("srv", "u3").is_some());
        assert_eq!(cache.len(), 2);

        // Oversized values are skipped fail-safe.
        cache.put_resource("srv", "big", json!({"contents": ["x".repeat(100)]}));
        assert!(cache.get_resource("srv", "big").is_none());
        assert_eq!(cache.len(), 2);

        cache.put_prompt("srv", "p", &json!({}), json!({"messages": []}));
        // resources invalidation leaves prompts.
        cache.invalidate_resources();
        assert!(cache.get_resource("srv", "u2").is_none());
        assert!(cache.get_prompt("srv", "p", &json!({})).is_some());
        cache.put_resource("srv", "u4", json!({"contents": []}));
        cache.invalidate_resource("u4");
        assert!(cache.get_resource("srv", "u4").is_none());
        cache.invalidate_prompts();
        assert!(cache.is_empty());
        cache.put_resource("srv", "u5", json!({"contents": []}));
        cache.invalidate_all();
        assert!(cache.is_empty());

        // Disabled configs never cache.
        let disabled = MemoryResponseCache::with_clock(
            ResponseCacheConfig {
                ttl_secs: 0.0,
                ..ResponseCacheConfig::default()
            },
            Arc::new(|| 100.0),
        );
        disabled.put_resource("srv", "u", json!({"contents": []}));
        assert!(disabled.get_resource("srv", "u").is_none());
        assert_eq!(disabled.len(), 0);
    }

    #[test]
    fn file_cache_persists_private_atomic_entries_with_ttl_and_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let (_clock, clock_fn) = fake_clock(100.0);
        let config = ResponseCacheConfig {
            ttl_secs: 30.0,
            max_entries: 4,
            max_value_chars: 4096,
        };
        let cache = FileResponseCache::new(dir.path(), config.clone()).with_clock(clock_fn);
        cache.put_resource(
            "srv",
            "file:///doc",
            json!({"contents": [{"text": "hello"}]}),
        );
        assert_eq!(
            cache.get_resource("srv", "file:///doc"),
            Some(json!({"contents": [{"text": "hello"}]}))
        );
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
        // Prompt arguments are canonicalized and persisted across cache instances.
        cache.put_prompt(
            "srv",
            "greet",
            &json!({"a": 1, "b": 2}),
            json!({"messages": [{"role": "user", "content": "hi"}]}),
        );
        let (clock2, clock2_fn) = fake_clock(110.0);
        let reopened = FileResponseCache::new(dir.path(), config).with_clock(clock2_fn);
        assert_eq!(
            reopened.get_prompt("srv", "greet", &json!({"b": 2, "a": 1})),
            Some(json!({"messages": [{"role": "user", "content": "hi"}]}))
        );
        assert_eq!(
            reopened.get_resource("srv", "file:///doc"),
            Some(json!({"contents": [{"text": "hello"}]}))
        );
        // TTL expiry follows the injected clock and is not persisted as an error.
        set_clock(&clock2, 131.0);
        assert!(reopened.get_resource("srv", "file:///doc").is_none());
        assert!(
            reopened
                .get_prompt("srv", "greet", &json!({"a": 1, "b": 2}))
                .is_none()
        );

        // Writes prune expired entries, and invalidation is durable.
        let (_clock3, clock3_fn) = fake_clock(200.0);
        let third = FileResponseCache::new(
            dir.path(),
            ResponseCacheConfig {
                ttl_secs: 60.0,
                max_entries: 4,
                max_value_chars: 4096,
            },
        )
        .with_clock(clock3_fn.clone());
        third.put_resource("srv", "new", json!({"contents": []}));
        assert_eq!(third.len(), 1);
        third.invalidate_server("other");
        assert_eq!(third.len(), 1);
        third.invalidate_resource("new");
        assert_eq!(third.len(), 0);
        let fourth = FileResponseCache::new(
            dir.path(),
            ResponseCacheConfig {
                ttl_secs: 60.0,
                max_entries: 4,
                max_value_chars: 4096,
            },
        )
        .with_clock(clock3_fn);
        assert_eq!(fourth.len(), 0);

        // Corrupt files fail soft as an empty cache.
        fs::write(&path, b"{not json").unwrap();
        assert!(fourth.get_resource("srv", "new").is_none());
        fourth.put_resource("srv", "after", json!({"contents": []}));
        assert!(fourth.get_resource("srv", "after").is_some());
    }

    #[test]
    fn file_cache_lock_blocks_writers_and_reclaims_stale_or_corrupt_locks() {
        let dir = tempfile::tempdir().unwrap();
        let (clock, clock_fn) = fake_clock(1000.0);
        let cache = FileResponseCache::new(
            dir.path(),
            ResponseCacheConfig {
                ttl_secs: 60.0,
                ..ResponseCacheConfig::default()
            },
        )
        .with_clock(Arc::clone(&clock_fn))
        .with_lock_stale_secs(30.0);
        let lock_path = cache.lock_path();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        fs::write(&lock_path, "1000").unwrap();
        set_clock(&clock, 1010.0);
        cache.put_resource("srv", "blocked", json!({"contents": []}));
        assert!(cache.get_resource("srv", "blocked").is_none());
        assert!(lock_path.exists());
        // After the stale window the lock is reclaimed and the write succeeds.
        set_clock(&clock, 1100.0);
        cache.put_resource("srv", "allowed", json!({"contents": []}));
        assert!(cache.get_resource("srv", "allowed").is_some());
        assert!(!lock_path.exists());
        // Corrupt lock contents are treated as stale.
        fs::write(&lock_path, "not-a-timestamp").unwrap();
        cache.invalidate_all();
        assert!(!lock_path.exists());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn cache_config_parses_mapping_bounds_and_profile_defaults() {
        assert_eq!(parse_response_cache_setting(None), (false, None));
        assert_eq!(
            parse_response_cache_setting(Some(&json!(false))),
            (false, None)
        );
        assert_eq!(
            parse_response_cache_setting(Some(&json!(true))),
            (true, None)
        );
        assert_eq!(
            parse_response_cache_setting(Some(&json!("yes"))),
            (true, None)
        );
        let (enabled, config) = parse_response_cache_setting(Some(&json!({
            "enabled": true,
            "ttl_secs": 12.5,
            "max_entries": 100000,
            "max_value_chars": 2048
        })));
        assert!(enabled);
        assert_eq!(
            config.unwrap(),
            ResponseCacheConfig {
                ttl_secs: 12.5,
                max_entries: MAX_RESPONSE_CACHE_MAX_ENTRIES,
                max_value_chars: 2048,
            }
        );
        let (enabled, config) = parse_response_cache_setting(Some(&json!({
            "enabled": false,
            "ttl_seconds": "30",
            "max_entries": 2
        })));
        assert!(!enabled);
        let config = config.unwrap();
        assert_eq!(config.ttl_secs, 30.0);
        assert_eq!(config.max_entries, 2);
        assert_eq!(
            config.max_value_chars,
            DEFAULT_RESPONSE_CACHE_MAX_VALUE_CHARS
        );
        // Malformed/out-of-range fields fall back to valid defaults instead of disabling.
        let (enabled, config) = parse_response_cache_setting(Some(&json!({
            "ttl_secs": "soon",
            "max_entries": -5,
            "max_value_chars": 0
        })));
        assert!(enabled);
        assert_eq!(config.unwrap(), ResponseCacheConfig::default());
        // Top-level YAML `mcp.response_cache` defaults apply; malformed/missing sections fall back.
        let yaml = "mcp:\n  response_cache:\n    ttl_secs: 45\n    max_entries: 12\n    max_value_chars: 4096\n";
        let parsed = response_cache_config_from_yaml(yaml);
        assert_eq!(parsed.ttl_secs, 45.0);
        assert_eq!(parsed.max_entries, 12);
        assert_eq!(parsed.max_value_chars, 4096);
        assert_eq!(
            response_cache_config_from_yaml("mcp:\n  response_cache: bad\n"),
            ResponseCacheConfig::default()
        );
        assert_eq!(
            response_cache_config_from_yaml("model: {}\n"),
            ResponseCacheConfig::default()
        );

        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        std::fs::write(profile.join("config.yaml"), yaml).unwrap();
        assert_eq!(response_cache_config_for_profile(profile), parsed);
        let servers = parse_servers(
            "mcp_servers:\n  cached:\n    command: fake\n    response_cache: true\n  mapped:\n    command: fake\n    response_cache:\n      ttl_secs: 9\n      max_entries: 3\n      max_value_chars: 500\n  plain:\n    command: fake\n",
        );
        assert!(servers["cached"].response_cache);
        assert!(servers["cached"].response_cache_config.is_none());
        assert_eq!(
            response_cache_config_for_server(profile, &servers["cached"]),
            parsed
        );
        assert!(servers["mapped"].response_cache);
        let mapped = response_cache_config_for_server(profile, &servers["mapped"]);
        assert_eq!(
            mapped,
            ResponseCacheConfig {
                ttl_secs: 9.0,
                max_entries: 3,
                max_value_chars: 500,
            }
        );
        assert!(!servers["plain"].response_cache);
        assert!(servers["plain"].response_cache_config.is_none());
    }
}
