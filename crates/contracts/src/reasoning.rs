//! Readable reasoning text from the persisted reasoning carriers shared by the
//! runtime, CLI, gateway and RPC surfaces.
//!
//! Carriers are provider-shaped JSON items stored on assistant messages
//! (`Message::reasoning`): Anthropic thinking blocks, Responses reasoning
//! items, Chat Completions `reasoning_details` fragments, and the private
//! imported-row carrier that keeps `reasoning_content`/`reasoning` together.
//! Opaque replay material (`signature`, `data`, `encrypted_content`) is never
//! shown; only readable summaries/thinking text is returned.

use serde_json::Value;

fn nonblank(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.trim().is_empty())
}

fn detail_text(detail: &Value) -> Option<&str> {
    let kind = detail.get("type").and_then(Value::as_str)?;
    match kind {
        "reasoning.text" => nonblank(detail.get("text").and_then(Value::as_str)),
        "reasoning.summary" => nonblank(detail.get("summary").and_then(Value::as_str)),
        "thinking" => nonblank(detail.get("thinking").and_then(Value::as_str)),
        _ => None,
    }
}

fn summary_parts(item: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(summary) = item.get("summary").and_then(Value::as_array) {
        for part in summary {
            if let Some(text) = nonblank(part.get("text").and_then(Value::as_str)) {
                parts.push(text);
            }
        }
    }
    if let Some(text) = nonblank(item.get("text").and_then(Value::as_str)) {
        parts.push(text);
    }
    parts.join("\n\n")
}

/// Readable reasoning text from one assistant message's `reasoning` items.
///
/// A private carrier's plain `reasoning_content`/`reasoning` mirror wins over
/// its `reasoning_details` so mirrored fields are shown once; otherwise the
/// readable thinking/summary entries are joined with blank lines. Redacted or
/// encrypted blocks carry no readable text and are skipped.
pub fn reasoning_text(items: &[Value]) -> String {
    let mut parts = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(Value::as_str);
        if kind == Some("thinking") {
            if let Some(text) = nonblank(item.get("thinking").and_then(Value::as_str)) {
                parts.push(text.to_owned());
            }
            continue;
        }
        if kind == Some("redacted_thinking") || kind == Some("compaction") {
            continue;
        }
        if let Some(plain) = nonblank(item.get("reasoning_content").and_then(Value::as_str))
            .or_else(|| nonblank(item.get("reasoning").and_then(Value::as_str)))
        {
            parts.push(plain.to_owned());
            continue;
        }
        if let Some(details) = item.get("reasoning_details").and_then(Value::as_array) {
            let texts: Vec<&str> = details.iter().filter_map(detail_text).collect();
            if !texts.is_empty() {
                parts.push(texts.join("\n\n"));
                continue;
            }
        }
        if kind == Some("reasoning") {
            let summary = summary_parts(item);
            if !summary.trim().is_empty() {
                parts.push(summary);
                continue;
            }
        }
        if let Some(text) = detail_text(item) {
            parts.push(text.to_owned());
        }
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_carriers_without_exposing_opaque_material() {
        let items = [
            json!({
                "type": "hermes.imported_reasoning",
                "reasoning_content": "plain thought",
                "reasoning_details": [{"type": "thinking", "thinking": "plain thought", "signature": "sig"}],
            }),
            json!({"type": "thinking", "thinking": "signed thought", "signature": "sig"}),
            json!({"type": "redacted_thinking", "data": "opaque"}),
        ];
        assert_eq!(reasoning_text(&items), "plain thought\n\nsigned thought");
    }

    #[test]
    fn reads_details_only_and_responses_summaries() {
        let details = json!({
            "type": "hermes.imported_reasoning",
            "reasoning_details": [
                {"type": "reasoning.summary", "summary": "**One**"},
                {"type": "reasoning.encrypted", "data": "secret"},
                {"type": "reasoning.text", "text": "**Two**", "signature": "sig"},
            ],
        });
        assert_eq!(reasoning_text(&[details]), "**One**\n\n**Two**");
        let responses = json!({
            "type": "reasoning",
            "encrypted_content": "blob",
            "summary": [{"type": "summary_text", "text": "checked files"}],
        });
        assert_eq!(reasoning_text(&[responses]), "checked files");
    }
}
