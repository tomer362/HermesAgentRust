//! Parse an OpenAI `messages` array like the pinned Python `_parse_chat_messages`.

use hermes_contracts::Message;
use serde_json::{Map, Value, json};

const MAX_TEXT_CHARS: usize = 65_536;
const MAX_LIST_ITEMS: usize = 1_000;
const MAX_DEPTH: usize = 10;
const TEXT_TYPES: [&str; 3] = ["text", "input_text", "output_text"];
const IMAGE_TYPES: [&str; 2] = ["image_url", "input_image"];
const FILE_TYPES: [&str; 2] = ["file", "input_file"];

/// A request rejected with a 400 and the exact upstream JSON error body.
#[derive(Debug, PartialEq)]
pub(super) struct ChatRequestError(pub Value);

impl ChatRequestError {
    /// `_invalid_request`: bare `{message, type}` envelope.
    fn bare(message: &str) -> Self {
        Self(json!({"error": {"message": message, "type": "invalid_request_error"}}))
    }

    /// `_error_response`: OpenAI envelope with `param` and `code`.
    pub(super) fn openai(message: &str, param: Option<&str>, code: Option<&str>) -> Self {
        Self(json!({"error": {
            "message": message, "type": "invalid_request_error", "param": param, "code": code,
        }}))
    }
}

/// The system prompt, client supplied history and current turn of one request.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ChatTurn {
    pub system_prompt: Option<String>,
    pub history: Vec<Message>,
    pub user_message: String,
    /// First user message of the conversation, which seeds the implicit session ID.
    pub first_user: String,
}

pub(super) enum Content {
    Text(String),
    /// Valid image parts are accepted upstream but cannot be sent by this port yet.
    Image,
}

pub(super) fn parse_chat_messages(body: &Value) -> Result<ChatTurn, ChatRequestError> {
    let Some(messages) = body
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| !messages.is_empty())
    else {
        return Err(ChatRequestError::bare(
            "Missing or invalid 'messages' field",
        ));
    };
    let mut system_prompt: Option<String> = None;
    let mut conversation = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let Some(message) = message.as_object() else {
            return Err(ChatRequestError::bare(
                "Missing or invalid 'messages' field",
            ));
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let raw = message.get("content").unwrap_or(&Value::Null);
        match role {
            "system" => {
                let text = normalize_chat_content(raw, 0);
                system_prompt = Some(match system_prompt {
                    Some(previous) => format!("{previous}\n{text}"),
                    None => text,
                });
            }
            "user" | "assistant" => {
                let content = normalize_multimodal(raw).map_err(|(code, message)| {
                    ChatRequestError::openai(
                        &message,
                        Some(&format!("messages[{index}].content")),
                        Some(&code),
                    )
                })?;
                conversation.push((role == "user", content, index));
            }
            _ => {}
        }
    }
    let Some((_, last, _)) = conversation.last() else {
        return Err(ChatRequestError::bare("No user message found in messages"));
    };
    let visible = match last {
        Content::Text(text) => !text.trim().is_empty(),
        Content::Image => true,
    };
    if !visible {
        return Err(ChatRequestError::bare("No user message found in messages"));
    }
    let mut history = Vec::with_capacity(conversation.len() - 1);
    let mut user_message = String::new();
    let mut first_user = None;
    let last_index = conversation.len() - 1;
    for (position, (is_user, content, index)) in conversation.into_iter().enumerate() {
        let Content::Text(content) = content else {
            return Err(ChatRequestError::openai(
                "Image inputs are not supported by this gateway yet.",
                Some(&format!("messages[{index}].content")),
                Some("unsupported_content_type"),
            ));
        };
        if is_user && first_user.is_none() {
            first_user = Some(content.clone());
        }
        if position == last_index {
            user_message = content;
        } else if is_user {
            history.push(Message::User { content });
        } else {
            history.push(Message::Assistant {
                reasoning: Vec::new(),
                content,
            });
        }
    }
    Ok(ChatTurn {
        system_prompt,
        history,
        user_message,
        first_user: first_user.unwrap_or_default(),
    })
}

fn cap_text(text: String) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => text[..end].to_owned(),
        None => text,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

