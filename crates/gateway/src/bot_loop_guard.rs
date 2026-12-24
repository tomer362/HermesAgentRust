//! Bot-to-bot loop guard and per-platform `*_ALLOW_BOTS` helpers.
//!
//! Mirrors the bounded Rust subset of upstream `gateway/bot_loop_guard.py`:
//! `{PLATFORM}_ALLOW_BOTS` only decides admission, so two gateway profiles replying to each
//! other never stop. The guard keeps a sliding window budget per conversation with a cooldown
//! once the budget trips, and applies the chain rules (human messages start a new chain, each
//! bot message is a hop, repeated asks and answers-to-an-answer do not start a turn, and a
//! billing/auth failure holds the conversation until a human writes or a turn succeeds).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::platform::PlatformConfig;

/// Failure reasons whose retry cannot succeed until someone fixes the account.
const HOLDING_FAILURE_REASONS: &[&str] =
    &["billing", "billing_unverified", "auth", "auth_permanent"];

#[derive(Debug, Clone, PartialEq)]
pub struct BotLoopGuardSettings {
    pub enabled: bool,
    pub max_events: usize,
    pub window_seconds: f64,
    pub cooldown_seconds: f64,
    pub max_hops: usize,
    pub bot_replies_expect_reply: bool,
}

impl Default for BotLoopGuardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_events: 20,
            window_seconds: 300.0,
            cooldown_seconds: 600.0,
            max_hops: 4,
            bot_replies_expect_reply: false,
        }
    }
}

fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => default,
    }
}

fn positive_f64(value: Option<&Value>, default: f64) -> f64 {
    match value {
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|number| number.is_finite() && *number > 0.0)
            .unwrap_or(default),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite() && *number > 0.0)
            .unwrap_or(default),
        _ => default,
    }
}

fn positive_usize(value: Option<&Value>, default: usize) -> usize {
    let raw = positive_f64(value, default as f64);
    if raw >= 1.0 && raw == raw.trunc() && raw <= usize::MAX as f64 {
        raw as usize
    } else {
        default
    }
}

impl BotLoopGuardSettings {
    pub fn from_config(config: &Value) -> Self {
        let defaults = Self::default();
        let block = config
            .get("gateway")
            .and_then(|gateway| gateway.get("bot_loop_guard"))
            .or_else(|| config.get("bot_loop_guard"));
        let Some(block) = block.and_then(Value::as_object) else {
            return defaults;
        };
        let get = |key: &str| block.get(key);
        Self {
            enabled: coerce_bool(get("enabled"), defaults.enabled),
            max_events: positive_usize(get("max_events"), defaults.max_events),
            window_seconds: positive_f64(get("window_seconds"), defaults.window_seconds),
            cooldown_seconds: positive_f64(get("cooldown_seconds"), defaults.cooldown_seconds),
            max_hops: positive_usize(get("max_hops"), defaults.max_hops),
            bot_replies_expect_reply: coerce_bool(
                get("bot_replies_expect_reply"),
                defaults.bot_replies_expect_reply,
            ),
        }
    }
}

/// Whether `user_id` is listed in the platform block's `extra.bot_users` opt-in.
pub fn configured_bot_user(config: Option<&PlatformConfig>, user_id: Option<&str>) -> bool {
    let Some(user_id) = user_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return false;
    };
    let Some(value) = config.and_then(|config| config.extra.get("bot_users")) else {
        return false;
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|item| item.trim() == user_id),
        Value::String(text) => text
            .split(',')
            .map(str::trim)
            .any(|item| !item.is_empty() && item == user_id),
        _ => false,
    }
}

/// Turn outcome used to hold or release a bot chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BotTurnResult {
    pub completed: bool,
    pub failed: bool,
    pub interrupted: bool,
    pub failure_reason: Option<String>,
    pub failure_retryable: bool,
    pub failure_resets_at: Option<u64>,
}

impl BotTurnResult {
    pub fn completed() -> Self {
        Self {
            completed: true,
            ..Self::default()
        }
    }

    pub fn failed(reason: &str, retryable: bool) -> Self {
        Self {
            failed: true,
            failure_reason: Some(reason.to_owned()),
            failure_retryable: retryable,
            ..Self::default()
        }
    }

