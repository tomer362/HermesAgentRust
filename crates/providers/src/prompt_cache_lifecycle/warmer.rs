//! Per-chat prompt-cache warmer (`agent/prompt_cache_lifecycle/warmer.py`).
//!
//! The controller keeps one prompt-cache entry alive by replaying its request with the smallest
//! output cap the model accepts before the entry expires (`WARM_BUDGET` idle keep-alives per user
//! message), keeps warming while a tool runs bounded by the one rewrite it prevents, stops on a
//! keep-alive miss, and answers the cache edge (`compact` / `offload`).
//!
//! The port's controller is synchronous and transport-agnostic: [`PromptCacheWarmer::fire`] asks
//! the caller to send the replay payload and folds the returned usage into the clock. The timer
//! loop/surface glue that calls `fire` on schedule lives in the host runtime.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_config::model::CacheTtlCeilings;
use hermes_contracts::TokenUsage;
use serde_json::Value;

use super::clock::{
    self, AttemptFacts, CacheClock, CacheEvent, CacheWindow, ContextWitness, RecordInput, Route,
    cache_certainly_cold, cache_certainly_warm, route_key, upstream_switched,
};
use super::economics::{CacheWarmingDecision, PricingRates, evaluate_economics};
use super::edge::{
    CHECK_INTERVAL_SECONDS, COMPACT_CONTEXT_FRACTION, EdgeDecision, SessionGate, Spent, TRIGGER,
    grew_enough, human_paced, offload_reason, session_gate, window_gate,
};
use super::replay::{
    WARMABLE_API_MODES, bounded_chat_replay, has_cache_markers, is_replayable, replay_cap_honoured,
    replay_output_cap, request_split,
};
use super::routes;
use crate::prompt_cache::ttl_seconds;

/// Idle keep-alives per user message (sent while no tool runs).
pub const WARM_BUDGET: u32 = 3;
/// Why a session warms no more after its keep-alives missed on its route.
pub const WARMING_DISABLED: &str = "prompt cache warming disabled for session: keep-alive missed";
/// Consecutive real misses that end warming (the first is retried).
pub const REAL_MISSES_TO_STOP: u32 = 2;
/// Consecutive misses of any kind that end warming.
pub const ANY_MISSES_TO_STOP: u32 = 3;
/// A miss that still read at least this share of the stable system+tools prefix was routing noise.
pub const PARTIAL_READ_SHARE: f64 = 0.5;
/// Replays are one HTTP round trip; never let a hung socket pin the timer thread.
pub const WARM_REQUEST_TIMEOUT_S: f64 = 60.0;
const MISSED_ROUTES_MAX: usize = 1000;

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Refresh at 5/6 of the TTL (5m -> 250 s, 30m -> 25 min, 1h -> 50 min), keeping at least ten
/// seconds of margin; `None` when the TTL is too short to leave any margin.
pub fn cache_warming_delay_s(ttl_s: f64) -> Option<f64> {
    if ttl_s <= 10.0 {
        return None;
    }
    Some((ttl_s * 5.0 / 6.0).clamp(1.0, ttl_s - 10.0))
}

#[derive(Clone, Debug, Default)]
pub struct WarmConfig {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_mode: String,
    pub session_id: String,
    pub generation: Option<u64>,
    /// Session source (`cli`, `tui`, `cron`, `api_server`, `background_review`, ...).
    pub source: Option<String>,
    pub use_prompt_caching: bool,
    pub cache_disabled: bool,
    pub interrupt_requested: bool,
    pub skip_warming: bool,
    pub delegate_depth: u32,
    pub side_agent: bool,
    pub finite_turn: bool,
    pub executing_tools: bool,
    pub compression_enabled: bool,
    pub context_tokens: u64,
    pub threshold_tokens: u64,
    pub summary_target_ratio: f64,
    pub awaiting_usage: bool,
    pub cooldown: bool,
    pub baseline_rough_tokens: u64,
    pub rough_tokens: u64,
    pub pricing: Option<PricingRates>,
    pub stable_prefix_tokens: u64,
    /// Serialized history rewrite count (compaction/prune witness).
    pub rewrite_count: u64,
    /// Bypass learned-route shortening in tests.
    pub store_path: Option<PathBuf>,
    pub ceilings: CacheTtlCeilings,
}

impl WarmConfig {
    pub fn human_paced(&self) -> bool {
        human_paced(
            self.delegate_depth,
            self.side_agent,
            self.skip_warming,
            self.finite_turn,
            self.source.as_deref(),
        )
    }

