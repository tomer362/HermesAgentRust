//! Per-session prompt-cache host cache across gateway turns.
//!
//! The api_server builds a fresh model/tool set per request. Without a shared cache each turn
//! would create a new [`PromptCacheHost`] and lose the in-flight keep-alive timer, learned clock
//! state and route memory between turns. This registry parks one host per
//! `(profile, session, route, cache policy, replay credential fingerprint)` with a bounded LRU.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_providers::prompt_cache_lifecycle::{PromptCacheHost, WarmConfig};
use sha2::{Digest, Sha256};

const DEFAULT_MAX_SIZE: usize = 128;
const DEFAULT_IDLE_TTL_SECS: f64 = 3600.0;

type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Clone)]
struct Entry {
    host: PromptCacheHost,
    last_used: f64,
}

/// Bounded cache of live gateway prompt-cache hosts.
pub struct ApiServerPromptCacheSessions {
    entries: Mutex<BTreeMap<String, Entry>>,
    max_size: usize,
    idle_ttl_secs: f64,
    clock: Clock,
}

impl Default for ApiServerPromptCacheSessions {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SIZE)
    }
}

impl ApiServerPromptCacheSessions {
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            max_size: max_size.max(1),
            idle_ttl_secs: DEFAULT_IDLE_TTL_SECS,
            clock: Arc::new(system_now_secs),
        }
    }

    /// Deterministic clock injection for tests (seconds).
    #[cfg(test)]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Digest of the route's API key (never store the raw credential in the key).
    pub fn replay_key_fingerprint(api_key: Option<&str>) -> String {
        match api_key.filter(|key| !key.trim().is_empty()) {
            Some(key) => {
                let digest = Sha256::digest(key.trim().as_bytes());
                digest
                    .iter()
                    .take(8)
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            }
            None => "none".to_owned(),
        }
    }

    fn profile_key(profile_root: &Path) -> String {
        fs::canonicalize(profile_root)
            .unwrap_or_else(|_| profile_root.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    fn cache_key(profile_root: &Path, config: &WarmConfig, replay_key: &str) -> String {
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            Self::profile_key(profile_root),
            config.session_id,
            config.provider,
            config.base_url,
            config.model,
            config.api_mode,
            config.source.as_deref().unwrap_or(""),
            config
                .generation
                .map_or("-".to_owned(), |value| value.to_string()),
            config.use_prompt_caching,
            config.cache_disabled,
            config
                .store_path
                .as_ref()
                .map_or_else(String::new, |path| path.display().to_string()),
            replay_key,
        )
    }

    /// Reuse the session's parked host when its route/config/credential fingerprint matches.
    pub fn get(
        &self,
        profile_root: &Path,
        config: &WarmConfig,
        replay_key_fp: &str,
    ) -> Option<PromptCacheHost> {
        if config.session_id.trim().is_empty() {
            return None;
        }
        let key = Self::cache_key(profile_root, config, replay_key_fp);
        let now = (self.clock)();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.get_mut(&key)?;
        if now - entry.last_used > self.idle_ttl_secs || entry.last_used > now + 86_400.0 {
            entries.remove(&key);
            return None;
        }
        entry.last_used = now;
        Some(entry.host.clone())
    }

    /// Park a freshly-built host under its key, evicting expired and least-recently-used entries.
    pub fn insert(
        &self,
        profile_root: &Path,
        config: &WarmConfig,
        replay_key_fp: &str,
        host: PromptCacheHost,
    ) {
        if config.session_id.trim().is_empty() {
            return;
        }
        let key = Self::cache_key(profile_root, config, replay_key_fp);
        let now = (self.clock)();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let expired: Vec<String> = entries
            .iter()
            .filter(|(entry_key, entry)| {
                **entry_key != key
                    && (now - entry.last_used > self.idle_ttl_secs
                        || entry.last_used > now + 86_400.0)
            })
            .map(|(entry_key, _)| entry_key.clone())
            .collect();
        for expired_key in expired {
            entries.remove(&expired_key);
        }
        entries.insert(
            key.clone(),
            Entry {
                host,
                last_used: now,
            },
        );
        while entries.len() > self.max_size {
            let Some(evict_key) = entries
                .iter()
                .filter(|(entry_key, _)| **entry_key != key)
                .min_by(|(_, left), (_, right)| left.last_used.total_cmp(&right.last_used))
                .map(|(entry_key, _)| entry_key.clone())
            else {
                break;
            };
            entries.remove(&evict_key);
        }
    }

    /// Drop every parked host (gateway shutdown).
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn system_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_providers::prompt_cache_lifecycle::{ManualScheduler, MemoryClockStore};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn config(session_id: &str) -> WarmConfig {
        WarmConfig {
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            model: "claude-opus-4-7".into(),
            api_mode: "anthropic_messages".into(),
            session_id: session_id.into(),
            source: Some("api_server".into()),
            use_prompt_caching: true,
            ..WarmConfig::default()
        }
    }

    fn host(config: WarmConfig) -> PromptCacheHost {
        PromptCacheHost::new(
            config,
            Arc::new(MemoryClockStore::new()),
            Arc::new(ManualScheduler::new()),
            None,
        )
    }

    #[test]
    fn reuses_host_for_same_session_route_and_credential_and_misses_on_changes() {
        static CLOCK: AtomicU64 = AtomicU64::new(100);
        let cache = ApiServerPromptCacheSessions::new(8)
            .with_clock(Arc::new(|| CLOCK.fetch_add(1, Ordering::SeqCst) as f64));
        let root = tempfile::tempdir().unwrap();
        let config = config("session-a");
        assert!(cache.get(root.path(), &config, "none").is_none());
        let first = host(config.clone());
        cache.insert(root.path(), &config, "none", first.clone());
        let reused = cache.get(root.path(), &config, "none").unwrap();
        assert_eq!(reused.session_id(), "session-a");
        assert!(reused.clock_event().is_none());
        // Shared state: an event recorded on one handle is visible on the other.
        let usage = hermes_contracts::TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            cache_write_tokens: 100,
            ..Default::default()
        };
        first.record_payload_response(
            &serde_json::json!({"messages": [{"role": "user", "content": "hi"}]}),
            &usage,
            None,
            1000.0,
        );
        assert!(reused.clock_event().is_some());

        // Different credential fingerprint / route / generation all miss.
        assert!(cache.get(root.path(), &config, "other-key").is_none());
        let mut switched = config.clone();
        switched.model = "claude-sonnet-4-6".into();
        assert!(cache.get(root.path(), &switched, "none").is_none());
        let mut compacted = config.clone();
        compacted.generation = Some(1);
        assert!(cache.get(root.path(), &compacted, "none").is_none());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn bounds_entries_by_lru_and_expires_idle_hosts() {
        let clock = Arc::new(std::sync::Mutex::new(100.0_f64));
        let clock_for_cache = Arc::clone(&clock);
        let cache = ApiServerPromptCacheSessions::new(2)
            .with_clock(Arc::new(move || *clock_for_cache.lock().unwrap()));
        let root = tempfile::tempdir().unwrap();
        let a = config("a");
        let b = config("b");
        let c = config("c");
        cache.insert(root.path(), &a, "none", host(a.clone()));
        *clock.lock().unwrap() = 101.0;
        cache.insert(root.path(), &b, "none", host(b.clone()));
        *clock.lock().unwrap() = 102.0;
        assert!(cache.get(root.path(), &a, "none").is_some());
        *clock.lock().unwrap() = 103.0;
        cache.insert(root.path(), &c, "none", host(c.clone()));
        assert_eq!(cache.len(), 2);
        // Least recently used (b) was evicted; a and c remain.
        assert!(cache.get(root.path(), &b, "none").is_none());
        assert!(cache.get(root.path(), &a, "none").is_some());
        assert!(cache.get(root.path(), &c, "none").is_some());
        *clock.lock().unwrap() = 103.0 + 3601.0;
        assert!(cache.get(root.path(), &a, "none").is_none());
        assert_eq!(cache.len(), 1);
        assert!(cache.get(root.path(), &c, "none").is_none());
        assert_eq!(cache.len(), 0);
    }
}