    /// Classify a turn error into a billing/auth hold when the message names a non-retryable
    /// account failure. Bounded heuristic matching upstream's `error_classifier` outcomes.
    pub fn from_error_message(message: &str) -> Self {
        let lowered = message.to_ascii_lowercase();
        let billing = [
            "402",
            "billing",
            "insufficient credit",
            "credits exhausted",
            "payment required",
        ]
        .iter()
        .any(|needle| lowered.contains(needle));
        if billing {
            return Self::failed("billing", false);
        }
        let auth = [
            "401",
            "403",
            "unauthorized",
            "authentication",
            "invalid api key",
            "invalid_api_key",
            "sign-in",
            "sign in",
        ]
        .iter()
        .any(|needle| lowered.contains(needle));
        if auth {
            return Self::failed("auth", false);
        }
        Self::failed("turn_error", true)
    }
}

#[derive(Default)]
struct Chain {
    asks: Vec<(String, String)>,
    held: bool,
    held_until: Option<f64>,
    hops: usize,
    replied_to: String,
    updated: f64,
}

#[derive(Default)]
struct Inner {
    events: HashMap<String, VecDeque<f64>>,
    cooldown_until: HashMap<String, f64>,
    last_sweep: f64,
    chains: HashMap<String, Chain>,
}

/// Per-conversation sliding window with a cooldown once the budget trips, plus bot chain rules.
pub struct BotLoopGuard {
    settings: BotLoopGuardSettings,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    inner: Mutex<Inner>,
}

fn system_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

impl BotLoopGuard {
    pub fn new(settings: BotLoopGuardSettings) -> Self {
        Self::with_clock(settings, system_clock)
    }

