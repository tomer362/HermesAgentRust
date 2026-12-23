//! Per-route event coalescing, ported from upstream
//! `gateway/platforms/webhook_coalesce.py` (debounce + max-wait, latest event wins).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use super::filters::render_prompt;

pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub type DispatchFn = Arc<dyn Fn(SettledEvent) -> BoxFuture + Send + Sync>;

#[derive(Debug, Clone)]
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
        let first_at = {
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
            pending.insert(
                group_key.clone(),
                PendingEvent {
                    event: SettledEvent {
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
                    },
                    generation,
                },
            );
            first_at
        };
        let delay = window.min((first_at + max_wait - now).max(0.0));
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
                event.prompt = prompt_with_note(&event.prompt, event.count);
                (inner.dispatch)(event).await;
            }
        });
        self.inner
            .timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(group_key, handle);
        let _ = generation;
        true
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
        let pending: Vec<SettledEvent> = {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.drain().map(|(_, entry)| entry.event).collect()
        };
        for event in pending {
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
