//! Empty / thinking-only response recovery ladder (`agent/turn_empty_response.py` and
//! `agent/empty_response_guard.py`).
//!
//! Retry budget defaults to three attempts, reduced to one when a single attempt's estimated
//! input cost exceeds the configured threshold. Two consecutive empty attempts with the same
//! `(model, provider, finish_reason)` signature and likewise-zero evidence are classified as
//! deterministic and skip the remaining paid retries. All decisions fail open on missing usage
//! or observed generation.

use std::time::Duration;

use hermes_contracts::{Message, TokenUsage};

use super::prompts;

pub const DEFAULT_EMPTY_RETRY_BUDGET: usize = 3;
pub const REDUCED_EMPTY_RETRY_BUDGET: usize = 1;
pub const DEFAULT_COST_THRESHOLD_USD: f64 = 0.25;
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 5_000;
pub const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 60_000;
pub const MAX_THINKING_NUDGES: usize = 2;

/// Policy for the runtime empty-response ladder.
#[derive(Clone, Debug)]
pub struct EmptyResponsePolicy {
    /// Enable runtime empty-response retries/nudges. `legacy()` leaves this off so provider
    /// adapters keep their existing terminal-empty behavior; `upstream()` enables it.
    pub enabled: bool,
    /// Deterministic-empty + cost-aware budget guard.
    pub guard_enabled: bool,
    pub cost_threshold_usd: f64,
    pub max_retries: usize,
    pub reduced_retries: usize,
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    pub thinking_nudges: usize,
}

impl EmptyResponsePolicy {
    pub fn upstream() -> Self {
        Self {
            enabled: true,
            guard_enabled: true,
            cost_threshold_usd: DEFAULT_COST_THRESHOLD_USD,
            max_retries: DEFAULT_EMPTY_RETRY_BUDGET,
            reduced_retries: REDUCED_EMPTY_RETRY_BUDGET,
            retry_base_delay: Duration::from_millis(DEFAULT_RETRY_BASE_DELAY_MS),
            retry_max_delay: Duration::from_millis(DEFAULT_RETRY_MAX_DELAY_MS),
            thinking_nudges: MAX_THINKING_NUDGES,
        }
    }

    pub fn legacy() -> Self {
        Self {
            enabled: false,
            ..Self::upstream()
        }
    }
}

impl Default for EmptyResponsePolicy {
    fn default() -> Self {
        Self::upstream()
    }
}

/// One observed empty/thinking-only completion within the current streak.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmptyAttempt {
    pub model: String,
    pub provider: String,
    pub finish_reason: String,
    pub usage_present: bool,
    pub zero_output: bool,
    pub observed_generation: bool,
}

impl EmptyAttempt {
    pub fn signature(&self) -> (&str, &str, &str) {
        (&self.model, &self.provider, &self.finish_reason)
    }
}

/// Inputs for one empty-response observation.
#[derive(Clone, Debug)]
pub struct EmptyObservation {
    pub model: String,
    pub provider: String,
    pub finish_reason: String,
    pub usage: Option<TokenUsage>,
    /// Pre-estimated USD cost of this attempt, when the host knows it.
    pub estimated_cost_usd: Option<f64>,
    /// Whether the reply carried hidden/inline reasoning but no visible answer.
    pub reasoning_only: bool,
    /// Inline ` thinking` blocks in the visible content (Ollama-style).
    pub inline_thinking: bool,
    /// The newest conversation rows contain a tool result (post-tool empty reply).
    pub after_tool: bool,
}

/// Deterministic-empty and cost-aware budget state for one empty streak.
#[derive(Clone, Debug, Default)]
pub struct EmptyGuard {
    attempts: Vec<EmptyAttempt>,
    streak_cost_usd: f64,
}

impl EmptyGuard {
    pub fn attempts(&self) -> &[EmptyAttempt] {
        &self.attempts
    }

    pub fn streak_cost_usd(&self) -> Option<f64> {
        (self.streak_cost_usd > 0.0).then_some(self.streak_cost_usd)
    }

    pub fn clear(&mut self) {
        self.attempts.clear();
        self.streak_cost_usd = 0.0;
    }

