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
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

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

#[cfg(test)]
mod tests {
    use super::*;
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
}
