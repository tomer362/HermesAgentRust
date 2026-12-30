//! Host wiring for the prompt-cache lifecycle (`agent/prompt_cache_clock.py`,
//! `agent/prompt_cache_routes.py`, `agent/prompt_cache_lifecycle/warmer.py` host glue).
//!
//! The pure controller modules in this package decide *what* to record and warm. This module is
//! the missing host seam: it observes the final request body through [`RequestTrace`], folds each
//! response into the clock and learned route store, persists the clock event through an injectable
//! [`ClockStore`], and drives the warmer timer through an injectable [`WarmerScheduler`]. Tests use
//! [`ManualScheduler`] and inject `now` explicitly (no sleeps); hosts use [`ThreadScheduler`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hermes_config::model::CacheTtlCeilings;
use hermes_contracts::TokenUsage;
use hermes_runtime::pricing::UsageRecord;
use hermes_runtime::{AdapterError, Session, compaction::Compaction, compaction::CompactionGuard};
use serde_json::Value;

use crate::prompt_cache_lifecycle::clock::{
    self, AttemptFacts, CacheEvent, CacheWindow, RecordInput, attempt_facts, event_from_json,
    event_to_json,
};
use crate::prompt_cache_lifecycle::economics::PricingRates;
use crate::prompt_cache_lifecycle::warmer::{PromptCacheWarmer, WarmConfig, WarmResponse};
use crate::request_trace::{RequestTrace, RequestTraceEvent};

pub fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Persistence seam for the session's prompt-cache clock event (`sessions.prompt_cache_clock`).
pub trait ClockStore: Send + Sync {
    fn load(&self, session_id: &str) -> Option<String>;
    fn save(&self, session_id: &str, event_json: &str);
}

/// In-memory store for tests and hosts that persist the returned JSON themselves later.
#[derive(Default)]
pub struct MemoryClockStore {
    entries: Mutex<BTreeMap<String, String>>,
}

impl MemoryClockStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ClockStore for MemoryClockStore {
    fn load(&self, session_id: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    fn save(&self, session_id: &str, event_json: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session_id.to_owned(), event_json.to_owned());
    }
}

/// A cancelable timer returned by [`WarmerScheduler::schedule_at`].
pub trait ScheduledTimer: Send + Sync {
    fn cancel(&self);
}

/// Injectable timer seam. `due_at` is epoch seconds; the callback receives the firing time (tests
/// pass their logical clock so nothing sleeps).
pub trait WarmerScheduler: Send + Sync {
    fn schedule_at(
        &self,
        due_at: f64,
        callback: Arc<dyn Fn(f64) + Send + Sync>,
    ) -> Box<dyn ScheduledTimer>;
}

struct ManualEntry {
    due_at: f64,
    callback: Arc<dyn Fn(f64) + Send + Sync>,
    cancelled: Arc<AtomicBool>,
}

/// Deterministic scheduler for tests: [`Self::fire_due`] invokes callbacks due at `now`.
#[derive(Default)]
pub struct ManualScheduler {
    entries: Mutex<Vec<ManualEntry>>,
}

struct ManualTimer {
    cancelled: Arc<AtomicBool>,
}

impl ScheduledTimer for ManualTimer {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

impl ManualScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_due_times(&self) -> Vec<f64> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut pending: Vec<f64> = entries
            .iter()
            .filter(|entry| !entry.cancelled.load(Ordering::SeqCst))
            .map(|entry| entry.due_at)
            .collect();
        pending.sort_by(f64::total_cmp);
        pending
    }

    pub fn pending_len(&self) -> usize {
        self.pending_due_times().len()
    }

    /// Fire every uncancelled callback whose due time is at or before `now`, in due order.
    pub fn fire_due(&self, now: f64) -> usize {
        let due: Vec<ManualEntry> = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let mut due = Vec::new();
            let mut kept = Vec::new();
            for entry in entries.drain(..) {
                if entry.cancelled.load(Ordering::SeqCst) {
                    continue;
                }
                if entry.due_at <= now {
                    due.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            *entries = kept;
            due
        };
        let mut due = due;
        due.sort_by(|a, b| a.due_at.total_cmp(&b.due_at));
        let count = due.len();
        for entry in due {
            if !entry.cancelled.load(Ordering::SeqCst) {
                (entry.callback)(now);
            }
        }
        count
    }
}

