//! Idle deferral for background reviews (`agent/review_idle_queue.py`).
//!
//! Reviews bound for a managed local endpoint are queued instead of competing with the next
//! live prompt: one slot per session (newest snapshot wins, original age kept), dispatched
//! only after a sustained process-quiet window and when the server reports idle. Aged-out
//! items dispatch regardless of idleness. The clock and idle predicate are injectable, so
//! tests never sleep or touch a network endpoint.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use hermes_config::review::ReviewDeferMode;

/// Quiet window: two back-to-back prompts must not look idle, a coffee break must.
pub const IDLE_SETTLE_S: f64 = 15.0;
/// Dispatch regardless of idleness past this age (upstream default 30 min).
pub const MAX_AGE_DEFAULT_S: f64 = 30.0 * 60.0;
/// Bounded requeue attempts for a preempted deferred review.
pub const MAX_REQUEUE_ATTEMPTS: u32 = 4;

pub type QueueClock = Arc<dyn Fn() -> f64 + Send + Sync>;
pub type IdleProbe = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct QueuedReview<T> {
    pub session_key: String,
    pub payload: T,
    pub enqueued_at: f64,
    pub max_age_s: f64,
    /// Ownership token of the current snapshot (a newer enqueue replaces it).
    pub token: u64,
}

impl<T> QueuedReview<T> {
    pub fn age(&self, now: f64) -> f64 {
        (now - self.enqueued_at).max(0.0)
    }

    pub fn aged_out(&self, now: f64) -> bool {
        now - self.enqueued_at >= self.max_age_s
    }
}

struct Inner<T> {
    pending: BTreeMap<String, QueuedReview<T>>,
    live_turns: u32,
    quiet_since: Option<f64>,
    next_token: u64,
}

/// Session-coalescing deferral queue + idle gate. The optional dispatcher thread lives in the
/// host; callers drive [`ReviewIdleQueue::pop_dispatchable`] on their own cadence (or the
/// injected idle tick), keeping this core deterministic.
pub struct ReviewIdleQueue<T> {
    inner: Mutex<Inner<T>>,
    now: QueueClock,
    server_idle: IdleProbe,
}