/// Python `str(value)` for decoded JSON.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(value)` for decoded JSON. Object keys are ordered by `serde_json`.
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for ch in text.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    ch if ch == quote => {
                        out.push('\\');
                        out.push(ch);
                    }
                    ch if (ch as u32) < 0x20 || ch as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", ch as u32));
                    }
                    ch => out.push(ch),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(py_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(items) => {
            let items: Vec<_> = items
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        py_repr(&Value::String(key.clone())),
                        py_repr(value)
                    )
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn part_type(part: &Map<String, Value>) -> String {
    part.get("type")
        .filter(|value| truthy(value))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// `_normalize_chat_content`: flatten text and typed text parts into one string.
pub(super) fn normalize_chat_content(content: &Value, depth: usize) -> String {
    if depth > MAX_DEPTH || content.is_null() {
        return String::new();
    }
    match content {
        Value::String(text) => cap_text(text.clone()),
        Value::Array(items) => {
            let mut parts: Vec<String> = Vec::new();
            let mut total = 0;
            for item in items.iter().take(MAX_LIST_ITEMS) {
                let part = match item {
                    Value::String(text) => text.clone(),
                    Value::Object(part) if TEXT_TYPES.contains(&part_type(part).as_str()) => part
                        .get("text")
                        .filter(|text| truthy(text))
                        .map(py_str)
                        .unwrap_or_default(),
                    Value::Array(_) => normalize_chat_content(item, depth + 1),
                    _ => String::new(),
                };
                if !part.is_empty() {
                    let part = cap_text(part);
                    total += part.chars().count();
                    parts.push(part);
                }
                if total >= MAX_TEXT_CHARS {
                    break;
                }
            }
            cap_text(parts.join("\n"))
        }
        other => cap_text(py_str(other)),
    }
}

type ContentError = (String, String);

fn content_error(code: &str, message: &str) -> ContentError {
    (code.to_owned(), message.to_owned())
}

/// `_normalize_multimodal_content`, with image parts validated but not forwarded.
pub(super) fn normalize_multimodal(content: &Value) -> Result<Content, ContentError> {
    let items = match content {
        Value::Null => return Ok(Content::Text(String::new())),
        Value::String(text) => return Ok(Content::Text(cap_text(text.clone()))),
        Value::Array(items) => items,
        other => return Ok(Content::Text(normalize_chat_content(other, 0))),
    };
    let mut texts = Vec::new();
    let mut has_image = false;
    for part in items.iter().take(MAX_LIST_ITEMS) {
        let part = match part {
            Value::String(text) => {
                if !text.is_empty() {
                    texts.push(cap_text(text.clone()));
                }
                continue;
            }
            Value::Object(part) => part,
            _ => continue,
        };
        let kind = part_type(part);
        if TEXT_TYPES.contains(&kind.as_str()) {
            if let Some(text) = part.get("text").filter(|text| !text.is_null()) {
                let text = py_str(text);
                if !text.is_empty() {
                    texts.push(cap_text(text));
                }
            }
        } else if IMAGE_TYPES.contains(&kind.as_str()) {
            validate_image_part(part)?;
            has_image = true;
        } else if FILE_TYPES.contains(&kind.as_str()) {
            return Err(content_error(
                "unsupported_content_type",
                "Inline image inputs are supported, but uploaded files and document inputs are not supported on this endpoint.",
            ));
        } else {
            let raw = part.get("type").map_or_else(|| "None".to_owned(), py_repr);
            return Err(content_error(
                "unsupported_content_type",
                &format!(
                    "Unsupported content part type {raw}. Only text and image_url/input_image parts are supported."
                ),
            ));
        }
    }
    Ok(if has_image {
        Content::Image
    } else {
        Content::Text(texts.join("\n"))
    })
}

fn validate_image_part(part: &Map<String, Value>) -> Result<(), ContentError> {
    let mut detail = part.get("detail");
    let reference = part.get("image_url");
    let url = match reference {
        Some(Value::Object(reference)) => {
            detail = reference.get("detail").or(detail);
            reference.get("url")
        }
        other => other,
    };
    let url = url
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            content_error(
                "invalid_image_url",
                "Image parts must include a non-empty image URL.",
            )
        })?;
    let lowered = url.to_lowercase();
    if lowered.starts_with("data:") {
        if !lowered.starts_with("data:image/") || !url.contains(',') {
            return Err(content_error(
                "unsupported_content_type",
                "Only image data URLs are supported. Non-image data payloads are not supported.",
            ));
        }
    } else if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
        return Err(content_error(
            "invalid_image_url",
            "Image inputs must use http(s) URLs or data:image/... URLs.",
        ));
    }
    if let Some(detail) = detail.filter(|detail| !detail.is_null())
        && detail
            .as_str()
            .is_none_or(|detail| detail.trim().is_empty())
    {
        return Err(content_error(
            "invalid_content_part",
            "Image detail must be a non-empty string when provided.",
        ));
    }
    Ok(())
}

