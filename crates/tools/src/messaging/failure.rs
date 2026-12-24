//! Typed failure-reason codes for bot turns and relay replies.
//!
//! Port of upstream `bots/failure_reasons.py`: a closed vocabulary of machine-readable reason
//! codes carried alongside free-text errors, with an ordered classifier whose precedence matters
//! (provider auth outranks quota because real 401 bodies also say "out of funds").

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

// Platform-side codes.
pub const RUNTIME_OFFLINE: &str = "runtime_offline";
pub const QUEUED_EXPIRED: &str = "queued_expired";
pub const DELIVERY_TIMEOUT: &str = "delivery_timeout";
pub const AGENT_BLOCKED: &str = "agent_blocked";
pub const CANCELLED: &str = "cancelled";

// Agent-side codes.
pub const PROVIDER_AUTH_OR_ACCESS: &str = "provider_auth_or_access";
pub const PROVIDER_QUOTA_LIMIT: &str = "provider_quota_limit";
pub const PROVIDER_RATE_LIMIT: &str = "provider_rate_limit";
pub const PROVIDER_SERVER_ERROR: &str = "provider_server_error";
pub const CONTEXT_OVERFLOW: &str = "context_overflow";
pub const MISSING_CONFIG: &str = "missing_config";
pub const MODEL_UNAVAILABLE: &str = "model_unavailable";
pub const TARGET_SCOPE_UNRESOLVED: &str = "target_scope_unresolved";
pub const UNKNOWN: &str = "unknown";

/// Runtime refusal code carried by a settled not-sent Bot Chat receipt.
pub const HELD_NOT_SENT: &str = "runtime_coordination_required";

/// Every documented bot-turn/relay reason code.
pub const ALL_REASONS: &[&str] = &[
    RUNTIME_OFFLINE,
    QUEUED_EXPIRED,
    DELIVERY_TIMEOUT,
    AGENT_BLOCKED,
    CANCELLED,
    PROVIDER_AUTH_OR_ACCESS,
    PROVIDER_QUOTA_LIMIT,
    PROVIDER_RATE_LIMIT,
    PROVIDER_SERVER_ERROR,
    CONTEXT_OVERFLOW,
    MISSING_CONFIG,
    MODEL_UNAVAILABLE,
    TARGET_SCOPE_UNRESOLVED,
    UNKNOWN,
];

/// `target_busy` extends the structured refusal enum and predates `ALL_REASONS`.
pub const TARGET_BUSY: &str = "target_busy";

/// Reasons a supervisor may retry automatically without human intervention.
pub const AUTO_RETRYABLE: &[&str] = &[
    RUNTIME_OFFLINE,
    DELIVERY_TIMEOUT,
    PROVIDER_RATE_LIMIT,
    PROVIDER_SERVER_ERROR,
];

pub const RETRY_RESUME: &str = "resume";
pub const RETRY_COMPRESS_THEN_RESUME: &str = "compress_then_resume";
pub const RETRY_NONE: &str = "none";

pub fn is_known_reason(code: &str) -> bool {
    ALL_REASONS.contains(&code)
}

/// Map a failure reason to the bot-turn retry action.
pub fn retry_action(reason: &str) -> &'static str {
    if AUTO_RETRYABLE.contains(&reason) {
        RETRY_RESUME
    } else if reason == CONTEXT_OVERFLOW {
        RETRY_COMPRESS_THEN_RESUME
    } else {
        RETRY_NONE
    }
}

fn rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        const STATUS: &str = r"(?:error code:?\s*|status(?:\s*code)?:?\s*|http\s*)";
        let entries: Vec<(String, &'static str)> = vec![
            (
                r"could not read this profile's [^(]+\(an internal profile-scoping bug|served_profile_child_env\(inherit_credentials=true\)".to_owned(),
                TARGET_SCOPE_UNRESOLVED,
            ),
            (
                format!(r"authentication_error|invalid api key|{STATUS}(?:401|403)\b"),
                PROVIDER_AUTH_OR_ACCESS,
            ),
            (
                format!(r"{STATUS}402\b|out of funds|quota|balance"),
                PROVIDER_QUOTA_LIMIT,
            ),
            (
                format!(r"{STATUS}429\b|rate.?limit"),
                PROVIDER_RATE_LIMIT,
            ),
            (
                format!(r"{STATUS}5\d{{2}}\b|server[ _]?error|overloaded"),
                PROVIDER_SERVER_ERROR,
            ),
            (
                r"context length|context_overflow|maximum context".to_owned(),
                CONTEXT_OVERFLOW,
            ),
            (
                r"no llm provider configured|missing config|no access token".to_owned(),
                MISSING_CONFIG,
            ),
            (
                r"model .*(not found|does not exist)|model_not_found".to_owned(),
                MODEL_UNAVAILABLE,
            ),
        ];
        entries
            .into_iter()
            .map(|(pattern, code)| {
                (
                    Regex::new(&format!("(?i){pattern}")).expect("failure reason regex"),
                    code,
                )
            })
            .collect()
    })
}