    pub fn route(&self) -> Route {
        route_key(&self.provider, &self.base_url, &self.model)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Budget {
    pub turn: u64,
    pub used: u32,
    pub spent_usd: f64,
    pub last_warm_usd: f64,
    pub ended: bool,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub payload: Value,
    pub model: String,
    pub api_mode: String,
    pub cached_tokens: u64,
    pub uncached_tokens: u64,
    pub ttl_s: f64,
    pub deadline_at: f64,
    pub refresh_deadline_at: f64,
    pub next_warm_at: f64,
    pub witness: ContextWitness,
    pub awaiting_reply: bool,
    pub settled: bool,
    pub upstream: Option<String>,
    pub stable_prefix_tokens: u64,
    pub tool_warms: u32,
    pub tool_spent_usd: f64,
    pub last_billed_usd: Option<f64>,
    pub cancelled: bool,
}

/// Reply of one keep-alive replay.
#[derive(Clone, Debug, Default)]
pub struct WarmResponse {
    pub usage: Option<TokenUsage>,
    pub upstream: Option<String>,
}

/// Per-chat prompt-cache lifecycle controller.
#[derive(Clone, Debug)]
pub struct PromptCacheWarmer {
    pub config: WarmConfig,
    pub clock: CacheClock,
    pub run: Option<Run>,
    pub budget: Option<Budget>,
    pub spent: Option<Spent>,
    pub compacted: bool,
    pub offloaded: bool,
    pub missed_route: Option<Route>,
    pub miss_streak: (u32, u32),
    pub last_sent_at: Option<f64>,
    pub last_decision: Option<CacheWarmingDecision>,
    pub inactive_reason: String,
    pub user_turn: u64,
    marked: bool,
}

fn missed_routes() -> &'static Mutex<VecDeque<(String, Route)>> {
    static MISSED: OnceLock<Mutex<VecDeque<(String, Route)>>> = OnceLock::new();
    MISSED.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn remember_missed_route(session_id: &str, route: Option<Route>) {
    if session_id.is_empty() {
        return;
    }
    let mut routes = missed_routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(index) = routes.iter().position(|(id, _)| id == session_id) {
        routes.remove(index);
    }
    if let Some(route) = route {
        routes.push_back((session_id.to_owned(), route));
        while routes.len() > MISSED_ROUTES_MAX {
            routes.pop_front();
        }
    }
}

fn remembered_missed_route(session_id: &str) -> Option<Route> {
    missed_routes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(id, _)| id == session_id)
        .map(|(_, route)| route.clone())
}

/// Whether keep-alive warming is currently disabled for this session's exact route (a keep-alive
/// miss ended it). Agentless `/context` projections use this for the `warming_off` suffix.
pub fn warming_disabled_for_session(
    session_id: &str,
    provider: &str,
    base_url: &str,
    model: &str,
) -> bool {
    let route = route_key(provider, base_url, model);
    remembered_missed_route(session_id).as_ref() == Some(&route)
}

/// A compaction continued the conversation in a child session: its keep-alive miss goes with it.
pub fn carry_missed_route(old_session_id: Option<&str>, new_session_id: Option<&str>) {
    if let (Some(old), Some(new)) = (old_session_id, new_session_id) {
        let route = missed_routes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(id, _)| id == old)
            .map(|(_, route)| route.clone());
        if let Some(route) = route {
            remember_missed_route(new, Some(route));
        }
    }
}

impl PromptCacheWarmer {
    pub fn new(config: WarmConfig) -> Self {
        let missed_route = remembered_missed_route(&config.session_id);
        Self {
            config,
            clock: CacheClock::default(),
            run: None,
            budget: None,
            spent: None,
            compacted: false,
            offloaded: false,
            missed_route,
            miss_streak: (0, 0),
            last_sent_at: None,
            last_decision: None,
            inactive_reason: "waiting for first request".into(),
            user_turn: 1,
            marked: true,
        }
    }

    pub fn route(&self) -> Route {
        self.config.route()
    }

    pub fn witness(&self) -> ContextWitness {
        (
            self.config.session_id.clone(),
            self.config.generation,
            self.config.rewrite_count,
            self.route(),
        )
    }

    pub fn warming_disabled(&self) -> bool {
        self.missed_route.as_ref() == Some(&self.route())
    }

    pub fn window(&self, now: f64) -> Option<CacheWindow> {
        let _ = now;
        self.clock.window(
            Some(&self.route()),
            &self.config.session_id,
            self.config.generation,
            self.config.rewrite_count,
        )
    }

    pub fn touch_snapshot(&self) -> (Option<CacheWindow>, Option<f64>) {
        (self.window(now_seconds()), self.last_sent_at)
    }

