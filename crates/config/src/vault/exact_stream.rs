//! Exact-value stream scrubber for output that is retained chunk by chunk and cut head/tail
//! (upstream `agent/redaction/exact_stream.py`).
//!
//! The exact-value registries match a whole value. A consumer that keeps only a head and tail of
//! some output (the exec output collector, a background process rolling buffer, or a tool result
//! truncation) would cut a value in two before the result-time scrub runs, and a fragment no
//! longer matches anything. The stream form sees a value split across chunks whole by holding back
//! the stream's end while it could still be the start of a value, until the next chunk or
//! [`ExactValueStreamScrubber::flush`] arrives.

use super::{
    REDACTED_VAULT_VALUE, active_redaction_scope, all_registered_values, replace_values,
    scoped_values,
};

/// Feed chunks in order; every registered value of the profile it was built in leaves masked,
/// even one that straddles two chunks. The scope is bound at construction so chunks fed from a
/// drain thread use the spawning profile's registry rather than whatever is active on that thread.
#[derive(Clone, Debug)]
pub struct ExactValueStreamScrubber {
    scope: Option<String>,
    carry: String,
}

impl Default for ExactValueStreamScrubber {
    fn default() -> Self {
        Self::new()
    }
}

impl ExactValueStreamScrubber {
    /// Bind the profile active at construction. With no active profile, all registered scopes
    /// are scrubbed (matching legacy library/test callers of the text redactor).
    pub fn new() -> Self {
        Self {
            scope: active_redaction_scope(),
            carry: String::new(),
        }
    }

    /// Bind one explicit profile scope (tests and embedders that know the profile).
    pub fn for_scope(scope: &str) -> Self {
        Self {
            scope: Some(scope.to_owned()),
            carry: String::new(),
        }
    }

    fn values(&self) -> Vec<String> {
        match &self.scope {
            Some(scope) => scoped_values(scope),
            None => all_registered_values(),
        }
    }

    /// True when any exact value is currently registered for this scrubber's scope.
    pub fn has_values(&self) -> bool {
        !self.values().is_empty()
    }

    /// The scrubbed part of the stream so far that no later chunk can still complete a value in.
    pub fn feed(&mut self, text: &str) -> String {
        if text.is_empty() && self.carry.is_empty() {
            return String::new();
        }
        let values = self.values();
        let raw = if self.carry.is_empty() {
            text.to_owned()
        } else {
            let mut raw = std::mem::take(&mut self.carry);
            raw.push_str(text);
            raw
        };
        if values.is_empty() {
            self.carry.clear();
            return raw;
        }
        let held_suffix = longest_proper_prefix_suffix(&raw, &values);
        let mut cut = raw.len() - held_suffix;
        // Never cut in the middle of a matched value: move the cut back to the match start.
        let spans = masked_spans(&raw, &values);
        if let Some(start) = spans
            .iter()
            .filter(|(start, end)| *start < cut && cut < *end)
            .map(|(start, _)| *start)
            .min()
        {
            cut = start;
        }
        let release = raw[..cut].to_owned();
        self.carry = raw[cut..].to_owned();
        replace_values(release, &values)
    }

    /// Everything still held back, scrubbed: the stream has ended (or is rendered now).
    pub fn flush(&mut self) -> String {
        let carry = std::mem::take(&mut self.carry);
        if carry.is_empty() {
            return String::new();
        }
        let values = self.values();
        replace_values(carry, &values)
    }

    /// The partial value prefix still held back, without releasing it.
    pub fn held_back(&self) -> &str {
        &self.carry
    }

    pub fn held_back_len(&self) -> usize {
        self.carry.len()
    }
}

/// Longest end of `raw` (bytes) that is a proper prefix of one of `values` (longest first).
fn longest_proper_prefix_suffix(raw: &str, values: &[String]) -> usize {
    let mut best = 0usize;
    for value in values {
        let bytes = value.as_bytes();
        let max_end = bytes.len().saturating_sub(1).min(raw.len());
        if max_end <= best {
            continue;
        }
        for end in (best + 1..=max_end).rev() {
            if !value.is_char_boundary(end) {
                continue;
            }
            if raw.ends_with(&value[..end]) {
                best = end;
                break;
            }
        }
    }
    best
}