/// Map raw agent/provider error text to a closed reason code (`unknown` when unmatched/empty).
pub fn classify_agent_error(text: &str) -> &'static str {
    if text.trim().is_empty() {
        return UNKNOWN;
    }
    for (pattern, code) in rules() {
        if pattern.is_match(text) {
            return code;
        }
    }
    UNKNOWN
}

/// Join the two failure streams in the order the CLI writes them for classification.
pub fn turn_failure_text(stdout: Option<&str>, stderr: Option<&str>) -> String {
    [stdout, stderr]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Retry action for a finished in-process turn result dict.
pub fn result_retry_action(result: &Value) -> &'static str {
    if result.get("failed").and_then(Value::as_bool) != Some(true) {
        return RETRY_NONE;
    }
    let error = result.get("error").and_then(Value::as_str);
    let failure_reason = result.get("failure_reason").and_then(Value::as_str);
    let text = turn_failure_text(error, failure_reason);
    retry_action(classify_agent_error(&text))
}

/// The typed reason for a delivery refusal, kept inside the documented vocabulary.
/// An explicit `supplied` reason is trusted only when it names a real code or `target_busy`.
pub fn delivery_failure_reason(error_text: &str, supplied: Option<&str>) -> String {
    if let Some(supplied) = supplied.map(str::trim).filter(|value| !value.is_empty())
        && (supplied == TARGET_BUSY || ALL_REASONS.contains(&supplied))
    {
        return supplied.to_owned();
    }
    classify_agent_error(error_text).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifier_matches_upstream_fixtures_and_precedence() {
        let anthropic_401 = "Error code: 401 - {'type': 'error', 'error': {'type': 'authentication_error', \
            'message': 'Your API key is invalid, blocked or out of funds...'}}";
        assert_eq!(classify_agent_error(anthropic_401), PROVIDER_AUTH_OR_ACCESS);
        assert_eq!(
            classify_agent_error("authentication_error: account is out of funds"),
            PROVIDER_AUTH_OR_ACCESS
        );
        assert_eq!(
            classify_agent_error("account is out of funds"),
            PROVIDER_QUOTA_LIMIT
        );
        assert_eq!(
            classify_agent_error("Error code: 429 - Too Many Requests"),
            PROVIDER_RATE_LIMIT
        );
        assert_eq!(
            classify_agent_error("Error code: 529 - overloaded_error: Overloaded"),
            PROVIDER_SERVER_ERROR
        );
        assert_eq!(
            classify_agent_error("This model's maximum context length is 128000 tokens"),
            CONTEXT_OVERFLOW
        );
        assert_eq!(
            classify_agent_error("agent init failed: No LLM provider configured."),
            MISSING_CONFIG
        );
        assert_eq!(
            classify_agent_error("model 'gpt-9' not found"),
            MODEL_UNAVAILABLE
        );
        assert_eq!(
            classify_agent_error(
                "Hermes could not read this profile's API key (an internal profile-scoping bug on the multiplexed gateway, not your configuration)."
            ),
            TARGET_SCOPE_UNRESOLVED
        );
        assert_eq!(classify_agent_error("took 429 ms to fail"), UNKNOWN);
        assert_eq!(classify_agent_error(""), UNKNOWN);
    }

    #[test]
    fn retry_policy_and_delivery_reason_guard_vocabulary() {
        assert_eq!(retry_action(RUNTIME_OFFLINE), RETRY_RESUME);
        assert_eq!(retry_action(CONTEXT_OVERFLOW), RETRY_COMPRESS_THEN_RESUME);
        assert_eq!(retry_action(PROVIDER_AUTH_OR_ACCESS), RETRY_NONE);
        assert_eq!(retry_action(DELIVERY_TIMEOUT), RETRY_RESUME);
        assert_eq!(
            result_retry_action(&json!({"failed": true, "error": "Error code: 429 rate limit"})),
            RETRY_RESUME
        );
        assert_eq!(
            result_retry_action(&json!({"failed": false, "error": "429"})),
            RETRY_NONE
        );
        assert_eq!(
            delivery_failure_reason("boom", Some("target_busy")),
            "target_busy"
        );
        assert_eq!(delivery_failure_reason("boom", Some("free text")), UNKNOWN);
        assert_eq!(
            delivery_failure_reason("Error code: 500", Some("")),
            PROVIDER_SERVER_ERROR
        );
    }
}
