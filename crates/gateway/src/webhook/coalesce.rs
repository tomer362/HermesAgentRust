//! Per-route event coalescing, ported from upstream
//! `gateway/platforms/webhook_coalesce.py` (debounce + max-wait, latest event wins).
//!
//! Pending groups can optionally be backed by a [`CoalesceStore`] so a restart (or reconnect)
//! re-schedules buffered windows and dispatches overdue groups instead of dropping them.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::filters::render_prompt;

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub type DispatchFn = Arc<dyn Fn(SettledEvent) -> BoxFuture + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettledEvent {
    pub route_name: String,
    pub event_type: String,
    pub profile: Option<String>,
    pub route_config: Value,
    pub payload: Value,
    pub prompt: String,
    pub delivery_id: String,
    pub first_at: f64,
    pub count: usize,
    pub superseded: Vec<String>,
}

/// One persisted pending group (the latest event snapshot and its absolute settle time).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredPending {
    pub group_key: String,
    pub event: SettledEvent,
    pub settle_at: f64,
    pub updated_at: f64,
}

/// Durable backing for pending coalescer windows. Implementations must be fail-open: a store
/// error never drops an in-memory event.
pub trait CoalesceStore: Send + Sync {
    fn save(&self, group_key: &str, event: &SettledEvent, settle_at: f64, updated_at: f64);
    fn remove(&self, group_key: &str);
    fn load(&self) -> Vec<StoredPending>;
}

#[derive(Debug, Clone)]
struct PendingEvent {
    event: SettledEvent,
    generation: u64,
}

struct Inner {
    pending: Mutex<HashMap<String, PendingEvent>>,
    timers: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    dispatch: DispatchFn,
    generation: AtomicU64,
    store: Option<Arc<dyn CoalesceStore>>,
}

/// Debounce-and-supersede buffer. Only the latest event per group is dispatched after the quiet
/// window, bounded by `max_wait_seconds` from the group's first event.
#[derive(Clone)]
pub struct Coalescer {
    inner: Arc<Inner>,
}

fn placeholder_re() -> &'static Regex {
    static PLACEHOLDER: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PLACEHOLDER.get_or_init(|| Regex::new(r"\{[a-zA-Z0-9_.]+\}").expect("placeholder regex"))
}

impl Coalescer {
    pub fn new(dispatch: DispatchFn) -> Self {
        Self {
            inner: Arc::new(Inner {
                pending: Mutex::new(HashMap::new()),
                timers: Mutex::new(HashMap::new()),
                dispatch,
                generation: AtomicU64::new(1),
                store: None,
            }),
        }
    }

