//! Image-payload stripping during compaction, after the pinned upstream
//! `agent/context_compressor.py` helpers (`_strip_historical_media`,
//! `_retire_stale_tool_result_images`, `_strip_images_from_tool_msg`).
//!
//! The Rust transcript contract stores every message body as text. Multimodal part lists and the
//! native `{_multimodal: true, ...}` tool envelope therefore arrive as JSON-encoded strings; this
//! module recognises that shape, replaces image parts with the same upstream text placeholders,
//! and leaves every ordinary string untouched.

use hermes_contracts::Message;
use serde_json::{Value, json};

const IMAGE_PART_TYPES: [&str; 3] = ["image_url", "input_image", "image"];
/// Newest image-bearing tool results kept verbatim (`_MAX_KEEP_TOOL_IMAGES`).
pub(super) const MAX_KEEP_TOOL_IMAGES: usize = 3;
const TOOL_IMAGE_PLACEHOLDER: &str = "[screenshot removed to save context]";
const CONTENT_IMAGE_PLACEHOLDER: &str = "[Attached image — stripped after compression]";
const ENVELOPE_DEFAULT_SUMMARY: &str = "[screenshot removed to save context]";
const ENVELOPE_SUMMARY_LIMIT: usize = 200;

fn parse_json_content(content: &str) -> Option<Value> {
    let trimmed = content.trim_start();
    if !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

fn is_image_part(part: &Value) -> bool {
    matches!(
        part,
        Value::Object(map)
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| IMAGE_PART_TYPES.contains(&kind))
    )
}

fn has_image_parts(value: &Value) -> bool {
    matches!(value, Value::Array(items) if items.iter().any(is_image_part))
}

fn is_multimodal_envelope(value: &Value) -> bool {
    matches!(
        value,
        Value::Object(map) if map.get("_multimodal") == Some(&Value::Bool(true))
    )
}

fn tool_result_parts(value: &Value) -> Option<&Value> {
    match value {
        Value::Array(_) => Some(value),
        Value::Object(map) if map.get("_multimodal") == Some(&Value::Bool(true)) => {
            map.get("content")
        }
        _ => None,
    }
}

/// `_content_has_images`: a user/assistant content part list carrying an image block.
pub(super) fn content_has_images(content: &str) -> bool {
    parse_json_content(content).is_some_and(|value| has_image_parts(&value))
}

/// `_tool_content_has_images`: a tool-result body (part list or `_multimodal` envelope) with images.
pub(super) fn tool_content_has_images(content: &str) -> bool {
    parse_json_content(content)
        .is_some_and(|value| tool_result_parts(&value).is_some_and(has_image_parts))
}

fn replace_image_parts(items: &[Value], placeholder: &str) -> Option<Value> {
    if !items.iter().any(is_image_part) {
        return None;
    }
    let parts: Vec<Value> = items
        .iter()
        .map(|part| {
            if is_image_part(part) {
                json!({"type": "text", "text": placeholder})
            } else {
                part.clone()
            }
        })
        .collect();
    Some(Value::Array(parts))
}

fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// `_strip_images_from_tool_msg`: replace tool-result image payloads with text placeholders, or
/// collapse a native multimodal envelope to `[screenshot removed] <summary>`. `None` when the body
/// carries no image.
pub(super) fn strip_images_from_tool_content(content: &str) -> Option<String> {
    let value = parse_json_content(content)?;
    if is_multimodal_envelope(&value) {
        if !tool_result_parts(&value).is_some_and(has_image_parts) {
            return None;
        }
        let Value::Object(map) = &value else {
            return None;
        };
        let summary = match map.get("text_summary") {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            Some(Value::String(_)) | None | Some(Value::Null) => {
                ENVELOPE_DEFAULT_SUMMARY.to_owned()
            }
            Some(Value::Bool(true)) => "True".to_owned(),
            Some(Value::Bool(false)) => ENVELOPE_DEFAULT_SUMMARY.to_owned(),
            Some(Value::Number(number)) if number.as_f64() != Some(0.0) => number.to_string(),
            Some(Value::Number(_)) => ENVELOPE_DEFAULT_SUMMARY.to_owned(),
            Some(other) if !matches!(other, Value::Array(items) if items.is_empty()) => {
                py_str(other)
            }
            Some(_) => ENVELOPE_DEFAULT_SUMMARY.to_owned(),
        };
        return Some(format!(
            "[screenshot removed] {}",
            truncate_chars(&summary, ENVELOPE_SUMMARY_LIMIT)
        ));
    }
    let Value::Array(items) = &value else {
        return None;
    };
    let replaced = replace_image_parts(items, TOOL_IMAGE_PLACEHOLDER)?;
    serde_json::to_string(&replaced).ok()
}

