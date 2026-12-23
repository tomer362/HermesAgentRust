//! Unconditional redaction applied to monitoring data before egress.
//!
//! Every string that leaves the monitoring plane passes through [`redact_for_export`]: secrets
//! first (bearer/header credentials, vendor key prefixes, secret-looking assignments and URL query
//! credentials, PEM blocks), then PII shapes (email, UUID, phone). There are no modes or knobs.
//! Redaction fails closed: a failure returns [`REDACTION_UNAVAILABLE`] rather than the raw text.

use std::sync::LazyLock;

use regex::{Captures, Regex};

pub const REDACTION_UNAVAILABLE: &str = "[redaction-unavailable]";
pub const EMPTY_REDACTION: &str = "[redacted]";

struct Patterns {
    auth_header: Regex,
    bearer: Regex,
    secret_assignment: Regex,
    query_credential: Regex,
    vendor_keys: Regex,
    private_key: Regex,
    email: Regex,
    uuid: Regex,
    phone: Regex,
}

fn compiled(patterns: &[(&str, &str)]) -> Option<Vec<Regex>> {
    patterns
        .iter()
        .map(|(_, pattern)| Regex::new(pattern).ok())
        .collect()
}

fn patterns() -> Option<&'static Patterns> {
    static PATTERNS: LazyLock<Option<Patterns>> = LazyLock::new(|| {
        let compiled = compiled(&[
            (
                "auth_header",
                r"(?i)((?:proxy-)?authorization\s*[:=]\s*|x-api-key\s*[:=]\s*|api-key\s*[:=]\s*)(?:bearer\s+)?[^\s,;]+",
            ),
            ("bearer", r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{6,}"),
            (
                "secret_assignment",
                r#"(?i)((?:api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|id[_-]?token|client[_-]?secret|secret|password|passwd|credential|cookie)[A-Za-z0-9_-]*\s*[=:]\s*["']?)([^\s"',;&]+)"#,
            ),
            (
                "query_credential",
                r"(?i)([?&](?:api[_-]?key|apikey|access_token|refresh_token|id_token|token|key|secret|password|signature|code|sig)=)([^&\s#]+)",
            ),
            (
                "vendor_keys",
                r"\b(?:sk-[A-Za-z0-9_-](?:\.?[A-Za-z0-9_-]){9,}|ctx7sk-[A-Za-z0-9_-]{10,}|gh[pousr]_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{10,}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[A-Za-z0-9_-]{30,}|AKIA[A-Z0-9]{16}|xai-[A-Za-z0-9]{20,}|gsk_[A-Za-z0-9]{10,}|pplx-[A-Za-z0-9]{10,}|hf_[A-Za-z0-9]{10,}|npm_[A-Za-z0-9]{10,}|pypi-[A-Za-z0-9_-]{10,}|sk_live_[A-Za-z0-9]{10,}|sk_test_[A-Za-z0-9]{10,}|fw_[A-Za-z0-9]{20,}|glpat-[A-Za-z0-9_-]{10,})",
            ),
            (
                "private_key",
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            ),
            ("email", r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}"),
            (
                "uuid",
                r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
            ),
            (
                "phone",
                r"(^|[^0-9A-Za-z])((?:\+?\d{1,3}[\s.\-]?)?(?:\(\d{2,4}\)[\s.\-]?)?\d{3}[\s.\-]?\d{3,4}(?:[\s.\-]?\d{2,4})?)([^0-9A-Za-z]|$)",
            ),
        ])?;
        let mut into_iter = compiled.into_iter();
        Some(Patterns {
            auth_header: into_iter.next()?,
            bearer: into_iter.next()?,
            secret_assignment: into_iter.next()?,
            query_credential: into_iter.next()?,
            vendor_keys: into_iter.next()?,
            private_key: into_iter.next()?,
            email: into_iter.next()?,
            uuid: into_iter.next()?,
            phone: into_iter.next()?,
        })
    });
    PATTERNS.as_ref()
}

fn replace_second_group(
    regex: &Regex,
    text: &str,
    replacement: &str,
    prefix_group: bool,
) -> String {
    regex
        .replace_all(text, |caps: &Captures<'_>| {
            if prefix_group {
                format!("{}{replacement}", caps.get(1).map_or("", |m| m.as_str()))
            } else {
                replacement.to_owned()
            }
        })
        .into_owned()
}

fn redact_inner(text: &str) -> Option<String> {
    let patterns = patterns()?;
    let mut out = patterns
        .auth_header
        .replace_all(text, |caps: &Captures<'_>| {
            format!("{}[redacted]", caps.get(1).map_or("", |m| m.as_str()))
        })
        .into_owned();
    out = patterns
        .bearer
        .replace_all(&out, "Bearer [redacted]")
        .into_owned();
    out = replace_second_group(&patterns.secret_assignment, &out, "[redacted]", true);
    out = replace_second_group(&patterns.query_credential, &out, "[redacted]", true);
    out = patterns
        .vendor_keys
        .replace_all(&out, "[redacted]")
        .into_owned();
    out = patterns
        .private_key
        .replace_all(&out, "[redacted]")
        .into_owned();
    out = patterns.email.replace_all(&out, "[email]").into_owned();
    out = patterns.uuid.replace_all(&out, "[id]").into_owned();
    out = patterns
        .phone
        .replace_all(&out, |caps: &Captures<'_>| {
            format!(
                "{}[phone]{}",
                caps.get(1).map_or("", |m| m.as_str()),
                caps.get(3).map_or("", |m| m.as_str())
            )
        })
        .into_owned();
    Some(out)
}