    /// `(guaranteed-warm deadline, tier seconds)` from the clock, or `None` when nothing is
    /// guaranteed warm now.
    pub fn guaranteed_window(&self, now: f64) -> Option<(f64, f64)> {
        let window = self.window(now)?;
        if !cache_certainly_warm(Some(&window), now) {
            return None;
        }
        let ttl_s = ttl_seconds(window.tier.as_deref()?)?;
        window.guaranteed_until.map(|deadline| (deadline, ttl_s))
    }

    fn learned_window(
        &self,
        window: (f64, f64),
        marked: bool,
        now: f64,
    ) -> (Option<(f64, f64)>, Option<String>) {
        let rule = if let Some(path) = &self.config.store_path {
            routes::warming_rule_at(
                path,
                &self.config.provider,
                &self.config.base_url,
                &self.config.model,
                marked,
                Some(window.1),
                Some(now),
            )
        } else if routes::default_path().is_some() {
            routes::warming_rule(
                &self.config.provider,
                &self.config.base_url,
                &self.config.model,
                marked,
                Some(window.1),
                Some(now),
            )
        } else {
            None
        };
        let Some(rule) = rule else {
            return (Some(window), None);
        };
        if !rule.starts_with("lifetime:") {
            return (None, Some(rule));
        }
        let life = rule
            .split_once(':')
            .and_then(|(_, value)| value.parse::<f64>().ok())
            .unwrap_or(window.1)
            .min(window.1);
        (Some((window.0 - (window.1 - life), life)), Some(rule))
    }

    fn refusal(&mut self, payload: &Value) -> Option<String> {
        if self.config.skip_warming {
            return Some("the parent agent keeps this prefix warm".into());
        }
        if !WARMABLE_API_MODES.contains(&self.config.api_mode.as_str()) {
            return Some("only Anthropic Messages and Chat Completions requests are warmed".into());
        }
        if self.config.cache_disabled
            || (self.config.api_mode == "anthropic_messages" && !self.config.use_prompt_caching)
        {
            return Some("prompt caching disabled".into());
        }
        if payload.get("_moa_prepared_request").is_some() || self.config.provider == "moa" {
            return Some("MoA requests are not replayable".into());
        }
        if self.config.interrupt_requested {
            return Some("turn interrupted".into());
        }
        if self.config.api_mode == "anthropic_messages" && !has_cache_markers(payload) {
            return Some("request carries no cache markers".into());
        }
        if !is_replayable(payload) {
            return Some("request cannot be replayed safely (budget thinking)".into());
        }
        self.marked = has_cache_markers(payload);
        None
    }

    fn prompt_split(response: &WarmResponse) -> (u64, u64) {
        let Some(usage) = &response.usage else {
            return (0, 0);
        };
        (
            usage.cache_read_tokens + usage.cache_write_tokens,
            usage.input_tokens,
        )
    }

    fn pricing_known(&self, cached_tokens: u64, uncached_tokens: u64) -> bool {
        let Some(pricing) = &self.config.pricing else {
            return false;
        };
        if cached_tokens == 0 && uncached_tokens == 0 {
            return false;
        }
        let input = pricing.input_cost_per_million.is_some();
        let output = pricing.output_cost_per_million.is_some();
        let read = pricing.cache_read_cost_per_million.is_some();
        let write_ok = if self.marked {
            pricing.cache_write_cost_per_million.is_some()
        } else {
            true
        };
        input && output && read && write_ok
    }

    fn decide(
        &self,
        cached_tokens: u64,
        uncached_tokens: u64,
        spent_usd: f64,
        observed_warm_usd: f64,
    ) -> CacheWarmingDecision {
        let pricing = self.config.pricing.clone().unwrap_or_default();
        let decision = evaluate_economics(
            &pricing,
            cached_tokens,
            uncached_tokens,
            spent_usd,
            observed_warm_usd,
            replay_output_cap(&self.config.model),
        );
        if decision.action == "warm" && !self.pricing_known(cached_tokens, uncached_tokens) {
            return CacheWarmingDecision {
                warm_cost: decision.warm_cost,
                miss_cost: decision.miss_cost,
                expected_savings: decision.expected_savings,
                economics_available: false,
                action: "stop",
                within_miss: decision.within_miss,
            };
        }
        decision
    }

    fn stop(&mut self, reason: &str) -> String {
        self.run = None;
        self.inactive_reason = reason.to_owned();
        reason.to_owned()
    }