impl<T> ReviewIdleQueue<T> {
    pub fn new(now: QueueClock, server_idle: IdleProbe) -> Self {
        Self {
            inner: Mutex::new(Inner {
                pending: BTreeMap::new(),
                live_turns: 0,
                quiet_since: None,
                next_token: 1,
            }),
            now,
            server_idle,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<T>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn note_turn_started(&self) {
        let mut inner = self.lock();
        inner.live_turns = inner.live_turns.saturating_add(1);
        inner.quiet_since = None;
    }

    pub fn note_turn_finished(&self) {
        let mut inner = self.lock();
        inner.live_turns = inner.live_turns.saturating_sub(1);
        if inner.live_turns == 0 {
            inner.quiet_since = Some((self.now)());
        }
    }

    /// `(seconds since the last live turn ended, quiet-period start)`; `(0, None)` while a
    /// turn runs or before the first turn ends.
    pub fn quiet_period(&self) -> (f64, Option<f64>) {
        let inner = self.lock();
        if inner.live_turns > 0 {
            return (0.0, None);
        }
        let Some(since) = inner.quiet_since else {
            return (0.0, None);
        };
        (((self.now)() - since).max(0.0), Some(since))
    }

    /// Add or replace (newest snapshot wins) a session's pending review. Coalescing keeps the
    /// ORIGINAL enqueue time so a busy session cannot push its age-out forever. Returns the
    /// new snapshot's ownership token.
    pub fn enqueue(&self, session_key: impl Into<String>, payload: T, max_age_s: f64) -> u64 {
        let session_key = session_key.into();
        let now = (self.now)();
        let max_age_s = if max_age_s.is_finite() && max_age_s > 0.0 {
            max_age_s
        } else {
            MAX_AGE_DEFAULT_S
        };
        let mut inner = self.lock();
        let enqueued_at = inner
            .pending
            .get(&session_key)
            .map_or(now, |existing| existing.enqueued_at);
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        inner.pending.insert(
            session_key.clone(),
            QueuedReview {
                session_key,
                payload,
                enqueued_at,
                max_age_s,
                token,
            },
        );
        token
    }

    pub fn pending_count(&self) -> usize {
        self.lock().pending.len()
    }

    pub fn pending(&self, session_key: &str) -> Option<QueuedReview<T>>
    where
        T: Clone,
    {
        self.lock().pending.get(session_key).cloned()
    }

    /// Drop the session's pending item only while it is still the snapshot identified by
    /// `token` (a newer item that replaced it stays queued).
    pub fn discard(&self, session_key: &str, token: u64) -> bool {
        let mut inner = self.lock();
        if inner
            .pending
            .get(session_key)
            .is_some_and(|item| item.token == token)
        {
            inner.pending.remove(session_key);
            true
        } else {
            false
        }
    }

    /// Pop the oldest aged-out item, else the oldest item once quiet + server-idle hold.
    pub fn pop_dispatchable(&self) -> Option<QueuedReview<T>> {
        let now = (self.now)();
        let (quiet, candidate_aged) = {
            let inner = self.lock();
            if inner.pending.is_empty() {
                return None;
            }
            let aged = inner
                .pending
                .values()
                .filter(|item| item.aged_out(now))
                .min_by(|left, right| {
                    left.enqueued_at
                        .total_cmp(&right.enqueued_at)
                        .then_with(|| left.session_key.cmp(&right.session_key))
                })
                .map(|item| item.session_key.clone());
            let quiet = if inner.live_turns == 0 {
                inner
                    .quiet_since
                    .map_or(0.0, |since| (now - since).max(0.0))
            } else {
                0.0
            };
            (quiet, aged)
        };
        if let Some(key) = candidate_aged {
            return self.lock().pending.remove(&key);
        }
        if quiet < IDLE_SETTLE_S || !(self.server_idle)() {
            return None;
        }
        let mut inner = self.lock();
        let key = inner
            .pending
            .values()
            .min_by(|left, right| {
                left.enqueued_at
                    .total_cmp(&right.enqueued_at)
                    .then_with(|| left.session_key.cmp(&right.session_key))
            })
            .map(|item| item.session_key.clone())?;
        inner.pending.remove(&key)
    }
}

/// Whether an automatic review should be queued rather than spawned now. Explicit `/refine`
/// (with or without focus text) and `defer: never` always spawn immediately; non-managed
/// endpoints keep immediate spawn as the safe default.
pub fn defer_review(mode: ReviewDeferMode, managed_local: bool, explicit: bool) -> bool {
    mode == ReviewDeferMode::Auto && managed_local && !explicit
}

/// Requeue policy for a preempted deferred review: only an auto-deferred managed-local review
/// that was cancelled before completion and still has attempts left.
pub fn should_requeue_preempted(
    cancelled: bool,
    managed_local: bool,
    mode: ReviewDeferMode,
    explicit: bool,
    attempts_used: u32,
) -> bool {
    cancelled && defer_review(mode, managed_local, explicit) && attempts_used < MAX_REQUEUE_ATTEMPTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct Harness {
        queue: ReviewIdleQueue<&'static str>,
        clock: Arc<AtomicU64>,
    }

    fn harness(idle: bool) -> Harness {
        let clock = Arc::new(AtomicU64::new(0));
        let clock_view = Arc::clone(&clock);
        let idle_flag = Arc::new(AtomicBool::new(idle));
        let queue = ReviewIdleQueue::new(
            Arc::new(move || clock_view.load(Ordering::Relaxed) as f64),
            Arc::new(move || idle_flag.load(Ordering::Relaxed)),
        );
        Harness { queue, clock }
    }

    fn set(h: &Harness, seconds: u64) {
        h.clock.store(seconds, Ordering::Relaxed);
    }

    #[test]
    fn coalesces_per_session_newest_wins_oldest_age() {
        let h = harness(true);
        set(&h, 100);
        let first = h.queue.enqueue("s1", "old", MAX_AGE_DEFAULT_S);
        set(&h, 200);
        let second = h.queue.enqueue("s1", "new", MAX_AGE_DEFAULT_S);
        h.queue.enqueue("s2", "other", MAX_AGE_DEFAULT_S);
        assert_eq!(h.queue.pending_count(), 2);
        let item = h.queue.pending("s1").unwrap();
        assert_eq!(item.payload, "new");
        assert_eq!(item.enqueued_at, 100.0);
        assert_eq!(item.token, second);
        assert!(!h.queue.discard("s1", first));
        assert!(h.queue.discard("s1", second));
        assert_eq!(h.queue.pending_count(), 1);
    }

    #[test]
    fn dispatch_waits_for_sustained_quiet_and_idle_server() {
        let h = harness(true);
        h.queue.enqueue("s1", "review", MAX_AGE_DEFAULT_S);
        h.queue.note_turn_started();
        assert!(h.queue.pop_dispatchable().is_none());
        h.queue.note_turn_finished();
        assert!(h.queue.pop_dispatchable().is_none());
        set(&h, IDLE_SETTLE_S as u64 - 1);
        assert!(h.queue.pop_dispatchable().is_none());
        set(&h, IDLE_SETTLE_S as u64 + 1);
        let item = h.queue.pop_dispatchable().unwrap();
        assert_eq!(item.session_key, "s1");
        assert_eq!(h.queue.pending_count(), 0);
    }

    #[test]
    fn busy_server_holds_young_items_but_aged_out_items_dispatch() {
        let h = harness(false);
        h.queue.enqueue("s1", "review", 60.0);
        h.queue.note_turn_started();
        h.queue.note_turn_finished();
        set(&h, IDLE_SETTLE_S as u64 + 1);
        assert!(h.queue.pop_dispatchable().is_none());
        set(&h, 61);
        let item = h.queue.pop_dispatchable().unwrap();
        assert_eq!(item.session_key, "s1");
    }

    #[test]
    fn aged_out_item_dispatches_even_while_a_turn_is_live() {
        let h = harness(false);
        h.queue.enqueue("s1", "review", 60.0);
        h.queue.note_turn_started();
        set(&h, 61);
        assert!(h.queue.pop_dispatchable().is_some());
    }

    #[test]
    fn new_turn_resets_quiet_clock_and_nested_turns_all_finish() {
        let h = harness(true);
        h.queue.enqueue("s1", "review", MAX_AGE_DEFAULT_S);
        h.queue.note_turn_started();
        h.queue.note_turn_started();
        h.queue.note_turn_finished();
        set(&h, IDLE_SETTLE_S as u64 + 1);
        assert!(h.queue.pop_dispatchable().is_none());
        h.queue.note_turn_finished();
        set(&h, 2 * IDLE_SETTLE_S as u64 + 2);
        assert!(h.queue.pop_dispatchable().is_some());

        let h = harness(true);
        h.queue.enqueue("s1", "review", MAX_AGE_DEFAULT_S);
        h.queue.note_turn_started();
        h.queue.note_turn_finished();
        set(&h, 10);
        h.queue.note_turn_started();
        set(&h, 40);
        assert!(h.queue.pop_dispatchable().is_none());
        h.queue.note_turn_finished();
        set(&h, 41);
        assert!(h.queue.pop_dispatchable().is_none());
        set(&h, 60);
        assert!(h.queue.pop_dispatchable().is_some());
    }

    #[test]
    fn explicit_refine_never_defers_and_preemption_requeue_is_capped() {
        assert!(defer_review(ReviewDeferMode::Auto, true, false));
        assert!(!defer_review(ReviewDeferMode::Auto, true, true));
        assert!(!defer_review(ReviewDeferMode::Auto, false, false));
        assert!(!defer_review(ReviewDeferMode::Never, true, false));
        assert!(should_requeue_preempted(
            true,
            true,
            ReviewDeferMode::Auto,
            false,
            1
        ));
        assert!(!should_requeue_preempted(
            false,
            true,
            ReviewDeferMode::Auto,
            false,
            1
        ));
        assert!(!should_requeue_preempted(
            true,
            false,
            ReviewDeferMode::Auto,
            false,
            1
        ));
        assert!(!should_requeue_preempted(
            true,
            true,
            ReviewDeferMode::Auto,
            true,
            1
        ));
        assert!(!should_requeue_preempted(
            true,
            true,
            ReviewDeferMode::Auto,
            false,
            MAX_REQUEUE_ATTEMPTS
        ));
    }
}