/// `_strip_images_from_content`: replace user/assistant image parts with the compression placeholder.
fn strip_images_from_content(content: &str) -> Option<String> {
    let value = parse_json_content(content)?;
    let Value::Array(items) = &value else {
        return None;
    };
    let replaced = replace_image_parts(items, CONTENT_IMAGE_PLACEHOLDER)?;
    serde_json::to_string(&replaced).ok()
}

fn in_range(index: usize, range: Option<(usize, usize)>) -> bool {
    range.is_some_and(|(start, end)| index >= start && index < end)
}

/// `_retire_stale_tool_result_images`: keep the newest `keep_newest` image-bearing tool results
/// (spared pending-round images still count toward that window) and replace older payloads.
pub(super) fn retire_stale_tool_result_images(
    messages: &mut [Message],
    keep_newest: usize,
    spared: Option<(usize, usize)>,
) -> usize {
    let mut seen = 0usize;
    let mut pruned = 0usize;
    for index in (0..messages.len()).rev() {
        let Message::Tool { content, .. } = &messages[index] else {
            continue;
        };
        if !tool_content_has_images(content) {
            continue;
        }
        seen += 1;
        if seen <= keep_newest || in_range(index, spared) {
            continue;
        }
        let Some(stripped) = strip_images_from_tool_content(content) else {
            continue;
        };
        if let Message::Tool { content, .. } = &mut messages[index] {
            *content = stripped;
            pruned += 1;
        }
    }
    pruned
}