    /// Arm keep-alives for the request that just produced `response`. Returns `Err(reason)` when
    /// nothing was armed.
    pub fn start(
        &mut self,
        payload: &Value,
        response: &WarmResponse,
        now: f64,
    ) -> Result<(), String> {
        self.run = None;
        let turn = self.user_turn;
        if self
            .budget
            .as_ref()
            .is_none_or(|budget| budget.turn != turn)
        {
            self.budget = Some(Budget {
                turn,
                ..Budget::default()
            });
            self.spent = None;
            self.compacted = false;
            self.offloaded = false;
        }
        if self.missed_route.is_some() && !self.warming_disabled() {
            self.missed_route = None;
        }
        if self.warming_disabled() {
            if let Some(budget) = &mut self.budget {
                budget.ended = true;
            }
            self.carry_ended_budget(now);
            return Err(self.stop(WARMING_DISABLED));
        }
        if self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.ended || budget.used >= WARM_BUDGET)
        {
            self.carry_ended_budget(now);
            return Err(self.stop("warm budget spent this turn"));
        }
        self.spent = None;
        if let Some(reason) = self.refusal(payload) {
            return Err(self.stop(&reason));
        }
        let Some(window) = self.guaranteed_window(now) else {
            return Err(self.stop("cache window not guaranteed warm"));
        };
        if cache_warming_delay_s(window.1).is_none() {
            return Err(self.stop("cache window not guaranteed warm"));
        }
        let marked = self.marked;
        let (window, learned) = self.learned_window(window, marked, now);
        let Some(window) = window else {
            return Err(self.stop(&format!("learned: {}", learned.unwrap_or_default())));
        };
        let (cached_tokens, uncached_tokens) = Self::prompt_split(response);
        if cached_tokens + uncached_tokens == 0 {
            return Err(self.stop("prompt size unavailable"));
        }
        let budget = self.budget.clone().unwrap_or_default();
        let decision = self.decide(cached_tokens, uncached_tokens, 0.0, budget.last_warm_usd);
        self.last_decision = Some(decision.clone());
        if decision.action != "warm" {
            return Err(self.stop(decision.stop_reason()));
        }
        let run = Run {
            payload: replay_kwargs(payload),
            model: self.config.model.clone(),
            api_mode: self.config.api_mode.clone(),
            cached_tokens,
            uncached_tokens,
            ttl_s: window.1,
            deadline_at: window.0,
            refresh_deadline_at: 0.0,
            next_warm_at: 0.0,
            witness: self.witness(),
            awaiting_reply: false,
            settled: false,
            upstream: response.upstream.clone(),
            stable_prefix_tokens: self.config.stable_prefix_tokens,
            tool_warms: 0,
            tool_spent_usd: 0.0,
            last_billed_usd: None,
            cancelled: false,
        };
        self.arm(run, now)
    }

    /// Arm keep-alives for a request going out now, replaying it while its reply generates.
    pub fn start_in_flight(&mut self, payload: &Value, now: f64) -> Result<(), String> {
        self.run = None;
        if let Some(reason) = self.refusal(payload) {
            return Err(self.stop(&reason));
        }
        if self.missed_route.is_some() && !self.warming_disabled() {
            self.missed_route = None;
        }
        if self.warming_disabled() {
            return Err(self.stop(WARMING_DISABLED));
        }
        let window = self.in_flight_window(payload, now);
        let Some(window) = window else {
            return Err(self.stop("no cache window to keep warm (no markers, nothing proven)"));
        };
        if cache_warming_delay_s(window.1).is_none() {
            return Err(self.stop("no cache window to keep warm (no markers, nothing proven)"));
        }
        let marked = self.marked;
        let (window, learned) = self.learned_window(window, marked, now);
        let Some(window) = window else {
            return Err(self.stop(&format!("learned: {}", learned.unwrap_or_default())));
        };
        let (cached_tokens, uncached_tokens) = request_split(payload);
        let decision = self.decide(cached_tokens, uncached_tokens, 0.0, 0.0);
        self.last_decision = Some(decision.clone());
        if decision.action != "warm" {
            return Err(self.stop(decision.stop_reason()));
        }
        let turn = self.user_turn;
        let budget = self
            .budget
            .clone()
            .filter(|budget| budget.turn == turn)
            .unwrap_or(Budget {
                turn,
                ..Budget::default()
            });
        self.budget = Some(budget);
        let run = Run {
            payload: replay_kwargs(payload),
            model: self.config.model.clone(),
            api_mode: self.config.api_mode.clone(),
            cached_tokens,
            uncached_tokens,
            ttl_s: window.1,
            deadline_at: window.0,
            refresh_deadline_at: 0.0,
            next_warm_at: 0.0,
            witness: self.witness(),
            awaiting_reply: true,
            settled: false,
            upstream: None,
            stable_prefix_tokens: self.config.stable_prefix_tokens,
            tool_warms: 0,
            tool_spent_usd: 0.0,
            last_billed_usd: None,
            cancelled: false,
        };
        self.arm(run, now)
    }

    fn in_flight_window(&self, payload: &Value, now: f64) -> Option<(f64, f64)> {
        let window = self.window(now);
        let proven = window
            .as_ref()
            .is_some_and(|window| matches!(window.confidence.as_str(), "proven" | "declared"));
        let facts = clock::attempt_facts(payload, now);
        if !proven && facts.marker_ttl.is_none() {
            return None;
        }
        let tier = clock::requested_cache_tier(
            payload,
            &self.config.provider,
            &self.config.base_url,
            Some(&self.config.ceilings),
        )
        .or_else(|| window.and_then(|window| window.tier))?;
        let ttl_s = ttl_seconds(&tier)?;
        Some((facts.sent_at + ttl_s, ttl_s))
    }

    fn arm(&mut self, mut run: Run, now: f64) -> Result<(), String> {
        let delay = cache_warming_delay_s(run.ttl_s).unwrap_or(run.ttl_s);
        let margin = run.ttl_s - delay;
        run.next_warm_at = run.deadline_at - margin;
        if run.deadline_at <= now {
            return Err(self.stop("cache entry already expired"));
        }
        run.refresh_deadline_at = run.next_warm_at + margin / 2.0;
        let booked = self.booked_on_run(&run);
        let budget_ended = self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.ended || budget.used >= WARM_BUDGET);
        self.run = Some(run);
        if !booked && budget_ended {
            let due_at = self.run.as_ref().map_or(now, |run| run.next_warm_at);
            self.end_budget("warm budget spent", due_at);
        }
        Ok(())
    }

    fn carry_ended_budget(&mut self, now: f64) {
        let Some((deadline, tier)) = self.guaranteed_window(now) else {
            return;
        };
        let Some(delay) = cache_warming_delay_s(tier) else {
            return;
        };
        self.spent = Some(Spent {
            due_at: deadline - (tier - delay),
            tier_s: tier,
            witness: self.witness(),
        });
    }

    fn booked_on_run(&self, run: &Run) -> bool {
        run.awaiting_reply || self.config.executing_tools
    }

    /// The turn settled: a machine session stops warming; a human chat keeps its budget idle.
    pub fn end_turn(&mut self) {
        let idle_ok = self.config.human_paced();
        if self.run.is_none() || !idle_ok {
            self.cancel("agent run settled");
        }
    }

    pub fn cancel(&mut self, reason: &str) {
        if let Some(run) = &mut self.run {
            run.cancelled = true;
        }
        self.stop(reason);
    }

    fn end_budget(&mut self, reason: &str, due_at: f64) {
        if let Some(budget) = &mut self.budget {
            budget.ended = true;
        }
        let spent = self.run.as_ref().map(|run| Spent {
            due_at,
            tier_s: run.ttl_s,
            witness: run.witness.clone(),
        });
        self.stop(reason);
        if let Some(spent) = spent {
            self.spent = Some(spent);
        }
    }

    /// The replay payload for a run: the original prompt with the smallest accepted output cap,
    /// not streamed, and (Chat Completions) no response-cache bypass.
    pub fn replay_payload(run: &Run) -> Value {
        if run.api_mode == "chat_completions" {
            let mut payload = bounded_chat_replay(&run.payload, &run.model);
            if let Some(headers) = payload
                .get_mut("extra_headers")
                .and_then(Value::as_object_mut)
            {
                headers.insert("X-OpenRouter-Cache".into(), Value::String("false".into()));
            }
            payload
        } else {
            let mut payload = run.payload.clone();
            if let Some(object) = payload.as_object_mut() {
                object.remove("stream");
                object.remove("timeout");
            }
            payload["max_tokens"] = Value::from(1);
            payload
        }
    }

    /// Fire the armed keep-alive now, calling `send` with the bounded replay payload. Folds the
    /// returned usage into the clock and schedules the next refresh or ends warming.
    pub fn fire<F>(&mut self, now: f64, send: F) -> Result<(), String>
    where
        F: FnOnce(&Value) -> Result<WarmResponse, String>,
    {
        let Some(run) = self.run.clone() else {
            return Err(self.stop("inactive"));
        };
        if self.run.as_ref().is_some_and(|current| current.cancelled) {
            return Ok(());
        }
        if self.witness() != run.witness || self.config.interrupt_requested {
            return Err(self.stop("conversation context changed"));
        }
        if now > run.refresh_deadline_at {
            return Err(self.stop("cache refresh deadline missed"));
        }
        if self.warming_disabled() {
            return Err(self.stop(WARMING_DISABLED));
        }
        let booked = self.booked_on_run(&run);
        let spent = if booked {
            run.tool_spent_usd
        } else {
            self.budget.as_ref().map_or(0.0, |budget| budget.spent_usd)
        };
        let observed = self
            .budget
            .as_ref()
            .map_or(0.0, |budget| budget.last_warm_usd);
        let decision = self.decide(run.cached_tokens, run.uncached_tokens, spent, observed);
        self.last_decision = Some(decision.clone());
        if decision.action != "warm" {
            if decision.economics_available && !decision.within_miss && !booked {
                self.end_budget(decision.stop_reason(), run.next_warm_at);
                return Err(self.stop(decision.stop_reason()));
            }
            return Err(self.stop(decision.stop_reason()));
        }
        let reserved = decision.warm_cost;
        if booked {
            if run.tool_spent_usd + reserved > decision.miss_cost {
                return Err(self.stop(
                    "tool-wait refreshes would cost more than the cache write they prevent",
                ));
            }
            if let Some(current) = &mut self.run {
                current.tool_warms += 1;
                current.tool_spent_usd += reserved;
            }
        } else {
            let budget = self.budget.get_or_insert_with(|| Budget {
                turn: self.user_turn,
                ..Budget::default()
            });
            if budget.ended || budget.used >= WARM_BUDGET {
                self.end_budget("warm budget spent", run.next_warm_at);
                return Err(self.stop("warm budget spent"));
            }
            if budget.spent_usd + reserved > decision.miss_cost {
                self.end_budget(
                    "refreshes would cost more than the cache write they prevent",
                    run.next_warm_at,
                );
                return Err(
                    self.stop("refreshes would cost more than the cache write they prevent")
                );
            }
            budget.used += 1;
            budget.spent_usd += reserved;
        }
        self.last_sent_at = Some(now);
        let payload = Self::replay_payload(&run);
        let response = match send(&payload) {
            Ok(response) => response,
            Err(error) => {
                self.last_sent_at = None;
                return Err(self.stop(&format!("warm request failed: {error}")));
            }
        };
        self.last_sent_at = None;
        let Some(usage) = response.usage else {
            return Err(self.stop("cache refresh returned no usage"));
        };
        let amount = self.price_usage(&usage);
        if let Some(amount) = amount {
            let booked = self
                .run
                .as_ref()
                .is_some_and(|current| current.awaiting_reply || self.config.executing_tools);
            if booked {
                if let Some(current) = &mut self.run {
                    current.tool_spent_usd += amount - reserved;
                    current.last_billed_usd = Some(amount);
                }
            } else if let Some(budget) = &mut self.budget {
                budget.spent_usd += amount - reserved;
                budget.last_warm_usd = amount;
            }
            if let Some(current) = &mut self.run {
                current.last_billed_usd = Some(amount);
            }
        }
        let event_before = self.clock.event.clone();
        let upstream = response.upstream.as_deref();
        let attempt = AttemptFacts {
            sent_at: now,
            marker_ttl: clock::marker_ttl(&run.payload),
            openai_ttl: clock::attempt_facts(&run.payload, now).openai_ttl,
            retention: clock::attempt_facts(&run.payload, now).retention,
            replay: true,
        };
        self.clock.record(
            RecordInput {
                provider: &self.config.provider,
                base_url: &self.config.base_url,
                model: &self.config.model,
                usage: &usage,
                attempt,
                session_id: &self.config.session_id,
                generation: self.config.generation,
                upstream,
                now,
            },
            Some(&self.config.ceilings),
            self.config.store_path.as_deref(),
        );
        let _ = event_before;
        let hit =
            usage.cache_read_tokens > 0 && usage.cache_write_tokens <= usage.cache_read_tokens;
        if !hit {
            let cost = amount.map_or_else(|| "?".into(), |amount| format!("${amount:.4}"));
            let miss = format!(
                "cache refresh missed (read={}, write={}, cost={cost})",
                usage.cache_read_tokens, usage.cache_write_tokens
            );
            if amount.is_none() {
                return Err(self.stop("cache refresh cost unavailable"));
            }
            if self.miss_ends_warming(&run, &response, usage.cache_read_tokens) {
                self.disable_warming();
                if let Some((deadline, tier)) = self.guaranteed_window(now)
                    && let Some(current) = &mut self.run
                {
                    current.deadline_at = deadline;
                    current.ttl_s = tier;
                }
                self.end_budget(&miss, now);
                return Err(self.stop(&miss));
            }
            self.uncharge_miss(booked, amount.unwrap_or(0.0));
            // A miss that does not end warming re-wrote the prefix: warm on its lifetime from now.
            let life = self
                .window(now)
                .and_then(|window| window.tier.and_then(|tier| ttl_seconds(&tier)))
                .unwrap_or(run.ttl_s);
            if let Some(current) = &mut self.run {
                current.deadline_at = current.deadline_at.max(now + life);
                current.ttl_s = life;
            }
        } else {
            self.miss_streak = (0, 0);
        }
        let mut current = self.run.clone().unwrap_or(run);
        let window = self.guaranteed_window(now);
        if hit {
            if let Some((deadline, tier)) = window {
                current.deadline_at = deadline;
                current.ttl_s = tier;
            }
        } else {
            let life = window
                .map(|(_, tier)| tier)
                .or_else(|| {
                    self.window(now)
                        .and_then(|window| window.tier.and_then(|tier| ttl_seconds(&tier)))
                })
                .unwrap_or(current.ttl_s);
            let base_deadline = window.map_or(current.deadline_at, |(deadline, _)| deadline);
            current.deadline_at = base_deadline.max(now + life);
            current.ttl_s = life;
        }
        let delay = cache_warming_delay_s(current.ttl_s).unwrap_or(current.ttl_s);
        let margin = current.ttl_s - delay;
        current.next_warm_at = current.deadline_at - margin;
        current.refresh_deadline_at = current.next_warm_at + margin / 2.0;
        self.run = Some(current);
        // Schedule: `_schedule` ends the idle budget when no more keep-alives are allowed.
        let booked = self.run.as_ref().is_some_and(|run| self.booked_on_run(run));
        let budget_done = self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.ended || budget.used >= WARM_BUDGET);
        let next_warm_at = self.run.as_ref().map_or(now, |run| run.next_warm_at);
        if !booked && budget_done {
            self.end_budget("warm budget spent", next_warm_at);
        }
        Ok(())
    }

    fn price_usage(&self, usage: &TokenUsage) -> Option<f64> {
        let pricing = self.config.pricing.as_ref()?;
        let read = pricing.cache_read_cost_per_million? / 1_000_000.0;
        let write = pricing
            .cache_write_cost_per_million
            .unwrap_or(pricing.input_cost_per_million?)
            / 1_000_000.0;
        let input = pricing.input_cost_per_million? / 1_000_000.0;
        let output = pricing.output_cost_per_million? / 1_000_000.0;
        let fee = pricing.request_cost.unwrap_or(0.0);
        Some(
            usage.input_tokens as f64 * input
                + usage.output_tokens as f64 * output
                + usage.cache_read_tokens as f64 * read
                + usage.cache_write_tokens as f64 * write
                + fee,
        )
    }

    fn miss_ends_warming(&mut self, run: &Run, response: &WarmResponse, read: u64) -> bool {
        let switched = upstream_switched(run.upstream.as_deref(), response.upstream.as_deref());
        let partial = run.stable_prefix_tokens > 0
            && read > 0
            && (run.stable_prefix_tokens as f64 * PARTIAL_READ_SHARE) <= read as f64;
        let (real, any) = self.miss_streak;
        let real = real + u32::from(!(switched || partial));
        let any = any + 1;
        self.miss_streak = (real, any);
        if let Some(current) = &mut self.run {
            current.upstream = response.upstream.clone().or(current.upstream.clone());
        }
        real >= REAL_MISSES_TO_STOP || any >= ANY_MISSES_TO_STOP
    }

    fn uncharge_miss(&mut self, booked: bool, amount: f64) {
        if booked {
            if let Some(current) = &mut self.run {
                current.tool_spent_usd -= amount;
                current.last_billed_usd = None;
            }
        } else if let Some(budget) = &mut self.budget {
            budget.spent_usd -= amount;
            budget.last_warm_usd = 0.0;
        }
    }

    fn disable_warming(&mut self) {
        let route = self.route();
        self.missed_route = Some(route.clone());
        remember_missed_route(&self.config.session_id, Some(route));
    }

    fn session_gate(&self) -> SessionGate {
        SessionGate {
            compression_enabled: self.config.compression_enabled,
            api_mode: self.config.api_mode.clone(),
            human_paced: self.config.human_paced(),
            context_tokens: self.config.context_tokens,
            threshold_tokens: self.config.threshold_tokens,
            awaiting_usage: self.config.awaiting_usage,
            cooldown: self.config.cooldown,
            baseline_rough_tokens: self.config.baseline_rough_tokens,
            rough_tokens: self.config.rough_tokens,
            summary_target_ratio: self.config.summary_target_ratio,
        }
    }

    pub fn edge_decision(&self, releasing: bool, now: f64) -> EdgeDecision {
        let window = self.window(now);
        let mut spent = self.spent.clone();
        if spent.is_none()
            && releasing
            && let Some(run) = &self.run
        {
            spent = Some(Spent {
                due_at: now,
                tier_s: run.ttl_s,
                witness: run.witness.clone(),
            });
        }
        let compact = if let Some(mut spent) = spent {
            if releasing {
                spent.due_at = spent.due_at.min(now);
            }
            let gate = session_gate(&self.session_gate());
            let window_reason = window_gate(&spent, window.as_ref(), &self.witness(), now);
            match gate.or(window_reason) {
                Some(reason) => reason.to_owned(),
                None if !grew_enough(&self.session_gate()) => "no_growth".into(),
                None => "due".into(),
            }
        } else if self.compacted {
            "compacted_this_stretch".into()
        } else {
            "budget_not_spent".into()
        };
        let offload = if compact == "due" {
            "compaction_due".into()
        } else {
            offload_reason(
                self.offloaded,
                self.run.is_some(),
                self.config.compression_enabled,
                window.as_ref(),
                now,
            )
            .unwrap_or("due")
            .to_owned()
        };
        let action = if compact == "due" {
            Some("compact")
        } else if offload == "due" {
            Some("offload")
        } else {
            None
        };
        EdgeDecision {
            action,
            compact,
            offload,
        }
    }

    pub fn claim_edge(&mut self, releasing: bool, now: f64) -> Option<&'static str> {
        let action = self.edge_decision(releasing, now).action;
        match action {
            Some("compact") => {
                if releasing {
                    self.cancel("owner releasing the agent: compacting first");
                }
                self.spent = None;
                self.compacted = true;
            }
            Some("offload") => self.offloaded = true,
            _ => {}
        }
        action
    }

    /// Reset per-session state (`/new`): budget, miss, edge latches.
    pub fn reset_session(&mut self) {
        self.cancel("session reset");
        self.missed_route = None;
        self.miss_streak = (0, 0);
        self.budget = None;
        self.spent = None;
        self.compacted = false;
        self.offloaded = false;
    }

    pub fn prompt_cache_is_cold(&self, now: f64) -> bool {
        let (window, in_flight) = self.touch_snapshot();
        if window
            .as_ref()
            .is_some_and(|window| window.reason == "route_changed")
        {
            return true;
        }
        in_flight.is_none()
            && window.as_ref().is_some_and(|window| {
                matches!(window.confidence.as_str(), "proven" | "declared")
                    && cache_certainly_cold(Some(window), now)
            })
    }

    pub fn cache_warming_delay_s(ttl_s: f64) -> Option<f64> {
        cache_warming_delay_s(ttl_s)
    }

    /// Constants re-exported for tests/diagnostics.
    pub const CHECK_INTERVAL_SECONDS: f64 = CHECK_INTERVAL_SECONDS;
    pub const COMPACT_CONTEXT_FRACTION: f64 = COMPACT_CONTEXT_FRACTION;
    pub const TRIGGER: &'static str = TRIGGER;
    pub const WARM_REQUEST_TIMEOUT_S: f64 = WARM_REQUEST_TIMEOUT_S;
}

fn replay_kwargs(payload: &Value) -> Value {
    let mut copy = payload.clone();
    if let Some(object) = copy.as_object_mut() {
        object.remove("stream");
        object.remove("_moa_prepared_request");
    }
    copy
}

/// Test helper: build a warm response from token usage.
pub fn warm_response(
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> WarmResponse {
    WarmResponse {
        usage: Some(TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            ..TokenUsage::default()
        }),
        upstream: None,
    }
}

/// Test helper: record a response into a clock with a caller-supplied route.
pub fn record_for_tests(
    clock: &mut CacheClock,
    config: &WarmConfig,
    usage: &TokenUsage,
    attempt: AttemptFacts,
    upstream: Option<&str>,
    now: f64,
) -> Option<CacheEvent> {
    clock
        .record(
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
            config.store_path.as_deref(),
        )
        .cloned()
}

/// Replay cap check re-export for hosts with a custom client.
pub fn replay_cap_is_honoured(
    reported_effective_cap: Option<u64>,
    payload: &Value,
    model: &str,
    api_mode: &str,
) -> bool {
    replay_cap_honoured(reported_effective_cap, payload, model, api_mode)
}
