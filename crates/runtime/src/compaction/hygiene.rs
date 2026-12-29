//! Gateway session-hygiene planning, progress-aware wait timeouts, failure cooldown ladder,
//! recovery predicate and payload bounding.
//!
//! Ported from `gateway/run.py` (`_hygiene_cooldown_for_failure`, `_reset_hygiene_failure_streak`,
//! `hygiene_compaction_recovered`, `hygiene_wait_should_extend`, `_hygiene_compression_timeout_message`),
//! `gateway/run_turn_hygiene.py` (`_hmwa_hygiene_wait_for_summary`), `gateway/run_turn.py`
//! (`bound_model_input_without_hygiene`) and `agent/conversation_compression_deadline.py`.
//!
//! All timing is explicit (`now` arguments or an injected monotonic clock value) so deterministic
//! tests never sleep.

use hermes_contracts::Message;

use super::{CompactionPolicy, estimate_messages_tokens};

/// `_HYGIENE_COOLDOWN_LADDER_MULTIPLIERS`.
pub const COOLDOWN_LADDER_MULTIPLIERS: [f64; 3] = [1.0, 3.0, 9.0];
/// `_HYGIENE_COOLDOWN_MAX_SECONDS`.
pub const COOLDOWN_MAX_SECONDS: f64 = 3600.0;
/// `_HYGIENE_TURNHOLD_RETRY_SECONDS`.
pub const TURNHOLD_RETRY_SECONDS: f64 = 60.0;
/// Default `compression.hygiene_hard_message_limit`.
pub const DEFAULT_HARD_MESSAGE_LIMIT: usize = 5000;
/// Default `compression.hygiene_timeout_seconds`.
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 30.0;
/// Default `compression.hygiene_total_ceiling_seconds`.
pub const DEFAULT_TOTAL_CEILING_SECONDS: f64 = 600.0;
/// Default `compression.hygiene_failure_cooldown_seconds`.
pub const DEFAULT_FAILURE_COOLDOWN_SECONDS: f64 = 300.0;
/// Default `compression.hygiene_max_turn_hold_seconds`.
pub const DEFAULT_MAX_TURN_HOLD_SECONDS: f64 = 10.0;
/// Default `compression.context_timeout_seconds`.
pub const DEFAULT_CONTEXT_TIMEOUT_SECONDS: f64 = 120.0;
/// Default `compression.context_total_ceiling_seconds`.
pub const DEFAULT_CONTEXT_TOTAL_CEILING_SECONDS: f64 = 600.0;
/// Default hygiene token threshold fraction (higher than the in-agent 0.50 safety net).
pub const DEFAULT_THRESHOLD_PERCENT: f64 = 0.85;
/// Default warning threshold fraction.
pub const DEFAULT_WARN_THRESHOLD_PERCENT: f64 = 0.95;

/// Resolved session-hygiene knobs (`_HygieneSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct HygieneSettings {
    pub compression_enabled: bool,
    pub threshold_percent: f64,
    pub warn_threshold_percent: f64,
    pub hard_message_limit: usize,
    pub timeout_seconds: f64,
    pub total_ceiling_seconds: f64,
    pub max_turn_hold_seconds: f64,
    pub failure_cooldown_seconds: f64,
}

impl Default for HygieneSettings {
    fn default() -> Self {
        Self {
            compression_enabled: true,
            threshold_percent: DEFAULT_THRESHOLD_PERCENT,
            warn_threshold_percent: DEFAULT_WARN_THRESHOLD_PERCENT,
            hard_message_limit: DEFAULT_HARD_MESSAGE_LIMIT,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            total_ceiling_seconds: DEFAULT_TOTAL_CEILING_SECONDS,
            max_turn_hold_seconds: DEFAULT_MAX_TURN_HOLD_SECONDS,
            failure_cooldown_seconds: DEFAULT_FAILURE_COOLDOWN_SECONDS,
        }
    }
}

