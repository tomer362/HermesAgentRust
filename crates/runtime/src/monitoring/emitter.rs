//! Monitoring emitter: a bounded fire-and-forget queue plus fail-isolated batch subscribers.
//!
//! Hot-path invariant: [`MonitoringEmitter::emit`] returns quickly, never blocks on disk/network,
//! and never panics into the caller. On a full queue the *oldest* event is dropped (newest wins).
//! A daemon thread fans batches out to fail-isolated subscribers; a panic or failure in one
//! subscriber never prevents the others from seeing the batch. Nothing is persisted.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const MAX_QUEUE: usize = 10_000;
pub const DRAIN_BATCH: usize = 256;

pub type Subscriber = Arc<dyn Fn(&[Value]) + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmitterStats {
    pub queued: usize,
    pub dispatched: usize,
    pub dropped: usize,
    pub subscribers: usize,
}

struct Inner {
    queue: VecDeque<Value>,
    subscribers: Vec<Subscriber>,
    dropped: usize,
    dispatched: usize,
    started: bool,
    stopping: bool,
    dispatching: bool,
    thread: Option<JoinHandle<()>>,
}

impl Inner {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            subscribers: Vec::new(),
            dropped: 0,
            dispatched: 0,
            started: false,
            stopping: false,
            dispatching: false,
            thread: None,
        }
    }
}

struct Shared {
    enabled: AtomicBool,
    inner: Mutex<Inner>,
    wake: Condvar,
    idle: Condvar,
    max_queue: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dispatch_loop(self: Arc<Self>) {
        loop {
            let mut inner = self.lock();
            while inner.queue.is_empty() && !inner.stopping {
                inner = self
                    .wake
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if inner.queue.is_empty() && inner.stopping {
                break;
            }
            let take = DRAIN_BATCH.min(inner.queue.len());
            let batch: Vec<Value> = inner.queue.drain(..take).collect();
            inner.dispatching = true;
            let subscribers = inner.subscribers.clone();
            drop(inner);
            for subscriber in subscribers {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    subscriber(&batch);
                }));
            }
            let mut inner = self.lock();
            inner.dispatching = false;
            inner.dispatched = inner.dispatched.saturating_add(batch.len());
            if inner.queue.is_empty() {
                self.idle.notify_all();
            }
            if inner.stopping && inner.queue.is_empty() {
                break;
            }
        }
    }
}

#[derive(Clone)]
pub struct MonitoringEmitter {
    shared: Arc<Shared>,
}

impl Default for MonitoringEmitter {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MonitoringEmitter {
    pub fn new(enabled: bool) -> Self {
        Self {
            shared: Arc::new(Shared {
                enabled: AtomicBool::new(enabled),
                inner: Mutex::new(Inner::new()),
                wake: Condvar::new(),
                idle: Condvar::new(),
                max_queue: MAX_QUEUE,
            }),
        }
    }

    pub fn with_max_queue(max_queue: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                enabled: AtomicBool::new(true),
                inner: Mutex::new(Inner::new()),
                wake: Condvar::new(),
                idle: Condvar::new(),
                max_queue: max_queue.max(1),
            }),
        }
    }

    fn ensure_started_locked(&self, inner: &mut Inner) {
        if inner.started {
            return;
        }
        inner.started = true;
        inner.stopping = false;
        let shared = Arc::clone(&self.shared);
        inner.thread = thread::Builder::new()
            .name("hermes-monitoring-dispatch".to_owned())
            .spawn(move || shared.dispatch_loop())
            .ok();
    }

    /// Enqueue one event. Never blocks on I/O and never panics into the caller.
    pub fn emit(&self, event: Value) -> bool {
        if !self.shared.enabled.load(Ordering::Acquire) {
            return false;
        }
        let Value::Object(mut object) = event else {
            return false;
        };
        object
            .entry("ts_ns")
            .or_insert_with(|| Value::from(now_ns()));
        let payload = Value::Object(object);
        let mut inner = self.shared.lock();
        if inner.stopping {
            return false;
        }
        self.ensure_started_locked(&mut inner);
        if inner.queue.len() >= self.shared.max_queue {
            inner.queue.pop_front();
            inner.dropped = inner.dropped.saturating_add(1);
        }
        inner.queue.push_back(payload);
        self.shared.wake.notify_one();
        true
    }

    /// Register a live batch subscriber. The first subscriber enables collection.
    pub fn subscribe(&self, callback: Subscriber) {
        let mut inner = self.shared.lock();
        if !inner
            .subscribers
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &callback))
        {
            inner.subscribers.push(callback);
        }
        self.shared.enabled.store(true, Ordering::Release);
    }

    /// Remove a subscriber; the last unsubscribe disables collection, as upstream does.
    pub fn unsubscribe(&self, callback: &Subscriber) {
        let mut inner = self.shared.lock();
        if let Some(index) = inner
            .subscribers
            .iter()
            .position(|existing| Arc::ptr_eq(existing, callback))
        {
            inner.subscribers.remove(index);
        }
        if inner.subscribers.is_empty() {
            self.shared.enabled.store(false, Ordering::Release);
        }
    }

    pub fn flush(&self, timeout: Duration) -> bool {
        if timeout.is_zero() {
            return self.is_idle();
        }
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.lock();
        loop {
            if inner.queue.is_empty() && !inner.dispatching {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, _) = self
                .shared
                .idle
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
        }
    }

    fn is_idle(&self) -> bool {
        let inner = self.shared.lock();
        inner.queue.is_empty() && !inner.dispatching
    }

    pub fn stats(&self) -> EmitterStats {
        let inner = self.shared.lock();
        EmitterStats {
            queued: inner.queue.len(),
            dispatched: inner.dispatched,
            dropped: inner.dropped,
            subscribers: inner.subscribers.len(),
        }
    }

    pub fn close(&self) {
        let handle = {
            let mut inner = self.shared.lock();
            inner.stopping = true;
            if inner.queue.is_empty() {
                self.shared.idle.notify_all();
            }
            self.shared.wake.notify_all();
            inner.thread.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let mut inner = self.shared.lock();
        inner.started = false;
        inner.stopping = false;
    }
}

