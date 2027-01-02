//! Bounded provider-error classifier for credential-pool verdicts.
//!
//! Mirrors the credential-affecting subset of upstream `agent/error_classifier.py`,
//! `agent/credential_pool_errors.py` and `agent/credential_pool_model_cooldowns.py`: extract a
//! provider error's reason code/message/reset window (body fields, headers and message grammar),
//! redact echoed secrets before persistence, and decide whether a failure rotates the credential
//! whole, cools down only the requested model, or leaves the key healthy. Error text is never
//! persisted with known secrets verbatim.

use std::sync::OnceLock;

use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;

use super::Failure;

pub const FAILURE_REASON_AUTH: &str = "auth";
pub const FAILURE_REASON_BILLING: &str = "billing";
pub const FAILURE_REASON_BILLING_UNVERIFIED: &str = "billing_unverified";
pub const FAILURE_REASON_RATE_LIMIT: &str = "rate_limit";
pub const FAILURE_REASON_USAGE_WINDOW: &str = "usage_window";
pub const FAILURE_REASON_MODEL_ENTITLEMENT: &str = "model_entitlement";
pub const FAILURE_REASON_UPSTREAM_RATE_LIMIT: &str = "upstream_rate_limit";
pub const FAILURE_REASON_OVERLOADED: &str = "overloaded";
pub const FAILURE_REASON_TIMEOUT: &str = "timeout";
pub const FAILURE_REASON_MODEL_NOT_FOUND: &str = "model_not_found";
pub const FAILURE_REASON_FORMAT_ERROR: &str = "format_error";
pub const FAILURE_REASON_SERVER_ERROR: &str = "server_error";
pub const FAILURE_REASON_UNKNOWN: &str = "unknown";

const ACCOUNT_WIDE_PLAN_WINDOWS: [&str; 2] = ["five_hour", "seven_day"];
const CODEX_ACCOUNT_MODEL_ENTITLEMENT_MARKER: &str =
    "model is not supported when using codex with a chatgpt account";
const XAI_SPENDING_LIMIT_CODE: &str = "personal-team-blocked:spending-limit";
const NOUS_USAGE_WINDOW_402_CODE: &str = "usage_window_and_credits_exhausted";

const BILLING_PATTERNS: &[&str] = &[
    "insufficient credits",
    "insufficient_quota",
    "insufficient balance",
    "credit balance",
    "credits exhausted",
    "credits have been exhausted",
    "requires available credits",
    "account balance is too low",
    "no usable credits",
    "top up your credits",
    "payment required",
    "billing hard limit",
    "exceeded your current quota",
    "account is deactivated",
    "plan does not include",
    "out of funds",
    "run out of funds",
    "balance_depleted",
    "insufficient funds",
    "can only afford",
    "budget limit exceeded",
    "hard billing limit",
    "model_not_supported_on_free_tier",
    "not available on the free tier",
    "isn't available on the free tier",
];

const QUOTA_WINDOW_PATTERNS: &[&str] = &[
    "tokens per day",
    "daily limit",
    "daily quota",
    "weekly usage limit",
    "weekly limit",
    "reached your session usage limit",
    "quota exceeded",
    "quota_exceeded",
    "upgrade for higher limits",
];

const ACCOUNT_WALL_PATTERNS: &[&str] = &[
    "key limit exceeded",
    "spending limit",
    "budget limit",
    "requires a subscription",
    "upgrade for access",
];

