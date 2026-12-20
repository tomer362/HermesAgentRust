//! The cache edge (`agent/prompt_cache_lifecycle/edge.py`): once a chat's keep-alives are over,
//! compact the context (step 2) or offload old tool output (step 3).

use super::clock::{CacheWindow, ContextWitness, cache_certainly_cold};
use crate::prompt_cache::is_machine_paced_source;

pub const COMPACT_CONTEXT_FRACTION: f64 = 0.5;
pub const CHECK_INTERVAL_SECONDS: f64 = 30.0;
pub const TRIGGER: &str = "cache_expiry";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeDecision {
    pub action: Option<&'static str>,
    pub compact: String,
    pub offload: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spent {
    pub due_at: f64,
    pub tier_s: f64,
    pub witness: ContextWitness,
}

/// A chat a person types into (CLI, TUI, Desktop, messaging); not subagents, side agents, forks
/// or machine-paced sources.
pub fn human_paced(
    delegate_depth: u32,
    side_agent: bool,
    skip_warming: bool,
    finite_turn: bool,
    source: Option<&str>,
) -> bool {
    if delegate_depth > 0 || side_agent || skip_warming || finite_turn {
        return false;
    }
    !is_machine_paced_source(source)
}

#[derive(Clone, Debug)]
pub struct SessionGate {
    pub compression_enabled: bool,
    pub api_mode: String,
    pub human_paced: bool,
    pub context_tokens: u64,
    pub threshold_tokens: u64,
    pub awaiting_usage: bool,
    pub cooldown: bool,
    pub baseline_rough_tokens: u64,
    pub rough_tokens: u64,
    pub summary_target_ratio: f64,
}

/// Why this chat is never compacted at the cache edge, or `None`.
pub fn session_gate(state: &SessionGate) -> Option<&'static str> {
    if !state.compression_enabled {
        return Some("disabled");
    }
    if state.api_mode == "codex_app_server" {
        return Some("codex_app_server");
    }
    if !state.human_paced {
        return Some("machine_paced");
    }
    if state.threshold_tokens == 0
        || (state.context_tokens as f64) < COMPACT_CONTEXT_FRACTION * state.threshold_tokens as f64
    {
        return Some("small_context");
    }
    if state.awaiting_usage {
        return Some("awaiting_usage");
    }
    if state.cooldown {
        return Some("cooldown");
    }
    None
}

/// Growth guard: a chat that stays large after compacting must gain a floor's worth of new
/// content before it is summarized again.
pub fn grew_enough(state: &SessionGate) -> bool {
    let floor = (state.threshold_tokens as f64 * state.summary_target_ratio).trunc() as u64;
    state.baseline_rough_tokens == 0
        || state.rough_tokens > state.baseline_rough_tokens.saturating_add(floor)
}

/// Why the spent budget's window does not compact now, or `None`.
pub fn window_gate(
    spent: &Spent,
    window: Option<&CacheWindow>,
    witness: &ContextWitness,
    now: f64,
) -> Option<&'static str> {
    if now < spent.due_at {
        return Some("not_yet");
    }
    let Some(window) = window else {
        return Some("window_not_proven");
    };
    if !matches!(window.confidence.as_str(), "proven" | "declared") {
        return Some("window_not_proven");
    }
    if witness != &spent.witness {
        return Some("context_changed");
    }
    None
}

/// Why step 3's offload does not run now, or `None` (due).
pub fn offload_reason(
    offloaded: bool,
    run_active: bool,
    compression_enabled: bool,
    window: Option<&CacheWindow>,
    now: f64,
) -> Option<&'static str> {
    if offloaded {
        return Some("offloaded_this_stretch");
    }
    if run_active {
        return Some("still_warming");
    }
    if !compression_enabled {
        return Some("disabled");
    }
    if cache_certainly_cold(window, now) {
        None
    } else {
        Some("not_cold")
    }
}
