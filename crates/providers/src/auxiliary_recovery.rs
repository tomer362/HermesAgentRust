//! Bounded recovery policy for auxiliary calls (`agent/auxiliary_error_policy.py`,
//! `agent/auxiliary_rate_limit_backoff.py` and the transient retry block in
//! `call_llm`): classify a failed request, decide whether a same-provider transient retry or a
//! configured `fallback_chain` hop is allowed, and derive a deterministic exponential backoff.

use std::error::Error;
use std::time::Duration;

use hermes_config::auxiliary_config::AuxiliaryTaskSettings;
use hermes_runtime::compaction::{FailureKind, ModelFailure};

pub const DEFAULT_TRANSIENT_RETRIES: u8 = 2;
pub const MAX_TRANSIENT_RETRIES: u8 = 6;
pub const TRANSIENT_RETRY_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const TRANSIENT_RETRY_BACKOFF_CAP: Duration = Duration::from_secs(8);
/// Same-credential retry budget for a per-key rate limit (`RATE_LIMIT_RETRIES`).
pub const RATE_LIMIT_RETRIES: u8 = 1;

/// Class of one auxiliary attempt failure, from the typed adapter error when present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    /// 401 or an OAuth-refreshable 403 (xAI `bad-credentials`).
    Auth,
    /// 402 / credits exhausted.
    Payment,
    /// 429 rate limit.
    RateLimit,
    /// 404 / model not available on this route.
    ModelUnavailable,
    /// Timeout, connection failure, 408, 5xx.
    Transient,
    /// The request itself was refused (400/422, refusal, malformed answer): another provider
    /// receives the same request, so neither retry nor fallback helps.
    RequestRejected,
    /// Caller/host cancellation.
    Cancelled,
    Unknown,
}

impl FailureClass {
    /// Whether the same provider may be retried after this failure.
    pub fn retryable_same_provider(self) -> bool {
        matches!(self, Self::Transient | Self::RateLimit)
    }

    /// Whether another configured route may be tried.
    pub fn fallback_eligible(self) -> bool {
        matches!(
            self,
            Self::Auth | Self::Payment | Self::RateLimit | Self::ModelUnavailable | Self::Transient
        )
    }
}

/// Deterministic transient retry/backoff ladder: attempt N waits `base * 2^(N-1)`, capped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u8,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_TRANSIENT_RETRIES,
            backoff_base: TRANSIENT_RETRY_BACKOFF_BASE,
            backoff_cap: TRANSIENT_RETRY_BACKOFF_CAP,
        }
    }
}

impl RetryPolicy {
    /// Policy from task settings: `auxiliary.transient_retries` clamped to `[0, 6]`.
    pub fn from_settings(settings: &AuxiliaryTaskSettings) -> Self {
        Self {
            max_retries: settings
                .transient_retries
                .unwrap_or(DEFAULT_TRANSIENT_RETRIES)
                .min(MAX_TRANSIENT_RETRIES),
            ..Self::default()
        }
    }

    /// Retry budget for one failure class on `task`.
    ///
    /// A timeout that consumes the call's remaining deadline never retries (the outer deadline
    /// is the bound for every task); rate limits keep upstream's single same-credential retry.
    pub fn retries_for(&self, task: &str, class: FailureClass) -> u8 {
        if !class.retryable_same_provider() || self.max_retries == 0 {
            return 0;
        }
        let _ = task;
        match class {
            FailureClass::RateLimit => RATE_LIMIT_RETRIES.min(self.max_retries),
            FailureClass::Transient => self.max_retries,
            _ => 0,
        }
    }

    /// Backoff before same-provider retry `attempt` (1-based). Zero base disables waiting.
    pub fn delay(&self, attempt: u8) -> Duration {
        let base = self.backoff_base.as_secs_f64();
        if base <= 0.0 {
            return Duration::ZERO;
        }
        let exponent = i32::from(attempt.saturating_sub(1).min(16));
        let seconds = (base * 2_f64.powi(exponent)).min(self.backoff_cap.as_secs_f64());
        Duration::from_secs_f64(seconds.max(0.0))
    }
}

/// Extract the adapter's typed [`ModelFailure`] from an error chain.
pub fn model_failure<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a ModelFailure> {
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(error) = current {
        if let Some(failure) = error.downcast_ref::<ModelFailure>() {
            return Some(failure);
        }
        current = error.source();
    }
    None
}

/// Whether the error is an auth refusal eligible for an OAuth refresh (401, or xAI's 403
/// `unauthenticated:bad-credentials`). Generic 403s are not refreshable.
pub fn is_refreshable_auth_error(status: u16, message: &str) -> bool {
    if status == 401 {
        return true;
    }
    if status == 403 {
        let lower = message.to_ascii_lowercase();
        return lower.contains("bad-credentials")
            || lower.contains("unauthenticated")
            || lower.contains("oauth2 access token could not be validated");
    }
    false
}

fn class_from_text(text: &str) -> FailureClass {
    let lower = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if has(&["timed out", "timeout", "deadline elapsed"]) {
        return FailureClass::Transient;
    }
    if has(&[
        "connection refused",
        "connection reset",
        "connection closed",
        "error sending request",
        "broken pipe",
        "stream closed",
        "response ended prematurely",
        "remote protocol error",
        "dns",
        "nodename nor servname",
    ]) {
        return FailureClass::Transient;
    }
    if has(&["bad-credentials", "unauthorized", "authentication", "401"]) {
        return FailureClass::Auth;
    }
    if has(&["rate limit", "rate-limit", "too many requests", "429"]) {
        return FailureClass::RateLimit;
    }
    if has(&[
        "insufficient credits",
        "payment required",
        "out of credits",
        "out of funds",
        "402",
    ]) {
        return FailureClass::Payment;
    }
    if has(&["model not found", "model_not_found", "404"]) {
        return FailureClass::ModelUnavailable;
    }
    if has(&["cancelled", "canceled", "interrupted"]) {
        return FailureClass::Cancelled;
    }
    FailureClass::Unknown
}

