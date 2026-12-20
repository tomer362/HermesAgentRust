//! Which cache tier a human `auto` chat asks for (`agent/prompt_cache_lifecycle/tier.py`).
//!
//! A human `auto` chat starts on 5m and upgrades to 1h only after its 5m entry first expires (or
//! the session already upgraded, remembered per session id). Machine-paced sessions never upgrade.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use hermes_config::model::CacheTtl;

use super::clock::{CacheWindow, cache_certainly_warm};

pub const START_TIER: CacheTtl = CacheTtl::FiveMinutes;
pub const UPGRADED_TIER: CacheTtl = CacheTtl::OneHour;
pub const UPGRADE_AFTER_SECONDS: f64 = 300.0;
const UPGRADED_MAX: usize = 1000;

fn upgraded() -> &'static Mutex<VecDeque<String>> {
    static UPGRADED: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
    UPGRADED.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn lock() -> std::sync::MutexGuard<'static, VecDeque<String>> {
    upgraded()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Session ids that upgraded (bounded LRU): a rebuilt agent or compaction child keeps 1h.
pub fn remember_upgraded(session_id: &str) {
    if session_id.is_empty() {
        return;
    }
    let mut sessions = lock();
    if let Some(index) = sessions.iter().position(|id| id == session_id) {
        sessions.remove(index);
    }
    sessions.push_back(session_id.to_owned());
    while sessions.len() > UPGRADED_MAX {
        sessions.pop_front();
    }
}

pub fn is_upgraded(session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    lock().iter().any(|id| id == session_id)
}

/// A compaction continued the conversation in a child session: its upgrade goes with it.
pub fn carry_cache_tier(old_session_id: Option<&str>, new_session_id: Option<&str>) {
    if let (Some(old), Some(new)) = (old_session_id, new_session_id)
        && is_upgraded(old)
    {
        remember_upgraded(new);
    }
}

/// `adaptive_start_tier`: a 1h source choice starts on 5m and is marked adaptive.
pub fn adaptive_start_tier(resolved: CacheTtl) -> (CacheTtl, bool) {
    if resolved == UPGRADED_TIER {
        (START_TIER, true)
    } else {
        (resolved, false)
    }
}

/// A session that already asked for 1h: remembered in this process, or its stored clock was last
/// written by a 1h request.
pub fn session_upgraded(
    session_id: Option<&str>,
    event: Option<&super::clock::CacheEvent>,
) -> bool {
    session_id.is_some_and(is_upgraded)
        || event.is_some_and(|event| event.requested_ttl.as_deref() == Some("1h"))
}

/// Whether this idle stretch paused past the adaptive start window (the 5m entry is gone, or a
/// cache-edge compaction rewrote the prompt).
pub fn paused_past_start_window(
    window: Option<&CacheWindow>,
    edge_compacted: bool,
    in_flight_sent_at: Option<f64>,
    now: f64,
) -> bool {
    let Some(window) = window else {
        return false;
    };
    let Some(refreshed) = window.refreshed_at else {
        return false;
    };
    if edge_compacted && matches!(window.reason.as_str(), "compacted" | "session_rotated") {
        return true;
    }
    if cache_certainly_warm(Some(window), now) {
        return false;
    }
    now - refreshed.max(in_flight_sent_at.unwrap_or(0.0)) >= UPGRADE_AFTER_SECONDS
}

/// Turn start of a new user message: upgrade an adaptive `auto` chat to 1h when the session already
/// upgraded or this message finds its 5m entry expired. Returns whether the tier is 1h afterwards.
#[allow(clippy::too_many_arguments)]
pub fn maybe_upgrade_cache_tier(
    session_id: Option<&str>,
    adaptive: bool,
    auto: bool,
    human_paced: bool,
    ttl: &mut CacheTtl,
    window: Option<&CacheWindow>,
    event: Option<&super::clock::CacheEvent>,
    edge_compacted: bool,
    in_flight_sent_at: Option<f64>,
    now: f64,
) -> bool {
    if !adaptive || !auto {
        return false;
    }
    if *ttl == UPGRADED_TIER {
        return true;
    }
    if !human_paced {
        return false;
    }
    if !session_upgraded(session_id, event)
        && !paused_past_start_window(window, edge_compacted, in_flight_sent_at, now)
    {
        return false;
    }
    *ttl = UPGRADED_TIER;
    if let Some(session_id) = session_id {
        remember_upgraded(session_id);
    }
    true
}

/// An adaptive chat still on 5m (`/context` says it moves to 1h once its 5m cache first expires).
pub fn tier_pending(adaptive: bool, ttl: CacheTtl) -> bool {
    adaptive && ttl == START_TIER
}