const USAGE_LIMIT_PATTERNS: &[&str] = &[
    "usage limit",
    "quota",
    "limit exceeded",
    "key limit exceeded",
];
const USAGE_LIMIT_TRANSIENT_SIGNALS: &[&str] = &[
    "try again",
    "retry",
    "resets at",
    "reset in",
    "resets in",
    "reset after",
    "available in",
    "wait",
    "requests remaining",
    "periodic",
    "window",
    "per minute",
    "per second",
];
const RATE_LIMIT_PATTERNS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "too many requests",
    "throttled",
    "requests per minute",
    "tokens per minute",
    "requests per day",
    "try again in",
    "please retry after",
    "resource exhausted",
    "resource_exhausted",
    "resource-exhausted",
    "rate increased too quickly",
    "throttlingexception",
    "too many concurrent requests",
    "servicequotaexceededexception",
    "throttling",
];
const OVERLOADED_PATTERNS: &[&str] = &[
    "overloaded",
    "temporarily overloaded",
    "service is temporarily overloaded",
    "service may be temporarily overloaded",
    "server is overloaded",
    "server overloaded",
    "server overload",
    "server_overload",
    "service overloaded",
    "service is overloaded",
    "upstream overloaded",
    "currently overloaded",
    "upstream model provider is temporarily unavailable",
    "at capacity",
    "over capacity",
];
const BILLING_CODES: &[&str] = &[
    "insufficient_quota",
    "billing_not_active",
    "payment_required",
    "insufficient_credits",
    "no_usable_credits",
    "balance_depleted",
    "model_not_supported_on_free_tier",
    "member_spend_cap_exceeded",
    "terminal_quota_exhausted",
    "personal-team-blocked:spending-limit",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "project_spend_limit_exceeded",
    "insufficient_credits_for_paid_model",
];
const ACCOUNT_GATES_MODEL_PATTERNS: &[&str] = &[
    "not available for your account",
    "not available for this account",
    "not entitled to",
    "your account does not have access to",
    "your plan does not include",
    "model is not supported when using codex with a chatgpt account",
];
const AUTH_400_PATTERNS: &[&str] = &[
    "invalid api key",
    "api_key_invalid",
    "incorrect api key",
    "invalid x-api-key",
    "invalid authentication",
];
const CONNECT_REFUSAL_PATTERNS: &[&str] = &[
    "connection refused",
    "failed to connect",
    "could not connect",
    "error sending request",
    "connection reset",
];

/// Normalized provider error context (`_normalize_error_context`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ErrorContext {
    pub reason: Option<String>,
    pub message: Option<String>,
    pub reset_at: Option<f64>,
    pub subscription_window: Option<String>,
    pub usage_window: bool,
}

fn regex(pattern: &'static str) -> Option<&'static Regex> {
    static CACHE: OnceLock<
        std::sync::Mutex<std::collections::HashMap<&'static str, &'static Regex>>,
    > = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = guard.get(pattern) {
        return Some(*found);
    }
    let Ok(compiled) = Regex::new(pattern) else {
        return None;
    };
    let leaked: &'static Regex = Box::leak(Box::new(compiled));
    guard.insert(pattern, leaked);
    Some(leaked)
}

/// Mask known secrets and credential-shaped substrings before error text reaches `auth.json`
/// (`redact_error_text` with a forced pattern pass).
pub fn redact_error_text(text: &str, known_secrets: &[&str]) -> String {
    let mut secrets: Vec<&str> = known_secrets
        .iter()
        .map(|secret| secret.trim())
        .filter(|secret| secret.len() >= 8)
        .collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut output = text.to_owned();
    for secret in secrets {
        output = output.replace(secret, "***");
    }
    for pattern in [
        r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{8,}",
        r"(?i)\bsk-[A-Za-z0-9_-]{8,}",
        r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
        r"(?i)\b(xox[baprs]-|ghp_|hf_)[A-Za-z0-9_-]{8,}",
        r#"(?i)\b(api[_-]?key|token|secret)\s*[:=]\s*[^\s,;"']{8,}"#,
    ] {
        if let Some(regex) = regex(pattern) {
            output = regex.replace_all(&output, "***").into_owned();
        }
    }
    output
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn parse_timestamp_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => {
            let raw = number.as_f64()?;
            if !raw.is_finite() || raw <= 0.0 {
                return None;
            }
            Some(if raw > 100_000_000_000.0 {
                raw / 1000.0
            } else {
                raw
            })
        }
        Value::String(text) => {
            let text = text.trim();
            if let Ok(number) = text.parse::<f64>() {
                if !number.is_finite() || number <= 0.0 {
                    return None;
                }
                return Some(if number > 100_000_000_000.0 {
                    number / 1000.0
                } else {
                    number
                });
            }
            chrono::DateTime::parse_from_rfc3339(&text.replace(' ', "T"))
                .ok()
                .map(|at| at.timestamp_millis() as f64 / 1000.0)
        }
        _ => None,
    }
}

