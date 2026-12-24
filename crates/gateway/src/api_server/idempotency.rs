//! In-memory `Idempotency-Key` cache for buffered chat completions.
//!
//! Mirrors `_IdempotencyCache` in the pinned `gateway/platforms/api_server.py`: a
//! per-process store holding at most 1000 entries for 300 seconds, a replay only when
//! the body fingerprint matches, a recompute (not a conflict) when it differs, and one
//! shared run for concurrent requests with the same key and fingerprint. Failures are
//! never cached.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) const MAX_ITEMS: usize = 1000;
pub(super) const TTL: Duration = Duration::from_secs(300);

/// Request fields the upstream chat route fingerprints, in its order.
const FINGERPRINT_KEYS: [&str; 8] = [
    "model",
    "provider",
    "model_options",
    "messages",
    "tools",
    "tool_choice",
    "stream",
    "hermes_notification_category",
];

pub(super) type Outcome<T> = Result<Arc<T>, Arc<anyhow::Error>>;
type Flight<T> = Shared<BoxFuture<'static, Outcome<T>>>;

struct Entry<T> {
    fingerprint: String,
    value: Arc<T>,
    stored_at: Instant,
    /// Position of the key's first insertion: overwriting keeps it, as an `OrderedDict` does.
    sequence: u64,
}

struct State<T> {
    ttl: Duration,
    max_items: usize,
    next_sequence: u64,
    store: HashMap<String, Entry<T>>,
    inflight: HashMap<(String, String), Flight<T>>,
}

impl<T> State<T> {
    fn purge(&mut self) {
        let ttl = self.ttl;
        self.store
            .retain(|_, entry| entry.stored_at.elapsed() <= ttl);
        while self.store.len() > self.max_items {
            let Some(oldest) = self
                .store
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.store.remove(&oldest);
        }
    }

    fn insert(&mut self, key: String, fingerprint: String, value: Arc<T>) {
        let sequence = match self.store.get(&key) {
            Some(existing) => existing.sequence,
            None => {
                self.next_sequence += 1;
                self.next_sequence
            }
        };
        self.store.insert(
            key,
            Entry {
                fingerprint,
                value,
                stored_at: Instant::now(),
                sequence,
            },
        );
        self.purge();
    }
}

/// Clears the in-flight slot when the run ends, however it ends.
struct FlightGuard<T> {
    state: Arc<Mutex<State<T>>>,
    key: (String, String),
}

impl<T> Drop for FlightGuard<T> {
    fn drop(&mut self) {
        lock(&self.state).inflight.remove(&self.key);
    }
}

fn lock<T>(state: &Mutex<State<T>>) -> MutexGuard<'_, State<T>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct IdempotencyCache<T> {
    state: Arc<Mutex<State<T>>>,
}

impl<T: Send + Sync + 'static> IdempotencyCache<T> {
    pub(super) fn new() -> Self {
        Self::with_limits(MAX_ITEMS, TTL)
    }

    pub(super) fn with_limits(max_items: usize, ttl: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                ttl,
                max_items,
                next_sequence: 0,
                store: HashMap::new(),
                inflight: HashMap::new(),
            })),
        }
    }

    /// Replay a completed value for `key` when its fingerprint matches.
    pub(super) fn lookup(&self, key: &str, fingerprint: &str) -> Option<Arc<T>> {
        let mut state = lock(&self.state);
        state.purge();
        state
            .store
            .get(key)
            .filter(|entry| entry.fingerprint == fingerprint)
            .map(|entry| Arc::clone(&entry.value))
    }

    /// Store a completed value for `key` when no matching entry is present.
    pub(super) fn store(&self, key: String, fingerprint: String, value: T) {
        let mut state = lock(&self.state);
        state.purge();
        state.insert(key, fingerprint, Arc::new(value));
    }

    /// Replay the stored answer for `key` when its fingerprint matches, join a run already
    /// in flight for the same key and fingerprint, or start `compute` as a detached task
    /// so a client that disconnects does not cancel the shared run.
    pub(super) async fn get_or_set<F>(
        &self,
        key: String,
        fingerprint: String,
        compute: F,
    ) -> Outcome<T>
    where
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let flight = {
            let mut state = lock(&self.state);
            state.purge();
            if let Some(entry) = state.store.get(&key)
                && entry.fingerprint == fingerprint
            {
                return Ok(Arc::clone(&entry.value));
            }
            let flight_key = (key.clone(), fingerprint.clone());
            if let Some(flight) = state.inflight.get(&flight_key) {
                flight.clone()
            } else {
                let shared = Arc::clone(&self.state);
                let guard_key = flight_key.clone();
                // The task needs the lock this block holds, so it cannot finish before
                // its slot is recorded below.
                let handle = tokio::spawn(async move {
                    let _guard = FlightGuard {
                        state: Arc::clone(&shared),
                        key: guard_key,
                    };
                    match compute.await {
                        Ok(value) => {
                            let value = Arc::new(value);
                            lock(&shared).insert(key, fingerprint, Arc::clone(&value));
                            Ok(value)
                        }
                        Err(error) => Err(Arc::new(error)),
                    }
                });
                let flight: Flight<T> = async move {
                    handle.await.unwrap_or_else(|error| {
                        Err(Arc::new(anyhow::anyhow!(
                            "gateway turn task failed: {error}"
                        )))
                    })
                }
                .boxed()
                .shared();
                state.inflight.insert(flight_key, flight.clone());
                flight
            }
        };
        flight.await
    }

    #[cfg(test)]
    fn len(&self) -> (usize, usize) {
        let state = lock(&self.state);
        (state.store.len(), state.inflight.len())
    }
}