impl WarmerScheduler for ManualScheduler {
    fn schedule_at(
        &self,
        due_at: f64,
        callback: Arc<dyn Fn(f64) + Send + Sync>,
    ) -> Box<dyn ScheduledTimer> {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ManualEntry {
                due_at,
                callback,
                cancelled: Arc::clone(&cancelled),
            });
        Box::new(ManualTimer { cancelled })
    }
}

/// Real timer for CLI/gateway hosts; cancelling wakes the timer thread immediately.
#[derive(Default)]
pub struct ThreadScheduler;

struct ThreadTimer {
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl ScheduledTimer for ThreadTimer {
    fn cancel(&self) {
        let (lock, condvar) = &*self.state;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        condvar.notify_all();
    }
}

impl Drop for ThreadTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl WarmerScheduler for ThreadScheduler {
    fn schedule_at(
        &self,
        due_at: f64,
        callback: Arc<dyn Fn(f64) + Send + Sync>,
    ) -> Box<dyn ScheduledTimer> {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_state = Arc::clone(&state);
        let delay = (due_at - now_seconds()).max(0.0);
        let _ = std::thread::Builder::new()
            .name("prompt-cache-warmer".to_owned())
            .spawn(move || {
                let (lock, condvar) = &*thread_state;
                let mut cancelled = lock.lock().unwrap_or_else(PoisonError::into_inner);
                if !*cancelled {
                    let (guard, _) = condvar
                        .wait_timeout(cancelled, Duration::from_secs_f64(delay))
                        .unwrap_or_else(PoisonError::into_inner);
                    cancelled = guard;
                }
                if !*cancelled {
                    drop(cancelled);
                    callback(now_seconds().max(due_at));
                }
            });
        Box::new(ThreadTimer { state })
    }
}

/// Transport seam for a keep-alive replay. Hosts without a replay transport leave it `None`; the
/// timer still fires and stops fail-open rather than disturbing the live turn.
pub trait WarmReplay: Send + Sync {
    fn send(&self, payload: &Value) -> Result<WarmResponse, String>;
}

impl<F> WarmReplay for F
where
    F: Fn(&Value) -> Result<WarmResponse, String> + Send + Sync,
{
    fn send(&self, payload: &Value) -> Result<WarmResponse, String> {
        self(payload)
    }
}

struct HostState {
    warmer: PromptCacheWarmer,
    pending_attempt: Option<(Value, AttemptFacts)>,
    last_event: Option<CacheEvent>,
    timer: Option<Box<dyn ScheduledTimer>>,
}

struct HostShared {
    state: Mutex<HostState>,
    scheduler: Arc<dyn WarmerScheduler>,
    store: Arc<dyn ClockStore>,
    replay: Option<Arc<dyn WarmReplay>>,
    trace: RequestTrace,
}

impl HostShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn valid_previous(previous: Option<&CacheEvent>, config: &WarmConfig) -> Option<CacheEvent> {
        let previous = previous?;
        if previous.confidence == clock::UNKNOWN {
            return None;
        }
        if !previous.session_id.is_empty() && previous.session_id != config.session_id {
            return None;
        }
        if config.generation.is_some() && previous.generation != config.generation {
            return None;
        }
        if previous.route != config.route() {
            return None;
        }
        Some(previous.clone())
    }

    fn reschedule(self: &Arc<Self>, state: &mut HostState) {
        if let Some(timer) = state.timer.take() {
            timer.cancel();
        }
        let Some(run) = state.warmer.run.as_ref() else {
            return;
        };
        if run.cancelled {
            return;
        }
        let due_at = run.next_warm_at;
        let weak: Weak<HostShared> = Arc::downgrade(self);
        let callback: Arc<dyn Fn(f64) + Send + Sync> = Arc::new(move |now| {
            if let Some(shared) = weak.upgrade() {
                shared.fire_due(now);
            }
        });
        state.timer = Some(self.scheduler.schedule_at(due_at, callback));
    }