    pub fn with_store(dispatch: DispatchFn, store: Arc<dyn CoalesceStore>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pending: Mutex::new(HashMap::new()),
                timers: Mutex::new(HashMap::new()),
                dispatch,
                generation: AtomicU64::new(1),
                store: Some(store),
            }),
        }
    }

    pub fn pending_len(&self) -> usize {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn group_key(
        route_name: &str,
        key_template: &str,
        payload: &Value,
        event_type: &str,
    ) -> Option<String> {
        let trimmed = key_template.trim();
        let template = if trimmed.contains('{') {
            trimmed.to_owned()
        } else {
            format!("{{{trimmed}}}")
        };
        let rendered = render_prompt(&template, payload, event_type, route_name);
        if placeholder_re().is_match(&rendered) {
            return None;
        }
        Some(format!("{route_name}|{rendered}"))
    }

    fn schedule_timer(&self, group_key: String, generation: u64, delay: f64) {
        let inner = Arc::clone(&self.inner);
        let timer_key = group_key.clone();
        if let Some(old) = self
            .inner
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&group_key)
        {
            old.abort();
        }
        let handle = tokio::spawn(async move {
            if delay > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            let settled = {
                let mut pending = inner
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match pending.get(&timer_key) {
                    Some(entry) if entry.generation == generation => {
                        pending.remove(&timer_key).map(|entry| entry.event)
                    }
                    _ => None,
                }
            };
            if let Some(mut event) = settled {
                if let Some(store) = &inner.store {
                    store.remove(&timer_key);
                }
                event.prompt = prompt_with_note(&event.prompt, event.count);
                (inner.dispatch)(event).await;
            }
        });
        self.inner
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(group_key, handle);
    }

    /// Buffer one event. Returns `false` when the key did not resolve and the caller must dispatch
    /// immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &self,
        route_name: &str,
        coalesce: &Value,
        payload: Value,
        event_type: &str,
        prompt: String,
        delivery_id: String,
        profile: Option<String>,
        route_config: Value,
        now: f64,
    ) -> bool {
        let key_template = coalesce
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(group_key) = Self::group_key(route_name, key_template, &payload, event_type)
        else {
            return false;
        };
        let window = coalesce
            .get("window_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(30.0);
        let max_wait = coalesce
            .get("max_wait_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(300.0);
        let generation = self.inner.generation.fetch_add(1, Ordering::Relaxed);
        let delay = {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let existing = pending.get(&group_key).cloned();
            let first_at = existing.as_ref().map_or(now, |entry| entry.event.first_at);
            let count = existing.as_ref().map_or(1, |entry| entry.event.count + 1);
            let mut superseded = existing
                .as_ref()
                .map(|entry| entry.event.superseded.clone())
                .unwrap_or_default();
            if let Some(existing) = existing {
                superseded.push(existing.event.delivery_id);
            }
            let event = SettledEvent {
                route_name: route_name.to_owned(),
                event_type: event_type.to_owned(),
                profile: profile.clone(),
                route_config: route_config.clone(),
                payload: payload.clone(),
                prompt: prompt.clone(),
                delivery_id: delivery_id.clone(),
                first_at,
                count,
                superseded,
            };
            let delay = window.min((first_at + max_wait - now).max(0.0));
            let settle_at = now + delay;
            if let Some(store) = &self.inner.store {
                store.save(&group_key, &event, settle_at, now);
            }
            pending.insert(
                group_key.clone(),
                PendingEvent {
                    event,
                    generation,
                },
            );
            delay
        };
        self.schedule_timer(group_key, generation, delay);
        true
    }

    /// Re-schedule pending groups loaded from the durable store. Groups whose window elapsed
    /// while the process was down dispatch immediately; groups already in memory are skipped.
    pub async fn restore(&self, now: f64) {
        let Some(store) = &self.inner.store else {
            return;
        };
        for stored in store.load() {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.contains_key(&stored.group_key) {
                continue;
            }
            let generation = self.inner.generation.fetch_add(1, Ordering::Relaxed);
            let settle_at = stored.settle_at;
            pending.insert(
                stored.group_key.clone(),
                PendingEvent {
                    event: stored.event,
                    generation,
                },
            );
            drop(pending);
            let delay = (settle_at - now).max(0.0);
            self.schedule_timer(stored.group_key, generation, delay);
        }
    }

    /// Dispatch every pending group now (disconnect/reconnect drops nothing).
    pub async fn flush(&self) {
        let handles: Vec<_> = self
            .inner
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, handle)| handle)
            .collect();
        for handle in handles {
            handle.abort();
        }
        let pending: Vec<(String, SettledEvent)> = {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .drain()
                .map(|(key, entry)| (key, entry.event))
                .collect()
        };
        for (key, mut event) in pending {
            if let Some(store) = &self.inner.store {
                store.remove(&key);
            }
            event.prompt = prompt_with_note(&event.prompt, event.count);
            (self.inner.dispatch)(event).await;
        }
    }
}