/// A fresh session (`/new`): an adaptive chat starts on 5m again.
pub fn reset_cache_tier(adaptive: bool, ttl: &mut CacheTtl) {
    if adaptive {
        *ttl = START_TIER;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_cache_lifecycle::clock::{CacheEvent, CacheWindow};
    use std::collections::BTreeMap;

    fn event(requested_ttl: &str, sent_at: f64) -> CacheEvent {
        CacheEvent {
            route: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude".into(),
            ),
            destination: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude".into(),
            ),
            route_class: "anthropic_spec".into(),
            requested_ttl: Some(requested_ttl.into()),
            sent_at,
            read_tokens: 0,
            write_tokens: 1000,
            tier: Some(requested_ttl.into()),
            confidence: "declared".into(),
            reason: "anthropic_requested".into(),
            coverage: BTreeMap::from([(
                requested_ttl.to_owned(),
                sent_at + if requested_ttl == "1h" { 3600.0 } else { 300.0 },
            )]),
            guaranteed_until: Some(sent_at + if requested_ttl == "1h" { 3600.0 } else { 300.0 }),
            estimated_until: Some(sent_at + if requested_ttl == "1h" { 3600.0 } else { 300.0 }),
            session_id: "s".into(),
            generation: None,
            upstream: None,
        }
    }

    fn window(event: &CacheEvent) -> CacheWindow {
        CacheWindow {
            guaranteed_until: event.guaranteed_until,
            estimated_until: event.estimated_until,
            tier: event.tier.clone(),
            confidence: event.confidence.clone(),
            reason: event.reason.clone(),
            refreshed_at: Some(event.sent_at),
            coverage: event.coverage.clone(),
        }
    }

    #[test]
    fn a_human_auto_chat_upgrades_only_after_the_five_minute_entry_expires() {
        let _ = maybe_upgrade_cache_tier(
            Some("tier-session-a"),
            true,
            true,
            true,
            &mut CacheTtl::FiveMinutes,
            None,
            None,
            false,
            None,
            1000.0,
        );
        let five = event("5m", 1000.0);
        let win = window(&five);
        let mut ttl = CacheTtl::FiveMinutes;
        assert!(!maybe_upgrade_cache_tier(
            Some("tier-session-a"),
            true,
            true,
            true,
            &mut ttl,
            Some(&win),
            Some(&five),
            false,
            None,
            1240.0
        ));
        assert!(!maybe_upgrade_cache_tier(
            Some("tier-session-a"),
            true,
            true,
            true,
            &mut ttl,
            Some(&win),
            Some(&five),
            false,
            Some(1240.0),
            1240.0 + 299.0
        ));
        assert!(maybe_upgrade_cache_tier(
            Some("tier-session-a"),
            true,
            true,
            true,
            &mut ttl,
            Some(&win),
            Some(&five),
            false,
            Some(1240.0),
            1240.0 + 301.0
        ));
        assert_eq!(ttl, CacheTtl::OneHour);
        assert!(!tier_pending(true, ttl));
        // A rebuilt agent for the same session keeps 1h even with a cold clock.
        let mut rebuilt = CacheTtl::FiveMinutes;
        assert!(maybe_upgrade_cache_tier(
            Some("tier-session-a"),
            true,
            true,
            true,
            &mut rebuilt,
            None,
            None,
            false,
            None,
            9999.0
        ));
        assert_eq!(rebuilt, CacheTtl::OneHour);
        // Compaction child carries the upgrade.
        carry_cache_tier(Some("tier-session-a"), Some("tier-session-child"));
        let mut child = CacheTtl::FiveMinutes;
        assert!(maybe_upgrade_cache_tier(
            Some("tier-session-child"),
            true,
            true,
            true,
            &mut child,
            None,
            None,
            false,
            None,
            10000.0
        ));
    }

    #[test]
    fn machine_paced_and_pinned_chats_never_upgrade() {
        let mut ttl = CacheTtl::FiveMinutes;
        assert!(!maybe_upgrade_cache_tier(
            Some("tier-session-cron"),
            true,
            true,
            false,
            &mut ttl,
            None,
            None,
            false,
            None,
            10_000.0
        ));
        assert_eq!(ttl, CacheTtl::FiveMinutes);
        let mut pinned = CacheTtl::FiveMinutes;
        assert!(!maybe_upgrade_cache_tier(
            Some("tier-session-pinned"),
            false,
            false,
            true,
            &mut pinned,
            None,
            None,
            false,
            None,
            10_000.0
        ));
        assert_eq!(pinned, CacheTtl::FiveMinutes);
        let mut reset = CacheTtl::OneHour;
        reset_cache_tier(true, &mut reset);
        assert_eq!(reset, CacheTtl::FiveMinutes);
    }
}