    /// A model recorded its final request body: keep this session's prefix warm while its
    /// reply generates (the in-flight cache window). Fail-open: warming errors never affect
    /// the live turn.
    fn record_trace_request(self: &Arc<Self>, event: &RequestTraceEvent, now: f64) {
        let mut state = self.lock();
        if event.api_mode != state.warmer.config.api_mode {
            return;
        }
        if let Some(provider) = event.provider.as_deref()
            && !state.warmer.config.provider.is_empty()
            && provider != state.warmer.config.provider
        {
            return;
        }
        if state.warmer.config.cache_disabled || state.warmer.warming_disabled() {
            return;
        }
        let _ = state.warmer.start_in_flight(&event.body, now);
        self.reschedule(&mut state);
    }

    fn fire_due(self: &Arc<Self>, now: f64) {
        let mut state = self.lock();
        state.timer = None;
        let replay = self.replay.clone();
        let _ = state.warmer.fire(now, |payload| match &replay {
            Some(replay) => replay.send(payload),
            None => Err("cache warming replay transport unavailable in this host".to_owned()),
        });
        let event = state.warmer.clock.event.clone();
        if let Some(event) = event
            && state.last_event.as_ref() != Some(&event)
        {
            self.store
                .save(&state.warmer.config.session_id, &event_to_json(&event));
            state.last_event = Some(event);
        }
        if state.warmer.run.is_some() {
            self.reschedule(&mut state);
        }
    }
}

/// Per-session prompt-cache lifecycle host: clock/route recording, persistence and warmer timer.
#[derive(Clone)]
pub struct PromptCacheHost {
    shared: Arc<HostShared>,
}

impl PromptCacheHost {
    pub fn new(
        config: WarmConfig,
        store: Arc<dyn ClockStore>,
        scheduler: Arc<dyn WarmerScheduler>,
        replay: Option<Arc<dyn WarmReplay>>,
    ) -> Self {
        let restored = store
            .load(&config.session_id)
            .and_then(|raw| event_from_json(&raw))
            .filter(|event| HostShared::valid_previous(Some(event), &config).is_some());
        let mut warmer = PromptCacheWarmer::new(config);
        let (state, last_event) = if let Some(event) = restored {
            warmer.clock.event = Some(event.clone());
            warmer.clock.restored = true;
            (
                HostState {
                    warmer,
                    pending_attempt: None,
                    last_event: Some(event.clone()),
                    timer: None,
                },
                Some(event),
            )
        } else {
            (
                HostState {
                    warmer,
                    pending_attempt: None,
                    last_event: None,
                    timer: None,
                },
                None,
            )
        };
        let _ = last_event;
        let shared = Arc::new(HostShared {
            state: Mutex::new(state),
            scheduler,
            store,
            replay,
            trace: RequestTrace::new(),
        });
        let weak = Arc::downgrade(&shared);
        shared.trace.subscribe(Arc::new(move |event| {
            if let Some(shared) = weak.upgrade() {
                shared.record_trace_request(event, now_seconds());
            }
        }));
        Self { shared }
    }

    /// Attach this host's request trace to a model (`ChatModel::with_request_trace`).
    pub fn request_trace(&self) -> RequestTrace {
        self.shared.trace.clone()
    }

    pub fn session_id(&self) -> String {
        self.shared.lock().warmer.config.session_id.clone()
    }

    pub fn config(&self) -> WarmConfig {
        self.shared.lock().warmer.config.clone()
    }

    pub fn clock_event(&self) -> Option<CacheEvent> {
        self.shared.lock().last_event.clone()
    }

    pub fn warmer(&self) -> PromptCacheWarmer {
        self.shared.lock().warmer.clone()
    }

    pub fn warming_disabled(&self) -> bool {
        self.shared.lock().warmer.warming_disabled()
    }

