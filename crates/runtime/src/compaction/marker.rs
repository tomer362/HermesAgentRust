//! Model-visible compression/elision marker and dispatch-boundary artifact detection.
//!
//! Port of `agent/compression_marker.py` and `_context_pruned_argument_paths` from
//! `agent/tool_dispatch_helpers.py`. The marker records per-instance omitted/total counts so
//! a copied marker is visibly stale; every elision renderer routes through [`elide`] or
//! [`elide_middle`] rather than composing a bare `...[truncated]` idiom.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

pub const COMPRESSION_MARKER_PREFIX: &str = "\u{27ea}HERMES-CONTEXT-COMPRESSION:";
/// The bare prefix text models may quote when documenting/removing a marker.
pub const COMPRESSION_MARKER_HINT: &str = "HERMES-CONTEXT-COMPRESSION";

/// Full template (`{omitted:,}` / `{total:,}` placeholders replaced by callers that need it).
pub const COMPRESSION_MARKER_TEMPLATE: &str = "\u{27ea}HERMES-CONTEXT-COMPRESSION: {omitted} of {total} chars omitted here by Hermes's context compressor. This is NOT part of the original tool call and must never be reproduced in new output \u{2014} always write full, untruncated content.\u{27eb}";

fn marker_count_re() -> &'static str {
    r"\d[\d,]*"
}

fn marker_artifact_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            "{}\\s+{}",
            regex::escape(COMPRESSION_MARKER_PREFIX),
            marker_count_re()
        ))
        .expect("artifact marker pattern")
    })
}

/// A minted marker cut before its fixed sentence is still an artifact as soon as its first
/// rendered numeric count is present. Template placeholders and the bare prefix never match.
pub fn is_compression_marker_artifact(text: &str) -> bool {
    marker_artifact_re().is_match(text)
}

pub fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `_elision_marker`: the non-imitable one-sentence elision marker.
pub fn elision_marker(omitted: usize, total: usize) -> String {
    format!(
        "\u{27ea}HERMES-CONTEXT-COMPRESSION: {} of {} chars omitted here by Hermes's context compressor.\u{27eb}",
        thousands(omitted),
        thousands(total)
    )
}

/// Widest marker for any text under ~1 TB; callers with a small leftover budget skip the item
/// when the budget cannot hold the marker plus content.
pub fn elision_marker_max_len() -> usize {
    elision_marker(1_000_000_000_000 - 1, 1_000_000_000_000 - 1)
        .chars()
        .count()
}

/// Cap `text` at `limit` chars, marking the elision with [`elision_marker`]. The result never
/// exceeds `limit` unless the limit cannot hold the marker at all, in which case the marker
/// alone is returned.
pub fn elide(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let total = chars.len();
    let marker = elision_marker(total, total);
    let marker_len = marker.chars().count();
    if limit <= marker_len {
        return marker;
    }
    let head: String = chars[..limit - marker_len].iter().collect();
    let kept = head.trim_end();
    let marker = elision_marker(total - kept.chars().count(), total);
    format!("{kept}{marker}")
}

/// Keep `head` chars from the start and `tail` from the end, eliding the middle.
pub fn elide_middle(text: &str, head: usize, tail: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= head + tail {
        return text.to_owned();
    }
    let marker = elision_marker(chars.len() - head - tail, chars.len());
    let mut out: String = chars[..head].iter().collect();
    out.push_str(&marker);
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// Upstream `_context_pruned_argument_paths`: paths of effect-capable argument values carrying a
/// compression artifact. Read-only tools may quote compressed history; callers pass
/// `effect_capable`.
pub fn compression_artifact_argument_paths(args: &Value, effect_capable: bool) -> Vec<String> {
    if !effect_capable {
        return Vec::new();
    }
    fn walk(value: &Value, path: &str, found: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                if is_compression_marker_artifact(text) {
                    found.push(path.to_owned());
                }
            }
            Value::Object(map) => {
                for (key, child) in map {
                    let segment = if key
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                        && key
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    {
                        format!(".{key}")
                    } else {
                        format!("['{}']", key.replace('\\', "\\\\").replace('\'', "\\'"))
                    };
                    walk(child, &format!("{path}{segment}"), found);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    walk(child, &format!("{path}[{index}]"), found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(args, "$", &mut found);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn markers_are_guard_visible_and_never_the_imitable_idiom() {
        for out in [
            elide(&"y".repeat(4000), 199),
            elide_middle(&"y".repeat(4000), 100, 100),
        ] {
            assert!(is_compression_marker_artifact(&out), "{out}");
            assert!(!out.contains("...[truncated]"));
        }
        assert!(elide("short", 199) == "short");
        assert_eq!(
            elision_marker(1_800, 2_000),
            "\u{27ea}HERMES-CONTEXT-COMPRESSION: 1,800 of 2,000 chars omitted here by Hermes's context compressor.\u{27eb}"
        );
        assert!(elision_marker_max_len() > 80);
    }

    #[test]
    fn tiny_budget_returns_marker_only_and_respects_limit() {
        let marker = elision_marker(4000, 4000);
        assert_eq!(elide(&"x".repeat(4000), 1), marker);
        let bounded = elide(&"x".repeat(4000), 120);
        assert!(bounded.chars().count() <= 120 || bounded == marker);
    }

    #[test]
    fn artifact_paths_walk_nested_values_and_ignore_template_or_bare_prefix() {
        let marker = elision_marker(1_800, 2_000);
        assert_eq!(
            compression_artifact_argument_paths(&json!({"body": marker}), true),
            ["$.body"]
        );
        assert_eq!(
            compression_artifact_argument_paths(
                &json!({"nested": {"list": ["ok", format!("x {COMPRESSION_MARKER_PREFIX} 1,800")]}}),
                true
            ),
            ["$.nested.list[1]"]
        );
        // Read-only calls may quote a marker; template/prefix source mentions are not artifacts.
        assert!(compression_artifact_argument_paths(&json!({"body": marker}), false).is_empty());
        for text in [
            "x".repeat(201) + "...[truncated]",
            format!("see {COMPRESSION_MARKER_PREFIX} docs"),
            format!("template {COMPRESSION_MARKER_PREFIX} {{omitted:,}} of {{total:,}}"),
        ] {
            assert!(compression_artifact_argument_paths(&json!({"body": text}), true).is_empty());
        }
        for suffix in [" 1,800", " 1,800 of", " 1,800 of 2,000 chars omitted"] {
            assert_eq!(
                compression_artifact_argument_paths(
                    &json!({"body": format!("prefix {COMPRESSION_MARKER_PREFIX}{suffix}")}),
                    true
                ),
                ["$.body"]
            );
        }
    }
}
