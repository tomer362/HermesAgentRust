//! Summary-failure cooldown and anti-thrash state of the upstream `ContextCompressor`.
//!
//! Upstream keeps this on the compressor and mirrors it to the session row so a restart or a
//! rebuilt compressor never disarms a guard. Here it is one durable record per session. Times are
//! wall-clock Unix seconds (upstream persists the cooldown and recovery deadline the same way).

use serde_json::{Value, json};

use super::failure::{FailureKind as Kind, SummaryFailure};

/// `_SUMMARY_FAILURE_COOLDOWN_SECONDS`: no auxiliary provider.
const NO_PROVIDER_COOLDOWN: f64 = 600.0;
/// `_TIMEOUT_COOLDOWN_LADDER`.
const TIMEOUT_LADDER: [f64; 3] = [60.0, 300.0, 900.0];
/// `_ANTI_THRASH_RECOVERY_SECONDS`.
const RECOVERY_SECONDS: f64 = 300.0;
/// `_CONSECUTIVE_OVERLOAD_ABORT_ESCALATION`.
const OVERLOAD_ESCALATION: u32 = 3;
/// `_STRUCTURAL_NO_OP_BACKOFF_SECONDS`.
const STRUCTURAL_BACKOFF_SECONDS: f64 = 300.0;
/// `_FEASIBILITY_SKIP_MIDDLE_FRACTION`.
const FEASIBILITY_MIDDLE_FRACTION: f64 = 0.10;
/// Consecutive fallback summaries that bench the summary model (`_fallback_streak_skip`).
const FALLBACK_STREAK_BENCH: u32 = 2;
/// Two provider-confirmed ineffective compactions trip the breaker (`_tripped`).
const TRIP_COUNT: u32 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct CompactionGuard {
    /// `_ineffective_compression_count`.
    pub ineffective_count: u32,
    /// `_fallback_compression_streak`.
    pub fallback_streak: u32,
    /// `_summary_failure_cooldown_until` (Unix seconds, 0 = none).
    pub cooldown_until: f64,
    pub cooldown_error: Option<String>,
    /// `_anti_thrash_recovery_deadline` (Unix seconds, 0 = disarmed).
    pub recovery_deadline: f64,
    pub timeout_failures: u32,
    pub truncation_failures: u32,
    /// `_consecutive_overload_aborts`.
    pub overload_aborts: u32,
    /// `_verify_compaction_cleared_threshold`: the next real prompt count judges the compaction.
    pub verify_pending: bool,
    /// `_structural_no_op_backoff_until` (Unix seconds, 0 = none). Upstream keeps it in memory
    /// on a compressor that lives across turns; a turn here is a fresh load, so it is stored.
    pub structural_backoff_until: f64,
    /// `_structural_no_op_len`: the message count the no-op verdict was reached on.
    pub structural_len: u32,
    /// `_fallback_probe_at` (Unix seconds, 0 = unarmed): when the benched summary model is
    /// probed again.
    pub fallback_probe_at: f64,
    /// Rolling micro-compaction cadence counter (`_micro_compact_turns_since_pass`).
    pub micro_turns_since_pass: u32,
    /// `_micro_compact_consecutive_failures`.
    pub micro_consecutive_failures: u32,
    /// `_micro_compact_last_failure_cursor` (`-1` = none).
    pub micro_last_failure_cursor: i64,
}

impl Default for CompactionGuard {
    fn default() -> Self {
        Self {
            ineffective_count: 0,
            fallback_streak: 0,
            cooldown_until: 0.0,
            cooldown_error: None,
            recovery_deadline: 0.0,
            timeout_failures: 0,
            truncation_failures: 0,
            overload_aborts: 0,
            verify_pending: false,
            structural_backoff_until: 0.0,
            structural_len: 0,
            fallback_probe_at: 0.0,
            micro_turns_since_pass: 0,
            micro_consecutive_failures: 0,
            micro_last_failure_cursor: -1,
        }
    }
}

/// Why automatic compaction is not attempted.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Cooldown { remaining: f64 },
    StructuralBackoff { remaining: f64 },
    Ineffective { retry_in: f64 },
}

/// What the compaction does after a failed summary request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAction {
    /// Keep the history unchanged (terminal failure).
    Abort,
    /// Replace the window with the deterministic fallback summary.
    Fallback,
}