impl HygieneSettings {
    /// Build from a compaction policy; the ceiling is never tighter than one idle window.
    pub fn from_policy(policy: &CompactionPolicy) -> Self {
        Self {
            compression_enabled: policy.enabled,
            threshold_percent: DEFAULT_THRESHOLD_PERCENT,
            warn_threshold_percent: DEFAULT_WARN_THRESHOLD_PERCENT,
            hard_message_limit: policy.hygiene_hard_message_limit.max(1),
            timeout_seconds: positive_or(policy.hygiene_timeout_seconds, DEFAULT_TIMEOUT_SECONDS),
            total_ceiling_seconds: positive_or(
                policy.hygiene_total_ceiling_seconds,
                DEFAULT_TOTAL_CEILING_SECONDS,
            )
            .max(positive_or(
                policy.hygiene_timeout_seconds,
                DEFAULT_TIMEOUT_SECONDS,
            )),
            max_turn_hold_seconds: positive_or(
                policy.hygiene_max_turn_hold_seconds,
                DEFAULT_MAX_TURN_HOLD_SECONDS,
            ),
            failure_cooldown_seconds: nonnegative_or(
                policy.hygiene_failure_cooldown_seconds,
                DEFAULT_FAILURE_COOLDOWN_SECONDS,
            ),
        }
    }
}

/// Resolved in-agent compression wait budgets (`resolve_context_compression_timeouts`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextTimeouts {
    pub idle_seconds: f64,
    pub total_ceiling_seconds: f64,
}

/// Resolve `(idle_timeout_seconds, total_ceiling_seconds)` from `compression.context_*`.
/// An explicit non-positive idle disables the progress-aware wrapper; the ceiling stays at
/// least one idle window and at least the aux compression timeout floor when idle is enabled.
pub fn resolve_context_timeouts(
    idle: f64,
    ceiling: f64,
    aux_timeout_seconds: Option<f64>,
) -> ContextTimeouts {
    let mut idle = if idle.is_finite() {
        idle
    } else {
        DEFAULT_CONTEXT_TIMEOUT_SECONDS
    };
    let mut ceiling = if ceiling.is_finite() && ceiling > 0.0 {
        ceiling
    } else {
        DEFAULT_CONTEXT_TOTAL_CEILING_SECONDS
    };
    if idle > 0.0 {
        ceiling = ceiling.max(idle);
        if let Some(aux) = aux_timeout_seconds.filter(|value| value.is_finite() && *value > 0.0) {
            ceiling = ceiling.max(aux);
            idle = idle.max(aux.min(ceiling));
        }
    }
    ContextTimeouts {
        idle_seconds: idle,
        total_ceiling_seconds: ceiling,
    }
}

fn positive_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn nonnegative_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        fallback
    }
}

/// Where the hygiene token estimate came from (`actual`, `anchored` or `estimated`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HygieneTokenSource {
    Actual,
    Anchored,
    Estimated,
}

impl HygieneTokenSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Actual => "actual",
            Self::Anchored => "anchored",
            Self::Estimated => "estimated",
        }
    }
}

/// Outcome of the pre-agent hygiene pre-check (`_HygienePlan`).
#[derive(Clone, Debug, PartialEq)]
pub struct HygienePlan {
    pub needs_compress: bool,
    pub approx_tokens: u64,
    pub msg_count: usize,
    pub warn_token_threshold: u64,
    pub compress_token_threshold: u64,
    pub token_source: HygieneTokenSource,
}

/// `_hygiene_plan`: token/message threshold with real usage precedence, durable cooldown and
/// an in-flight compression gate.
///
/// * `last_prompt_tokens` — the provider-reported prompt size of the previous turn (0 = none).
/// * `anchored_tokens` — persisted anchor reading (real count + appended delta), when available.
/// * `cooldown_until` — durable compression cooldown deadline (Unix seconds; 0 = none).
/// * `now` — current Unix seconds.
/// * `compression_in_flight` — another compression currently holds the durable lock.
#[allow(clippy::too_many_arguments)]
pub fn plan_hygiene(
    settings: &HygieneSettings,
    history: &[Message],
    context_length: u64,
    last_prompt_tokens: u64,
    anchored_tokens: Option<u64>,
    cooldown_until: f64,
    now: f64,
    compression_in_flight: bool,
) -> HygienePlan {
    let compress_token_threshold = (context_length as f64 * settings.threshold_percent) as u64;
    let warn_token_threshold = (context_length as f64 * settings.warn_threshold_percent) as u64;
    let msg_count = history.len();
    let (approx_tokens, token_source) = if last_prompt_tokens > 0 {
        (last_prompt_tokens, HygieneTokenSource::Actual)
    } else if let Some(anchored) = anchored_tokens {
        (anchored, HygieneTokenSource::Anchored)
    } else {
        (
            estimate_messages_tokens(history),
            HygieneTokenSource::Estimated,
        )
    };
    let mut needs_compress =
        approx_tokens >= compress_token_threshold || msg_count >= settings.hard_message_limit;
    if needs_compress && cooldown_until > now {
        needs_compress = false;
    }
    if needs_compress && compression_in_flight {
        needs_compress = false;
    }
    if !settings.compression_enabled {
        needs_compress = false;
    }
    HygienePlan {
        needs_compress,
        approx_tokens,
        msg_count,
        warn_token_threshold,
        compress_token_threshold,
        token_source,
    }
}

