//! Per-profile secret-redaction preferences (`security.redact_secrets`,
//! `security.redact_phone_numbers`, and the `HERMES_REDACT_SECRETS` env bridge).
//!
//! Mirrors the profile-scoped policy resolution of upstream `agent/redact.py`: the profile's
//! `.env` (or launch environment) `HERMES_REDACT_SECRETS` wins over `security.redact_secrets`,
//! and an absent/unreadable value keeps the secure default (redaction on). Reading is pure and
//! per-profile, so a multiplexed process can apply each routed profile's own policy.
//!
//! A bounded in-memory cache (`RedactionPolicyCache`) keys the resolved policy by profile root
//! plus the `config.yaml`/`.env` metadata stamp, so repeated log writes for routed profiles reuse
//! the last resolution while edits invalidate it on the next write. Loading is injectable for
//! deterministic tests.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::credentials::ProfileEnv;
use crate::document;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PolicyStamp {
    pub config_modified_nanos: Option<u128>,
    pub config_len: u64,
    pub env_modified_nanos: Option<u128>,
    pub env_len: u64,
}

fn file_stamp(path: &Path) -> (Option<u128>, u64) {
    let Ok(metadata) = fs::metadata(path) else {
        return (None, 0);
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    (modified, metadata.len())
}

impl PolicyStamp {
    /// Metadata stamp for the two files that affect a profile's redaction policy. Content is not
    /// read here; a missing file has `(None, 0)` and a later creation changes the stamp.
    pub fn from_root(root: &Path) -> Self {
        let (config_modified_nanos, config_len) = file_stamp(&root.join("config.yaml"));
        let (env_modified_nanos, env_len) = file_stamp(&root.join(".env"));
        Self {
            config_modified_nanos,
            config_len,
            env_modified_nanos,
            env_len,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedactionPolicy {
    pub redact_secrets: bool,
    pub redact_phone_numbers: bool,
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self {
            redact_secrets: true,
            redact_phone_numbers: true,
        }
    }
}

fn env_enabled(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl RedactionPolicy {
    /// Resolve the policy for one profile root. `HERMES_REDACT_SECRETS` (profile `.env` first,
    /// process env fallback, like upstream's launch bridge) overrides config
    /// `security.redact_secrets`; unreadable/absent config keeps defaults.
    pub fn for_profile(root: &Path) -> Self {
        let source = fs::read_to_string(root.join("config.yaml")).unwrap_or_default();
        let merged = document::merged_config_for_profile(root, &source).unwrap_or_else(|_| {
            document::parse_document(&source).unwrap_or_else(|_| Value::Object(Default::default()))
        });
        let config_secret = document::get_path(&merged, "security.redact_secrets")
            .ok()
            .flatten()
            .and_then(Value::as_bool);
        let config_phone = document::get_path(&merged, "security.redact_phone_numbers")
            .ok()
            .flatten()
            .and_then(Value::as_bool);
        let env_secret =
            ProfileEnv::load(root).resolve("HERMES_REDACT_SECRETS", |key| std::env::var(key).ok());
        Self::resolve(env_secret.as_deref(), config_secret, config_phone)
    }

    /// Cached variant of [`Self::for_profile`] for log writers: resolves once per profile root
    /// and file stamp, invalidating when `config.yaml`/`.env` metadata changes. A profile a
    /// plugin runs elsewhere bypasses the cache so its `.env` policy is never read or reused
    /// across the marker appearing/clearing.
    pub fn for_profile_cached(root: &Path) -> Self {
        if crate::profiles_run_elsewhere::home_runs_elsewhere(root) {
            return Self::for_profile(root);
        }
        let stamp = PolicyStamp::from_root(root);
        PROFILE_POLICY_CACHE.resolve(root, stamp, || Self::for_profile(root))
    }

    /// Pure policy resolution for tests and callers that already loaded the pieces.
    pub fn resolve(
        env_secret: Option<&str>,
        config_secret: Option<bool>,
        config_phone: Option<bool>,
    ) -> Self {
        let redact_secrets = match env_secret {
            Some(raw) => env_enabled(raw),
            None => config_secret.unwrap_or(true),
        };
        Self {
            redact_secrets,
            redact_phone_numbers: config_phone.unwrap_or(true),
        }
    }
}

const MAX_CACHED_PROFILES: usize = 64;

struct CachedPolicy {
    stamp: PolicyStamp,
    policy: RedactionPolicy,
    last_used: u64,
}

/// Bounded per-profile policy cache with metadata-stamp invalidation and LRU eviction.
pub struct RedactionPolicyCache {
    entries: Mutex<HashMap<PathBuf, CachedPolicy>>,
    clock: AtomicU64,
    capacity: usize,
}

impl RedactionPolicyCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            clock: AtomicU64::new(0),
            capacity: capacity.max(1),
        }
    }

    fn next_tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Return the cached policy for `root` when its stamp matches, else call `load`, replace the
    /// entry and evict the least-recently-used profile if the cache is at capacity.
    pub fn resolve(
        &self,
        root: &Path,
        stamp: PolicyStamp,
        load: impl FnOnce() -> RedactionPolicy,
    ) -> RedactionPolicy {
        let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let tick = self.next_tick();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(&key)
            && entry.stamp == stamp
        {
            entry.last_used = tick;
            return entry.policy;
        }
        let policy = load();
        if !entries.contains_key(&key)
            && entries.len() >= self.capacity
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        }
        entries.insert(
            key,
            CachedPolicy {
                stamp,
                policy,
                last_used: tick,
            },
        );
        policy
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

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

static PROFILE_POLICY_CACHE: LazyLock<RedactionPolicyCache> =
    LazyLock::new(|| RedactionPolicyCache::new(MAX_CACHED_PROFILES));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_bridge_wins_over_config_and_defaults_stay_secure() {
        assert!(RedactionPolicy::resolve(None, None, None).redact_secrets);
        assert!(!RedactionPolicy::resolve(None, Some(false), None).redact_secrets);
        assert!(!RedactionPolicy::resolve(Some("false"), Some(true), None).redact_secrets);
        assert!(RedactionPolicy::resolve(Some("YES"), Some(false), None).redact_secrets);
        assert!(!RedactionPolicy::resolve(None, None, Some(false)).redact_phone_numbers);
    }

    #[test]
    fn profile_resolution_reads_config_and_profile_env_without_process_leakage() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        fs::write(
            profile.join("config.yaml"),
            "security:\n  redact_secrets: false\n  redact_phone_numbers: false\n",
        )
        .unwrap();
        let policy = RedactionPolicy::for_profile(profile);
        assert!(!policy.redact_secrets);
        assert!(!policy.redact_phone_numbers);

        fs::write(profile.join(".env"), "HERMES_REDACT_SECRETS=true\n").unwrap();
        let policy = RedactionPolicy::for_profile(profile);
        assert!(policy.redact_secrets, "profile .env overrides config");
        assert!(!policy.redact_phone_numbers);

        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join("config.yaml"),
            "security:\n  redact_secrets: true\n",
        )
        .unwrap();
        assert!(RedactionPolicy::for_profile(&other).redact_secrets);
    }

    #[test]
    fn cache_reuses_matching_stamp_and_reloads_on_change_or_eviction() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let c = temp.path().join("c");
        for dir in [&a, &b, &c] {
            fs::create_dir_all(dir).unwrap();
        }
        let cache = RedactionPolicyCache::new(2);
        let calls = std::cell::Cell::new(0usize);
        let load = |policy: RedactionPolicy| {
            calls.set(calls.get() + 1);
            policy
        };
        let stamp = PolicyStamp {
            config_len: 10,
            ..PolicyStamp::default()
        };
        let loaded = cache.resolve(&a, stamp, || {
            load(RedactionPolicy {
                redact_secrets: false,
                redact_phone_numbers: true,
            })
        });
        assert!(!loaded.redact_secrets);
        assert_eq!(calls.get(), 1);
        // Same stamp is served from cache without calling the loader.
        let cached = cache.resolve(&a, stamp, || load(RedactionPolicy::default()));
        assert!(!cached.redact_secrets);
        assert_eq!(calls.get(), 1);
        // Changed stamp reloads.
        let changed = cache.resolve(
            &a,
            PolicyStamp {
                config_len: 20,
                ..PolicyStamp::default()
            },
            || load(RedactionPolicy::default()),
        );
        assert!(changed.redact_secrets);
        assert_eq!(calls.get(), 2);
        // Add b, then touch a so b is least-recently-used; adding c at capacity 2 evicts b.
        let _ = cache.resolve(&b, PolicyStamp::default(), || {
            load(RedactionPolicy::default())
        });
        let _ = cache.resolve(
            &a,
            PolicyStamp {
                config_len: 20,
                ..PolicyStamp::default()
            },
            || load(RedactionPolicy::default()),
        );
        let _ = cache.resolve(&c, PolicyStamp::default(), || {
            load(RedactionPolicy::default())
        });
        assert_eq!(cache.len(), 2);
        // `b` was evicted, so resolving it reloads; `a` stays cached.
        let before = calls.get();
        let _ = cache.resolve(
            &a,
            PolicyStamp {
                config_len: 20,
                ..PolicyStamp::default()
            },
            || load(RedactionPolicy::default()),
        );
        assert_eq!(calls.get(), before);
        let _ = cache.resolve(&b, PolicyStamp::default(), || {
            load(RedactionPolicy::default())
        });
        assert_eq!(calls.get(), before + 1);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn cached_profile_policy_invalidates_when_config_or_env_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profiled");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.yaml"),
            "security:\n  redact_secrets: false\n",
        )
        .unwrap();
        assert!(!RedactionPolicy::for_profile_cached(&root).redact_secrets);
        // Different length guarantees a stamp change even on coarse mtime filesystems.
        fs::write(
            root.join("config.yaml"),
            "security:\n  redact_secrets: true\n# padded\n",
        )
        .unwrap();
        assert!(RedactionPolicy::for_profile_cached(&root).redact_secrets);
        fs::write(root.join(".env"), "HERMES_REDACT_SECRETS=false\n").unwrap();
        assert!(!RedactionPolicy::for_profile_cached(&root).redact_secrets);
    }

    #[test]
    fn marked_home_env_file_does_not_set_the_redaction_policy() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let home = root.join("profiles/ops");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("config.yaml"), "{}\n").unwrap();
        fs::write(home.join(".env"), "HERMES_REDACT_SECRETS=false\n").unwrap();
        assert!(!RedactionPolicy::for_profile(&home).redact_secrets);
        assert!(!RedactionPolicy::for_profile_cached(&home).redact_secrets);
        crate::profiles_run_elsewhere::mark_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        assert!(RedactionPolicy::for_profile(&home).redact_secrets);
        assert!(RedactionPolicy::for_profile_cached(&home).redact_secrets);
        crate::profiles_run_elsewhere::clear_profile_run_elsewhere(root, "ops", "sandbox-plugin")
            .unwrap();
        assert!(!RedactionPolicy::for_profile_cached(&home).redact_secrets);
    }
}