/// Scrub a string for egress: secrets, then PII. Unconditional; fails closed with
/// [`REDACTION_UNAVAILABLE`] when a pattern could not be compiled or redaction panicked.
pub fn redact_for_export(text: Option<&str>) -> Option<String> {
    let text = text?;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| redact_inner(text))) {
        Ok(Some(redacted)) => Some(redacted),
        Ok(None) | Err(_) => Some(REDACTION_UNAVAILABLE.to_owned()),
    }
}

/// Redact and length-bound one exported value. Empty results become `empty`; a failed redaction
/// returns `unavailable` and never the raw input.
pub fn redact_bounded(raw: &str, limit: usize) -> String {
    let redacted = redact_for_export(Some(raw)).unwrap_or_else(|| REDACTION_UNAVAILABLE.to_owned());
    if redacted == REDACTION_UNAVAILABLE {
        return REDACTION_UNAVAILABLE.to_owned();
    }
    let redacted = if redacted.is_empty() {
        EMPTY_REDACTION.to_owned()
    } else {
        redacted
    };
    redacted.chars().take(limit).collect()
}

/// Redact a scalar JSON value; non-strings are stringified first.
pub fn redact_scalar(value: &serde_json::Value, limit: usize) -> String {
    let raw = match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    redact_bounded(&raw, limit)
}

/// Explicit hook used by tests to exercise the fail-closed path without a broken regex engine.
#[doc(hidden)]
pub fn redact_or_unavailable(text: &str, available: bool) -> String {
    if !available {
        return REDACTION_UNAVAILABLE.to_owned();
    }
    redact_for_export(Some(text)).unwrap_or_else(|| REDACTION_UNAVAILABLE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_key() -> String {
        format!("sk-ant-api03-{}", "A".repeat(24))
    }

    #[test]
    fn secret_keys_headers_and_query_credentials_are_stripped() {
        let key = fake_key();
        let redacted = redact_for_export(Some(&format!(
            "calling with key {key} Authorization: Bearer abc.def-ghi_jkl"
        )))
        .unwrap();
        assert!(!redacted.contains(&key), "{redacted}");
        assert!(!redacted.contains("abc.def-ghi_jkl"), "{redacted}");
        assert!(redacted.contains("calling with key"), "{redacted}");

        let query_key = format!("Zo4{}", "Ab8RN6Jx2kq9Zs0VwT4yLm3PbQe7HcUfGdA1nX5oIr");
        let redacted = redact_for_export(Some(&format!(
            "GET https://x.example/y?api_key={query_key}&page=2 failed"
        )))
        .unwrap();
        assert!(!redacted.contains(&query_key), "{redacted}");
        assert!(redacted.contains("page=2"), "{redacted}");
    }

    #[test]
    fn pii_is_scrubbed_while_structure_survives() {
        let redacted = redact_for_export(Some(
            "platform.slack entered fatal after auth_failed for alice@example.com id 123e4567-e89b-12d3-a456-426614174000",
        ))
        .unwrap();
        assert!(redacted.contains("platform.slack"), "{redacted}");
        assert!(redacted.contains("auth_failed"), "{redacted}");
        assert!(!redacted.contains("alice@example.com"), "{redacted}");
        assert!(
            !redacted.contains("123e4567-e89b-12d3-a456-426614174000"),
            "{redacted}"
        );
        assert!(redacted.contains("[email]"), "{redacted}");
        assert!(redacted.contains("[id]"), "{redacted}");
    }

    #[test]
    fn bounded_redaction_caps_length_and_fails_closed() {
        let long = format!("error {} {}", "x".repeat(600), fake_key());
        let bounded = redact_bounded(&long, 64);
        assert!(bounded.chars().count() <= 64, "{bounded}");
        assert!(!bounded.contains("sk-ant"), "{bounded}");
        assert_eq!(redact_bounded("", 10), EMPTY_REDACTION);
        assert_eq!(
            redact_or_unavailable("secret", false),
            REDACTION_UNAVAILABLE
        );
    }

    #[test]
    fn phone_shaped_values_are_replaced_without_eating_boundaries() {
        let redacted = redact_for_export(Some("call +1 415-555-0100 now")).unwrap();
        assert!(redacted.contains("[phone]"), "{redacted}");
        assert!(redacted.starts_with("call "), "{redacted}");
        assert!(redacted.ends_with(" now"), "{redacted}");
    }
}
