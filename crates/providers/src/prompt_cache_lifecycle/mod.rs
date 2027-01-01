//! Prompt-cache lifecycle (`agent/prompt_cache_lifecycle/` and `agent/prompt_cache_routes.py`).
//!
//! Ports the adaptive `auto` tier, learned per-route cache behavior, the prompt-cache clock,
//! keep-alive economics/replay rules, cache-edge compaction/offload decisions, the per-chat
//! warmer controller, and the injectable host seam for clock/route recording and the warmer timer.

pub mod clock;
pub mod economics;
pub mod edge;
pub mod host;
pub mod replay;
pub mod routes;
pub mod tier;
pub mod transport;
pub mod warmer;

pub use clock::{
    AttemptFacts, CacheClock, CacheEvent, CacheWindow, ContextWitness, RecordInput,
    Route as CacheRoute, StoredWindowOptions, cache_certainly_cold, cache_certainly_warm,
    cache_window, cache_window_payload, record_cache_response, render_prompt_cache_line,
    requested_cache_tier, response_upstream, stored_cache_window_payload,
    stored_cache_window_payload_with, upstream_switched,
};
pub use economics::{
    CacheWarmingDecision, MIN_CACHEABLE_PREFIX_TOKENS, PricingRates, evaluate_economics,
};
pub use edge::{
    CHECK_INTERVAL_SECONDS, COMPACT_CONTEXT_FRACTION, EdgeDecision, SessionGate, Spent, TRIGGER,
    grew_enough, human_paced, offload_reason, session_gate, window_gate,
};
pub use host::{
    ClockStore, ManualScheduler, MemoryClockStore, PromptCacheHost, PromptCacheTrackingSession,
    ScheduledTimer, ThreadScheduler, WarmReplay, WarmerScheduler, host_warm_config, pricing_rates,
};
pub use replay::{
    WARMABLE_API_MODES, bounded_chat_replay, has_cache_markers, is_replayable, replay_cap_honoured,
    replay_output_cap, request_split,
};
pub use routes::{
    EXPIRY_SECONDS, MAX_ENTRIES, MIN_LEARNED_FIRE_SECONDS, MIN_SAMPLES, RouteEntry, display_rule,
    learned_lifetime, marker_preference, observe, route_key, rule_for, warming_rule,
};
pub use tier::{
    START_TIER, UPGRADE_AFTER_SECONDS, UPGRADED_TIER, adaptive_start_tier, carry_cache_tier,
    maybe_upgrade_cache_tier, remember_upgraded, reset_cache_tier, tier_pending,
};
pub use transport::{
    HttpWarmReplay, ReplayHttp, ReplayHttpResponse, ReplayTarget, ReqwestReplayHttp,
};
pub use warmer::{
    PromptCacheWarmer, WARM_BUDGET, WARM_REQUEST_TIMEOUT_S, WARMING_DISABLED, WarmConfig,
    WarmResponse, cache_warming_delay_s, carry_missed_route, warm_response,
    warming_disabled_for_session,
};

#[cfg(test)]
mod tests;