struct FailureKind {
    no_provider: bool,
    access: bool,
    timeout: bool,
    json_decode: bool,
    network: bool,
    empty: bool,
    truncated: bool,
    overloaded: bool,
}

/// `_SUMMARY_PERMANENT_QUOTA_MARKERS` and `_SUMMARY_MISSING_CREDENTIAL_MARKERS`.
const ACCESS_MARKERS: [&str; 10] = [
    "insufficient_quota",
    "quota exceeded",
    "quota_exceeded",
    "out of funds",
    "out of credits",
    "out of credit",
    "out of extra usage",
    "no api key was found",
    "no api key found",
    "no credentials were found",
];

/// `_classify_summary_failure` and `_is_summary_access_or_quota_error`: the typed class and HTTP
/// status decide first; message text is only consulted where upstream also reads it, plus, for
/// an error the adapter did not type, the status and class markers an untyped message carries.
fn classify(failure: &SummaryFailure) -> FailureKind {
    let err = failure.text.to_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|marker| err.contains(marker));
    let typed = failure.is_typed();
    let kind = failure.kind;
    let status = failure.status;
    let status_in = |codes: &[u16]| status.is_some_and(|status| codes.contains(&status));
    let access = status != Some(429)
        && (status_in(&[401, 402, 403])
            || has(&ACCESS_MARKERS)
            || (!typed
                && has(&[
                    "401",
                    "402",
                    "403",
                    "unauthorized",
                    "forbidden",
                    "permission",
                    "quota",
                    "insufficient",
                    "billing",
                    "invalid api key",
                ])));
    FailureKind {
        no_provider: failure.is_no_provider(),
        access,
        timeout: kind == Some(Kind::Timeout)
            || status_in(&[408, 429, 502, 504])
            || has(&["timeout", "timed out"])
            || (!typed && has(&["429", "rate limit", "502", "504"])),
        json_decode: kind == Some(Kind::InvalidJson)
            || has(&["expecting value"])
            || (!typed && has(&["invalid json", "non-json"])),
        network: matches!(kind, Some(Kind::Connection | Kind::Certificate))
            || (!typed
                && has(&[
                    "connection",
                    "error sending request",
                    "stream closed",
                    "broken pipe",
                    "dns",
                    "certificate",
                    "tls",
                ])),
        empty: matches!(kind, Some(Kind::Empty | Kind::Refusal))
            || has(&[
                "empty content",
                "refusal content",
                "llm returned none response",
                "llm returned invalid response",
                "returned none",
                "invalid response",
            ]),
        truncated: kind == Some(Kind::Truncated)
            || has(&["finish_reason=length"])
            || (!typed && has(&["truncated", "output token cap"])),
        overloaded: status_in(&[503, 529]) || has(&["overloaded", "at capacity", "over capacity"]),
    }
}

fn short_error(error: &str) -> String {
    let text = error.trim();
    let text = if text.is_empty() { "Error" } else { text };
    if text.chars().count() <= 220 {
        text.to_owned()
    } else {
        let head: String = text.chars().take(217).collect();
        format!("{}...", head.trim_end())
    }
}

impl CompactionGuard {
    pub fn tripped(&self) -> bool {
        self.ineffective_count >= TRIP_COUNT
    }

    /// `_automatic_compression_blocked_locally`: `Some` when auto-compaction must be skipped.
    /// Mutates the recovery deadline and, once it passes, releases one probation probe.
    pub fn check(&mut self, now: f64) -> Option<Block> {
        if self.cooldown_until > now {
            return Some(Block::Cooldown {
                remaining: self.cooldown_until - now,
            });
        }
        if self.structural_backoff_until > now {
            return Some(Block::StructuralBackoff {
                remaining: self.structural_backoff_until - now,
            });
        }
        if !self.tripped() {
            self.recovery_deadline = 0.0;
            return None;
        }
        if self.recovery_deadline <= 0.0 || self.recovery_deadline - now > RECOVERY_SECONDS {
            self.recovery_deadline = now + RECOVERY_SECONDS;
        } else if now >= self.recovery_deadline {
            self.recovery_deadline = 0.0;
            self.ineffective_count = 1;
            return None;
        }
        Some(Block::Ineffective {
            retry_in: (self.recovery_deadline - now).max(0.0),
        })
    }