impl Drop for MonitoringEmitter {
    fn drop(&mut self) {
        // Only the last owner tears the dispatcher down; clones may still be active.
        if Arc::strong_count(&self.shared) == 1 {
            self.close();
        }
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
        })
}

static EMITTER: LazyLock<Mutex<Option<Arc<MonitoringEmitter>>>> =
    LazyLock::new(|| Mutex::new(None));

/// Return the process-wide monitoring emitter. Collection is opt-in and stays dormant until a
/// plane exporter attaches its first subscriber.
pub fn get_emitter() -> Arc<MonitoringEmitter> {
    let mut guard = EMITTER.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(guard.get_or_insert_with(|| Arc::new(MonitoringEmitter::new(false))))
}

/// Module-level convenience: emit via the process-wide singleton.
pub fn emit(event: Value) -> bool {
    get_emitter().emit(event)
}

/// Swap the singleton (tests only); closes the previous emitter.
pub fn reset_emitter_for_tests(emitter: Option<Arc<MonitoringEmitter>>) {
    let previous = {
        let mut guard = EMITTER.lock().unwrap_or_else(PoisonError::into_inner);
        guard.replace(emitter.unwrap_or_else(|| Arc::new(MonitoringEmitter::new(false))))
    };
    if let Some(previous) = previous {
        previous.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(name: &str) -> Value {
        json!({"event": "gateway_health", "name": name})
    }

    #[test]
    fn disabled_emitter_never_queues_or_starts() {
        let emitter = MonitoringEmitter::new(false);
        assert!(!emitter.emit(event("ignored")));
        assert_eq!(emitter.stats().queued, 0);
        assert!(emitter.flush(Duration::ZERO));
    }

    #[test]
    fn subscribers_receive_batches_and_panics_are_isolated() {
        let emitter = MonitoringEmitter::new(true);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bad: Subscriber = Arc::new(|_batch| panic!("export down"));
        let seen_clone = Arc::clone(&seen);
        let good: Subscriber = Arc::new(move |batch: &[Value]| {
            let mut seen = seen_clone.lock().unwrap();
            seen.extend(
                batch
                    .iter()
                    .filter_map(|ev| ev["name"].as_str().map(str::to_owned)),
            );
        });
        emitter.subscribe(bad);
        emitter.subscribe(good);
        assert!(emitter.emit(event("a")));
        assert!(emitter.emit(event("b")));
        assert!(emitter.flush(Duration::from_secs(2)));
        assert_eq!(&*seen.lock().unwrap(), &["a".to_owned(), "b".to_owned()]);
        emitter.close();
    }

    #[test]
    fn full_queue_drops_the_oldest_event() {
        let emitter = MonitoringEmitter::with_max_queue(2);
        // Keep collection dormant without subscribers? A fresh enabled emitter starts dispatching
        // on emit, so subscribe a blocking subscriber that we release after observing the queue.
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::clone(&release);
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let started_gate = Arc::clone(&started);
        let blocker: Subscriber = Arc::new(move |_batch| {
            let (lock, condvar) = &*started_gate;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
            let (lock, condvar) = &*gate;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = condvar.wait(open).unwrap();
            }
        });
        emitter.subscribe(blocker);
        assert!(emitter.emit(json!({"seq": 0})));
        // Wait until the dispatcher has taken the first batch and is blocked in the subscriber.
        {
            let (lock, condvar) = &*started;
            let mut seen = lock.lock().unwrap();
            while !*seen {
                seen = condvar.wait(seen).unwrap();
            }
        }
        assert!(emitter.emit(json!({"seq": 1})));
        assert!(emitter.emit(json!({"seq": 2})));
        assert!(emitter.emit(json!({"seq": 3})));
        assert_eq!(emitter.stats().dropped, 1);
        {
            let (lock, condvar) = &*release;
            *lock.lock().unwrap() = true;
            condvar.notify_all();
        }
        assert!(emitter.flush(Duration::from_secs(2)));
        emitter.close();
    }

    #[test]
    fn unsubscribe_stops_delivery() {
        let emitter = MonitoringEmitter::new(false);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let callback: Subscriber = Arc::new(move |batch: &[Value]| {
            let mut seen = seen_clone.lock().unwrap();
            seen.extend(
                batch
                    .iter()
                    .filter_map(|ev| ev["name"].as_str().map(str::to_owned)),
            );
        });
        emitter.subscribe(Arc::clone(&callback));
        assert!(emitter.emit(event("a")));
        assert!(emitter.flush(Duration::from_secs(2)));
        emitter.unsubscribe(&callback);
        assert!(!emitter.emit(event("b")));
        assert_eq!(&*seen.lock().unwrap(), &["a".to_owned()]);
        emitter.close();
    }
}