    /// Record one empty attempt. `retries_before` is the streak counter before the record
    /// (0 starts a fresh streak, matching upstream's reset sites).
    pub fn record(
        &mut self,
        retries_before: usize,
        observation: &EmptyObservation,
        cost_usd: Option<f64>,
    ) {
        if retries_before == 0 {
            self.clear();
        }
        let (usage_present, zero_output) = zero_output(observation.usage.as_ref());
        self.attempts.push(EmptyAttempt {
            model: observation.model.clone(),
            provider: observation.provider.clone(),
            finish_reason: observation.finish_reason.clone(),
            usage_present,
            zero_output,
            observed_generation: observation.reasoning_only || observation.inline_thinking,
        });
        if let Some(cost) = cost_usd
            && cost > 0.0
        {
            self.streak_cost_usd += cost;
        }
    }

    /// True when the current streak looks deterministic.
    pub fn deterministic(&self, guard_enabled: bool) -> bool {
        if !guard_enabled || self.attempts.len() < 2 {
            return false;
        }
        let first = &self.attempts[0];
        let same_signature = self
            .attempts
            .iter()
            .all(|attempt| attempt.signature() == first.signature());
        let usage_proves_empty = self
            .attempts
            .iter()
            .all(|attempt| attempt.usage_present && attempt.zero_output);
        let response_proves_empty = self
            .attempts
            .iter()
            .all(|attempt| !attempt.usage_present && !attempt.observed_generation);
        same_signature && (usage_proves_empty || response_proves_empty)
    }

    /// Cost-aware retry budget for the current streak.
    pub fn retry_budget(
        &self,
        guard_enabled: bool,
        threshold_usd: f64,
        attempt_cost_usd: Option<f64>,
        default_budget: usize,
        reduced_budget: usize,
    ) -> usize {
        if !guard_enabled {
            return default_budget;
        }
        if attempt_cost_usd.is_some_and(|cost| cost >= threshold_usd) {
            reduced_budget.min(default_budget)
        } else {
            default_budget
        }
    }
}

/// `zero_output`: returns `(usage_present, zero_output)` failing open on missing/empty usage.
pub fn zero_output(usage: Option<&TokenUsage>) -> (bool, bool) {
    let Some(usage) = usage else {
        return (false, false);
    };
    let prompt = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    if prompt == 0 {
        return (false, false);
    }
    (
        true,
        usage.output_tokens == 0 && usage.reasoning_tokens == 0,
    )
}

/// Estimate USD cost of one attempt from usage and the model's billing route (if known).
pub fn estimate_attempt_cost(
    route: Option<&crate::pricing::BillingRoute>,
    usage: Option<&TokenUsage>,
) -> Option<f64> {
    let route = route?;
    let usage = usage?;
    crate::pricing::estimate_usage_cost(route, usage).amount_usd
}

/// Action chosen by the empty-response ladder.
#[derive(Clone, Debug, PartialEq)]
pub enum EmptyAction {
    /// Re-issue the request with an optional request-only nudge suffix and backoff wait.
    Retry {
        hint: Option<&'static str>,
        delay: Duration,
        attempt: usize,
        budget: usize,
    },
    /// End the ladder: exhausted retries, deterministic-empty short-circuit, or disabled policy.
    Terminal {
        deterministic: bool,
        streak_cost_usd: Option<f64>,
    },
}

/// Bounded empty/thinking-only response ladder for one turn.
#[derive(Clone, Debug)]
pub struct EmptyResponseLadder {
    policy: EmptyResponsePolicy,
    guard: EmptyGuard,
    retries: usize,
    thinking_nudges: usize,
    tool_nudged: bool,
}

impl EmptyResponseLadder {
    pub fn new(policy: EmptyResponsePolicy) -> Self {
        Self {
            policy,
            guard: EmptyGuard::default(),
            retries: 0,
            thinking_nudges: 0,
            tool_nudged: false,
        }
    }

    pub fn retries(&self) -> usize {
        self.retries
    }

    pub fn guard(&self) -> &EmptyGuard {
        &self.guard
    }

    pub fn reset(&mut self) {
        self.guard.clear();
        self.retries = 0;
        self.thinking_nudges = 0;
        self.tool_nudged = false;
    }