/// `_hygiene_cooldown_for_failure`: bump the failure streak and return the escalated cooldown
/// (`base * [1, 3, 9]`, capped at 3600s; a zero base stays zero).
pub fn cooldown_for_failure(failure_streak: &mut u32, base_cooldown_seconds: f64) -> f64 {
    let base = nonnegative_or(base_cooldown_seconds, DEFAULT_FAILURE_COOLDOWN_SECONDS);
    *failure_streak = failure_streak.saturating_add(1);
    let multiplier = COOLDOWN_LADDER_MULTIPLIERS
        [((*failure_streak).min(COOLDOWN_LADDER_MULTIPLIERS.len() as u32) as usize) - 1];
    if base == 0.0 {
        0.0
    } else {
        (base * multiplier).min(COOLDOWN_MAX_SECONDS)
    }
}

/// Persisted cumulative hygiene failure state (survives per-run agent rebuilds).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HygieneFailureState {
    pub failure_streak: u32,
    pub cooldown_until: f64,
    pub cooldown_error: Option<String>,
}

impl HygieneFailureState {
    pub fn reset_streak(&mut self) {
        self.failure_streak = 0;
    }

    /// Escalate and arm the durable cooldown (`_hygiene_cooldown_for_failure` +
    /// `_record_hygiene_cooldown`). Returns the applied cooldown seconds.
    pub fn record_failure(
        &mut self,
        base_cooldown_seconds: f64,
        now: f64,
        error: Option<&str>,
    ) -> f64 {
        let seconds = cooldown_for_failure(&mut self.failure_streak, base_cooldown_seconds);
        self.cooldown_until = (now + seconds).max(now);
        self.cooldown_error = error.map(str::to_owned);
        seconds
    }

    pub fn active_cooldown(&self, now: f64) -> Option<f64> {
        (self.cooldown_until > now).then_some(self.cooldown_until - now)
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "failure_streak": self.failure_streak,
            "cooldown_until": self.cooldown_until,
            "cooldown_error": self.cooldown_error,
        })
    }

    pub fn from_json(value: &serde_json::Value) -> Self {
        Self {
            failure_streak: value
                .get("failure_streak")
                .and_then(serde_json::Value::as_u64)
                .map_or(0, |count| u32::try_from(count).unwrap_or(u32::MAX)),
            cooldown_until: value
                .get("cooldown_until")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            cooldown_error: value
                .get("cooldown_error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        }
    }
}

/// `hygiene_wait_should_extend`: keep waiting while progress is recent, under the ceiling, and
/// the commit fence was not cancelled.
pub fn wait_should_extend(
    idle: f64,
    timeout: f64,
    waited: f64,
    ceiling: f64,
    fence_cancelled: bool,
) -> bool {
    !fence_cancelled && idle < timeout && waited < ceiling
}

/// Why the progress-aware inline wait stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HygieneWaitOutcome {
    /// The summary future completed (caller may adopt it).
    Completed,
    /// Progress arrived recently and the ceilings still allow waiting.
    Extend,
    /// `hygiene_max_turn_hold_seconds` elapsed; proceed without compression this turn.
    TurnHold,
    /// No streamed progress for `hygiene_timeout_seconds`.
    IdleTimeout,
    /// Absolute total ceiling exceeded.
    TotalCeiling,
    /// The commit fence was cancelled (`/stop`, session boundary).
    FenceCancelled,
}