    fn arm_cooldown(&mut self, seconds: f64, now: f64, error: &str) {
        // Never shorten a longer live deadline; keep the latest error text.
        self.cooldown_until = self.cooldown_until.max(now + seconds);
        self.cooldown_error = Some(error.to_owned());
    }

    fn ladder(count: &mut u32) -> f64 {
        *count += 1;
        TIMEOUT_LADDER[(*count as usize).min(TIMEOUT_LADDER.len()) - 1]
    }

    /// `_clear_compression_failure_cooldown` + structural no-op reset for manual `/compress`
    /// (`compress(force=True)` bypasses and clears the failure cooldown/backoff).
    pub fn clear_for_manual(&mut self) {
        self.cooldown_until = 0.0;
        self.cooldown_error = None;
        self.timeout_failures = 0;
        self.truncation_failures = 0;
        self.structural_backoff_until = 0.0;
    }

    /// A healthy summary clears the failure state (`_record_summary_success`).
    pub fn record_summary_success(&mut self) {
        self.cooldown_until = 0.0;
        self.cooldown_error = None;
        self.timeout_failures = 0;
        self.truncation_failures = 0;
        self.overload_aborts = 0;
    }

    /// Classify a failed summary request, arm the cooldown and choose abort or fallback
    /// (`_on_summary_failure` and `_abort_on_summary_failure`). `abort_configured` is
    /// `compression.abort_on_summary_failure`.
    pub fn record_summary_failure(
        &mut self,
        failure: impl Into<SummaryFailure>,
        now: f64,
        abort_configured: bool,
    ) -> FailureAction {
        self.record_summary_failure_after(failure, false, now, abort_configured)
    }

    /// `record_summary_failure` after a main-model retry. Upstream flags an access or quota
    /// failure the moment a summary model fails and only a later success clears the flag, so
    /// `access_carried` keeps the first attempt's access verdict terminal.
    pub fn record_summary_failure_after(
        &mut self,
        failure: impl Into<SummaryFailure>,
        access_carried: bool,
        now: f64,
        abort_configured: bool,
    ) -> FailureAction {
        let failure = failure.into();
        let kind = classify(&failure);
        let error = failure.text.as_str();
        if kind.no_provider {
            self.arm_cooldown(
                NO_PROVIDER_COOLDOWN,
                now,
                "no auxiliary LLM provider configured",
            );
            return if abort_configured {
                FailureAction::Abort
            } else {
                FailureAction::Fallback
            };
        }
        let access = kind.access || access_carried;
        let seconds = if kind.timeout {
            Self::ladder(&mut self.timeout_failures)
        } else if kind.truncated {
            Self::ladder(&mut self.truncation_failures)
        } else if kind.json_decode || kind.network || kind.empty {
            30.0
        } else {
            60.0
        };
        self.arm_cooldown(seconds, now, &short_error(error));
        let mut terminal = access || kind.network || kind.truncated || kind.empty;
        if kind.overloaded && !access {
            self.overload_aborts += 1;
            // Sustained overload stops being terminal and clears stale terminal flags.
            terminal = self.overload_aborts < OVERLOAD_ESCALATION;
        }
        if terminal || abort_configured {
            FailureAction::Abort
        } else {
            FailureAction::Fallback
        }
    }

    /// Whether this failure is an access or quota error (`_is_summary_access_or_quota_error`).
    pub fn is_access_failure(failure: &SummaryFailure) -> bool {
        classify(failure).access
    }

    /// `_fallback_to_main_for_compression`: the distinct summary model failed, so the main
    /// model retries at once with no cooldown and fresh ladders.
    pub fn clear_for_main_retry(&mut self) {
        self.cooldown_until = 0.0;
        self.cooldown_error = None;
        self.timeout_failures = 0;
        self.truncation_failures = 0;
    }

    /// `_record_structural_no_op`: nothing was eligible among `n_messages`. Defers the next
    /// attempt without an ineffectiveness strike.
    pub fn record_structural_no_op(&mut self, now: f64, n_messages: usize) {
        self.structural_backoff_until = now + STRUCTURAL_BACKOFF_SECONDS;
        self.structural_len = u32::try_from(n_messages).unwrap_or(u32::MAX);
    }

    /// `lift_structural_backoff_if_grown`: more messages is new evidence.
    pub fn lift_structural_if_grown(&mut self, n_messages: usize) {
        if self.structural_backoff_until > 0.0
            && u32::try_from(n_messages).unwrap_or(u32::MAX) > self.structural_len
        {
            self.structural_backoff_until = 0.0;
        }
    }