    pub fn window(&self, now: f64) -> Option<CacheWindow> {
        self.shared.lock().warmer.window(now)
    }

    pub fn snapshot(&self, now: f64) -> (Option<CacheWindow>, Option<f64>) {
        let state = self.shared.lock();
        (state.warmer.window(now), state.warmer.last_sent_at)
    }

    pub fn next_warm_at(&self) -> Option<f64> {
        self.shared
            .lock()
            .warmer
            .run
            .as_ref()
            .map(|run| run.next_warm_at)
    }

    /// Record the request about to go out (attempt facts) for the next response fold.
    pub fn record_attempt(&self, payload: &Value, now: f64) -> AttemptFacts {
        let facts = attempt_facts(payload, now);
        let mut state = self.shared.lock();
        state.pending_attempt = Some((payload.clone(), facts.clone()));
        facts
    }

    /// Fold one response into the clock and route store, persist the event, arm the warmer and
    /// schedule its timer. Reads the request body from the attached [`RequestTrace`] unless a
    /// pending attempt was recorded explicitly.
    pub fn record_response(
        &self,
        usage: &TokenUsage,
        upstream: Option<&str>,
        now: f64,
    ) -> Option<CacheEvent> {
        let pending = self.shared.lock().pending_attempt.take();
        let (payload, attempt) = match pending {
            Some((payload, attempt)) => (payload, attempt),
            None => {
                let event = self.shared.trace.last()?;
                let attempt = attempt_facts(&event.body, now);
                (event.body, attempt)
            }
        };
        self.record_with_attempt(&payload, attempt, usage, upstream, now)
    }

    /// Fold a response for an explicit request payload (no trace required).
    pub fn record_payload_response(
        &self,
        payload: &Value,
        usage: &TokenUsage,
        upstream: Option<&str>,
        now: f64,
    ) -> Option<CacheEvent> {
        let attempt = attempt_facts(payload, now);
        self.record_with_attempt(payload, attempt, usage, upstream, now)
    }

    fn record_with_attempt(
        &self,
        payload: &Value,
        attempt: AttemptFacts,
        usage: &TokenUsage,
        upstream: Option<&str>,
        now: f64,
    ) -> Option<CacheEvent> {
        let mut state = self.shared.lock();
        let config = state.warmer.config.clone();
        let previous = HostShared::valid_previous(state.warmer.clock.event.as_ref(), &config);
        let route_store = config
            .store_path
            .clone()
            .or_else(crate::prompt_cache_lifecycle::routes::default_path);
        let event = clock::record_cache_response(
            previous.as_ref(),
            RecordInput {
                provider: &config.provider,
                base_url: &config.base_url,
                model: &config.model,
                usage,
                attempt,
                session_id: &config.session_id,
                generation: config.generation,
                upstream,
                now,
            },
            Some(&config.ceilings),
            route_store.as_deref(),
        )?;
        state.warmer.clock.event = Some(event.clone());
        state.warmer.clock.restored = true;
        state.warmer.clock.compression_mark = 0;
        self.shared
            .store
            .save(&config.session_id, &event_to_json(&event));
        state.last_event = Some(event.clone());
        let response = WarmResponse {
            usage: Some(*usage),
            upstream: upstream.map(str::to_owned),
        };
        let _ = state.warmer.start(payload, &response, now);
        self.shared.reschedule(&mut state);
        Some(event)
    }

    /// Arm keep-alives for a request going out now (in-flight warming window).
    pub fn start_in_flight(&self, payload: &Value, now: f64) -> Result<(), String> {
        let mut state = self.shared.lock();
        let facts = attempt_facts(payload, now);
        state.pending_attempt = Some((payload.clone(), facts));
        let result = state.warmer.start_in_flight(payload, now);
        self.shared.reschedule(&mut state);
        result
    }

    /// Fire any due warmer timer synchronously (manual-scheduler convenience).
    pub fn fire_due_now(&self, now: f64) {
        self.shared.fire_due(now);
    }