/// Progress-aware commit fence state (`CompressionCommitFence` subset used by hygiene waits).
#[derive(Clone, Debug, PartialEq)]
pub struct HygieneFence {
    pub wait_started: f64,
    pub last_progress: f64,
    pub progress_observed: bool,
    pub deadline_monotonic: Option<f64>,
    pub cancelled: bool,
    pub commit_started: bool,
    pub commit_watermark_fenced: bool,
}

impl HygieneFence {
    pub fn new(now: f64, total_ceiling_seconds: f64) -> Self {
        let ceiling = positive_or(total_ceiling_seconds, DEFAULT_TOTAL_CEILING_SECONDS);
        Self {
            wait_started: now,
            last_progress: now,
            progress_observed: false,
            deadline_monotonic: Some(now + ceiling),
            cancelled: false,
            commit_started: false,
            commit_watermark_fenced: false,
        }
    }

    pub fn touch_progress(&mut self, now: f64) {
        self.last_progress = now;
        self.progress_observed = true;
    }

    pub fn seconds_since_progress(&self, now: f64) -> f64 {
        (now - self.last_progress).max(0.0)
    }

    pub fn extend_deadline(&mut self, seconds: f64, now: f64) -> bool {
        if seconds <= 0.0 || self.cancelled {
            return false;
        }
        if let Some(deadline) = self.deadline_monotonic
            && deadline > now
        {
            self.deadline_monotonic = Some(deadline + seconds);
            return true;
        }
        false
    }

    pub fn deadline_exceeded(&self, now: f64) -> bool {
        self.deadline_monotonic
            .is_some_and(|deadline| now >= deadline)
    }

    /// `effective_ceiling`: configured ceiling, or longer when prompt reading pushed the fence
    /// deadline back.
    pub fn effective_ceiling(&self, configured_ceiling: f64) -> f64 {
        self.deadline_monotonic
            .map_or(configured_ceiling, |deadline| {
                configured_ceiling.max(deadline - self.wait_started)
            })
    }

    /// `cancel_before_commit`: mark cancelled unless a commit already started.
    pub fn cancel_before_commit(&mut self) -> bool {
        if !self.commit_started {
            self.cancelled = true;
        }
        !self.commit_started
    }

    pub fn try_cancel(&mut self) -> Option<bool> {
        if self.commit_started {
            return None;
        }
        self.cancel_before_commit().into()
    }

    /// Classify the inline wait's state at `now` (`_hmwa_hygiene_wait_for_summary`).
    pub fn wait_outcome(&self, settings: &HygieneSettings, now: f64) -> HygieneWaitOutcome {
        if self.cancelled {
            return HygieneWaitOutcome::FenceCancelled;
        }
        let waited = (now - self.wait_started).max(0.0);
        let ceiling = self.effective_ceiling(settings.total_ceiling_seconds);
        if waited >= settings.max_turn_hold_seconds {
            return HygieneWaitOutcome::TurnHold;
        }
        if self.deadline_exceeded(now) || waited >= ceiling {
            return HygieneWaitOutcome::TotalCeiling;
        }
        let idle = self.seconds_since_progress(now);
        if idle < settings.timeout_seconds {
            HygieneWaitOutcome::Extend
        } else {
            HygieneWaitOutcome::IdleTimeout
        }
    }

    /// Next polling slice bounded by idle/ceiling/turn-hold budgets (`0.005..=0.25s`).
    pub fn next_slice(&self, settings: &HygieneSettings, now: f64) -> f64 {
        let waited = (now - self.wait_started).max(0.0);
        let ceiling = self.effective_ceiling(settings.total_ceiling_seconds);
        let idle_left = (settings.timeout_seconds - self.seconds_since_progress(now)).max(0.005);
        let ceiling_left = (ceiling - waited).max(0.005);
        let turn_hold_left = (settings.max_turn_hold_seconds - waited).max(0.005);
        idle_left.min(ceiling_left).min(turn_hold_left).min(0.25)
    }
}