fn parse_duration_value(value: &Value) -> Option<f64> {
    let parse_text = |text: &str| -> Option<f64> {
        let text = text.trim().to_ascii_lowercase();
        if text.is_empty() {
            return None;
        }
        if let Ok(seconds) = text.parse::<f64>() {
            return (seconds.is_finite() && seconds > 0.0).then_some(seconds);
        }
        parse_duration_text(&text)
    };
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0),
        Value::String(text) => parse_text(text),
        _ => None,
    }
}

fn parse_duration_text(text: &str) -> Option<f64> {
    let text = text.trim().to_ascii_lowercase();
    if let Ok(seconds) = text.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.0).then_some(seconds);
    }
    // Provider headers/messages: `5m`, `1h30m`, `6m0s`, `500ms`, `2 minutes`.
    let mut total = 0.0;
    let mut matched = false;
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        while index < chars.len() && (chars[index].is_whitespace() || chars[index] == ',') {
            index += 1;
        }
        let start = index;
        while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
            index += 1;
        }
        if index == start {
            return None;
        }
        let number: String = chars[start..index].iter().collect();
        let value: f64 = number.parse().ok()?;
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        let unit_start = index;
        while index < chars.len() && chars[index].is_ascii_alphabetic() {
            index += 1;
        }
        let unit: String = chars[unit_start..index].iter().collect();
        let multiplier = match unit.as_str() {
            "ms" | "millisecond" | "milliseconds" => 0.001,
            "" | "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            "d" | "day" | "days" => 86_400.0,
            _ => return None,
        };
        total += value * multiplier;
        matched = true;
    }
    (matched && total.is_finite() && total > 0.0).then_some(total)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find_map(|(key, value)| {
        key.eq_ignore_ascii_case(name)
            .then_some(value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn parse_retry_after_header(value: &str, now: f64) -> Option<f64> {
    if let Some(seconds) = parse_duration_text(value) {
        return Some(now + seconds);
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|at| at.timestamp_millis() as f64 / 1000.0)
        .filter(|at| *at > now)
}

fn parse_reset_from_object(object: &serde_json::Map<String, Value>, now: f64) -> Option<f64> {
    for key in ["resets_at", "reset_at", "retry_until"] {
        if let Some(value) = object.get(key)
            && let Some(parsed) = parse_timestamp_value(value)
        {
            return Some(parsed);
        }
    }
    for key in ["resets_in_seconds", "retry_after", "retry_after_seconds"] {
        if let Some(value) = object.get(key)
            && let Some(seconds) = parse_duration_value(value)
        {
            return Some(now + seconds);
        }
    }
    if let Some(value) = object.get("retry_after_ms")
        && let Some(ms) = parse_duration_value(value)
    {
        return Some(now + ms / 1000.0);
    }
    None
}

fn message_delay(message: &str, now: f64) -> Option<f64> {
    for pattern in [
        r"(?i)(?:try again|retry|available|back) in\s+(\d+(?:\.\d+)?\s*(?:milliseconds?|ms|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d))",
        r"(?i)(?:resets?|reset)\s+(?:at|in)\s+(\d+(?:\.\d+)?\s*(?:milliseconds?|ms|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d))",
        r"(?i)retry[\s-]*after\s+(\d+(?:\.\d+)?\s*(?:milliseconds?|ms|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d))",
    ] {
        if let Some(regex) = regex(pattern)
            && let Some(captures) = regex.captures(message)
            && let Some(text) = captures.get(1)
            && let Some(seconds) = parse_duration_text(text.as_str())
        {
            return Some(now + seconds);
        }
    }
    // "try again in 5" is seconds for common proxies.
    if let Some(regex) = regex(r"(?i)try again in\s+(\d+(?:\.\d+)?)\s*(?:$|[.,;])")
        && let Some(captures) = regex.captures(message)
        && let Some(text) = captures.get(1)
        && let Ok(seconds) = text.as_str().parse::<f64>()
    {
        return Some(now + seconds);
    }
    None
}

/// Normalize error context from a provider response body + headers (`_normalize_error_context`).
pub fn normalize_error_context(
    body: &Value,
    headers: &[(String, String)],
    known_secrets: &[&str],
    now: f64,
) -> ErrorContext {
    let mut context = ErrorContext::default();
    let mut reset_at = None;
    if let Some(object) = body.as_object() {
        let error_object = object.get("error").and_then(Value::as_object);
        let error_string = object.get("error").and_then(Value::as_str);
        let mut code = error_object
            .and_then(|error| text_of(&Value::Object(error.clone()), "code"))
            .or_else(|| {
                error_object.and_then(|error| text_of(&Value::Object(error.clone()), "type"))
            })
            .or_else(|| text_of(body, "code"))
            .or_else(|| text_of(body, "type"));
        if code.is_none()
            && let Some(error_string) = error_string
        {
            code = Some(error_string.trim().to_owned());
        }
        context.reason = code.clone();
        let message = error_object
            .and_then(|error| text_of(&Value::Object(error.clone()), "message"))
            .or_else(|| text_of(body, "message"))
            .or_else(|| text_of(body, "detail"))
            .or_else(|| text_of(body, "error_description"))
            .or_else(|| error_string.map(str::trim).map(str::to_owned));
        if let Some(message) = message {
            context.message = Some(redact_error_text(&message, known_secrets));
        }
        reset_at = error_object.and_then(|error| parse_reset_from_object(error, now));
        if reset_at.is_none() {
            reset_at = parse_reset_from_object(object, now);
        }
    } else if let Some(text) = body.as_str() {
        let text = text.trim();
        if !text.is_empty() {
            context.message = Some(redact_error_text(text, known_secrets));
        }
    }
    // Anthropic subscription plan-window headers.
    let unified_status = header(headers, "anthropic-ratelimit-unified-status");
    let claim = header(headers, "anthropic-ratelimit-unified-representative-claim");
    if unified_status.is_some_and(|status| status.eq_ignore_ascii_case("rejected"))
        && let Some(claim) = claim
    {
        context.subscription_window = Some(claim.to_ascii_lowercase());
    }
    if let Some(reset) = header(headers, "anthropic-ratelimit-unified-reset") {
        let parsed = if let Ok(seconds) = reset.parse::<f64>() {
            Some(if seconds > 100_000_000_000.0 {
                seconds / 1000.0
            } else {
                seconds
            })
        } else {
            chrono::DateTime::parse_from_rfc3339(&reset.replace(' ', "T"))
                .ok()
                .map(|at| at.timestamp_millis() as f64 / 1000.0)
        };
        if let Some(parsed) = parsed.filter(|parsed| *parsed > now)
            && let Some(window) = context.subscription_window.as_deref()
        {
            let account_wide = ACCOUNT_WIDE_PLAN_WINDOWS.contains(&window);
            if account_wide || reset_at.is_none() {
                reset_at = Some(parsed);
            }
        }
    }
    if reset_at.is_none()
        && let Some(retry_after) = header(headers, "retry-after")
    {
        reset_at = parse_retry_after_header(retry_after, now);
    }
    if reset_at.is_none()
        && let Some(limit_reset) = header(headers, "x-ratelimit-reset")
    {
        reset_at = parse_duration_text(limit_reset)
            .map(|seconds| now + seconds)
            .or_else(|| parse_retry_after_header(limit_reset, now));
    }
    if reset_at.is_none()
        && let Some(message) = context.message.as_deref()
    {
        reset_at = message_delay(message, now);
    }
    context.reset_at = reset_at;
    context
}

fn contains_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| text.contains(pattern))
}

fn is_billing_pattern(message: &str) -> bool {
    contains_any(message, BILLING_PATTERNS)
        || contains_any(message, QUOTA_WINDOW_PATTERNS)
        || contains_any(message, ACCOUNT_WALL_PATTERNS)
}

fn is_billing_code(code: &str) -> bool {
    BILLING_CODES.contains(&code)
}

fn has_transient_signal(
    message: &str,
    context: &ErrorContext,
    headers: &[(String, String)],
) -> bool {
    contains_any(message, USAGE_LIMIT_TRANSIENT_SIGNALS)
        || context.reset_at.is_some()
        || header(headers, "retry-after").is_some()
        || header(headers, "x-ratelimit-reset").is_some()
}

fn account_window_spent(context: &ErrorContext) -> bool {
    context
        .subscription_window
        .as_deref()
        .is_some_and(|window| ACCOUNT_WIDE_PLAN_WINDOWS.contains(&window))
}

fn failure(
    reason: &'static str,
    context: ErrorContext,
    status: Option<u16>,
    modeled: Option<String>,
    model_scoped: bool,
) -> Failure {
    Failure {
        status,
        reason: context.reason.clone(),
        message: context.message.clone(),
        reset_at: context.reset_at,
        dead: false,
        failure_reason: Some(reason.to_owned()),
        model: modeled,
        model_scoped,
    }
}

fn scoped_by_model(model: Option<&str>, allowed: bool) -> (Option<String>, bool) {
    let model = model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    let scoped = allowed && model.is_some();
    (model, scoped)
}

/// Whether a classifier verdict rotates/benches the credential in the pool.
pub fn should_rotate_reason(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some(
            FAILURE_REASON_AUTH
                | "auth_permanent"
                | FAILURE_REASON_BILLING
                | FAILURE_REASON_BILLING_UNVERIFIED
                | FAILURE_REASON_RATE_LIMIT
                | FAILURE_REASON_USAGE_WINDOW
                | FAILURE_REASON_MODEL_ENTITLEMENT
        )
    )
}

