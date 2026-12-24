//! Streamed and persisted reasoning text helpers for the Chat Completions wire,
//! mirroring upstream `agent/reasoning_summaries.py` and the reasoning-capture
//! rules in `agent/chat_completion_helpers.py` at the pinned commit.
//!
//! Summary-part providers stream one `reasoning_content` / `reasoning.summary`
//! delta per completed summary block without a separator; the boundary is
//! re-derived from a delta opening a closed bold heading. Consecutive
//! `reasoning.text` / `reasoning.summary` fragments merge into one logical
//! `reasoning_details` entry so replay stays compact.

use serde_json::{Value, json};

use hermes_sqlite::IMPORTED_REASONING_TYPE;

/// `separate_glued_reasoning_blocks`: prefix a paragraph break when `delta`
/// opens a closed bold heading and `previous` is mid-line. Token-streamed
/// reasoning is left alone (a fragment merely opening `**` is not a boundary).
pub(super) fn separate_glued_reasoning_blocks(previous: &str, delta: &str) -> String {
    let glued = !previous.is_empty()
        && !delta.is_empty()
        && !previous.ends_with(char::is_whitespace)
        && delta.starts_with("**")
        && delta[2..].contains("**");
    if glued {
        format!("\n\n{delta}")
    } else {
        delta.to_owned()
    }
}

/// Readable text from one streamed `reasoning_details` delta; opaque entries
/// (encrypted/native carriers) carry no display text.
pub(super) fn streamed_reasoning_detail_text(detail: &Value) -> &str {
    let Some(kind) = detail.get("type").and_then(Value::as_str) else {
        return "";
    };
    let key = match kind {
        "reasoning.text" => "text",
        "reasoning.summary" => "summary",
        _ => return "",
    };
    detail.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `append_streamed_reasoning_detail`: merge word-level
/// `reasoning.text`/`reasoning.summary` fragments into one logical entry,
/// backfilling `signature`/`id`/`format`/`index`; encrypted/native entries
/// stay discrete.
pub(super) fn append_streamed_reasoning_detail(acc: &mut Vec<Value>, detail: &Value) {
    let Some(object) = detail.as_object() else {
        return;
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return;
    };
    let merge_key = match kind {
        "reasoning.text" => Some("text"),
        "reasoning.summary" => Some("summary"),
        _ => None,
    };
    if let Some(key) = merge_key
        && let Some(delta) = object.get(key).and_then(Value::as_str)
        && let Some(last) = acc.last_mut()
        && last.get("type").and_then(Value::as_str) == Some(kind)
        && last.get(key).is_some_and(Value::is_string)
    {
        let combined = format!(
            "{}{}",
            last.get(key).and_then(Value::as_str).unwrap_or_default(),
            delta
        );
        last[key] = Value::String(combined);
        for backfill in ["signature", "id", "format", "index"] {
            let missing = last
                .get(backfill)
                .is_none_or(|value| value.is_null() || value.as_str() == Some(""));
            if missing
                && let Some(value) = object.get(backfill)
                && !value.is_null()
                && value.as_str() != Some("")
            {
                last[backfill] = value.clone();
            }
        }
        return;
    }
    acc.push(Value::Object(object.clone()));
}

/// Readable text of a full (non-streamed) `reasoning_details` list, skipping
/// opaque entries. Consecutive fragments concatenate unless a closed bold
/// summary heading opens a new block (blank-line boundary).
pub(super) fn readable_detail_text(details: &[Value]) -> String {
    let mut out = String::new();
    for detail in details {
        let text = streamed_reasoning_detail_text(detail);
        if text.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(text);
            continue;
        }
        let separated = separate_glued_reasoning_blocks(&out, text);
        if separated.starts_with("\n\n")
            || (!out.ends_with(char::is_whitespace)
                && !text.starts_with(char::is_whitespace)
                && !is_mergeable(detail))
        {
            out.push_str(&separated);
        } else if out.ends_with(char::is_whitespace) || text.starts_with(char::is_whitespace) {
            out.push_str(text);
        } else {
            out.push_str(&separated);
        }
    }
    out
}

fn is_mergeable(detail: &Value) -> bool {
    matches!(
        detail.get("type").and_then(Value::as_str),
        Some("reasoning.text" | "reasoning.summary")
    )
}