/// Mirror `_make_request_fingerprint`: SHA-256 over the fingerprinted body fields.
pub(super) fn request_fingerprint(body: &Value) -> String {
    request_fingerprint_with_keys(body, &FINGERPRINT_KEYS)
}

/// `_make_request_fingerprint(body, keys=...)` for routes with their own key list.
pub(super) fn request_fingerprint_with_keys(body: &Value, keys: &[&str]) -> String {
    let subset = Value::Array(
        keys.iter()
            .map(|key| body.get(*key).cloned().unwrap_or(Value::Null))
            .collect(),
    );
    hex(&Sha256::digest(subset.to_string()))
}

/// Mirror `_run_idempotency_scope`: an opaque digest of the routed profile and the
/// expected API key, so a key never replays across principals.
pub(super) fn scope(profile: Option<&str>, api_key: &str) -> String {
    hex(&Sha256::digest(format!(
        "{}\0{api_key}",
        profile.unwrap_or("default")
    )))
}

/// Mirror `_run_idempotent`'s cache key: scope, logical route and the client key.
pub(super) fn cache_key(scope: &str, route: &str, idempotency_key: &str) -> String {
    format!("{scope}\0{route}\0{idempotency_key}")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    fn counted(
        runs: &Arc<AtomicUsize>,
        value: &'static str,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static {
        let runs = Arc::clone(runs);
        async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(value.to_owned())
        }
    }

    #[tokio::test]
    async fn matching_fingerprint_replays_and_other_fingerprint_recomputes() {
        let cache = IdempotencyCache::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let first = cache
            .get_or_set("k".into(), "a".into(), counted(&runs, "one"))
            .await;
        let again = cache
            .get_or_set("k".into(), "a".into(), counted(&runs, "two"))
            .await;
        assert_eq!(*first.unwrap(), "one");
        assert_eq!(*again.unwrap(), "one");
        let other = cache
            .get_or_set("k".into(), "b".into(), counted(&runs, "three"))
            .await;
        assert_eq!(*other.unwrap(), "three");
        // The newer body replaced the entry, so the original fingerprint recomputes.
        let back = cache
            .get_or_set("k".into(), "a".into(), counted(&runs, "four"))
            .await;
        assert_eq!(*back.unwrap(), "four");
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn failures_are_not_cached() {
        let cache: IdempotencyCache<String> = IdempotencyCache::new();
        let failed = cache
            .get_or_set("k".into(), "a".into(), async {
                Err(anyhow::anyhow!("boom"))
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(cache.len(), (0, 0));
        let runs = Arc::new(AtomicUsize::new(0));
        let ok = cache
            .get_or_set("k".into(), "a".into(), counted(&runs, "fine"))
            .await;
        assert_eq!(*ok.unwrap(), "fine");
    }

    #[tokio::test]
    async fn concurrent_duplicates_share_one_run() {
        let cache = Arc::new(IdempotencyCache::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let counter = Arc::clone(&runs);
        let first = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .get_or_set("k".into(), "a".into(), async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let _ = gate.await;
                        Ok("shared".to_owned())
                    })
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let second = {
            let cache = Arc::clone(&cache);
            let runs = Arc::clone(&runs);
            tokio::spawn(async move {
                cache
                    .get_or_set("k".into(), "a".into(), counted(&runs, "ignored"))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.send(()).unwrap();
        assert_eq!(*first.await.unwrap().unwrap(), "shared");
        assert_eq!(*second.await.unwrap().unwrap(), "shared");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), (1, 0));
    }

    #[tokio::test]
    async fn run_survives_a_dropped_waiter() {
        let cache = IdempotencyCache::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&runs);
        let waiter = cache.get_or_set("k".into(), "a".into(), async move {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok("done".to_owned())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), waiter)
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        let replay = cache
            .get_or_set("k".into(), "a".into(), counted(&runs, "again"))
            .await;
        assert_eq!(*replay.unwrap(), "done");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn capacity_evicts_the_first_inserted_key_and_ttl_expires_entries() {
        let cache = IdempotencyCache::with_limits(2, Duration::from_millis(400));
        let runs = Arc::new(AtomicUsize::new(0));
        for key in ["a", "b", "c"] {
            cache
                .get_or_set(key.into(), "f".into(), counted(&runs, "v"))
                .await
                .unwrap();
        }
        assert_eq!(cache.len().0, 2);
        // "c" still replays; "a" was evicted and recomputes.
        cache
            .get_or_set("c".into(), "f".into(), counted(&runs, "v"))
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        cache
            .get_or_set("a".into(), "f".into(), counted(&runs, "v"))
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 4);
        tokio::time::sleep(Duration::from_millis(600)).await;
        cache
            .get_or_set("c".into(), "f".into(), counted(&runs, "v"))
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn fingerprint_covers_only_the_pinned_fields() {
        let base = json!({"model":"m","messages":[{"role":"user","content":"x"}]});
        let same = json!({"model":"m","messages":[{"role":"user","content":"x"}],"user":"u"});
        let other = json!({"model":"m","messages":[{"role":"user","content":"y"}]});
        assert_eq!(request_fingerprint(&base), request_fingerprint(&same));
        assert_ne!(request_fingerprint(&base), request_fingerprint(&other));
    }

    #[test]
    fn scope_separates_api_keys_and_profiles() {
        assert_ne!(scope(None, "key-one"), scope(None, "key-two"));
        assert_ne!(scope(Some("coder"), "key-one"), scope(None, "key-one"));
        assert_eq!(scope(Some("default"), "k"), scope(None, "k"));
        assert_ne!(
            cache_key("s", "chat_completions", "a"),
            cache_key("s", "chat_completions", "b")
        );
    }
}