    pub fn cancel(&self, reason: &str) {
        let mut state = self.shared.lock();
        if let Some(timer) = state.timer.take() {
            timer.cancel();
        }
        state.warmer.cancel(reason);
    }

    pub fn end_turn(&self) {
        let mut state = self.shared.lock();
        state.warmer.end_turn();
        if state.warmer.run.is_none()
            && let Some(timer) = state.timer.take()
        {
            timer.cancel();
        }
    }

    pub fn claim_edge(&self, releasing: bool, now: f64) -> Option<&'static str> {
        let mut state = self.shared.lock();
        let action = state.warmer.claim_edge(releasing, now);
        self.shared.reschedule(&mut state);
        action
    }

    pub fn reset_session(&self) {
        let mut state = self.shared.lock();
        if let Some(timer) = state.timer.take() {
            timer.cancel();
        }
        state.warmer.reset_session();
        state.pending_attempt = None;
    }
}

/// Session wrapper that folds each main-loop usage record into a [`PromptCacheHost`]. Hosts wrap
/// their durable session with this at the turn boundary; auxiliary usage is delegated untouched.
pub struct PromptCacheTrackingSession<'a, S: Session + ?Sized> {
    inner: &'a mut S,
    host: Option<&'a PromptCacheHost>,
}

impl<'a, S: Session + ?Sized> PromptCacheTrackingSession<'a, S> {
    pub fn new(inner: &'a mut S, host: Option<&'a PromptCacheHost>) -> Self {
        Self { inner, host }
    }

    pub fn inner_mut(&mut self) -> &mut S {
        self.inner
    }
}

#[async_trait]
impl<S: Session + ?Sized> Session for PromptCacheTrackingSession<'_, S> {
    fn id(&self) -> &hermes_contracts::SessionId {
        self.inner.id()
    }

    async fn load(&self) -> Result<Vec<hermes_contracts::Message>, AdapterError> {
        self.inner.load().await
    }

    async fn append(&mut self, messages: &[hermes_contracts::Message]) -> Result<(), AdapterError> {
        self.inner.append(messages).await
    }

    async fn compaction(&self) -> Result<Option<Compaction>, AdapterError> {
        self.inner.compaction().await
    }

    async fn save_compaction(&mut self, compaction: &Compaction) -> Result<(), AdapterError> {
        self.inner.save_compaction(compaction).await
    }

    async fn replace_system_prompt(
        &mut self,
        prompt: &str,
    ) -> Result<Option<String>, AdapterError> {
        self.inner.replace_system_prompt(prompt).await
    }

    async fn compaction_guard(&self) -> Result<Option<CompactionGuard>, AdapterError> {
        self.inner.compaction_guard().await
    }

    async fn save_compaction_guard(&mut self, guard: &CompactionGuard) -> Result<(), AdapterError> {
        self.inner.save_compaction_guard(guard).await
    }

    async fn record_usage(&mut self, usage: &UsageRecord) -> Result<(), AdapterError> {
        if let Some(host) = self.host {
            host.record_response(&usage.usage, None, now_seconds());
        }
        self.inner.record_usage(usage).await
    }

    async fn record_auxiliary_usage(
        &mut self,
        task: &str,
        usage: &UsageRecord,
    ) -> Result<(), AdapterError> {
        self.inner.record_auxiliary_usage(task, usage).await
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        self.inner.started_tool().await
    }

    async fn start_tool(&mut self, call_id: &str) -> Result<(), AdapterError> {
        self.inner.start_tool(call_id).await
    }

    async fn finish_tool(
        &mut self,
        result: &hermes_contracts::Message,
    ) -> Result<(), AdapterError> {
        self.inner.finish_tool(result).await
    }
}