/// `compression_made_progress`: fewer rows, or a >5% token cut with the same rows.
pub fn compression_made_progress(
    orig_len: usize,
    new_len: usize,
    orig_tokens: u64,
    new_tokens: u64,
) -> bool {
    new_len < orig_len || (orig_tokens > 0 && (new_tokens as f64) < (orig_tokens as f64) * 0.95)
}

/// `hygiene_compaction_recovered`: no abort, an actual rewrite (rotate or in-place), and
/// material shrink.
pub fn hygiene_compaction_recovered(
    aborted: bool,
    rotated: bool,
    in_place: bool,
    msg_count: usize,
    new_count: usize,
    approx_tokens: u64,
    new_tokens: u64,
) -> bool {
    !aborted
        && (rotated || in_place)
        && compression_made_progress(msg_count, new_count, approx_tokens, new_tokens)
}

/// `_hygiene_compression_timeout_message`: user-facing timeout copy (the lead/hint split mirrors
/// the gateway locale strings without leaking raw config values).
pub fn hygiene_timeout_message(total_exhausted: bool) -> &'static str {
    if total_exhausted {
        "Context compression timed out before it could finish \u{2014} please try /compress again or start a new session with /new."
    } else {
        "Context compression timed out before it could finish \u{2014} please try /compress again, start a new session with /new, or run `hermes doctor` to check the compression model."
    }
}