pub fn prompt_with_note(prompt: &str, count: usize) -> String {
    if count <= 1 {
        prompt.to_owned()
    } else {
        format!(
            "{prompt}\n\n(Note: {count} webhook events for this item arrived in quick succession and were coalesced — this is the most recent one; earlier events are superseded.)"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct MemoryStore {
        inner: Mutex<HashMap<String, StoredPending>>,
    }

    impl MemoryStore {
        fn new() -> Self {
            Self {
                inner: Mutex::new(HashMap::new()),
            }
        }
    }

    impl CoalesceStore for MemoryStore {
        fn save(&self, group_key: &str, event: &SettledEvent, settle_at: f64, updated_at: f64) {
            self.inner
                .lock()
                .unwrap()
                .insert(
                    group_key.to_owned(),
                    StoredPending {
                        group_key: group_key.to_owned(),
                        event: event.clone(),
                        settle_at,
                        updated_at,
                    },
                );
        }
        fn remove(&self, group_key: &str) {
            self.inner.lock().unwrap().remove(group_key);
        }
        fn load(&self) -> Vec<StoredPending> {
            self.inner.lock().unwrap().values().cloned().collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persisted_window_restores_and_dispatches_after_restart() {
        let store = Arc::new(MemoryStore::new());
        let settled: Arc<Mutex<Vec<SettledEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let dispatch_settled = Arc::clone(&settled);
        let dispatch: DispatchFn = Arc::new(move |event| {
            let settled = Arc::clone(&dispatch_settled);
            Box::pin(async move {
                settled.lock().unwrap().push(event);
            })
        });
        let first = Coalescer::with_store(Arc::clone(&dispatch), store.clone() as Arc<dyn CoalesceStore>);
        assert!(first.enqueue(
            "deploy",
            &json!({"key": "service", "window_seconds": 30, "max_wait_seconds": 300}),
            json!({"service": "api", "state": "one"}),
            "push",
            "prompt".to_owned(),
            "d1".to_owned(),
            None,
            json!({}),
            100.0,
        ));
        assert!(first.enqueue(
            "deploy",
            &json!({"key": "service", "window_seconds": 30, "max_wait_seconds": 300}),
            json!({"service": "api", "state": "two"}),
            "push",
            "prompt".to_owned(),
            "d2".to_owned(),
            None,
            json!({}),
            105.0,
        ));
        drop(first);

        // Simulate a new process at t=110: the persisted window still has 25s left.
        let second = Coalescer::with_store(dispatch, store.clone() as Arc<dyn CoalesceStore>);
        second.restore(110.0).await;
        assert_eq!(second.pending_len(), 1);
        assert!(settled.lock().unwrap().is_empty());
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(settled.lock().unwrap().is_empty());
        tokio::time::sleep(Duration::from_secs(6)).await;
        let events = settled.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].delivery_id, "d2");
        assert_eq!(events[0].count, 2);
        assert_eq!(events[0].superseded, vec!["d1"]);
        assert!(store.load().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn overdue_persisted_window_dispatches_immediately_on_restore() {
        let store = Arc::new(MemoryStore::new());
        let settled: Arc<Mutex<Vec<SettledEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let dispatch_settled = Arc::clone(&settled);
        let dispatch: DispatchFn = Arc::new(move |event| {
            let settled = Arc::clone(&dispatch_settled);
            Box::pin(async move {
                settled.lock().unwrap().push(event);
            })
        });
        let first = Coalescer::with_store(Arc::clone(&dispatch), store.clone() as Arc<dyn CoalesceStore>);
        assert!(first.enqueue(
            "deploy",
            &json!({"key": "service", "window_seconds": 5, "max_wait_seconds": 30}),
            json!({"service": "api"}),
            "push",
            "prompt".to_owned(),
            "d1".to_owned(),
            Some("work".to_owned()),
            json!({}),
            100.0,
        ));
        drop(first);
        let second = Coalescer::with_store(dispatch, store as Arc<dyn CoalesceStore>);
        second.restore(200.0).await;
        tokio::task::yield_now().await;
        let events = settled.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].delivery_id, "d1");
        assert_eq!(events[0].profile.as_deref(), Some("work"));
        assert_eq!(second.pending_len(), 0);
    }
}
