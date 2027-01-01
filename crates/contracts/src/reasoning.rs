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

fn commentary_message_text(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let phase = item
        .get("phase")
        .and_then(Value::as_str)?
        .trim()
        .to_ascii_lowercase();
    if !matches!(phase.as_str(), "commentary" | "analysis") {
        return None;
    }
    let text = match item.get("content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let kind = part.get("type").and_then(Value::as_str);
                if kind.is_some_and(|kind| {
                    !matches!(kind, "output_text" | "text" | "refusal" | "summary_text")
                }) {
                    return None;
                }
                part.get("text")
                    .or_else(|| part.get("refusal"))
                    .and_then(Value::as_str)
            })
            .collect::<String>(),
        Some(Value::String(text)) => text.clone(),
        _ => return None,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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
        if kind == Some("message") {
            if let Some(text) = commentary_message_text(item) {
                parts.push(text);
            }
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

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn opaque_entry(value: &Value) -> bool {
    truthy(value.get("signature"))
        || truthy(value.get("encrypted_content"))
        || truthy(value.get("data"))
}

fn redact_text_field(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    redact: &dyn Fn(&str) -> String,
) -> bool {
    let Some(text) = object.get(key).and_then(Value::as_str) else {
        return false;
    };
    if text.trim().is_empty() {
        return false;
    }
    let redacted = redact(text);
    if redacted == text {
        return false;
    }
    object.insert(key.to_owned(), Value::String(redacted));
    true
}

fn redact_detail(detail: &Value, redact: &dyn Fn(&str) -> String) -> Option<Value> {
    let object = detail.as_object()?;
    if opaque_entry(detail) {
        return None;
    }
    let key = match object.get("type").and_then(Value::as_str) {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        Some("thinking") => "thinking",
        _ => return None,
    };
    let mut copy = object.clone();
    redact_text_field(&mut copy, key, redact).then_some(Value::Object(copy))
}

fn redact_reasoning_details(details: &Value, redact: &dyn Fn(&str) -> String) -> Option<Value> {
    let items = details.as_array()?;
    let mut changed = false;
    let sanitized: Vec<Value> = items
        .iter()
        .map(|detail| match redact_detail(detail, redact) {
            Some(copy) => {
                changed = true;
                copy
            }
            None => detail.clone(),
        })
        .collect();
    changed.then_some(Value::Array(sanitized))
}

fn redact_summary_parts(
    item: &mut serde_json::Map<String, Value>,
    redact: &dyn Fn(&str) -> String,
) -> bool {
    let mut changed = false;
    if let Some(parts) = item.get_mut("summary").and_then(Value::as_array_mut) {
        for part in parts {
            if let Some(object) = part.as_object_mut()
                && redact_text_field(object, "text", redact)
            {
                changed = true;
            }
        }
    }
    if redact_text_field(item, "text", redact) {
        changed = true;
    }
    changed
}

/// Storage-boundary redaction for persisted assistant reasoning carriers (upstream
/// `agent.reasoning_summaries.redact_reasoning_fields`).
///
/// The unsigned plain mirrors (`reasoning` / `reasoning_content`), unsigned
/// `reasoning_details` text entries (`reasoning.text`, `reasoning.summary`, `thinking`) and
/// unsigned summary-only Responses reasoning items are redacted copy-on-write. Signed or
/// opaque entries (`signature`, `encrypted_content`, `data`) stay byte-exact because providers
/// verify them on replay; an identity redactor (redaction disabled) leaves everything verbatim.
pub fn redact_reasoning_items(items: &[Value], redact: &dyn Fn(&str) -> String) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            let Some(object) = item.as_object() else {
                return item.clone();
            };
            let kind = object.get("type").and_then(Value::as_str);
            let mut copy = object.clone();
            let mut changed = false;
            if redact_text_field(&mut copy, "reasoning_content", redact) {
                changed = true;
            }
            if redact_text_field(&mut copy, "reasoning", redact) {
                changed = true;
            }
            if let Some(details) = copy.get("reasoning_details").cloned()
                && let Some(redacted) = redact_reasoning_details(&details, redact)
            {
                copy.insert("reasoning_details".to_owned(), redacted);
                changed = true;
            }
            if kind == Some("thinking") && !opaque_entry(item) {
                if redact_text_field(&mut copy, "thinking", redact) {
                    changed = true;
                }
            } else if kind == Some("reasoning") && !opaque_entry(item) {
                if redact_summary_parts(&mut copy, redact) {
                    changed = true;
                }
            } else if kind == Some("message") && !opaque_entry(item) {
                let phase = object
                    .get("phase")
                    .and_then(Value::as_str)
                    .map(|phase| phase.trim().to_ascii_lowercase());
                if matches!(phase.as_deref(), Some("commentary" | "analysis"))
                    && let Some(parts) = copy.get_mut("content").and_then(Value::as_array_mut)
                {
                    let mut any = false;
                    for part in parts {
                        if let Some(object) = part.as_object_mut()
                            && redact_text_field(object, "text", redact)
                        {
                            any = true;
                        }
                    }
                    if any {
                        changed = true;
                    }
                }
            } else if matches!(kind, Some("reasoning.text" | "reasoning.summary"))
                && !opaque_entry(item)
            {
                let key = if kind == Some("reasoning.text") {
                    "text"
                } else {
                    "summary"
                };
                if redact_text_field(&mut copy, key, redact) {
                    changed = true;
                }
            }
            if changed {
                Value::Object(copy)
            } else {
                item.clone()
            }
        })
        .collect()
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

    #[test]
    fn reads_and_redacts_responses_commentary_message_items() {
        let items = [json!({
            "type": "message",
            "role": "assistant",
            "phase": "commentary",
            "content": [{"type": "output_text", "text": "Checking the secret sk-abc"}],
        })];
        assert_eq!(reasoning_text(&items), "Checking the secret sk-abc");
        let redacted =
            redact_reasoning_items(&items, &|text: &str| text.replace("sk-abc", "[REDACTED]"));
        assert_eq!(
            redacted[0]["content"][0]["text"],
            "Checking the secret [REDACTED]"
        );
        assert_eq!(
            reasoning_text(&[
                json!({"type":"message","role":"assistant","phase":"final_answer",
                "content":[{"type":"output_text","text":"final"}]})
            ]),
            ""
        );
    }

    #[test]
    fn redacts_unsigned_reasoning_mirrors_and_preserves_signed_bytes() {
        let secret = "ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
        let thought = format!("I will use the token {secret} to call the API.");
        let redact = |text: &str| text.replace(secret, "[REDACTED]");
        let items = vec![
            json!({
                "type": "hermes.imported_reasoning",
                "reasoning_content": thought,
                "reasoning": thought,
                "reasoning_details": [
                    {"type": "reasoning.summary", "summary": thought},
                    {"type": "reasoning.text", "text": thought, "signature": "sig-opaque"},
                    {"type": "reasoning.encrypted", "data": "opaque-blob"},
                    {"type": "thinking", "thinking": thought},
                    {"type": "thinking", "thinking": thought, "signature": "sig-anthropic"},
                ],
            }),
            json!({"type": "thinking", "thinking": thought}),
            json!({"type": "thinking", "thinking": thought, "signature": "sig"}),
            json!({"type": "redacted_thinking", "data": "opaque", "thinking": thought}),
            json!({
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": thought}],
            }),
            json!({
                "type": "reasoning",
                "encrypted_content": "blob",
                "summary": [{"type": "summary_text", "text": thought}],
            }),
        ];
        let redacted = redact_reasoning_items(&items, &redact);
        let imported = &redacted[0];
        assert_eq!(
            imported["reasoning_content"],
            "I will use the token [REDACTED] to call the API."
        );
        assert_eq!(
            imported["reasoning"],
            "I will use the token [REDACTED] to call the API."
        );
        let details = imported["reasoning_details"].as_array().unwrap();
        assert_eq!(
            details[0]["summary"],
            "I will use the token [REDACTED] to call the API."
        );
        assert_eq!(
            details[1],
            json!({"type": "reasoning.text", "text": thought, "signature": "sig-opaque"})
        );
        assert_eq!(
            details[2],
            json!({"type": "reasoning.encrypted", "data": "opaque-blob"})
        );
        assert_eq!(
            details[3]["thinking"],
            "I will use the token [REDACTED] to call the API."
        );
        assert_eq!(
            details[4],
            json!({"type": "thinking", "thinking": thought, "signature": "sig-anthropic"})
        );
        assert_eq!(
            redacted[1]["thinking"],
            "I will use the token [REDACTED] to call the API."
        );
        assert_eq!(
            redacted[2],
            json!({"type": "thinking", "thinking": thought, "signature": "sig"})
        );
        assert_eq!(redacted[3], items[3]);
        assert_eq!(
            redacted[4]["summary"][0]["text"],
            "I will use the token [REDACTED] to call the API."
        );
        assert_eq!(
            redacted[5],
            json!({
                "type": "reasoning",
                "encrypted_content": "blob",
                "summary": [{"type": "summary_text", "text": thought}],
            })
        );
        // Copy-on-write: the source carriers are untouched.
        assert_eq!(items[0]["reasoning_content"], thought);
        assert_eq!(items[4]["summary"][0]["text"], thought);
    }

    #[test]
    fn identity_redactor_leaves_carriers_verbatim() {
        let items =
            vec![json!({"type": "hermes.imported_reasoning", "reasoning_content": "plain"})];
        let redacted = redact_reasoning_items(&items, &|text: &str| text.to_owned());
        assert_eq!(redacted, items);
    }
}
