//! Per-session memory-provider manager cache across gateway turns.
//!
//! Bounded port of upstream `gateway/platforms/api_server_memory_sessions.py`: the api_server
//! builds a fresh model/tool set per request, so a provider re-initialised per turn would lose
//! the previous turn's prefetched recall and re-run provider startup. This registry parks one
//! initialised `MemoryManager` per `(profile home, session id)`; checkout is exclusive and the
//! checked-in manager is shut down when displaced, idle past its TTL, or over the LRU bound.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hermes_tools::memory_provider::MemoryManager;

const DEFAULT_MAX_SIZE: usize = 128;
const DEFAULT_IDLE_TTL_SECS: f64 = 3600.0;
/// Upstream `persistence.authority.vocabulary.RETRY_HORIZON_S` (7 days).
pub const RETRY_HORIZON_SECS: f64 = 7.0 * 86_400.0;

type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Clone)]
struct Entry {
    manager: Arc<Mutex<MemoryManager>>,
    last_used: f64,
}

pub struct ApiServerMemorySessions {
    entries: Mutex<BTreeMap<(String, String), Entry>>,
    max_size: usize,
    idle_ttl_secs: f64,
    retry_horizon_secs: f64,
    clock: Clock,
}

impl Default for ApiServerMemorySessions {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_SIZE,
            Duration::from_secs_f64(DEFAULT_IDLE_TTL_SECS),
            Duration::from_secs_f64(RETRY_HORIZON_SECS),
        )
    }
}

impl ApiServerMemorySessions {
    /// Bounds from `agent.agent_cache.{max_size,idle_ttl_secs}` (defaults preserved on error).
    pub fn from_profile(profile_root: &Path) -> Self {
        let (max_size, idle_ttl) = profile_bounds(profile_root);
        Self::new(
            max_size,
            idle_ttl,
            Duration::from_secs_f64(RETRY_HORIZON_SECS),
        )
    }