/// Bundled per-million rates for the prompt-cache warmer economics from the provider pricing
/// table; `None` when the route has no complete input/output/cache pricing.
pub fn pricing_rates(provider: Option<&str>, model: &str, base_url: &str) -> Option<PricingRates> {
    let route = hermes_runtime::pricing::BillingRoute {
        provider: provider.unwrap_or("").to_owned(),
        model: model.to_owned(),
        base_url: base_url.to_owned(),
    };
    let probe = |usage: TokenUsage| -> Option<f64> {
        hermes_runtime::pricing::estimate_usage_cost(&route, &usage)
            .amount_usd
            .map(|amount| amount * 1000.0)
    };
    let input = probe(TokenUsage {
        input_tokens: 1000,
        ..TokenUsage::default()
    })?;
    let output = probe(TokenUsage {
        output_tokens: 1000,
        ..TokenUsage::default()
    })?;
    let cache_read = probe(TokenUsage {
        cache_read_tokens: 1000,
        ..TokenUsage::default()
    })?;
    let cache_write = probe(TokenUsage {
        cache_write_tokens: 1000,
        ..TokenUsage::default()
    })?;
    Some(PricingRates {
        input_cost_per_million: Some(input),
        output_cost_per_million: Some(output),
        cache_read_cost_per_million: Some(cache_read),
        cache_write_cost_per_million: Some(cache_write),
        request_cost: None,
    })
}