/// Build the persisted Chat Completions reasoning carrier. Plain text wins over
/// detail text for `reasoning_content`/`reasoning`; details are preserved
/// byte-exact (including signatures/encrypted entries) for replay.
pub(super) fn chat_carrier(plain: Option<&str>, details: &[Value]) -> Vec<Value> {
    let plain = plain.filter(|text| !text.trim().is_empty());
    let details_kept: Vec<Value> = details
        .iter()
        .filter(|detail| !detail.is_null())
        .cloned()
        .collect();
    let readable = plain.map(str::to_owned).or_else(|| {
        let text = readable_detail_text(&details_kept);
        (!text.trim().is_empty()).then_some(text)
    });
    if readable.is_none() && details_kept.is_empty() {
        return Vec::new();
    }
    let mut carrier = json!({"type": IMPORTED_REASONING_TYPE});
    if let Some(text) = readable {
        carrier["reasoning_content"] = json!(text);
        carrier["reasoning"] = json!(text);
    }
    if !details_kept.is_empty() {
        carrier["reasoning_details"] = json!(details_kept);
    }
    vec![carrier]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_headings_get_blank_line_boundaries() {
        let mut text = String::new();
        for delta in [
            "**Investigating likely culprit PRs**",
            "**Inspecting message schema and tool_calls content**",
            "**Analyzing interrupted tool call impact**",
        ] {
            let delta = separate_glued_reasoning_blocks(&text, delta);
            text.push_str(&delta);
        }
        assert!(!text.contains("****"));
        assert_eq!(
            text.split("\n\n").collect::<Vec<_>>(),
            [
                "**Investigating likely culprit PRs**",
                "**Inspecting message schema and tool_calls content**",
                "**Analyzing interrupted tool call impact**"
            ]
        );
        // Prose butting a heading is split too; token streams and emphasis are kept.
        assert_eq!(
            separate_glued_reasoning_blocks("interaction!", "**Next**"),
            "\n\n**Next**"
        );
        assert_eq!(
            separate_glued_reasoning_blocks("Looking at", " the logs"),
            " the logs"
        );
        assert_eq!(separate_glued_reasoning_blocks("weighing", "**"), "**");
        assert_eq!(
            separate_glued_reasoning_blocks("", "**first**"),
            "**first**"
        );
        assert_eq!(separate_glued_reasoning_blocks("**first**", ""), "");
    }

    #[test]
    fn fragments_merge_per_block_and_backfill_replay_fields() {
        let mut acc = Vec::new();
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.text","text":"The user "}),
        );
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.text","text":"wants X.","signature":"sig1"}),
        );
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.encrypted","data":"AAAA"}),
        );
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.encrypted","data":"BBBB"}),
        );
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.summary","summary":"s1 "}),
        );
        append_streamed_reasoning_detail(
            &mut acc,
            &json!({"type":"reasoning.summary","summary":"s2"}),
        );
        assert_eq!(
            acc,
            vec![
                json!({"type":"reasoning.text","text":"The user wants X.","signature":"sig1"}),
                json!({"type":"reasoning.encrypted","data":"AAAA"}),
                json!({"type":"reasoning.encrypted","data":"BBBB"}),
                json!({"type":"reasoning.summary","summary":"s1 s2"}),
            ]
        );
        assert_eq!(
            readable_detail_text(&[
                json!({"type":"reasoning.summary","summary":"**One**"}),
                json!({"type":"reasoning.summary","summary":"**Two**"})
            ]),
            "**One**\n\n**Two**"
        );
    }

    #[test]
    fn carrier_mirrors_plain_text_or_detail_summary_once() {
        let details = vec![
            json!({"type":"reasoning.text","text":"I should ","signature":"sigZ"}),
            json!({"type":"reasoning.text","text":"answer."}),
        ];
        let carrier = chat_carrier(None, &details);
        assert_eq!(carrier.len(), 1);
        assert_eq!(carrier[0]["reasoning_content"], "I should answer.");
        assert_eq!(carrier[0]["reasoning_details"][0]["signature"], "sigZ");
        assert!(chat_carrier(Some("   "), &[]).is_empty());
        let plain = chat_carrier(
            Some("plain"),
            &[json!({"type":"reasoning.encrypted","data":"x"})],
        );
        assert_eq!(plain[0]["reasoning"], "plain");
        assert_eq!(
            plain[0]["reasoning_details"][0]["type"],
            "reasoning.encrypted"
        );
    }
}