/// `_coerce_request_bool` with a false default.
pub(super) fn coerce_request_bool(value: Option<&Value>) -> bool {
    coerce_request_bool_default(value, false)
}

/// `_coerce_request_bool(value, default)`: explicit bool-ish scalars only; any
/// other value (including an unrecognized string) keeps `default`.
pub(super) fn coerce_request_bool_default(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: Value) -> Result<ChatTurn, Value> {
        parse_chat_messages(&body).map_err(|error| error.0)
    }

    #[test]
    fn system_messages_join_and_other_roles_are_ignored() {
        let turn = parse(json!({"messages": [
            {"role": "system", "content": "A"}, {"role": "developer", "content": "D"},
            {"role": "user", "content": "u1"}, {"role": "assistant", "content": "a1"},
            {"role": "system", "content": ""}, {"role": "tool", "content": "t"},
            {"role": "user", "content": "u2"},
        ]}))
        .unwrap();
        assert_eq!(turn.system_prompt.as_deref(), Some("A\n"));
        assert_eq!(turn.user_message, "u2");
        assert_eq!(
            turn.history,
            vec![
                Message::User {
                    content: "u1".into()
                },
                Message::Assistant {
                    reasoning: Vec::new(),
                    content: "a1".into()
                }
            ]
        );
    }

    #[test]
    fn last_user_or_assistant_message_is_the_current_turn() {
        let turn = parse(json!({"messages": [
            {"role": "user", "content": "u1"}, {"role": "assistant", "content": "a1"},
        ]}))
        .unwrap();
        assert_eq!(turn.user_message, "a1");
        assert_eq!(turn.history.len(), 1);
    }

    #[test]
    fn content_parts_flatten_like_upstream() {
        let turn = parse(json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "a"}, {"type": " INPUT_text ", "text": "b"}, "c", 5,
            {"type": "text", "text": 0}, {"type": "text", "text": ""},
        ]}]}))
        .unwrap();
        assert_eq!(turn.user_message, "a\nb\nc\n0");
        let turn = parse(json!({"messages": [
            {"role": "system", "content": [{"type": "text", "text": 0}, {"type": "text", "text": "s"}, ["n"]]},
            {"role": "user", "content": {"a": 1}},
        ]}))
        .unwrap();
        assert_eq!(turn.system_prompt.as_deref(), Some("s\nn"));
        assert_eq!(turn.user_message, "{'a': 1}");
    }

    #[test]
    fn rejects_malformed_shapes_with_upstream_bodies() {
        let bare =
            |message: &str| json!({"error": {"message": message, "type": "invalid_request_error"}});
        for body in [json!({}), json!({"messages": []}), json!({"messages": "x"})] {
            assert_eq!(
                parse(body),
                Err(bare("Missing or invalid 'messages' field"))
            );
        }
        for messages in [
            json!([{"role": "system", "content": "s"}]),
            json!([{"role": "user", "content": " "}]),
            json!([{"role": "user"}]),
            json!([{"role": "User", "content": "x"}]),
        ] {
            assert_eq!(
                parse(json!({"messages": messages})),
                Err(bare("No user message found in messages"))
            );
        }
        let error = parse(json!({"messages": [
            {"role": "assistant", "content": [{"type": "audio"}]}, {"role": "user", "content": "u"},
        ]}))
        .unwrap_err();
        assert_eq!(error["error"]["param"], "messages[0].content");
        assert_eq!(error["error"]["code"], "unsupported_content_type");
        assert_eq!(
            error["error"]["message"],
            "Unsupported content part type 'audio'. Only text and image_url/input_image parts are supported."
        );
    }

    #[test]
    fn images_are_validated_then_reported_unsupported() {
        let url = |value: &str| {
            parse(json!({"messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": value}}]}]}))
            .unwrap_err()
        };
        assert_eq!(url("ftp://x")["error"]["code"], "invalid_image_url");
        assert_eq!(
            url("data:text/plain,x")["error"]["code"],
            "unsupported_content_type"
        );
        assert_eq!(
            url("http://x/y.png")["error"]["message"],
            "Image inputs are not supported by this gateway yet."
        );
    }

    #[test]
    fn request_bool_matches_upstream_coercion() {
        assert!(coerce_request_bool(Some(&json!("YES"))));
        assert!(coerce_request_bool(Some(&json!(2))));
        assert!(!coerce_request_bool(Some(&json!("maybe"))));
        assert!(!coerce_request_bool(None));
    }
}