    /// Decide the next action for one empty/thinking-only reply.
    pub fn observe(&mut self, observation: EmptyObservation) -> EmptyAction {
        if !self.policy.enabled {
            return EmptyAction::Terminal {
                deterministic: false,
                streak_cost_usd: self.guard.streak_cost_usd(),
            };
        }
        if observation.after_tool && !self.tool_nudged && !observation.inline_thinking {
            self.tool_nudged = true;
            return EmptyAction::Retry {
                hint: Some(prompts::EMPTY_TOOL_NUDGE),
                delay: Duration::ZERO,
                attempt: 0,
                budget: self.policy.max_retries,
            };
        }
        let structured = observation.reasoning_only || observation.inline_thinking;
        if structured && self.thinking_nudges < self.policy.thinking_nudges {
            self.thinking_nudges += 1;
            return EmptyAction::Retry {
                hint: Some(prompts::INCOMPLETE_NUDGE),
                delay: Duration::ZERO,
                attempt: 0,
                budget: self.policy.max_retries,
            };
        }
        let cost = observation
            .estimated_cost_usd
            .or_else(|| estimate_attempt_cost(None, observation.usage.as_ref()));
        let budget = self.guard.retry_budget(
            self.policy.guard_enabled,
            self.policy.cost_threshold_usd,
            cost,
            self.policy.max_retries,
            self.policy.reduced_retries,
        );
        let retries_before = self.retries;
        self.guard.record(retries_before, &observation, cost);
        if retries_before == 0 {
            self.retries = 0;
        }
        let deterministic = self.guard.deterministic(self.policy.guard_enabled);
        if deterministic || self.retries >= budget {
            return EmptyAction::Terminal {
                deterministic,
                streak_cost_usd: self.guard.streak_cost_usd(),
            };
        }
        self.retries += 1;
        let delay = backoff_delay(
            self.policy.retry_base_delay,
            self.policy.retry_max_delay,
            self.retries,
        );
        EmptyAction::Retry {
            hint: None,
            delay,
            attempt: self.retries,
            budget,
        }
    }
}

/// Deterministic exponential backoff (no jitter) for attempt `n` (1-based).
pub fn backoff_delay(base: Duration, max: Duration, attempt: usize) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let exponent = attempt.saturating_sub(1).min(31) as u32;
    let delay = base.checked_mul(1u32 << exponent).unwrap_or(max);
    delay.min(max)
}

/// Whether content carries an inline thinking block (`<think>` / `<thinking>` /
/// `<reasoning>` / `<reasoning_scratchpad>`), as Ollama and some local models emit.
pub fn has_inline_thinking(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("<think") || lower.contains("<thinking") || lower.contains("<reasoning")
}