    pub fn new(max_size: usize, idle_ttl: Duration, retry_horizon: Duration) -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            max_size: max_size.max(1),
            idle_ttl_secs: idle_ttl.as_secs_f64(),
            retry_horizon_secs: retry_horizon.as_secs_f64(),
            clock: Arc::new(system_now_secs),
        }
    }

    /// Deterministic clock injection for tests (seconds).
    #[cfg(test)]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn profile_key(profile_root: &Path) -> String {
        fs::canonicalize(profile_root)
            .unwrap_or_else(|_| profile_root.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    /// Exclusive checkout: returns the session's parked manager (or `None` to build a fresh one).
    /// An entry checked in before the retry horizon is shut down and ignored so a reused session
    /// id never inherits a previous session's recall.
    pub fn checkout(
        &self,
        profile_root: &Path,
        session_id: &str,
    ) -> Option<Arc<Mutex<MemoryManager>>> {
        if session_id.trim().is_empty() {
            return None;
        }
        let key = (Self::profile_key(profile_root), session_id.to_owned());
        let entry = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries.remove(&key)?
        };
        let now = (self.clock)();
        if now - entry.last_used > self.retry_horizon_secs {
            shutdown_manager(&entry.manager);
            return None;
        }
        Some(entry.manager)
    }

    /// Check a manager back in under the session's final id. Whatever it displaces or evicts is
    /// drained and shut down.
    pub fn checkin(
        &self,
        profile_root: &Path,
        session_id: &str,
        manager: Arc<Mutex<MemoryManager>>,
    ) {
        if session_id.trim().is_empty() {
            return;
        }
        let key = (Self::profile_key(profile_root), session_id.to_owned());
        let now = (self.clock)();
        let mut doomed = Vec::new();
        {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            // A mid-turn session rotation re-parks the same manager under a new id.
            let stale_keys: Vec<(String, String)> = entries
                .iter()
                .filter(|(entry_key, entry)| {
                    **entry_key != key && Arc::ptr_eq(&entry.manager, &manager)
                })
                .map(|(entry_key, _)| entry_key.clone())
                .collect();
            for stale in stale_keys {
                entries.remove(&stale);
            }
            if let Some(displaced) = entries.remove(&key)
                && !Arc::ptr_eq(&displaced.manager, &manager)
            {
                doomed.push(displaced);
            }
            entries.insert(
                key.clone(),
                Entry {
                    manager: Arc::clone(&manager),
                    last_used: now,
                },
            );
            let expired: Vec<(String, String)> = entries
                .iter()
                .filter(|(entry_key, entry)| {
                    **entry_key != key
                        && (now - entry.last_used > self.idle_ttl_secs
                            || entry.last_used > now + self.retry_horizon_secs)
                })
                .map(|(entry_key, _)| entry_key.clone())
                .collect();
            for expired_key in expired {
                if let Some(entry) = entries.remove(&expired_key) {
                    doomed.push(entry);
                }
            }
            while entries.len() > self.max_size {
                let Some(evict_key) = entries
                    .iter()
                    .filter(|(entry_key, _)| **entry_key != key)
                    .min_by(|(_, left), (_, right)| left.last_used.total_cmp(&right.last_used))
                    .map(|(entry_key, _)| entry_key.clone())
                else {
                    break;
                };
                if let Some(entry) = entries.remove(&evict_key) {
                    doomed.push(entry);
                }
            }
        }
        for entry in doomed {
            shutdown_manager(&entry.manager);
        }
    }

    /// Build a lease whose drop checks *manager* back in for *(profile, session)*.
    pub fn lease(
        self: &Arc<Self>,
        profile_root: &Path,
        session_id: &str,
        manager: Option<Arc<Mutex<MemoryManager>>>,
    ) -> Option<MemorySessionLease> {
        let manager = manager?;
        Some(MemorySessionLease {
            sessions: Arc::clone(self),
            profile_home: profile_root.to_path_buf(),
            session_id: session_id.to_owned(),
            manager: Some(manager),
        })
    }

    /// Gateway shutdown: drain and shut down every parked manager inline.
    pub fn close_all(&self) {
        let entries = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *entries)
        };
        for (_, entry) in entries {
            shutdown_manager(&entry.manager);
        }
    }

    #[cfg(test)]
    pub fn parked(&self) -> BTreeMap<(String, String), Arc<Mutex<MemoryManager>>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(key, entry)| (key.clone(), Arc::clone(&entry.manager)))
            .collect()
    }

    #[cfg(test)]
    pub fn bounds(&self) -> (usize, f64, f64) {
        (self.max_size, self.idle_ttl_secs, self.retry_horizon_secs)
    }
}

/// Checked-out manager guard: dropping it parks the manager for the next turn.
pub struct MemorySessionLease {
    sessions: Arc<ApiServerMemorySessions>,
    profile_home: PathBuf,
    session_id: String,
    manager: Option<Arc<Mutex<MemoryManager>>>,
}

impl MemorySessionLease {
    fn checkin_inner(&mut self) {
        if let Some(manager) = self.manager.take() {
            self.sessions
                .checkin(&self.profile_home, &self.session_id, manager);
        }
    }
}

impl Drop for MemorySessionLease {
    fn drop(&mut self) {
        self.checkin_inner();
    }
}

fn shutdown_manager(manager: &Arc<Mutex<MemoryManager>>) {
    let mut guard = manager.lock().unwrap_or_else(PoisonError::into_inner);
    guard.release_soft();
}

fn profile_bounds(profile_root: &Path) -> (usize, Duration) {
    let defaults = (
        DEFAULT_MAX_SIZE,
        Duration::from_secs_f64(DEFAULT_IDLE_TTL_SECS),
    );
    let Ok(raw) = hermes_config::profile_config::read_config(profile_root) else {
        return defaults;
    };
    let Ok(config) = hermes_config::schema::Config::parse(&raw) else {
        return defaults;
    };
    let max_size = usize::try_from(config.agent.agent_cache.max_size)
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_SIZE);
    let idle_ttl = if config.agent.agent_cache.idle_ttl_secs > 0 {
        Duration::from_secs(config.agent.agent_cache.idle_ttl_secs as u64)
    } else {
        Duration::from_secs_f64(DEFAULT_IDLE_TTL_SECS)
    };
    (max_size, idle_ttl)
}