/// Non-overlapping leftmost-longest replacement spans, matching repeated `replace` in
/// longest-first value order.
fn masked_spans(raw: &str, values: &[String]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        for (start, matched) in raw.match_indices(value.as_str()) {
            let end = start + matched.len();
            if spans.iter().any(|(existing_start, existing_end)| {
                start < *existing_end && *existing_start < end
            }) {
                continue;
            }
            spans.push((start, end));
        }
    }
    spans
}

/// Exact-substring scrub of every vault and secret-source value of the active profile.
pub fn redact_exact_values(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    super::redact_registered_values_for_active(text)
}

/// Marker exposed for tests and downstream callers that need the mask string.
pub const MASK: &str = REDACTED_VAULT_VALUE;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{clear_secret_values_for, register_secret_value_for};

    #[test]
    fn stream_masks_values_split_across_chunks_and_holds_partial_prefixes() {
        let scope = "exact-stream-test";
        clear_secret_values_for(scope);
        register_secret_value_for(scope, "opaque-vault-value-42");
        let mut scrubber = ExactValueStreamScrubber::for_scope(scope);
        let mut output = String::new();
        for chunk in [
            "prefix opaque-vault-",
            "value-42 suffix and opa",
            "que-vault-value-42",
        ] {
            output.push_str(&scrubber.feed(chunk));
        }
        output.push_str(&scrubber.flush());
        assert_eq!(output, format!("prefix {MASK} suffix and {MASK}"));
        assert!(!output.contains("opaque-vault"));
        assert!(scrubber.held_back().is_empty());
        clear_secret_values_for(scope);
    }

    #[test]
    fn stream_does_not_cut_through_a_matched_value_at_head_tail_boundaries() {
        let scope = "exact-stream-boundary";
        clear_secret_values_for(scope);
        register_secret_value_for(scope, "boundary-secret-abcdef");
        let mut scrubber = ExactValueStreamScrubber::for_scope(scope);
        let mut output = String::new();
        output.push_str(&scrubber.feed("0123456789 boundary-secret-"));
        // The release point must be before the partial value, never in the middle.
        assert!(!output.contains("boundary"));
        output.push_str(&scrubber.feed("abcdef tail"));
        output.push_str(&scrubber.flush());
        assert!(output.contains(MASK), "{output}");
        assert!(!output.contains("boundary-secret"), "{output}");
        assert!(output.ends_with(" tail"), "{output}");
        clear_secret_values_for(scope);
    }

    #[test]
    fn stream_releases_a_value_that_is_itself_a_prefix_of_a_longer_one_only_when_complete() {
        let scope = "exact-stream-overlap";
        clear_secret_values_for(scope);
        register_secret_value_for(scope, "abcd1234");
        register_secret_value_for(scope, "abcd1234-extra");
        let mut scrubber = ExactValueStreamScrubber::for_scope(scope);
        let mut output = String::new();
        output.push_str(&scrubber.feed("token abcd1234"));
        assert!(!output.contains("abcd1234"), "{output:?}");
        output.push_str(&scrubber.feed("-extra done"));
        output.push_str(&scrubber.flush());
        assert_eq!(output, format!("token {MASK} done"));
        clear_secret_values_for(scope);
    }

    #[test]
    fn empty_scope_is_a_passthrough_and_flush_is_idempotent() {
        let scope = "exact-stream-empty";
        clear_secret_values_for(scope);
        let mut scrubber = ExactValueStreamScrubber::for_scope(scope);
        assert_eq!(scrubber.feed("nothing secret"), "nothing secret");
        assert_eq!(scrubber.flush(), "");
        assert_eq!(scrubber.flush(), "");
        assert_eq!(redact_exact_values(""), "");
    }
}