/// Injectable plugin hook for upstream `transform_api_error_classification`.
///
/// Implementations receive the failed-call payload before the built-in classifier and return
/// the first valid override object (`{"reason": <FailoverReason>, ...}`) or `None`.
#[async_trait]
pub trait ErrorClassificationHook: Send + Sync {
    async fn classify(&self, payload: Value) -> Option<Value>;
}

/// Convert one validated plugin override into a pool [`Failure`]. The reason has already been
/// checked against upstream `FailoverReason` names and the message/context bounded.
fn failure_from_override(
    verdict: &Value,
    status: Option<u16>,
    context: ErrorContext,
    model: Option<&str>,
) -> Failure {
    let reason = verdict
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .trim()
        .to_ascii_lowercase();
    let message = verdict
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .or(context.message.clone());
    Failure {
        status,
        reason: context.reason.clone(),
        message,
        reset_at: context.reset_at,
        dead: false,
        failure_reason: Some(reason),
        model: model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned),
        model_scoped: false,
    }
}

fn error_type_of(body: &Value) -> String {
    body.get("error")
        .and_then(|error| {
            error
                .get("type")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
        })
        .or_else(|| body.get("type").and_then(Value::as_str))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Classify one failed provider response, consulting the optional plugin hook first
/// (run-all-then-pick-first upstream `get_plugin_error_classification`). Any invalid or missing
/// hook result falls through to [`classify_failure`].
#[allow(clippy::too_many_arguments)]
pub async fn classify_failure_with_hook(
    hook: Option<&dyn ErrorClassificationHook>,
    status: Option<u16>,
    body: &str,
    headers: &[(String, String)],
    provider: Option<&str>,
    model: Option<&str>,
    now: f64,
    known_secrets: &[&str],
) -> Failure {
    if let Some(hook) = hook {
        let json: Option<Value> = serde_json::from_str(body).ok();
        let body_value = json.unwrap_or_else(|| Value::String(body.trim().to_owned()));
        let context = normalize_error_context(&body_value, headers, known_secrets, now);
        let error_body = body_value.as_object().map(|_| &body_value);
        let payload = hermes_runtime::native_hooks::build_error_classification_payload(
            provider.unwrap_or_default(),
            model.unwrap_or_default(),
            status,
            &error_type_of(&body_value),
            context.reason.as_deref().unwrap_or_default(),
            context.message.as_deref().unwrap_or(body),
            error_body,
            0,
            0,
            0,
        );
        if let Some(raw) = hook.classify(payload).await
            && let Some(verdict) =
                hermes_runtime::native_hooks::error_classification_override(&[raw])
        {
            return failure_from_override(&verdict, status, context, model);
        }
    }
    classify_failure(status, body, headers, provider, model, now, known_secrets)
}

/// Classify one failed provider response into a pool [`Failure`].
pub fn classify_failure(
    status: Option<u16>,
    body: &str,
    headers: &[(String, String)],
    provider: Option<&str>,
    model: Option<&str>,
    now: f64,
    known_secrets: &[&str],
) -> Failure {
    let json: Option<Value> = serde_json::from_str(body).ok();
    let body_value = json.unwrap_or_else(|| Value::String(body.trim().to_owned()));
    let context = normalize_error_context(&body_value, headers, known_secrets, now);
    let raw_message = context.message.clone().unwrap_or_default();
    let message = redact_error_text(&raw_message, known_secrets);
    let mut context = context;
    context.message = (!message.is_empty()).then(|| message.clone());
    let lower_message = message.to_ascii_lowercase();
    let code = context
        .reason
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let provider_lower = provider.unwrap_or("").trim().to_ascii_lowercase();
    match status {
        Some(400) => {
            if lower_message.contains(CODEX_ACCOUNT_MODEL_ENTITLEMENT_MARKER)
                || contains_any(&lower_message, ACCOUNT_GATES_MODEL_PATTERNS)
            {
                let (modeled, scoped) = scoped_by_model(model, true);
                return failure(
                    FAILURE_REASON_MODEL_ENTITLEMENT,
                    context,
                    status,
                    modeled,
                    scoped,
                );
            }
            if contains_any(&lower_message, AUTH_400_PATTERNS) {
                return failure(FAILURE_REASON_AUTH, context, status, None, false);
            }
            failure(FAILURE_REASON_FORMAT_ERROR, context, status, None, false)
        }
        Some(401) => {
            if contains_any(&lower_message, CONNECT_REFUSAL_PATTERNS) {
                return failure(FAILURE_REASON_TIMEOUT, context, status, None, false);
            }
            failure(FAILURE_REASON_AUTH, context, status, None, false)
        }
        Some(402) => {
            if code == NOUS_USAGE_WINDOW_402_CODE {
                let (modeled, scoped) = scoped_by_model(model, true);
                return failure(
                    FAILURE_REASON_USAGE_WINDOW,
                    context,
                    status,
                    modeled,
                    scoped,
                );
            }
            if is_billing_code(&code) {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            let transient = contains_any(&lower_message, USAGE_LIMIT_PATTERNS)
                && has_transient_signal(&lower_message, &context, headers);
            let reason = if transient {
                FAILURE_REASON_RATE_LIMIT
            } else {
                FAILURE_REASON_BILLING
            };
            failure(reason, context, status, None, false)
        }
        Some(403) => {
            let xai_spend = matches!(provider_lower.as_str(), "xai-oauth" | "xai")
                && code == XAI_SPENDING_LIMIT_CODE;
            if xai_spend {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            if is_billing_code(&code) || is_billing_pattern(&lower_message) {
                let unverified = lower_message.contains("out of extra usage")
                    && BILLING_PATTERNS
                        .iter()
                        .filter(|pattern| **pattern != "out of extra usage")
                        .all(|pattern| !lower_message.contains(pattern))
                    && !contains_any(&lower_message, QUOTA_WINDOW_PATTERNS)
                    && !contains_any(&lower_message, ACCOUNT_WALL_PATTERNS);
                let reason = if unverified {
                    FAILURE_REASON_BILLING_UNVERIFIED
                } else {
                    FAILURE_REASON_BILLING
                };
                return failure(reason, context, status, None, false);
            }
            if let Some(reset_at) = context.reset_at
                && lower_message.contains("rate limit")
            {
                context.reset_at = Some(reset_at);
                return failure(FAILURE_REASON_RATE_LIMIT, context, status, None, false);
            }
            failure(FAILURE_REASON_AUTH, context, status, None, false)
        }
        Some(404) => {
            if is_billing_code(&code) {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            failure(FAILURE_REASON_MODEL_NOT_FOUND, context, status, None, false)
        }
        Some(429) => {
            if is_billing_code(&code) {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            if provider_lower == "opencode-go" && lower_message.contains("upstream request failed")
            {
                return failure(
                    FAILURE_REASON_UPSTREAM_RATE_LIMIT,
                    context,
                    status,
                    None,
                    false,
                );
            }
            if contains_any(&lower_message, OVERLOADED_PATTERNS) {
                return failure(FAILURE_REASON_OVERLOADED, context, status, None, false);
            }
            let transient = has_transient_signal(&lower_message, &context, headers);
            if !transient && contains_any(&lower_message, QUOTA_WINDOW_PATTERNS) {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            let quota_wall = code == "usage_limit_reached"
                || contains_any(
                    &lower_message,
                    &[
                        "usage_limit_reached",
                        "usage limit",
                        "quota",
                        "limit exceeded",
                        "key limit exceeded",
                    ],
                )
                || is_billing_pattern(&lower_message);
            let explicit_rate_limit = contains_any(&lower_message, RATE_LIMIT_PATTERNS);
            if quota_wall && !explicit_rate_limit && !transient {
                return failure(FAILURE_REASON_BILLING, context, status, None, false);
            }
            // Anthropic generic 429s are per-model unless a plan window is account-wide; for other
            // providers 429s bench the credential as a whole.
            let model_scoped = provider_lower == "anthropic" && !account_window_spent(&context);
            let (modeled, scoped) = scoped_by_model(model, model_scoped);
            failure(FAILURE_REASON_RATE_LIMIT, context, status, modeled, scoped)
        }
        Some(408) => failure(FAILURE_REASON_TIMEOUT, context, status, None, false),
        Some(413) => failure("payload_too_large", context, status, None, false),
        Some(500 | 502) => failure(FAILURE_REASON_SERVER_ERROR, context, status, None, false),
        Some(503 | 529) => failure(FAILURE_REASON_OVERLOADED, context, status, None, false),
        Some(400..=499) => failure(FAILURE_REASON_FORMAT_ERROR, context, status, None, false),
        Some(500..=599) => failure(FAILURE_REASON_SERVER_ERROR, context, status, None, false),
        _ => {
            if lower_message.contains(CODEX_ACCOUNT_MODEL_ENTITLEMENT_MARKER)
                || contains_any(&lower_message, ACCOUNT_GATES_MODEL_PATTERNS)
            {
                let (modeled, scoped) = scoped_by_model(model, true);
                return failure(
                    FAILURE_REASON_MODEL_ENTITLEMENT,
                    context,
                    status,
                    modeled,
                    scoped,
                );
            }
            if is_billing_code(&code) || is_billing_pattern(&lower_message) {
                let reason = if lower_message.contains("out of extra usage") {
                    FAILURE_REASON_BILLING_UNVERIFIED
                } else {
                    FAILURE_REASON_BILLING
                };
                return failure(reason, context, status, None, false);
            }
            if contains_any(&lower_message, OVERLOADED_PATTERNS) {
                return failure(FAILURE_REASON_OVERLOADED, context, status, None, false);
            }
            failure(FAILURE_REASON_UNKNOWN, context, status, None, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn billing_bodies_403_rotates_whole_credential() {
        let failure = classify_failure(
            Some(403),
            &json!({"error": {"message": "Budget limit exceeded (monthly limit)"}}).to_string(),
            &[],
            Some("openrouter"),
            Some("m"),
            1000.0,
            &[],
        );
        assert_eq!(failure.failure_reason.as_deref(), Some("billing"));
        assert!(should_rotate_reason(failure.failure_reason.as_deref()));
        assert!(!failure.model_scoped);

        let xai = classify_failure(
            Some(403),
            &json!({"error": {"code": "personal-team-blocked:spending-limit", "message": "out of funds"}}).to_string(),
            &[],
            Some("xai-oauth"),
            Some("grok"),
            1000.0,
            &[],
        );
        assert_eq!(xai.failure_reason.as_deref(), Some("billing"));
    }

    #[test]
    fn unverified_billing_gets_the_short_bench() {
        let mut credential = super::super::Credential::api_key("l".into(), "k".into(), None);
        credential.last_status = Some(super::super::STATUS_EXHAUSTED.to_owned());
        credential.last_status_at = Some(1000.0);
        credential.last_error_code = Some(403);
        credential
            .extra
            .insert("failure_reason".into(), json!("billing_unverified"));
        // Billing unverified always uses the 60s bench, even as a sole credential/non-402.
        assert_eq!(credential.exhausted_until(false), Some(1060.0));
        credential.last_error_code = Some(402);
        assert_eq!(credential.exhausted_until(false), Some(1000.0 + 3600.0));
    }

    #[test]
    fn anthropic_429_is_model_scoped_but_account_plan_window_is_not() {
        let failure = classify_failure(
            Some(429),
            &json!({"error": {"type": "rate_limit_error", "message": "Rate limit exceeded"}})
                .to_string(),
            &[],
            Some("anthropic"),
            Some("claude-sonnet-4-6"),
            1000.0,
            &[],
        );
        assert_eq!(failure.failure_reason.as_deref(), Some("rate_limit"));
        assert!(failure.model_scoped);
        assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-6"));

        let account = classify_failure(
            Some(429),
            &json!({"error": {"message": "usage limit reached"}}).to_string(),
            &headers(&[
                ("anthropic-ratelimit-unified-status", "rejected"),
                (
                    "anthropic-ratelimit-unified-representative-claim",
                    "five_hour",
                ),
                ("anthropic-ratelimit-unified-reset", "4600"),
            ]),
            Some("anthropic"),
            Some("claude-sonnet-4-6"),
            1000.0,
            &[],
        );
        assert!(!account.model_scoped);
        assert_eq!(account.reset_at, Some(4600.0));
    }

    #[test]
    fn model_entitlement_400_and_nous_usage_window_402_are_model_scoped() {
        let codex = classify_failure(
            Some(400),
            &json!({"error": {"message": "Model is not supported when using Codex with a ChatGPT account."}}).to_string(),
            &[],
            Some("openai-codex"),
            Some("gpt-5.3-codex-spark"),
            1000.0,
            &[],
        );
        assert_eq!(codex.failure_reason.as_deref(), Some("model_entitlement"));
        assert!(codex.model_scoped);

        let nous = classify_failure(
            Some(402),
            &json!({"error": {"code": "usage_window_and_credits_exhausted", "message": "usage limit reached"}}).to_string(),
            &[],
            Some("nous"),
            Some("hermes-4"),
            1000.0,
            &[],
        );
        assert_eq!(nous.failure_reason.as_deref(), Some("usage_window"));
        assert!(nous.model_scoped);
    }

    #[test]
    fn provider_specific_429_and_overload_do_not_rotate_the_key() {
        let go = classify_failure(
            Some(429),
            &json!({"error": {"message": "Upstream request failed"}}).to_string(),
            &[],
            Some("opencode-go"),
            Some("glm-5"),
            1000.0,
            &[],
        );
        assert_eq!(go.failure_reason.as_deref(), Some("upstream_rate_limit"));
        assert!(!should_rotate_reason(go.failure_reason.as_deref()));

        let zai = classify_failure(
            Some(429),
            &json!({"error": {"message": "service is temporarily overloaded"}}).to_string(),
            &[],
            Some("zai"),
            Some("glm-5.2"),
            1000.0,
            &[],
        );
        assert_eq!(zai.failure_reason.as_deref(), Some("overloaded"));
        assert!(!should_rotate_reason(zai.failure_reason.as_deref()));
    }

    #[test]
    fn reset_window_comes_from_body_headers_or_message() {
        let body = classify_failure(
            Some(429),
            &json!({"error": {"message": "Rate limit exceeded", "resets_in_seconds": 7}})
                .to_string(),
            &[],
            Some("openrouter"),
            Some("m"),
            1000.0,
            &[],
        );
        assert_eq!(body.reset_at, Some(1007.0));

        let header_reset = classify_failure(
            Some(429),
            "{\"error\":{\"message\":\"too many requests\"}}",
            &headers(&[("Retry-After", "90")]),
            Some("anthropic"),
            Some("claude"),
            1000.0,
            &[],
        );
        assert_eq!(header_reset.reset_at, Some(1090.0));

        let message_reset = classify_failure(
            Some(429),
            "{\"error\":{\"message\":\"Rate limit exceeded. Try again in 2 minutes.\"}}",
            &[],
            Some("deepseek"),
            Some("m"),
            1000.0,
            &[],
        );
        assert_eq!(message_reset.reset_at, Some(1120.0));
    }

    #[test]
    fn error_text_redacts_known_and_shaped_secrets() {
        let redacted = redact_error_text(
            "Invalid API key: sk-live-secret123456 and Bearer abcdefghijklmnop and my-own-secret-value",
            &["my-own-secret-value"],
        );
        assert!(!redacted.contains("sk-live-secret123456"), "{redacted}");
        assert!(!redacted.contains("abcdefghijklmnop"), "{redacted}");
        assert!(!redacted.contains("my-own-secret-value"), "{redacted}");
    }
}