/// Classify one failed auxiliary attempt (`classify_api_error`'s bounded subset).
pub fn classify_error(error: &(dyn Error + 'static)) -> FailureClass {
    let Some(failure) = model_failure(error) else {
        return class_from_text(&error.to_string());
    };
    let message = failure.message.as_str();
    match failure.kind {
        FailureKind::Timeout | FailureKind::Connection => FailureClass::Transient,
        FailureKind::Certificate
        | FailureKind::InvalidJson
        | FailureKind::Empty
        | FailureKind::Refusal
        | FailureKind::Truncated
        | FailureKind::NoProvider => {
            let text_class = class_from_text(message);
            if text_class == FailureClass::Unknown {
                FailureClass::RequestRejected
            } else {
                text_class
            }
        }
        FailureKind::Http => match failure.status {
            Some(401 | 403) => FailureClass::Auth,
            Some(402) => FailureClass::Payment,
            Some(404) => FailureClass::ModelUnavailable,
            Some(408 | 409 | 425) => FailureClass::Transient,
            Some(429) => FailureClass::RateLimit,
            Some(500..=599) => FailureClass::Transient,
            Some(_) => {
                let text_class = class_from_text(message);
                if matches!(
                    text_class,
                    FailureClass::Auth
                        | FailureClass::Payment
                        | FailureClass::RateLimit
                        | FailureClass::ModelUnavailable
                        | FailureClass::Transient
                ) {
                    text_class
                } else {
                    FailureClass::RequestRejected
                }
            }
            None => {
                let text_class = class_from_text(message);
                if text_class == FailureClass::Unknown {
                    FailureClass::RequestRejected
                } else {
                    text_class
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(retries: Option<u8>) -> AuxiliaryTaskSettings {
        AuxiliaryTaskSettings {
            transient_retries: retries,
            ..AuxiliaryTaskSettings::default()
        }
    }

    #[test]
    fn retry_policy_clamps_config_and_schedules_exponential_backoff() {
        let policy = RetryPolicy::from_settings(&settings(Some(9)));
        assert_eq!(policy.max_retries, MAX_TRANSIENT_RETRIES);
        let default = RetryPolicy::from_settings(&settings(None));
        assert_eq!(default.max_retries, DEFAULT_TRANSIENT_RETRIES);
        assert_eq!(default.delay(1), Duration::from_secs(1));
        assert_eq!(default.delay(2), Duration::from_secs(2));
        assert_eq!(default.delay(3), Duration::from_secs(4));
        assert_eq!(default.delay(4), Duration::from_secs(8));
        assert_eq!(default.delay(5), Duration::from_secs(8));
        let zero = RetryPolicy {
            backoff_base: Duration::ZERO,
            ..default
        };
        assert_eq!(zero.delay(3), Duration::ZERO);
        assert_eq!(
            RetryPolicy::from_settings(&settings(Some(0)))
                .retries_for("mcp", FailureClass::Transient),
            0
        );
        assert_eq!(default.retries_for("mcp", FailureClass::RateLimit), 1);
        assert_eq!(default.retries_for("mcp", FailureClass::Auth), 0);
    }

    #[test]
    fn classification_uses_typed_status_and_transport_kind() {
        let http = |status: u16| ModelFailure::http(status, format!("model HTTP status {status}"));
        for (status, expected) in [
            (401, FailureClass::Auth),
            (403, FailureClass::Auth),
            (402, FailureClass::Payment),
            (404, FailureClass::ModelUnavailable),
            (408, FailureClass::Transient),
            (429, FailureClass::RateLimit),
            (500, FailureClass::Transient),
            (503, FailureClass::Transient),
            (400, FailureClass::RequestRejected),
            (422, FailureClass::RequestRejected),
        ] {
            let error: Box<dyn Error> = Box::new(http(status));
            assert_eq!(classify_error(&*error), expected, "status {status}");
        }
        let timeout: Box<dyn Error> =
            Box::new(ModelFailure::new(FailureKind::Timeout, "request timed out"));
        assert_eq!(classify_error(&*timeout), FailureClass::Transient);
        let cert: Box<dyn Error> = Box::new(ModelFailure::new(
            FailureKind::Certificate,
            "certificate verify failed",
        ));
        assert_eq!(classify_error(&*cert), FailureClass::RequestRejected);
        let connection: Box<dyn Error> = Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        ));
        assert_eq!(classify_error(&*connection), FailureClass::Transient);
    }

    #[test]
    fn only_specific_403s_are_refreshable_auth_refusals() {
        assert!(is_refreshable_auth_error(
            401,
            "model HTTP status 401 Unauthorized"
        ));
        assert!(is_refreshable_auth_error(
            403,
            "model HTTP status 403 Forbidden: unauthenticated:bad-credentials"
        ));
        assert!(!is_refreshable_auth_error(403, "forbidden: rate limit"));
        assert!(!is_refreshable_auth_error(500, "unauthenticated"));
    }
}