/// Build a host-friendly `WarmConfig` with defaults for the fields callers commonly derive.
#[allow(clippy::too_many_arguments)]
pub fn host_warm_config(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    api_mode: &str,
    session_id: &str,
    source: Option<&str>,
    generation: Option<u64>,
    store_path: Option<std::path::PathBuf>,
) -> WarmConfig {
    let pricing = pricing_rates(provider, model, base_url);
    WarmConfig {
        provider: provider.unwrap_or("").to_owned(),
        base_url: base_url.to_owned(),
        model: model.to_owned(),
        api_mode: api_mode.to_owned(),
        session_id: session_id.to_owned(),
        generation,
        source: source.map(str::to_owned),
        use_prompt_caching: true,
        pricing,
        store_path,
        ceilings: CacheTtlCeilings::default(),
        ..WarmConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    fn opus() -> PricingRates {
        PricingRates {
            input_cost_per_million: Some(5.0),
            output_cost_per_million: Some(25.0),
            cache_read_cost_per_million: Some(0.5),
            cache_write_cost_per_million: Some(6.25),
            request_cost: None,
        }
    }

    fn payload() -> Value {
        json!({
            "model": "claude-opus-4-7",
            "max_tokens": 8192,
            "stream": true,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "terminal", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}]
        })
    }

    fn config(store_path: Option<std::path::PathBuf>) -> WarmConfig {
        WarmConfig {
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            model: "claude-opus-4-7".into(),
            api_mode: "anthropic_messages".into(),
            session_id: "s1".into(),
            source: Some("cli".into()),
            use_prompt_caching: true,
            compression_enabled: true,
            context_tokens: 150_000,
            threshold_tokens: 200_000,
            summary_target_ratio: 0.2,
            pricing: Some(opus()),
            store_path,
            ceilings: CacheTtlCeilings::default(),
            ..WarmConfig::default()
        }
    }

    fn write_usage() -> TokenUsage {
        TokenUsage {
            input_tokens: 50,
            output_tokens: 30,
            cache_read_tokens: 0,
            cache_write_tokens: 119_950,
            ..TokenUsage::default()
        }
    }

    fn hit_response() -> WarmResponse {
        WarmResponse {
            usage: Some(TokenUsage {
                input_tokens: 3,
                output_tokens: 1,
                cache_read_tokens: 119_997,
                cache_write_tokens: 0,
                ..TokenUsage::default()
            }),
            upstream: None,
        }
    }

    #[test]
    fn pricing_rates_derive_from_the_bundled_provider_pricing_table() {
        let rates = pricing_rates(
            Some("anthropic"),
            "claude-opus-4-7",
            "https://api.anthropic.com",
        )
        .unwrap();
        assert_eq!(rates.input_cost_per_million, Some(5.0));
        assert_eq!(rates.output_cost_per_million, Some(25.0));
        assert_eq!(rates.cache_read_cost_per_million, Some(0.5));
        assert_eq!(rates.cache_write_cost_per_million, Some(6.25));
        assert!(
            pricing_rates(Some("unknown-provider"), "mystery", "https://example.test").is_none()
        );
    }

    #[test]
    fn host_records_clock_and_route_store_and_schedules_timer() {
        let dir = tempfile::tempdir().unwrap();
        let route_path = dir.path().join("cache").join("prompt_cache_routes.json");
        let store = Arc::new(MemoryClockStore::new());
        let scheduler = Arc::new(ManualScheduler::new());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_clone = Arc::clone(&sent);
        let replay = Arc::new(move |payload: &Value| {
            sent_clone.lock().unwrap().push(payload.clone());
            Ok(hit_response())
        });
        let host = PromptCacheHost::new(
            config(Some(route_path.clone())),
            store.clone(),
            scheduler.clone(),
            Some(replay),
        );
        let trace = host.request_trace();
        trace.record(
            "anthropic_messages",
            Some("anthropic".into()),
            "claude-opus-4-7",
            "https://api.anthropic.com",
            &payload(),
        );
        let t0 = 1000.0;
        let event = host.record_response(&write_usage(), None, t0).unwrap();
        assert_eq!(event.tier.as_deref(), Some("5m"));
        assert_eq!(event.confidence, "proven");
        assert_eq!(event.reason, "anthropic_usage_split");
        assert_eq!(event.guaranteed_until, Some(1300.0));
        let saved = store.load("s1").unwrap();
        assert_eq!(event_from_json(&saved).unwrap().tier.as_deref(), Some("5m"));

        let due = host.next_warm_at().unwrap();
        assert_eq!(scheduler.pending_due_times(), vec![due]);
        // Record a second response (a miss) so the route store learns from the gap.
        let trace = host.request_trace();
        trace.record(
            "anthropic_messages",
            Some("anthropic".into()),
            "claude-opus-4-7",
            "https://api.anthropic.com",
            &payload(),
        );
        let _ = host
            .record_response(&write_usage(), None, t0 + 10.0)
            .unwrap();
        assert!(route_path.exists(), "route store should be recorded");
        let learned = crate::prompt_cache_lifecycle::routes::rule_for_at(
            &route_path,
            "anthropic",
            "https://api.anthropic.com",
            "claude-opus-4-7",
            true,
            Some(300.0),
            t0 + 10.0,
        );
        assert_eq!(learned, None, "one sample must not decide a rule yet");

        // Fire the armed timer: the replay is capped at one token and the next timer is scheduled.
        let due = scheduler.pending_due_times()[0];
        assert_eq!(scheduler.fire_due(due), 1);
        let calls = sent.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["max_tokens"], json!(1));
        assert!(calls[0].get("stream").is_none());
        drop(calls);
        assert_eq!(host.warmer().budget.as_ref().unwrap().used, 1);
        let next_due = host.next_warm_at().unwrap();
        assert!(next_due > due);
        assert_eq!(scheduler.pending_due_times(), vec![next_due]);
        host.cancel("test done");
        assert_eq!(scheduler.pending_len(), 0);
    }

    #[test]
    fn host_restores_valid_clock_and_rejects_rotated_or_compacted_events() {
        let store = Arc::new(MemoryClockStore::new());
        let first = PromptCacheHost::new(
            config(None),
            store.clone(),
            Arc::new(ManualScheduler::new()),
            None,
        );
        let event = first
            .record_payload_response(&payload(), &write_usage(), None, 1000.0)
            .unwrap();
        assert!(store.load("s1").is_some());

        let restored = PromptCacheHost::new(
            config(None),
            store.clone(),
            Arc::new(ManualScheduler::new()),
            None,
        );
        assert_eq!(restored.clock_event().unwrap().tier, event.tier);
        assert_eq!(
            restored.window(1001.0).unwrap().guaranteed_until,
            Some(1300.0)
        );

        let mut moved = config(None);
        moved.generation = Some(1);
        let invalid =
            PromptCacheHost::new(moved, store.clone(), Arc::new(ManualScheduler::new()), None);
        assert!(invalid.clock_event().is_none());

        let mut other_route = config(None);
        other_route.model = "claude-sonnet-4-6".into();
        let invalid_route =
            PromptCacheHost::new(other_route, store, Arc::new(ManualScheduler::new()), None);
        assert!(invalid_route.clock_event().is_none());
    }

    #[test]
    fn host_without_replay_stops_fail_open_when_timer_fires() {
        let scheduler = Arc::new(ManualScheduler::new());
        let store = Arc::new(MemoryClockStore::new());
        let host = PromptCacheHost::new(config(None), store, scheduler.clone(), None);
        let _ = host
            .record_payload_response(&payload(), &write_usage(), None, 1000.0)
            .unwrap();
        let due = scheduler.pending_due_times()[0];
        assert_eq!(scheduler.fire_due(due), 1);
        let warmer = host.warmer();
        assert!(warmer.run.is_none());
        assert!(
            warmer
                .inactive_reason
                .contains("replay transport unavailable"),
            "{}",
            warmer.inactive_reason
        );
        assert_eq!(scheduler.pending_len(), 0);
    }

    #[test]
    fn explicit_attempt_and_in_flight_arming_use_the_same_timer_seam() {
        let scheduler = Arc::new(ManualScheduler::new());
        let store = Arc::new(MemoryClockStore::new());
        let host = PromptCacheHost::new(
            config(None),
            store,
            scheduler.clone(),
            Some(Arc::new(|_payload: &Value| Ok(hit_response()))),
        );
        let facts = host.record_attempt(&payload(), 1000.0);
        assert_eq!(facts.marker_ttl.as_deref(), Some("5m"));
        host.record_response(&write_usage(), None, 1000.0).unwrap();
        let due = scheduler.pending_due_times()[0];
        assert_eq!(scheduler.fire_due(due), 1);
        assert_eq!(scheduler.pending_len(), 1);

        let host2 = PromptCacheHost::new(
            config(None),
            Arc::new(MemoryClockStore::new()),
            scheduler.clone(),
            None,
        );
        // In-flight arming needs a proven window; a fresh host refuses without one.
        assert!(host2.start_in_flight(&payload(), 1000.0).is_err());
        assert_eq!(scheduler.pending_len(), 1);
    }
    #[test]
    fn trace_subscription_arms_in_flight_warming_from_recorded_body() {
        let store = Arc::new(MemoryClockStore::new());
        // Seed a proven route window through a first response, then a traced request arms warming.
        let scheduler = Arc::new(ManualScheduler::new());
        let replay = Arc::new(|payload: &Value| {
            assert_eq!(payload["max_tokens"], 1);
            Ok(WarmResponse {
                usage: Some(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 1,
                    cache_read_tokens: 900,
                    cache_write_tokens: 0,
                    ..TokenUsage::default()
                }),
                upstream: None,
            })
        });
        let host = PromptCacheHost::new(config(None), store, scheduler.clone(), Some(replay));
        let large_payload = json!({
            "model": "claude-opus-4-7",
            "max_tokens": 8192,
            "stream": true,
            "system": [{"type": "text", "text": "s".repeat(8000), "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "terminal", "description": "run", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}]
        });
        let response_payload = large_payload.clone();
        let event = host
            .record_payload_response(
                &response_payload,
                &TokenUsage {
                    input_tokens: 100,
                    output_tokens: 10,
                    cache_read_tokens: 900,
                    cache_write_tokens: 100,
                    ..TokenUsage::default()
                },
                None,
                1_000.0,
            )
            .expect("cache event");
        assert_eq!(event.confidence, "proven");
        // A request body recorded on the trace arms in-flight warming for the request
        // in process (the timer is scheduled, no wall-clock wait).
        host.request_trace().record(
            "anthropic_messages",
            Some("anthropic".into()),
            "claude-opus-4-7",
            "https://api.anthropic.com",
            &large_payload,
        );
        assert!(host.next_warm_at().is_some());
        assert!(scheduler.pending_len() >= 1);
        host.cancel("test done");
    }
}