    /// `_fallback_streak_skip`: while two summaries in a row fell back, compact
    /// deterministically instead of paying for a failing summary model; one probe per window.
    pub fn fallback_streak_skip(&mut self, now: f64) -> bool {
        if self.fallback_streak < FALLBACK_STREAK_BENCH {
            self.fallback_probe_at = 0.0;
            return false;
        }
        if self.fallback_probe_at > 0.0 && now >= self.fallback_probe_at {
            self.fallback_probe_at = 0.0;
            return false;
        }
        if self.fallback_probe_at <= 0.0 || self.fallback_probe_at - now > RECOVERY_SECONDS {
            self.fallback_probe_at = now + RECOVERY_SECONDS;
        }
        true
    }

    /// `_feasibility_skip`: after an ineffectiveness strike, a middle window below 10% of the
    /// threshold is dropped without a summary call.
    pub fn feasibility_skip(&self, middle_tokens: u64, threshold_tokens: u64) -> bool {
        self.ineffective_count >= 1
            && middle_tokens < (threshold_tokens as f64 * FEASIBILITY_MIDDLE_FRACTION) as u64
    }

    /// `record_completed_compaction`: a committed boundary arms the real-usage verdict.
    pub fn record_completed(&mut self, used_fallback: bool) {
        self.record_completed_with(used_fallback, false);
    }

    /// `record_completed_compaction(used_fallback, feasibility_skip)`: a deliberate pre-LLM
    /// skip is streak-neutral and leaves the overload budget alone, but still arms the verdict.
    pub fn record_completed_with(&mut self, used_fallback: bool, feasibility_skip: bool) {
        // A completed boundary proves compressibility: lift any structural no-op backoff.
        self.structural_backoff_until = 0.0;
        self.verify_pending = true;
        if feasibility_skip {
            return;
        }
        if used_fallback {
            self.fallback_streak += 1;
        } else {
            self.fallback_streak = 0;
        }
        self.overload_aborts = 0;
    }

    /// `record_rejected_compaction`: one strike for a pre-commit rejection.
    pub fn record_rejected(&mut self) {
        self.ineffective_count += 1;
    }