    pub fn with_clock(
        settings: BotLoopGuardSettings,
        clock: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            settings,
            clock: Arc::new(clock),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn settings(&self) -> &BotLoopGuardSettings {
        &self.settings
    }

    pub fn tracked_conversations(&self) -> usize {
        self.lock().events.len()
    }

    pub fn tracking_chains(&self) -> bool {
        !self.lock().chains.is_empty()
    }

    /// True while `conversation` is cooling down (read-only).
    pub fn blocked(&self, conversation: &str) -> bool {
        if !self.settings.enabled {
            return false;
        }
        let now = (self.clock)();
        self.lock()
            .cooldown_until
            .get(conversation)
            .is_some_and(|until| *until > now)
    }

    /// Count one admitted bot-authored message for `conversation`.
    pub fn admit(&self, conversation: &str) -> (bool, &'static str) {
        if !self.settings.enabled {
            return (true, "disabled");
        }
        let now = (self.clock)();
        let mut inner = self.lock();
        self.sweep(&mut inner, now);
        if inner
            .cooldown_until
            .get(conversation)
            .is_some_and(|until| *until > now)
        {
            return (false, "cooldown");
        }
        let cutoff = now - self.settings.window_seconds;
        let tripped = {
            let events = inner.events.entry(conversation.to_owned()).or_default();
            while events.front().is_some_and(|stamp| *stamp <= cutoff) {
                events.pop_front();
            }
            if events.len() >= self.settings.max_events {
                events.clear();
                true
            } else {
                events.push_back(now);
                false
            }
        };
        if tripped {
            inner.cooldown_until.insert(
                conversation.to_owned(),
                now + self.settings.cooldown_seconds,
            );
            return (false, "tripped");
        }
        (true, "ok")
    }

    /// Apply the chain rules to one admitted inbound message.
    pub fn chain_admit(
        &self,
        conversation: &str,
        sender: &str,
        text: &str,
        is_bot: bool,
    ) -> (bool, &'static str) {
        if !self.settings.enabled {
            return (true, "disabled");
        }
        let now = (self.clock)();
        let mut inner = self.lock();
        self.sweep(&mut inner, now);
        if !is_bot {
            inner.chains.remove(conversation);
            return (true, "human");
        }
        let settings = self.settings.clone();
        let chain = inner.chains.entry(conversation.to_owned()).or_default();
        if chain.held {
            let reset = chain.held_until.is_none_or(|until| now < until);
            if reset {
                return (false, "held");
            }
            *chain = Chain::default();
        }
        if chain.updated != 0.0 && now - chain.updated > settings.cooldown_seconds {
            *chain = Chain::default();
        }
        chain.updated = now;
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let digest = Sha256::digest(normalized.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let ask = (sender.to_owned(), digest);
        if chain.asks.contains(&ask) {
            return (false, "duplicate");
        }
        if !settings.bot_replies_expect_reply && chain.replied_to == sender {
            return (false, "reply_to_reply");
        }
        if chain.hops >= settings.max_hops {
            return (false, "max_hops");
        }
        chain.hops += 1;
        chain.asks.push(ask);
        (true, "ok")
    }

    /// A finished turn's result releases a completed chain, holds after a non-retryable billing
    /// or auth failure, and leaves interrupted/other failures alone.
    pub fn settle_turn(&self, conversation: &str, result: &BotTurnResult) {
        if !self.settings.enabled {
            return;
        }
        if result.completed && !result.failed && !result.interrupted {
            self.release(conversation);
            return;
        }
        if let Some(reason) = result.failure_reason.as_deref()
            && HOLDING_FAILURE_REASONS.contains(&reason)
            && !result.failure_retryable
        {
            let now = (self.clock)();
            match result.failure_resets_at {
                Some(resets_at) => {
                    if (resets_at as f64) > now {
                        self.hold(conversation, Some(resets_at as f64 - now));
                    }
                }
                None => self.hold(conversation, None),
            }
        }
    }

    /// Hold bot turns in `conversation`; `seconds == None` holds until a human message or release.
    pub fn hold(&self, conversation: &str, seconds: Option<f64>) {
        if !self.settings.enabled {
            return;
        }
        let now = (self.clock)();
        let mut inner = self.lock();
        let chain = inner.chains.entry(conversation.to_owned()).or_default();
        chain.held = true;
        chain.held_until = seconds.map(|seconds| now + seconds);
        chain.updated = now;
    }

    pub fn release(&self, conversation: &str) {
        let mut inner = self.lock();
        if inner
            .chains
            .get(conversation)
            .is_some_and(|chain| chain.held)
        {
            inner.chains.remove(conversation);
        }
    }

    /// Record that this bot's reply to `recipient` went out.
    pub fn note_reply(&self, conversation: &str, recipient: &str) {
        if !self.settings.enabled {
            return;
        }
        let mut inner = self.lock();
        if let Some(chain) = inner.chains.get_mut(conversation) {
            chain.replied_to = recipient.to_owned();
        }
    }

    fn sweep(&self, inner: &mut Inner, now: f64) {
        if now - inner.last_sweep < self.settings.window_seconds {
            return;
        }
        inner.last_sweep = now;
        let idle_cutoff = now - self.settings.window_seconds;
        inner
            .events
            .retain(|_, deque| deque.back().is_some_and(|last| *last > idle_cutoff));
        inner.cooldown_until.retain(|_, until| *until > now);
        let cooldown = self.settings.cooldown_seconds;
        inner.chains.retain(|_, chain| {
            let held = chain.held && chain.held_until.is_none_or(|until| now < until);
            held || now - chain.updated <= cooldown
        });
    }
}

/// Platform extra map helper for `configured_bot_user` when only an extra map is available.
pub fn configured_bot_user_in_extra(
    extra: &BTreeMap<String, Value>,
    user_id: Option<&str>,
) -> bool {
    let config = PlatformConfig {
        enabled: true,
        enabled_explicit: false,
        extra: extra.clone(),
    };
    configured_bot_user(Some(&config), user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;

    #[derive(Clone, Default)]
    struct FakeClock(Arc<StdMutex<f64>>);

    impl FakeClock {
        fn new(at: f64) -> Self {
            Self(Arc::new(StdMutex::new(at)))
        }

        fn advance(&self, seconds: f64) {
            *self.0.lock().unwrap() += seconds;
        }

        fn reader(&self) -> impl Fn() -> f64 + Send + Sync + 'static {
            let inner = Arc::clone(&self.0);
            move || *inner.lock().unwrap()
        }
    }

    fn guard(clock: &FakeClock, overrides: BotLoopGuardSettings) -> BotLoopGuard {
        BotLoopGuard::with_clock(overrides, clock.reader())
    }

    #[test]
    fn settings_parse_defaults_and_overrides() {
        assert_eq!(
            BotLoopGuardSettings::from_config(&json!({})),
            BotLoopGuardSettings::default()
        );
        let parsed = BotLoopGuardSettings::from_config(&json!({
            "gateway": {"bot_loop_guard": {
                "enabled": false, "max_events": 3, "window_seconds": 15,
                "cooldown_seconds": 30, "max_hops": 2, "bot_replies_expect_reply": "yes"
            }}
        }));
        assert!(!parsed.enabled);
        assert_eq!(parsed.max_events, 3);
        assert_eq!(parsed.window_seconds, 15.0);
        assert_eq!(parsed.cooldown_seconds, 30.0);
        assert_eq!(parsed.max_hops, 2);
        assert!(parsed.bot_replies_expect_reply);
        // Unusable values keep defaults.
        let bad = BotLoopGuardSettings::from_config(&json!({
            "gateway": {"bot_loop_guard": {"max_events": 0, "window_seconds": "soon", "max_hops": -1}}
        }));
        assert_eq!(bad.max_events, 20);
        assert_eq!(bad.window_seconds, 300.0);
        assert_eq!(bad.max_hops, 4);
    }

    #[test]
    fn configured_bot_users_accept_list_and_csv() {
        let mut extra = BTreeMap::new();
        extra.insert("bot_users".into(), json!(["peer_bot", " other "]));
        assert!(configured_bot_user_in_extra(&extra, Some("peer_bot")));
        assert!(configured_bot_user_in_extra(&extra, Some("other")));
        assert!(!configured_bot_user_in_extra(&extra, Some("alice")));
        extra.insert("bot_users".into(), json!("a,peer_bot"));
        assert!(configured_bot_user_in_extra(&extra, Some("peer_bot")));
        let empty = BTreeMap::new();
        assert!(!configured_bot_user_in_extra(&empty, Some("peer_bot")));
    }

    #[test]
    fn budget_trips_into_cooldown_and_readmits_after_expiry() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 3,
                window_seconds: 60.0,
                cooldown_seconds: 60.0,
                ..BotLoopGuardSettings::default()
            },
        );
        for _ in 0..3 {
            assert_eq!(guard.admit("c"), (true, "ok"));
        }
        assert_eq!(guard.admit("c"), (false, "tripped"));
        assert_eq!(guard.admit("c"), (false, "cooldown"));
        assert!(guard.blocked("c"));
        // Wait for both the cooldown and window to expire; budget is fresh.
        clock.advance(61.0);
        assert!(!guard.blocked("c"));
        for _ in 0..3 {
            assert_eq!(guard.admit("c"), (true, "ok"));
        }
        assert_eq!(guard.admit("c"), (false, "tripped"));
        assert_eq!(guard.admit("c"), (false, "cooldown"));
    }

    #[test]
    fn budget_trips_when_window_budget_is_already_full() {
        let clock = FakeClock::new(100.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 2,
                window_seconds: 60.0,
                cooldown_seconds: 60.0,
                ..BotLoopGuardSettings::default()
            },
        );
        assert!(guard.admit("c").0);
        assert!(guard.admit("c").0);
        clock.advance(10.0);
        assert_eq!(guard.admit("c"), (false, "tripped"));
        assert_eq!(guard.admit("c"), (false, "cooldown"));
    }

    #[test]
    fn disabled_guard_admits_everything() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                enabled: false,
                max_events: 1,
                max_hops: 1,
                ..BotLoopGuardSettings::default()
            },
        );
        for _ in 0..10 {
            assert_eq!(guard.admit("c"), (true, "disabled"));
            assert_eq!(
                guard.chain_admit("c", "bot", "same", true),
                (true, "disabled")
            );
        }
    }

    #[test]
    fn chain_stops_at_max_hops_and_human_resets() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 1000,
                max_hops: 3,
                bot_replies_expect_reply: true,
                ..BotLoopGuardSettings::default()
            },
        );
        let verdicts: Vec<_> = (0..10)
            .map(|index| {
                guard
                    .chain_admit("dm", "peer", &format!("ping {index}"), true)
                    .0
            })
            .collect();
        assert_eq!(
            verdicts,
            [
                true, true, true, false, false, false, false, false, false, false
            ]
        );
        assert_eq!(
            guard.chain_admit("dm", "human", "keep going", false),
            (true, "human")
        );
        assert_eq!(
            guard.chain_admit("dm", "peer", "ping 10", true),
            (true, "ok")
        );
    }

    #[test]
    fn reply_rule_and_duplicates() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 1000,
                bot_replies_expect_reply: false,
                ..BotLoopGuardSettings::default()
            },
        );
        assert_eq!(
            guard.chain_admit("dm", "peer", "what is 2+2?", true),
            (true, "ok")
        );
        guard.note_reply("dm", "peer");
        assert_eq!(
            guard.chain_admit("dm", "peer", "thanks!", true),
            (false, "reply_to_reply")
        );
        assert_eq!(
            guard.chain_admit("dm", "other_bot", "hello", true),
            (true, "ok")
        );

        let guard = super::tests::guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 1000,
                bot_replies_expect_reply: true,
                ..BotLoopGuardSettings::default()
            },
        );
        assert_eq!(
            guard.chain_admit("c", "peer", "Interrupting current task", true),
            (true, "ok")
        );
        assert_eq!(guard.chain_admit("c", "bot_b", "x", true), (true, "ok"));
        assert_eq!(
            guard.chain_admit("c", "peer", "  Interrupting   current task ", true),
            (false, "duplicate")
        );
    }

    #[test]
    fn billing_and_auth_failures_hold_until_human_or_success() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 1000,
                bot_replies_expect_reply: true,
                ..BotLoopGuardSettings::default()
            },
        );
        assert_eq!(
            guard.chain_admit("dm", "peer", "question", true),
            (true, "ok")
        );
        guard.settle_turn(
            "dm",
            &BotTurnResult::from_error_message("HTTP 402: credits exhausted"),
        );
        assert_eq!(
            guard.chain_admit("dm", "peer", "echo 402", true),
            (false, "held")
        );
        clock.advance(3600.0);
        assert_eq!(
            guard.chain_admit("dm", "peer", "still held", true),
            (false, "held")
        );
        assert_eq!(
            guard.chain_admit("dm", "human", "topped up", false),
            (true, "human")
        );
        assert_eq!(
            guard.chain_admit("dm", "peer", "welcome back", true),
            (true, "ok")
        );
        guard.settle_turn("dm", &BotTurnResult::completed());
        assert_eq!(guard.chain_admit("dm", "peer", "great", true), (true, "ok"));

        guard.settle_turn("dm", &BotTurnResult::failed("auth_permanent", false));
        assert_eq!(
            guard.chain_admit("dm", "peer", "anyone?", true),
            (false, "held")
        );
        // Retryable failures hold nothing.
        guard.release("dm");
        guard.settle_turn("dm", &BotTurnResult::failed("rate_limit", true));
        assert_eq!(
            guard.chain_admit("dm", "peer", "still there?", true),
            (true, "ok")
        );
    }

    #[test]
    fn hold_with_reset_time_expires() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(
            &clock,
            BotLoopGuardSettings {
                max_events: 1000,
                ..BotLoopGuardSettings::default()
            },
        );
        let result = BotTurnResult {
            failed: true,
            failure_reason: Some("billing".into()),
            failure_retryable: false,
            failure_resets_at: Some(1_600),
            ..BotTurnResult::default()
        };
        guard.settle_turn("dm", &result);
        assert_eq!(
            guard.chain_admit("dm", "peer", "limited?", true),
            (false, "held")
        );
        clock.advance(601.0);
        assert_eq!(
            guard.chain_admit("dm", "peer", "reset?", true),
            (true, "ok")
        );
    }

    #[test]
    fn rejected_or_human_messages_do_not_create_budgets() {
        let clock = FakeClock::new(1_000.0);
        let guard = guard(&clock, BotLoopGuardSettings::default());
        assert_eq!(
            guard.chain_admit("c", "human", "hi", false),
            (true, "human")
        );
        assert_eq!(guard.tracked_conversations(), 0);
        assert!(guard.tracking_chains() == false);
    }
}