fn system_now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use hermes_tools::memory_provider::{MemoryProvider, RecallStatus};
    use serde_json::{Value, json};

    struct ShutdownRecorder {
        events: Arc<Mutex<Vec<String>>>,
        id: String,
    }

    impl MemoryProvider for ShutdownRecorder {
        fn name(&self) -> &str {
            "fake"
        }

        fn is_available(&self) -> bool {
            true
        }

        fn shutdown(&mut self) {
            self.events
                .lock()
                .unwrap()
                .push(format!("shutdown:{}", self.id));
        }

        fn prefetch(&mut self, _query: &str, _session_id: &str) -> String {
            self.id.clone()
        }

        fn recall_status(&self) -> Option<RecallStatus> {
            Some(RecallStatus::new("Fake", 1))
        }

        fn get_tool_schemas(&self) -> Result<Vec<Value>, String> {
            Ok(vec![
                json!({"name": "fake_recall", "description": "Recall"}),
            ])
        }
    }

    fn manager(id: &str, events: &Arc<Mutex<Vec<String>>>) -> Arc<Mutex<MemoryManager>> {
        let mut manager = MemoryManager::new();
        manager
            .add_provider(Box::new(ShutdownRecorder {
                events: Arc::clone(events),
                id: id.to_owned(),
            }))
            .unwrap();
        Arc::new(Mutex::new(manager))
    }

    struct TestClock(Arc<AtomicU64>);

    impl TestClock {
        fn new(start: f64) -> Self {
            Self(Arc::new(AtomicU64::new((start * 1000.0) as u64)))
        }
        fn advance(&self, seconds: f64) {
            self.0
                .fetch_add((seconds * 1000.0) as u64, Ordering::SeqCst);
        }
        fn clock(&self) -> Clock {
            let ticks = Arc::clone(&self.0);
            Arc::new(move || ticks.load(Ordering::SeqCst) as f64 / 1000.0)
        }
    }

    #[test]
    fn manager_survives_across_turns_and_checkout_is_exclusive() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100.0);
        let sessions = Arc::new(
            ApiServerMemorySessions::new(
                8,
                Duration::from_secs(3600),
                Duration::from_secs_f64(RETRY_HORIZON_SECS),
            )
            .with_clock(clock.clock()),
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        assert!(sessions.checkout(home.path(), "sess-1").is_none());
        let first = manager("first", &events);
        drop(
            sessions
                .lease(home.path(), "sess-1", Some(Arc::clone(&first)))
                .unwrap(),
        );
        let checked_out = sessions.checkout(home.path(), "sess-1").unwrap();
        assert!(Arc::ptr_eq(&checked_out, &first));
        // Exclusively checked out: a concurrent turn builds its own manager.
        assert!(sessions.checkout(home.path(), "sess-1").is_none());
        let loser = manager("loser", &events);
        // The winner checks in first; the loser checking in behind displaces and shuts it down.
        sessions.checkin(home.path(), "sess-1", Arc::clone(&first));
        sessions.checkin(home.path(), "sess-1", Arc::clone(&loser));
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["shutdown:first".to_owned()]
        );
        assert!(Arc::ptr_eq(
            &sessions.checkout(home.path(), "sess-1").unwrap(),
            &loser
        ));
        // Same session id under another profile home is a different key.
        assert!(sessions.checkout(other.path(), "sess-1").is_none());
    }

    #[test]
    fn parked_manager_past_the_retry_horizon_is_shut_down_and_not_reused() {
        let home = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100.0);
        let sessions = Arc::new(
            ApiServerMemorySessions::new(
                8,
                Duration::from_secs(10 * 86_400),
                Duration::from_secs_f64(RETRY_HORIZON_SECS),
            )
            .with_clock(clock.clock()),
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let swept = manager("swept", &events);
        sessions.checkin(home.path(), "user-42", Arc::clone(&swept));
        clock.advance(RETRY_HORIZON_SECS + 60.0);
        assert!(sessions.checkout(home.path(), "user-42").is_none());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["shutdown:swept".to_owned()]
        );
    }

    #[test]
    fn idle_ttl_and_lru_bounds_evict_and_shut_down_old_managers() {
        let home = tempfile::tempdir().unwrap();
        let clock = TestClock::new(100.0);
        let sessions = Arc::new(
            ApiServerMemorySessions::new(
                2,
                Duration::from_secs(10),
                Duration::from_secs_f64(RETRY_HORIZON_SECS),
            )
            .with_clock(clock.clock()),
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let one = manager("one", &events);
        sessions.checkin(home.path(), "s1", Arc::clone(&one));
        clock.advance(5.0);
        let two = manager("two", &events);
        sessions.checkin(home.path(), "s2", Arc::clone(&two));
        clock.advance(6.0); // one is now 11s idle, two is 6s idle.
        let three = manager("three", &events);
        sessions.checkin(home.path(), "s3", Arc::clone(&three));
        assert!(sessions.checkout(home.path(), "s1").is_none());
        assert!(sessions.checkout(home.path(), "s2").is_some());
        assert!(sessions.checkout(home.path(), "s3").is_some());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["shutdown:one".to_owned()]
        );

        // LRU overflow: newest three entries with max_size=2 evicts the oldest.
        let four = manager("four", &events);
        sessions.checkin(home.path(), "s4", Arc::clone(&four));
        clock.advance(1.0);
        let five = manager("five", &events);
        sessions.checkin(home.path(), "s5", Arc::clone(&five));
        clock.advance(1.0);
        let six = manager("six", &events);
        sessions.checkin(home.path(), "s6", Arc::clone(&six));
        let parked = sessions.parked();
        assert_eq!(parked.len(), 2);
        assert!(parked.contains_key(&(
            ApiServerMemorySessions::profile_key(home.path()),
            "s5".to_owned()
        )));
        assert!(parked.contains_key(&(
            ApiServerMemorySessions::profile_key(home.path()),
            "s6".to_owned()
        )));
        assert!(sessions.checkout(home.path(), "s4").is_none());
    }

    #[test]
    fn close_all_shuts_down_every_parked_manager() {
        let home = tempfile::tempdir().unwrap();
        let sessions = ApiServerMemorySessions::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        sessions.checkin(home.path(), "a", manager("a", &events));
        sessions.checkin(home.path(), "b", manager("b", &events));
        sessions.close_all();
        assert!(sessions.parked().is_empty());
        let mut recorded = events.lock().unwrap().clone();
        recorded.sort();
        assert_eq!(
            recorded,
            vec!["shutdown:a".to_owned(), "shutdown:b".to_owned()]
        );
    }

    #[test]
    fn profile_bounds_read_agent_cache_configuration() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            "agent:\n  agent_cache:\n    max_size: 7\n    idle_ttl_secs: 42\n",
        )
        .unwrap();
        let sessions = ApiServerMemorySessions::from_profile(home.path());
        let (max_size, idle_ttl, retry) = sessions.bounds();
        assert_eq!(max_size, 7);
        assert_eq!(idle_ttl, 42.0);
        assert_eq!(retry, RETRY_HORIZON_SECS);
        let missing = tempfile::tempdir().unwrap();
        let defaults = ApiServerMemorySessions::from_profile(missing.path()).bounds();
        assert_eq!(defaults.0, DEFAULT_MAX_SIZE);
        assert_eq!(defaults.1, DEFAULT_IDLE_TTL_SECS);
    }
}