    /// `_apply_real_prompt_verdict`: judge a provider-reported prompt size against the trigger.
    pub fn apply_real_prompt(&mut self, prompt_tokens: u64, threshold_tokens: u64) {
        if prompt_tokens == 0 {
            return;
        }
        if prompt_tokens < threshold_tokens {
            self.ineffective_count = 0;
        } else if self.verify_pending {
            self.ineffective_count += 1;
        }
        self.verify_pending = false;
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ineffective_count": self.ineffective_count,
            "fallback_streak": self.fallback_streak,
            "cooldown_until": self.cooldown_until,
            "cooldown_error": self.cooldown_error,
            "recovery_deadline": self.recovery_deadline,
            "timeout_failures": self.timeout_failures,
            "truncation_failures": self.truncation_failures,
            "overload_aborts": self.overload_aborts,
            "verify_pending": self.verify_pending,
            "structural_backoff_until": self.structural_backoff_until,
            "structural_len": self.structural_len,
            "fallback_probe_at": self.fallback_probe_at,
            "micro_turns_since_pass": self.micro_turns_since_pass,
            "micro_consecutive_failures": self.micro_consecutive_failures,
            "micro_last_failure_cursor": self.micro_last_failure_cursor,
        })
    }

    /// Reset rolling micro-compaction cadence/failure state (a full compaction boundary or a
    /// new session invalidates the cursor).
    pub fn reset_micro_state(&mut self) {
        self.micro_turns_since_pass = 0;
        self.micro_consecutive_failures = 0;
        self.micro_last_failure_cursor = -1;
    }

    /// Persist one micro-compaction pass's cadence/failure state.
    pub fn set_micro_state(
        &mut self,
        turns_since_pass: usize,
        consecutive_failures: u32,
        last_failure_cursor: i64,
    ) {
        self.micro_turns_since_pass = u32::try_from(turns_since_pass).unwrap_or(u32::MAX);
        self.micro_consecutive_failures = consecutive_failures;
        self.micro_last_failure_cursor = last_failure_cursor;
    }

    pub fn from_json(value: &Value) -> Self {
        let count = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_u64)
                .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
        };
        let seconds = |key: &str| value.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        Self {
            ineffective_count: count("ineffective_count"),
            fallback_streak: count("fallback_streak"),
            cooldown_until: seconds("cooldown_until"),
            cooldown_error: value
                .get("cooldown_error")
                .and_then(Value::as_str)
                .map(str::to_owned),
            recovery_deadline: seconds("recovery_deadline"),
            timeout_failures: count("timeout_failures"),
            truncation_failures: count("truncation_failures"),
            overload_aborts: count("overload_aborts"),
            verify_pending: value
                .get("verify_pending")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            structural_backoff_until: seconds("structural_backoff_until"),
            structural_len: count("structural_len"),
            fallback_probe_at: seconds("fallback_probe_at"),
            micro_turns_since_pass: count("micro_turns_since_pass"),
            micro_consecutive_failures: count("micro_consecutive_failures"),
            micro_last_failure_cursor: value
                .get("micro_last_failure_cursor")
                .and_then(Value::as_i64)
                .unwrap_or(-1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_walk_the_ladder_and_fall_back() {
        let mut guard = CompactionGuard::default();
        for (expected, now) in [
            (60.0, 1000.0),
            (300.0, 2000.0),
            (900.0, 3000.0),
            (900.0, 4000.0),
        ] {
            let action = guard.record_summary_failure("request timed out", now, false);
            assert_eq!(action, FailureAction::Fallback);
            assert_eq!(guard.cooldown_until, now + expected);
        }
        guard.record_summary_success();
        assert_eq!(guard, CompactionGuard::default());
    }

    #[test]
    fn the_cooldown_is_never_shortened_and_no_provider_waits_ten_minutes() {
        let mut guard = CompactionGuard::default();
        guard.record_summary_failure("cannot summarize for context compaction", 100.0, false);
        assert_eq!(guard.cooldown_until, 700.0);
        assert_eq!(
            guard.cooldown_error.as_deref(),
            Some("no auxiliary LLM provider configured")
        );
        guard.record_summary_failure("boom", 100.0, false);
        assert_eq!(guard.cooldown_until, 700.0);
        assert_eq!(guard.cooldown_error.as_deref(), Some("boom"));
    }

    #[test]
    fn overload_aborts_until_the_third_strike_then_degrades() {
        let mut guard = CompactionGuard::default();
        let actions: Vec<_> = (0..3)
            .map(|_| guard.record_summary_failure("provider overloaded", 0.0, false))
            .collect();
        assert_eq!(
            actions,
            [
                FailureAction::Abort,
                FailureAction::Abort,
                FailureAction::Fallback
            ]
        );
        guard.record_completed(true);
        assert_eq!(guard.overload_aborts, 0);
        assert_eq!(guard.fallback_streak, 1);
    }

    #[test]
    fn access_and_truncation_failures_are_terminal() {
        for error in [
            "HTTP 403 forbidden",
            "summary was truncated",
            "empty content",
        ] {
            let mut guard = CompactionGuard::default();
            assert_eq!(
                guard.record_summary_failure(error, 0.0, false),
                FailureAction::Abort,
                "{error}"
            );
        }
    }

    fn http(status: u16, text: &str) -> SummaryFailure {
        SummaryFailure {
            text: text.to_owned(),
            kind: Some(Kind::Http),
            status: Some(status),
        }
    }

    #[test]
    fn a_status_decides_before_the_text_and_429_is_never_access() {
        // `rate_limit` wins over quota wording; 401/402/403 are access whatever the text says.
        assert!(!classify(&http(429, "quota exceeded")).access);
        assert!(classify(&http(429, "rate")).timeout);
        for status in [401, 402, 403] {
            assert!(classify(&http(status, "nothing to see")).access);
        }
        // A typed 500 whose text mentions "403" is not an access error.
        assert!(!classify(&http(500, "upstream said 403 once")).access);
        assert!(classify(&http(503, "x")).overloaded);
        assert!(classify(&http(529, "x")).overloaded);
        assert!(classify(&http(504, "x")).timeout);
        // Upstream's quota and credential markers still apply to any typed error.
        assert!(classify(&http(400, "You are out of credits")).access);
    }

    #[test]
    fn a_403_overload_is_an_access_abort_not_an_overload_strike() {
        let mut guard = CompactionGuard::default();
        let action = guard.record_summary_failure(http(403, "overloaded"), 0.0, false);
        assert_eq!(action, FailureAction::Abort);
        assert_eq!(guard.overload_aborts, 0);
    }

    #[test]
    fn structural_backoff_blocks_until_it_lapses_or_the_transcript_grows() {
        let mut guard = CompactionGuard::default();
        guard.record_structural_no_op(1000.0, 6);
        assert!(matches!(
            guard.check(1100.0),
            Some(Block::StructuralBackoff { remaining }) if (remaining - 200.0).abs() < 1e-9
        ));
        guard.lift_structural_if_grown(6);
        assert!(guard.check(1100.0).is_some());
        guard.lift_structural_if_grown(7);
        assert!(guard.check(1100.0).is_none());
        guard.record_structural_no_op(1000.0, 6);
        assert!(guard.check(1300.0).is_none());
        // It never strikes the anti-thrash breaker.
        assert_eq!(guard.ineffective_count, 0);
        // A completed boundary lifts it.
        guard.record_structural_no_op(2000.0, 6);
        guard.record_completed(false);
        assert_eq!(guard.structural_backoff_until, 0.0);
    }

    #[test]
    fn the_fallback_streak_benches_the_summary_model_with_one_probe_per_window() {
        let mut guard = CompactionGuard {
            fallback_streak: 1,
            ..CompactionGuard::default()
        };
        assert!(!guard.fallback_streak_skip(100.0));
        guard.fallback_streak = 2;
        assert!(guard.fallback_streak_skip(100.0));
        assert_eq!(guard.fallback_probe_at, 400.0);
        assert!(guard.fallback_streak_skip(399.0));
        assert!(!guard.fallback_streak_skip(400.0));
        assert_eq!(guard.fallback_probe_at, 0.0);
        // A clock that jumped back never waits longer than one window.
        guard.fallback_probe_at = 10_000.0;
        assert!(guard.fallback_streak_skip(100.0));
        assert_eq!(guard.fallback_probe_at, 400.0);
        // A healthy summary (streak reset) disarms the probe.
        guard.fallback_streak = 0;
        assert!(!guard.fallback_streak_skip(100.0));
        assert_eq!(guard.fallback_probe_at, 0.0);
    }

    #[test]
    fn the_feasibility_skip_needs_a_strike_and_a_middle_under_a_tenth_of_the_threshold() {
        let mut guard = CompactionGuard::default();
        assert!(!guard.feasibility_skip(0, 1000));
        guard.ineffective_count = 1;
        assert!(guard.feasibility_skip(99, 1000));
        assert!(!guard.feasibility_skip(100, 1000));
        // A skip is streak-neutral and leaves the overload budget alone.
        guard.fallback_streak = 3;
        guard.overload_aborts = 2;
        guard.record_completed_with(true, true);
        assert_eq!((guard.fallback_streak, guard.overload_aborts), (3, 2));
        assert!(guard.verify_pending);
    }

    #[test]
    fn manual_compress_clears_cooldown_and_structural_backoff() {
        let mut guard = CompactionGuard {
            cooldown_until: 500.0,
            cooldown_error: Some("down".into()),
            timeout_failures: 2,
            truncation_failures: 1,
            structural_backoff_until: 600.0,
            structural_len: 8,
            ineffective_count: 1,
            ..CompactionGuard::default()
        };
        guard.clear_for_manual();
        assert_eq!(guard.cooldown_until, 0.0);
        assert_eq!(guard.cooldown_error, None);
        assert_eq!(guard.timeout_failures, 0);
        assert_eq!(guard.truncation_failures, 0);
        assert_eq!(guard.structural_backoff_until, 0.0);
        // Manual force does not erase anti-thrash strikes.
        assert_eq!(guard.ineffective_count, 1);
    }

    #[test]
    fn json_round_trips() {
        let guard = CompactionGuard {
            ineffective_count: 2,
            fallback_streak: 3,
            cooldown_until: 12.5,
            cooldown_error: Some("x".into()),
            recovery_deadline: 99.0,
            timeout_failures: 1,
            truncation_failures: 2,
            overload_aborts: 1,
            verify_pending: true,
            structural_backoff_until: 7.5,
            structural_len: 4,
            fallback_probe_at: 8.5,
            micro_turns_since_pass: 2,
            micro_consecutive_failures: 1,
            micro_last_failure_cursor: 3,
        };
        assert_eq!(CompactionGuard::from_json(&guard.to_json()), guard);
    }
}