/// `bound_model_input_without_hygiene`: fail-closed in-context bound keeping leading setup rows
/// and the newest tail, never starting the kept tail on a tool result.
pub fn bound_model_input_without_hygiene(history: &[Message], limit: usize) -> Vec<Message> {
    if history.len() <= limit {
        return history.to_vec();
    }
    let limit = limit.max(1);
    // The transcript contract has no system/session_meta setup row role, so every row is a
    // conversation row; keep the newest tail under the hard limit.
    let mut tail_start = history.len() - limit;
    while tail_start < history.len() && matches!(history[tail_start], Message::Tool { .. }) {
        tail_start += 1;
    }
    history[tail_start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_settings() -> HygieneSettings {
        HygieneSettings {
            timeout_seconds: 30.0,
            total_ceiling_seconds: 600.0,
            max_turn_hold_seconds: 10.0,
            failure_cooldown_seconds: 300.0,
            ..HygieneSettings::default()
        }
    }

    #[test]
    fn settings_defaults_ceiling_never_tighter_than_idle() {
        let policy = CompactionPolicy {
            hygiene_timeout_seconds: 45.0,
            hygiene_total_ceiling_seconds: 20.0,
            hygiene_failure_cooldown_seconds: 0.0,
            ..CompactionPolicy::default()
        };
        let settings = policy.hygiene_settings();
        assert_eq!(settings.timeout_seconds, 45.0);
        assert_eq!(settings.total_ceiling_seconds, 45.0);
        assert_eq!(settings.failure_cooldown_seconds, 0.0);
        assert_eq!(settings.hard_message_limit, DEFAULT_HARD_MESSAGE_LIMIT);
        assert_eq!(HygieneSettings::default().threshold_percent, 0.85);
    }

    #[test]
    fn plan_prefers_actual_then_anchor_then_estimate_and_respects_gates() {
        let settings = small_settings();
        let history = vec![Message::User {
            content: "hello".repeat(1_000),
        }];
        let plan = plan_hygiene(
            &settings,
            &history,
            4_000,
            3_500,
            Some(3_600),
            0.0,
            0.0,
            false,
        );
        assert!(plan.needs_compress);
        assert_eq!(plan.approx_tokens, 3_500);
        assert_eq!(plan.token_source, HygieneTokenSource::Actual);
        assert_eq!(plan.compress_token_threshold, 3_400);
        assert_eq!(plan.warn_token_threshold, 3_800);

        let anchored = plan_hygiene(&settings, &history, 4_000, 0, Some(3_450), 0.0, 0.0, false);
        assert!(anchored.needs_compress);
        assert_eq!(anchored.token_source, HygieneTokenSource::Anchored);
        let estimated = plan_hygiene(&settings, &history, 4_000, 0, None, 0.0, 0.0, false);
        assert_eq!(estimated.token_source, HygieneTokenSource::Estimated);
        assert!(estimated.approx_tokens > 0);

        assert!(
            !plan_hygiene(&settings, &history, 4_000, 3_500, None, 100.0, 50.0, false)
                .needs_compress
        );
        assert!(
            !plan_hygiene(&settings, &history, 4_000, 3_500, None, 0.0, 50.0, true).needs_compress
        );
        let many = vec![
            Message::User {
                content: "x".into()
            };
            10
        ];
        let hard = HygieneSettings {
            hard_message_limit: 8,
            ..settings.clone()
        };
        assert!(plan_hygiene(&hard, &many, 1_000_000, 1, None, 0.0, 0.0, false).needs_compress);
        let disabled = HygieneSettings {
            compression_enabled: false,
            ..settings
        };
        assert!(
            !plan_hygiene(&disabled, &history, 4_000, 3_500, None, 0.0, 0.0, false).needs_compress
        );
    }

    #[test]
    fn failure_cooldown_ladder_escalates_caps_and_resets() {
        let mut state = HygieneFailureState::default();
        assert_eq!(state.record_failure(300.0, 100.0, Some("timed out")), 300.0);
        assert_eq!(state.cooldown_until, 400.0);
        assert_eq!(state.active_cooldown(150.0), Some(250.0));
        assert_eq!(state.record_failure(300.0, 200.0, None), 900.0);
        assert_eq!(state.record_failure(300.0, 300.0, None), 2700.0);
        assert_eq!(state.record_failure(300.0, 400.0, None), 2700.0);
        state.reset_streak();
        assert_eq!(state.record_failure(300.0, 500.0, None), 300.0);
        let mut zero = HygieneFailureState::default();
        assert_eq!(zero.record_failure(0.0, 100.0, None), 0.0);
        let mut big = HygieneFailureState::default();
        assert_eq!(big.record_failure(3600.0, 100.0, None), 3600.0);
        let round = HygieneFailureState::from_json(&state.to_json());
        assert_eq!(round, state);
    }

    #[test]
    fn context_timeouts_floor_idle_to_aux_budget_and_allow_disabling() {
        let defaults = resolve_context_timeouts(120.0, 600.0, None);
        assert_eq!(defaults.idle_seconds, 120.0);
        assert_eq!(defaults.total_ceiling_seconds, 600.0);
        let floored = resolve_context_timeouts(120.0, 200.0, Some(300.0));
        assert_eq!(floored.idle_seconds, 300.0);
        assert_eq!(floored.total_ceiling_seconds, 300.0);
        let explicit = resolve_context_timeouts(400.0, 100.0, Some(300.0));
        assert_eq!(explicit.idle_seconds, 400.0);
        assert_eq!(explicit.total_ceiling_seconds, 400.0);
        let disabled = resolve_context_timeouts(0.0, 600.0, Some(300.0));
        assert_eq!(disabled.idle_seconds, 0.0);
        assert_eq!(disabled.total_ceiling_seconds, 600.0);
        let policy = CompactionPolicy {
            context_timeout_seconds: 0.0,
            context_total_ceiling_seconds: 240.0,
            ..CompactionPolicy::default()
        };
        assert_eq!(policy.context_timeouts(None).idle_seconds, 0.0);
        assert_eq!(policy.context_timeouts(None).total_ceiling_seconds, 240.0);
    }

    #[test]
    fn wait_outcome_extends_on_progress_and_stops_at_budgets() {
        let settings = small_settings();
        assert!(wait_should_extend(1.0, 30.0, 10.0, 600.0, false));
        assert!(!wait_should_extend(30.0, 30.0, 10.0, 600.0, false));
        assert!(!wait_should_extend(1.0, 30.0, 600.0, 600.0, false));
        assert!(!wait_should_extend(0.0, 30.0, 0.1, 600.0, true));

        let mut fence = HygieneFence::new(1_000.0, 600.0);
        assert_eq!(
            fence.wait_outcome(&settings, 1_001.0),
            HygieneWaitOutcome::Extend
        );
        assert!((fence.next_slice(&settings, 1_001.0) - 0.25).abs() < 1e-9);
        // Progress extends the idle budget within the turn-hold window.
        let mut progress = HygieneFence::new(1_000.0, 600.0);
        progress.touch_progress(1_005.0);
        assert!(progress.progress_observed);
        assert_eq!(
            progress.wait_outcome(&settings, 1_008.0),
            HygieneWaitOutcome::Extend
        );
        assert_eq!(
            progress.wait_outcome(&settings, 1_010.0),
            HygieneWaitOutcome::TurnHold
        );
        // Progress after the turn-hold expiry cannot extend the turn wait.
        fence.touch_progress(1_020.0);
        assert!(fence.progress_observed);
        assert_eq!(
            fence.wait_outcome(&settings, 1_025.0),
            HygieneWaitOutcome::TurnHold
        );
        // No progress for the idle timeout stops the wait (turn-hold longer than the idle window).
        let idle_settings = HygieneSettings {
            max_turn_hold_seconds: 100.0,
            ..settings.clone()
        };
        let idle = HygieneFence::new(0.0, 600.0);
        assert_eq!(
            idle.wait_outcome(&idle_settings, 30.0),
            HygieneWaitOutcome::IdleTimeout
        );
        // Prompt-reading extension pushes the ceiling back.
        let mut extended = HygieneFence::new(100.0, 30.0);
        assert!(extended.extend_deadline(10.0, 105.0));
        assert_eq!(extended.effective_ceiling(30.0), 40.0);
        let long_hold = HygieneSettings {
            max_turn_hold_seconds: 100.0,
            ..settings.clone()
        };
        assert_eq!(
            extended.wait_outcome(&long_hold, 145.0),
            HygieneWaitOutcome::TotalCeiling
        );
        // Cancellation is final and blocks future commit admission.
        let mut cancelled = HygieneFence::new(0.0, 600.0);
        assert!(cancelled.cancel_before_commit());
        assert_eq!(
            cancelled.wait_outcome(&settings, 5.0),
            HygieneWaitOutcome::FenceCancelled
        );
        assert!(!cancelled.extend_deadline(5.0, 1.0));
        cancelled.commit_started = true;
        assert!(!cancelled.cancel_before_commit());
        assert_eq!(cancelled.try_cancel(), None);
    }

    #[test]
    fn recovery_predicate_requires_rewrite_and_material_progress() {
        assert!(compression_made_progress(220, 100, 50_000, 50_000));
        assert!(compression_made_progress(220, 220, 288_000, 183_000));
        assert!(!compression_made_progress(220, 220, 50_000, 49_900));
        assert!(hygiene_compaction_recovered(
            false, true, false, 220, 100, 50_000, 30_000
        ));
        assert!(hygiene_compaction_recovered(
            false, false, true, 220, 100, 50_000, 30_000
        ));
        assert!(!hygiene_compaction_recovered(
            true, true, false, 220, 100, 50_000, 30_000
        ));
        assert!(!hygiene_compaction_recovered(
            false, false, false, 220, 100, 50_000, 30_000
        ));
        assert!(hygiene_timeout_message(true).contains("/new"));
        assert!(hygiene_timeout_message(false).contains("hermes doctor"));
    }

    #[test]
    fn bounded_payload_keeps_tail_and_never_starts_on_a_tool_result() {
        let history = vec![
            Message::User {
                content: "u1".into(),
            },
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: "c1".into(),
                    name: "lookup".into(),
                    arguments: serde_json::json!({}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "result".into(),
                effect_disposition: None,
            },
            Message::User {
                content: "u2".into(),
            },
            Message::Assistant {
                content: "a2".into(),
                reasoning: Vec::new(),
            },
        ];
        assert_eq!(bound_model_input_without_hygiene(&history, 5), history);
        let bounded = bound_model_input_without_hygiene(&history, 3);
        assert_eq!(bounded.len(), 2);
        assert!(matches!(bounded[0], Message::User { .. }));
        assert!(matches!(bounded[1], Message::Assistant { .. }));
        assert!(!matches!(bounded[0], Message::Tool { .. }));
        let bounded = bound_model_input_without_hygiene(&history, 2);
        assert_eq!(bounded.len(), 2);
        assert!(matches!(bounded[0], Message::User { .. }));
    }
}
