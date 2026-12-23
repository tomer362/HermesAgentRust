//! Completion-notice queue lifecycle (`agent/completion_notices/awaiting.py`).
//!
//! A notice is pending from the moment its process can produce it until a consumer has finished
//! routing it: queued, taken with an in-flight owner hold (taken atomically with the dequeue under
//! the queue lock and released only after routing returns), requeued, or dropped. Reaper checks
//! read the queue and holds under the same lock so no owner is ever observed between them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;

use super::rendering::{
    format_process_notification, is_child_process_notification, should_surface_notification,
};

#[derive(Default)]
struct LifecycleInner {
    queue: VecDeque<Value>,
    in_flight: HashMap<String, usize>,
    consumed: HashSet<String>,
}

pub struct NoticeLifecycle {
    inner: Mutex<LifecycleInner>,
    available: Condvar,
}

impl Default for NoticeLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl NoticeLifecycle {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LifecycleInner::default()),
            available: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LifecycleInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owner(event: &Value) -> String {
        event
            .get("owner_task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    }

    /// Append one event to the bounded completion queue.
    pub fn enqueue(&self, event: Value) {
        if !event.is_object() {
            return;
        }
        let mut inner = self.lock();
        inner.queue.push_back(event);
        self.available.notify_all();
    }

    /// Dequeue everything queued (waiting up to `timeout` for the first event) and hold each
    /// event's owner in the same critical section, so no reaper check sees it as neither queued
    /// nor held. Callers must pass the result to [`Self::release`] after routing returns.
    pub fn take_ready(&self, timeout: Duration) -> Vec<Value> {
        let mut inner = self.lock();
        if inner.queue.is_empty() && !timeout.is_zero() {
            let (guard, _) = self
                .available
                .wait_timeout(inner, timeout)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
        }
        let events: Vec<Value> = inner.queue.drain(..).collect();
        if !events.is_empty() {
            for event in &events {
                let owner = Self::owner(event);
                if !owner.is_empty() {
                    *inner.in_flight.entry(owner).or_insert(0) += 1;
                }
            }
            self.available.notify_all();
        }
        events
    }

    /// End the in-flight hold `take_ready` took (after any requeue, so coverage is continuous).
    pub fn release(&self, events: &[Value]) {
        let mut inner = self.lock();
        for event in events {
            let owner = Self::owner(event);
            if owner.is_empty() {
                continue;
            }
            let Some(count) = inner.in_flight.get_mut(&owner) else {
                continue;
            };
            if *count <= 1 {
                inner.in_flight.remove(&owner);
            } else {
                *count -= 1;
            }
        }
    }

    /// Put rejected events back at the front of the queue, preserving their original order.
    pub fn requeue_front(&self, events: Vec<Value>) {
        if events.is_empty() {
            return;
        }
        let mut inner = self.lock();
        for event in events.into_iter().rev() {
            inner.queue.push_front(event);
        }
        self.available.notify_all();
    }

    pub fn queued_len(&self) -> usize {
        self.lock().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queued_len() == 0
    }

    pub fn in_flight(&self, owner: &str) -> usize {
        self.lock().in_flight.get(owner).copied().unwrap_or(0)
    }

    /// Whether `owner` has any queued or in-flight notice.
    pub fn owner_pending(&self, owner: &str) -> bool {
        if owner.is_empty() {
            return false;
        }
        let inner = self.lock();
        inner.in_flight.get(owner).copied().unwrap_or(0) > 0
            || inner.queue.iter().any(|event| Self::owner(event) == owner)
    }

    /// Whether a process spawned by one of `owners` still has a notice on its way:
    /// (1) a notifying process still running, (2) retained after finish but before publication,
    /// (3)/(4) queued or taken with an in-flight hold.
    pub fn awaits_notification(
        &self,
        owners: &[String],
        running_notifies: impl Fn(&str) -> bool,
        retained_notifies: impl Fn(&str) -> bool,
    ) -> bool {
        let owners: HashSet<&str> = owners
            .iter()
            .map(String::as_str)
            .filter(|owner| !owner.is_empty())
            .collect();
        if owners.is_empty() {
            return false;
        }
        if owners.iter().any(|owner| running_notifies(owner)) {
            return true;
        }
        if owners.iter().any(|owner| retained_notifies(owner)) {
            return true;
        }
        let inner = self.lock();
        if owners
            .iter()
            .any(|owner| inner.in_flight.get(*owner).copied().unwrap_or(0) > 0)
        {
            return true;
        }
        inner.queue.iter().any(|event| {
            let owner = Self::owner(event);
            owners.contains(owner.as_str())
        })
    }

    /// True once wait/log/kill/acked poll consumed a completion; keyed by full session id.
    pub fn is_consumed(&self, session_id: &str) -> bool {
        !session_id.is_empty() && self.lock().consumed.contains(session_id)
    }

    pub fn mark_consumed(&self, session_id: &str) {
        if !session_id.is_empty() {
            self.lock().consumed.insert(session_id.to_owned());
        }
    }
}

/// A finished entry whose completion is not yet published: pruning it would erase the only record
/// that a notice is coming, so the registry keeps it until publication.
pub fn retained_for_delivery(finish_claimed: bool, completion_published: bool) -> bool {
    finish_claimed && !completion_published
}

/// Drain events owned by `session_key` into formatted `(raw_event, text)` pairs, applying the
/// child-notification and consumed filters. Routes like upstream `ProcessRegistry.drain_notifications`:
/// ownership checks fail closed (a panicking callback rejects and requeues the event), foreign
/// events are requeued without consuming them, and all events stay held until routing ends.
pub fn drain_notifications(
    lifecycle: &NoticeLifecycle,
    session_key: &str,
    owns_event: Option<&dyn Fn(&Value) -> bool>,
    surface_child: bool,
) -> Vec<(Value, String)> {
    let ready = lifecycle.take_ready(Duration::ZERO);
    let mut accepted = Vec::new();
    let mut requeue = Vec::new();
    for event in &ready {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("completion");
        let is_async_delegation = kind == "async_delegation";
        let event_session_key = event
            .get("session_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let requires_positive_proof = is_async_delegation
            || !event_session_key.is_empty()
            || event
                .get("origin_ui_session_id")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty());
        let owned = if requires_positive_proof {
            if let Some(owns) = owns_event {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| owns(event)))
                    .unwrap_or(false)
            } else if !session_key.is_empty() {
                event_session_key == session_key
            } else {
                !(is_async_delegation
                    && event.get("restored").and_then(Value::as_bool) == Some(true))
            }
        } else {
            true
        };
        if !owned {
            requeue.push(event.clone());
            continue;
        }
        let event_session_id = event
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind == "completion" && lifecycle.is_consumed(event_session_id) {
            continue;
        }
        if is_child_process_notification(event)
            && !should_surface_notification(event, surface_child)
        {
            continue;
        }
        if let Some(text) = format_process_notification(event) {
            accepted.push((event.clone(), text));
        }
    }
    lifecycle.requeue_front(requeue);
    lifecycle.release(&ready);
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion_notices::rendering::{
        ProcessNotificationBatch, group_process_notifications, should_surface_notification,
    };
    use serde_json::json;

    fn completion(sid: &str, owner: &str) -> Value {
        json!({
            "type": "completion",
            "session_id": sid,
            "session_key": "session-a",
            "owner_task_id": owner,
            "command": "echo hi",
            "exit_code": 0,
            "output": "hi"
        })
    }

    #[test]
    fn take_ready_holds_owners_atomically_and_release_ends_hold() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(completion("proc_1", "owner-a"));
        let ready = lifecycle.take_ready(Duration::ZERO);
        assert_eq!(ready.len(), 1);
        assert_eq!(lifecycle.in_flight("owner-a"), 1);
        assert_eq!(lifecycle.queued_len(), 0);
        assert!(lifecycle.awaits_notification(&["owner-a".to_owned()], |_| false, |_| false));
        lifecycle.release(&ready);
        assert_eq!(lifecycle.in_flight("owner-a"), 0);
        assert!(!lifecycle.awaits_notification(&["owner-a".to_owned()], |_| false, |_| false));
    }

    #[test]
    fn requeue_keeps_owner_held_and_awaiting_sees_running_or_retained_work() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(completion("proc_1", "owner-a"));
        let ready = lifecycle.take_ready(Duration::ZERO);
        lifecycle.requeue_front(ready.clone());
        assert_eq!(lifecycle.queued_len(), 1);
        assert_eq!(lifecycle.in_flight("owner-a"), 1);
        lifecycle.release(&ready);
        assert!(lifecycle.owner_pending("owner-a"));
        assert!(lifecycle.awaits_notification(&["owner-a".to_owned()], |_| false, |_| false));
        assert!(lifecycle.awaits_notification(
            &["other".to_owned()],
            |owner| owner == "other",
            |_| false
        ));
        assert!(lifecycle.awaits_notification(
            &["other".to_owned()],
            |_| false,
            |owner| owner == "other"
        ));
        assert!(!lifecycle.awaits_notification(&[], |_| true, |_| true));
        assert!(retained_for_delivery(true, false));
        assert!(!retained_for_delivery(true, true));
        assert!(!retained_for_delivery(false, false));
    }

    #[test]
    fn drain_filters_foreign_events_and_requeues_them_without_consuming() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(json!({
            "type": "async_delegation", "delegation_id": "deleg_a",
            "session_key": "telegram:dm:111:a", "goal": "task A",
            "status": "completed", "summary": "done A", "api_calls": 1,
            "duration_seconds": 0.5
        }));
        lifecycle.enqueue(json!({
            "type": "async_delegation", "delegation_id": "deleg_b",
            "session_key": "telegram:dm:222:b", "goal": "task B",
            "status": "completed", "summary": "done B", "api_calls": 1,
            "duration_seconds": 0.3
        }));
        let mine = drain_notifications(&lifecycle, "telegram:dm:111:a", None, false);
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].0["delegation_id"], "deleg_a");
        assert!(mine[0].1.contains("done A"));
        assert_eq!(lifecycle.queued_len(), 1);
        assert_eq!(lifecycle.in_flight(""), 0);
        let other = drain_notifications(&lifecycle, "telegram:dm:222:b", None, false);
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].0["delegation_id"], "deleg_b");
        assert!(lifecycle.is_empty());
    }

    #[test]
    fn ownership_callback_beats_key_equality_and_fails_closed_on_panic() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(json!({
            "type": "async_delegation", "delegation_id": "deleg_old",
            "session_key": "old_parent_key", "status": "completed", "summary": "mine"
        }));
        lifecycle.enqueue(json!({
            "type": "async_delegation", "delegation_id": "deleg_foreign",
            "session_key": "someone_else", "status": "completed", "summary": "not mine"
        }));
        let lineage = ["old_parent_key", "new_child_key"];
        let owns = |event: &Value| {
            event
                .get("session_key")
                .and_then(Value::as_str)
                .is_some_and(|key| lineage.contains(&key))
        };
        let results = drain_notifications(&lifecycle, "new_child_key", Some(&owns), false);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0["delegation_id"], "deleg_old");
        assert_eq!(lifecycle.queued_len(), 1);
        let leftover = lifecycle.take_ready(Duration::ZERO);
        assert_eq!(leftover[0]["delegation_id"], "deleg_foreign");
        lifecycle.release(&leftover);

        let lifecycle = NoticeLifecycle::new();
        let event = json!({
            "type": "completion", "session_id": "proc_callback_error",
            "session_key": "session-a", "command": "safe-test-command", "exit_code": 0,
            "output": "done"
        });
        lifecycle.enqueue(event.clone());
        let broken = |_event: &Value| -> bool { panic!("ownership check exploded") };
        let results = drain_notifications(&lifecycle, "session-a", Some(&broken), false);
        assert!(results.is_empty());
        let leftover = lifecycle.take_ready(Duration::ZERO);
        assert_eq!(leftover, vec![event]);
        lifecycle.release(&leftover);
    }

    #[test]
    fn consumed_and_child_process_notices_are_filtered() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(completion("proc_done", "owner-a"));
        lifecycle.mark_consumed("proc_done");
        let consumed = drain_notifications(&lifecycle, "session-a", None, false);
        assert!(consumed.is_empty());
        assert!(lifecycle.is_empty());

        let mut child = completion("proc_child", "sa-child-1");
        child["session_key"] = json!("session-a");
        lifecycle.enqueue(child.clone());
        let suppressed = drain_notifications(&lifecycle, "session-a", None, false);
        assert!(suppressed.is_empty());
        assert!(lifecycle.is_empty());

        lifecycle.enqueue(child.clone());
        let surfaced = drain_notifications(&lifecycle, "session-a", None, true);
        assert_eq!(surfaced.len(), 1);
        assert_eq!(surfaced[0].0["session_id"], "proc_child");
    }

    #[test]
    fn batch_and_grouping_helpers_compose_with_drained_notices() {
        let lifecycle = NoticeLifecycle::new();
        lifecycle.enqueue(completion("proc_a", "owner-a"));
        lifecycle.enqueue(completion("proc_b", "owner-b"));
        let drained = drain_notifications(&lifecycle, "session-a", None, false);
        let groups = group_process_notifications(drained.clone());
        assert_eq!(groups.len(), 1);
        let batch = ProcessNotificationBatch::new(groups[0].clone());
        let rendered = batch.render(&|_| false).unwrap();
        assert!(rendered.contains("2 background processes completed"));
        assert!(!should_surface_notification(
            &json!({"owner_task_id": "sa-1", "type": "completion"}),
            false
        ));
    }
}
