//! Shared redaction/bounding helpers for dashboard diagnostics, logs, debug and action output.
//!
//! Every dashboard text surface (logs viewer, action logs, debug info, egress text) passes
//! through the same forced redaction policy used by the CLI logging/debug paths, plus a bounded
//! character truncation so a single line cannot bloat a JSON response.

use hermes_tools::redact::{redact_log_urls, redact_sensitive_text};

const TRUNCATION_SUFFIX: &str = "...[truncated]";

/// Redact secrets and credential-bearing URLs from free-form log/action text.
pub(super) fn redact_text(text: &str) -> String {
    redact_log_urls(&redact_sensitive_text(text, true))
}

/// Bound a line to `max_chars` characters (including the truncation marker).
pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(TRUNCATION_SUFFIX.len());
    let mut bounded: String = text.chars().take(keep).collect();
    bounded.push_str(TRUNCATION_SUFFIX);
    bounded
}

/// Redact and bound one text line.
pub(super) fn redact_bounded_line(text: &str, max_chars: usize) -> String {
    truncate_chars(&redact_text(text), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_bounds_long_lines() {
        let secret = "sk-De2fDe2fDe2fDe2fDe2fDe2f";
        let text = format!("GET https://example.test/?token={secret} failed");
        let redacted = redact_text(&text);
        assert!(!redacted.contains(secret), "{redacted}");
        let long = "x".repeat(200);
        let bounded = truncate_chars(&long, 40);
        assert_eq!(bounded.chars().count(), 40);
        assert!(bounded.ends_with(TRUNCATION_SUFFIX));
    }
}