/// Return a copy of `messages` with `hint` appended to the tail user/tool row only.
/// The stored transcript is never mutated.
pub fn apply_request_hint(messages: &[Message], hint: Option<&str>) -> Vec<Message> {
    let Some(hint) = hint.filter(|hint| !hint.is_empty()) else {
        return messages.to_vec();
    };
    let mut out = messages.to_vec();
    if let Some(Message::User { content } | Message::Tool { content, .. }) = out.last_mut() {
        if !content.is_empty() && !content.ends_with("\n\n") {
            content.push_str("\n\n");
        }
        content.push_str(hint);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(output: u64, reasoning: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: 25_900,
            output_tokens: output,
            reasoning_tokens: reasoning,
            ..TokenUsage::default()
        }
    }

    fn observation(usage: Option<TokenUsage>, reasoning_only: bool) -> EmptyObservation {
        EmptyObservation {
            model: "test/model".into(),
            provider: "test".into(),
            finish_reason: "stop".into(),
            usage,
            estimated_cost_usd: None,
            reasoning_only,
            inline_thinking: false,
            after_tool: false,
        }
    }

    #[test]
    fn two_zero_output_attempts_same_signature_are_deterministic() {
        let mut guard = EmptyGuard::default();
        let obs = observation(Some(response(0, 0)), false);
        guard.record(0, &obs, None);
        assert!(!guard.deterministic(true));
        guard.record(1, &obs, None);
        assert!(guard.deterministic(true));
        assert!(!guard.deterministic(false));
    }

    #[test]
    fn missing_usage_without_generation_is_deterministic_but_reasoning_fails_open() {
        let mut guard = EmptyGuard::default();
        let obs = observation(None, false);
        guard.record(0, &obs, None);
        guard.record(1, &obs, None);
        assert!(guard.deterministic(true));

        let mut guard = EmptyGuard::default();
        let obs = observation(None, true);
        guard.record(0, &obs, None);
        guard.record(1, &obs, None);
        assert!(!guard.deterministic(true));
    }

    #[test]
    fn nonzero_output_or_reasoning_tokens_fail_open() {
        for usage in [response(42, 0), response(0, 128)] {
            let mut guard = EmptyGuard::default();
            let obs = observation(Some(usage), false);
            guard.record(0, &obs, None);
            guard.record(1, &obs, None);
            assert!(!guard.deterministic(true));
        }
    }

    #[test]
    fn signature_changes_and_new_streak_clear_determinism() {
        let mut guard = EmptyGuard::default();
        let mut obs = observation(Some(response(0, 0)), false);
        guard.record(0, &obs, None);
        obs.model = "other/model".into();
        guard.record(1, &obs, None);
        assert!(!guard.deterministic(true));

        let mut streak = EmptyGuard::default();
        let obs = observation(Some(response(0, 0)), false);
        streak.record(0, &obs, None);
        streak.record(1, &obs, None);
        assert!(streak.deterministic(true));
        streak.record(0, &obs, None);
        assert!(!streak.deterministic(true));
    }

    #[test]
    fn cost_aware_budget_halves_when_attempt_exceeds_threshold() {
        let guard = EmptyGuard::default();
        assert_eq!(guard.retry_budget(true, 0.25, None, 3, 1), 3);
        assert_eq!(guard.retry_budget(true, 0.25, Some(0.80), 3, 1), 1);
        assert_eq!(guard.retry_budget(true, 0.25, Some(0.01), 3, 1), 3);
        assert_eq!(guard.retry_budget(false, 0.25, Some(9.99), 3, 1), 3);
    }

    #[test]
    fn streak_cost_accumulates_and_resets() {
        let mut guard = EmptyGuard::default();
        let obs = observation(Some(response(0, 0)), false);
        guard.record(0, &obs, Some(1.10));
        guard.record(1, &obs, Some(1.23));
        assert!((guard.streak_cost_usd().unwrap() - 2.33).abs() < 1e-9);
        guard.record(0, &obs, Some(1.0));
        assert!((guard.streak_cost_usd().unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn ladder_orders_tool_nudge_then_two_thinking_nudges_then_retries() {
        let mut ladder = EmptyResponseLadder::new(EmptyResponsePolicy::upstream());
        let mut obs = observation(None, true);
        obs.after_tool = true;
        assert!(matches!(
            ladder.observe(obs.clone()),
            EmptyAction::Retry {
                hint: Some(prompts::EMPTY_TOOL_NUDGE),
                delay,
                ..
            } if delay.is_zero()
        ));
        assert!(matches!(
            ladder.observe(obs.clone()),
            EmptyAction::Retry {
                hint: Some(prompts::INCOMPLETE_NUDGE),
                ..
            }
        ));
        assert!(matches!(
            ladder.observe(obs.clone()),
            EmptyAction::Retry {
                hint: Some(prompts::INCOMPLETE_NUDGE),
                ..
            }
        ));
        // Nudges exhausted: falls into the empty retry budget with deterministic backoff.
        assert!(matches!(
            ladder.observe(obs),
            EmptyAction::Retry {
                hint: None,
                attempt: 1,
                budget: 3,
                delay,
            } if delay == Duration::from_secs(5)
        ));
    }

    #[test]
    fn ladder_is_bounded_and_reports_deterministic_terminal() {
        let mut ladder = EmptyResponseLadder::new(EmptyResponsePolicy::upstream());
        let obs = observation(Some(response(0, 0)), false);
        assert!(
            matches!(ladder.observe(obs.clone()), EmptyAction::Retry { attempt: 1, delay, .. } if delay == Duration::from_secs(5))
        );
        let action = ladder.observe(obs);
        assert!(matches!(
            action,
            EmptyAction::Terminal {
                deterministic: true,
                ..
            }
        ));
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(60);
        assert_eq!(backoff_delay(base, max, 1), Duration::from_secs(5));
        assert_eq!(backoff_delay(base, max, 2), Duration::from_secs(10));
        assert_eq!(backoff_delay(base, max, 4), Duration::from_secs(40));
        assert_eq!(backoff_delay(base, max, 5), Duration::from_secs(60));
        assert_eq!(backoff_delay(Duration::ZERO, max, 5), Duration::ZERO);
    }

    #[test]
    fn request_hint_only_decorates_the_tail_and_never_mutates_input() {
        let messages = vec![Message::User {
            content: "Hi".into(),
        }];
        let hinted = apply_request_hint(&messages, Some("NUDGE"));
        assert_eq!(
            messages[0],
            Message::User {
                content: "Hi".into()
            }
        );
        assert_eq!(
            hinted[0],
            Message::User {
                content: "Hi\n\nNUDGE".into()
            }
        );
    }
}