/// `_strip_historical_media`: Rule 1 strips everything before the newest image-bearing user turn
/// (with Rule 1b aging out an opening attachment once a newer tool image exists); Rule 2 keeps only
/// the newest tool-result image, except tool results in a spared pending round.
pub(super) fn strip_historical_media(
    messages: Vec<Message>,
    spared: Option<(usize, usize)>,
) -> Vec<Message> {
    if messages.is_empty() {
        return messages;
    }
    let mut anchor: Option<usize> = None;
    let mut tool_anchor: Option<usize> = None;
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::User { content } if content_has_images(content) => anchor = Some(index),
            Message::Tool { content, .. } if tool_content_has_images(content) => {
                tool_anchor = Some(index);
            }
            _ => {}
        }
    }
    if anchor.is_none_or(|index| index == 0) && tool_anchor.is_none() {
        return messages;
    }
    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.into_iter().enumerate() {
        if in_range(index, spared) {
            out.push(message);
            continue;
        }
        let is_tool = matches!(message, Message::Tool { .. });
        let stale = anchor.is_some_and(|anchor| anchor > 0 && index < anchor)
            || (anchor == Some(0) && index == 0 && tool_anchor.is_some_and(|anchor| anchor > 0))
            || (is_tool && tool_anchor.is_none_or(|anchor| index != anchor));
        if !stale {
            out.push(message);
            continue;
        }
        let replaced = match &message {
            Message::Tool { content, .. } if tool_content_has_images(content) => {
                strip_images_from_tool_content(content)
            }
            Message::User { content } | Message::Assistant { content, .. }
                if content_has_images(content) =>
            {
                strip_images_from_content(content)
            }
            Message::AssistantToolCalls {
                content: Some(content),
                ..
            } if content_has_images(content) => strip_images_from_content(content),
            _ => None,
        };
        match (message, replaced) {
            (
                Message::Tool {
                    tool_call_id,
                    effect_disposition,
                    ..
                },
                Some(content),
            ) => {
                out.push(Message::Tool {
                    tool_call_id,
                    content,
                    effect_disposition,
                });
            }
            (Message::User { .. }, Some(content)) => out.push(Message::User { content }),
            (Message::Assistant { reasoning, .. }, Some(content)) => {
                out.push(Message::Assistant { content, reasoning });
            }
            (
                Message::AssistantToolCalls {
                    calls, reasoning, ..
                },
                Some(content),
            ) => out.push(Message::AssistantToolCalls {
                calls,
                content: Some(content),
                reasoning,
            }),
            (message, _) => out.push(message),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn content_of(message: &Message) -> &str {
        match message {
            Message::User { content }
            | Message::Assistant { content, .. }
            | Message::Tool { content, .. } => content,
            Message::AssistantToolCalls { content, .. } => content.as_deref().unwrap_or(""),
        }
    }

    fn image_tool(i: usize) -> Vec<Message> {
        vec![
            Message::AssistantToolCalls {
                calls: vec![hermes_contracts::ToolCall {
                    id: format!("call_{i}"),
                    name: "vision_analyze".into(),
                    arguments: json!({}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: format!("call_{i}"),
                content: json!([
                    {"type": "text", "text": format!("shot {i}")},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,AAA{i}")}}
                ])
                .to_string(),
                effect_disposition: None,
            },
        ]
    }

    fn user_image(label: &str) -> Message {
        Message::User {
            content: json!([
                {"type": "text", "text": label},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{label}")}}
            ])
            .to_string(),
        }
    }

    #[test]
    fn stale_tool_images_retire_except_the_newest_three() {
        let mut messages = vec![Message::User {
            content: "look".into(),
        }];
        for i in 0..5 {
            messages.extend(image_tool(i));
        }
        let pruned = retire_stale_tool_result_images(&mut messages, MAX_KEEP_TOOL_IMAGES, None);
        assert_eq!(pruned, 2);
        let kept: Vec<_> = messages
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } if tool_content_has_images(content) => Some(tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(kept, ["call_2", "call_3", "call_4"]);
        let older = messages.iter().find_map(|message| match message {
            Message::Tool {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "call_0" => Some(content),
            _ => None,
        });
        let older = older.unwrap();
        assert!(older.contains("[screenshot removed to save context]"));
        assert!(!older.contains("data:image"));
    }

    #[test]
    fn envelope_collapses_to_its_summary_and_drops_image_payloads() {
        let envelope = json!({
            "_multimodal": true,
            "content": [
                {"type": "text", "text": "shot"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,XYZ"}}
            ],
            "text_summary": "a poster"
        })
        .to_string();
        assert_eq!(
            strip_images_from_tool_content(&envelope).as_deref(),
            Some("[screenshot removed] a poster")
        );
        assert_eq!(strip_images_from_tool_content("plain text"), None);
        assert_eq!(
            strip_images_from_tool_content(
                &json!([{"type": "text", "text": "no images"}]).to_string()
            ),
            None
        );
    }

    #[test]
    fn historical_media_keeps_only_the_newest_image_bearing_user_and_tool_rows() {
        let mut messages = vec![user_image("old-user")];
        messages.push(Message::Assistant {
            content: "looked".into(),
            reasoning: Vec::new(),
        });
        messages.extend(image_tool(0));
        messages.extend(image_tool(1));
        let out = strip_historical_media(messages, None);
        // The oldest user image is before the newest user image (none here: the only user image is
        // the anchor at index 0), and Rule 1b ages the opener out once newer tool images exist.
        assert!(!content_of(&out[0]).contains("data:image"));
        assert!(content_of(&out[0]).contains("Attached image"));
        let tools: Vec<_> = out
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } => Some((tool_call_id.clone(), tool_content_has_images(content))),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            [("call_0".to_owned(), false), ("call_1".to_owned(), true)]
        );
    }

    #[test]
    fn a_text_follow_up_before_a_newer_image_strips_everything_earlier() {
        let mut messages = vec![
            user_image("first"),
            Message::Assistant {
                content: "ok".into(),
                reasoning: Vec::new(),
            },
            user_image("second"),
        ];
        messages.extend(image_tool(0));
        messages.push(image_tool(1).pop().unwrap());
        let out = strip_historical_media(messages, None);
        // Rule 1 strips everything before the newest image-bearing user turn; the newest tool image
        // after it survives.
        assert!(!content_of(&out[0]).contains("data:image"));
        assert!(content_of(&out[2]).contains("data:image"));
        let tools: Vec<_> = out
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } => Some((tool_call_id.clone(), tool_content_has_images(content))),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            [("call_0".to_owned(), false), ("call_1".to_owned(), true)]
        );
    }

    #[test]
    fn a_first_message_user_image_ages_out_once_a_newer_tool_image_exists() {
        let messages = vec![
            Message::User {
                content: json!([
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,OLD"}}
                ])
                .to_string(),
            },
            Message::Assistant {
                content: "ok".into(),
                reasoning: Vec::new(),
            },
            image_tool(0).pop().unwrap(),
        ];
        let out = strip_historical_media(messages, None);
        assert!(!content_of(&out[0]).contains("data:image"));
        assert!(content_of(&out[0]).contains("Attached image"));
    }

    #[test]
    fn a_sole_opening_image_is_kept() {
        let messages = vec![
            user_image("only"),
            Message::Assistant {
                content: "ok".into(),
                reasoning: Vec::new(),
            },
        ];
        let out = strip_historical_media(messages.clone(), None);
        assert_eq!(out, messages);
    }

    #[test]
    fn spared_tool_results_keep_their_image() {
        let mut messages = vec![Message::User {
            content: "go".into(),
        }];
        messages.extend(image_tool(0));
        messages.extend(image_tool(1));
        // Spare the oldest tool row via both passes.
        let pruned = retire_stale_tool_result_images(&mut messages, 0, Some((2, 3)));
        assert_eq!(pruned, 1);
        assert!(tool_content_has_images(content_of(&messages[2])));
    }

    #[test]
    fn spared_images_still_count_toward_the_keep_newest_window() {
        let mut messages = vec![Message::User {
            content: "go".into(),
        }];
        for i in 0..4 {
            messages.extend(image_tool(i));
        }
        // Four image-bearing tool rows at indices 2,4,6,8. Spare the newest image: it still
        // counts toward the keep-newest window of 2, so only rows 6 and 8 survive and the two
        // older rows retire.
        let pruned = retire_stale_tool_result_images(&mut messages, 2, Some((8, 9)));
        assert_eq!(pruned, 2);
        for (index, expected) in [(2usize, false), (4, false), (6, true), (8, true)] {
            assert_eq!(
                tool_content_has_images(content_of(&messages[index])),
                expected,
                "row {index}"
            );
        }
    }

    #[test]
    fn envelope_strip_uses_default_summary_for_blank_or_non_string_values() {
        for summary in [
            serde_json::Value::Null,
            json!(""),
            json!(false),
            json!(0),
            json!([]),
        ] {
            let envelope = json!({
                "_multimodal": true,
                "content": [
                    {"type": "text", "text": "shot"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,ZZZ"}}
                ],
                "text_summary": summary,
            })
            .to_string();
            assert_eq!(
                strip_images_from_tool_content(&envelope).as_deref(),
                Some("[screenshot removed] [screenshot removed to save context]")
            );
        }
        let truthy = json!({
            "_multimodal": true,
            "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,ZZZ"}
            ],
            "text_summary": 42,
        })
        .to_string();
        assert_eq!(
            strip_images_from_tool_content(&truthy).as_deref(),
            Some("[screenshot removed] 42")
        );
    }
}
