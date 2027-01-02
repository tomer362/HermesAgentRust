//! Inbound Telegram platform-event normalization (`edited_message` -> `message_edited`,
//! `message_reaction` -> `reaction`), modelled on upstream
//! `plugins/platforms/telegram/adapter.py::_normalize_platform_event` and the paired
//! auth-source extractors. The envelopes are additive hooks for `gateway_platform_event`
//! handlers; ordinary message dispatch stays unchanged.

use serde_json::{Value, json};

use crate::platform::{ChatType, PlatformId, SessionSource};

pub const MAX_EMOJI_CHARS: usize = 64;
pub const MAX_CUSTOM_EMOJI_IDS: usize = 64;
pub const MAX_ID_CHARS: usize = 128;
pub const MAX_EDITED_TEXT_CHARS: usize = 8192;

/// Stable hook envelope `{platform, event_type, payload}`.
#[derive(Debug, Clone, PartialEq)]
pub struct PlatformEvent {
    pub platform: &'static str,
    pub event_type: &'static str,
    pub payload: Value,
}

impl PlatformEvent {
    pub fn to_value(&self) -> Value {
        json!({
            "platform": self.platform,
            "event_type": self.event_type,
            "payload": self.payload,
        })
    }
}

fn id_like(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
}

fn clamp_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn normalize_reaction(update: &Value) -> Option<PlatformEvent> {
    let reaction = update.get("message_reaction")?.as_object()?;
    let chat_id = id_like(reaction.get("chat").and_then(|chat| chat.get("id")))?;
    let message_id = id_like(reaction.get("message_id"))?;
    let new_reaction = match reaction.get("new_reaction") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return None,
    };
    let mut emojis = Vec::new();
    let mut custom_emoji_ids = Vec::new();
    for entry in new_reaction.iter().take(MAX_CUSTOM_EMOJI_IDS) {
        if let Some(emoji) = entry
            .get("emoji")
            .and_then(Value::as_str)
            .filter(|emoji| !emoji.is_empty())
        {
            emojis.push(clamp_chars(emoji, MAX_EMOJI_CHARS));
        }
        if let Some(custom_id) = id_like(entry.get("custom_emoji_id")) {
            custom_emoji_ids.push(clamp_chars(&custom_id, MAX_ID_CHARS));
        }
    }
    Some(PlatformEvent {
        platform: "telegram",
        event_type: "reaction",
        payload: json!({
            "emojis": emojis,
            "custom_emoji_ids": custom_emoji_ids,
            "chat_id": clamp_chars(&chat_id, MAX_ID_CHARS),
            "message_id": clamp_chars(&message_id, MAX_ID_CHARS),
            "thread_id": Value::Null,
        }),
    })
}

fn normalize_message_edited(update: &Value) -> Option<PlatformEvent> {
    let message = update.get("edited_message")?.as_object()?;
    let chat_id = id_like(message.get("chat").and_then(|chat| chat.get("id")))?;
    let message_id = id_like(message.get("message_id"))?;
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str)
        .map(|text| clamp_chars(text, MAX_EDITED_TEXT_CHARS));
    let thread_id = if message
        .get("is_topic_message")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        id_like(message.get("message_thread_id")).map(|id| clamp_chars(&id, MAX_ID_CHARS))
    } else {
        None
    };
    let edited_at = message
        .get("edit_date")
        .and_then(Value::as_i64)
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|timestamp| clamp_chars(&timestamp.to_rfc3339(), 64));
    Some(PlatformEvent {
        platform: "telegram",
        event_type: "message_edited",
        payload: json!({
            "chat_id": clamp_chars(&chat_id, MAX_ID_CHARS),
            "message_id": clamp_chars(&message_id, MAX_ID_CHARS),
            "thread_id": thread_id,
            "text": text,
            "edited_at": edited_at,
        }),
    })
}

/// Normalize a Telegram update into a `gateway_platform_event` envelope, or `None` for update
/// types without one.
pub fn normalize_platform_event(update: &Value) -> Option<PlatformEvent> {
    if update.get("message_reaction").is_some() {
        return normalize_reaction(update);
    }
    if update.get("edited_message").is_some() {
        return normalize_message_edited(update);
    }
    None
}

fn display_name(user: &Value) -> Option<String> {
    user.get("username")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let first = user.get("first_name").and_then(Value::as_str)?;
            let last = user.get("last_name").and_then(Value::as_str);
            Some(last.map_or_else(|| first.to_owned(), |last| format!("{first} {last}")))
        })
        .or_else(|| user.get("title").and_then(Value::as_str).map(str::to_owned))
        .filter(|name| !name.trim().is_empty())
}

fn source_for_message(message: &Value, actor: &Value) -> Option<SessionSource> {
    let chat = message.get("chat")?;
    let chat_id = id_like(chat.get("id"))?;
    let user_id = id_like(actor.get("id"))?;
    let forum_chat = chat.get("is_forum").and_then(Value::as_bool) == Some(true);
    let kind = super::chat_type(
        chat.get("type")
            .and_then(Value::as_str)
            .unwrap_or("private"),
        forum_chat,
    );
    let thread_raw = id_like(message.get("message_thread_id"));
    let is_topic = message
        .get("is_topic_message")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let thread_id = if kind == ChatType::Forum {
        Some(thread_raw.unwrap_or_else(|| "1".to_owned()))
    } else {
        thread_raw.filter(|_| kind == ChatType::Dm && is_topic)
    };
    let mut source = SessionSource::new(PlatformId::new("telegram"), chat_id.clone());
    source.chat_type = kind;
    source.chat_name = chat
        .get("title")
        .or_else(|| chat.get("username"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    source.user_id = Some(user_id);
    source.user_name = display_name(actor);
    source.thread_id = thread_id;
    source.parent_chat_id =
        (kind == ChatType::Forum || kind == ChatType::Dm && is_topic).then_some(chat_id);
    source.is_bot = actor
        .get("is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    source.message_id = id_like(message.get("message_id"));
    Some(source)
}

/// Extract the actor/chat authorization source for a supported platform-event update. Returns
/// `None` for unsupported updates or updates missing the editor/reactor identity (fail closed).
pub fn platform_event_source(update: &Value) -> Option<SessionSource> {
    if let Some(reaction) = update.get("message_reaction") {
        let chat = reaction.get("chat")?;
        let actor = reaction
            .get("user")
            .or_else(|| reaction.get("actor_chat"))
            .filter(|actor| actor.is_object())?;
        let chat_id = id_like(chat.get("id"))?;
        let user_id = id_like(actor.get("id"))?;
        let forum_chat = chat.get("is_forum").and_then(Value::as_bool) == Some(true);
        let kind = super::chat_type(
            chat.get("type")
                .and_then(Value::as_str)
                .unwrap_or("private"),
            forum_chat,
        );
        let mut source = SessionSource::new(PlatformId::new("telegram"), chat_id.clone());
        source.chat_type = kind;
        source.chat_name = chat
            .get("title")
            .or_else(|| chat.get("username"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        source.user_id = Some(user_id);
        source.user_name = display_name(actor);
        source.is_bot = actor
            .get("is_bot")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        source.message_id = id_like(reaction.get("message_id"));
        return Some(source);
    }
    if let Some(message) = update.get("edited_message") {
        let actor = message
            .get("from")
            .or_else(|| message.get("sender_chat"))
            .filter(|actor| actor.is_object())?;
        return source_for_message(message, actor);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_reaction_envelope_and_bounds_fields() {
        let long_emoji = "😀".repeat(80);
        let update = json!({
            "update_id": 5,
            "message_reaction": {
                "chat": {"id": -100, "type": "supergroup", "title": "Team"},
                "message_id": 42,
                "user": {"id": 7, "username": "ann", "is_bot": false},
                "new_reaction": [
                    {"type": "emoji", "emoji": long_emoji},
                    {"type": "custom_emoji", "custom_emoji_id": "5368324170671202286"},
                    "not-an-object",
                ]
            }
        });
        let event = normalize_platform_event(&update).unwrap();
        assert_eq!(event.event_type, "reaction");
        let value = event.to_value();
        assert_eq!(value["platform"], json!("telegram"));
        assert_eq!(value["payload"]["chat_id"], json!("-100"));
        assert_eq!(value["payload"]["message_id"], json!("42"));
        assert_eq!(value["payload"]["thread_id"], Value::Null);
        assert_eq!(
            value["payload"]["emojis"][0]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            MAX_EMOJI_CHARS
        );
        assert_eq!(
            value["payload"]["custom_emoji_ids"][0],
            json!("5368324170671202286")
        );
        let source = platform_event_source(&update).unwrap();
        assert_eq!(source.chat_id, "-100");
        assert_eq!(source.user_id.as_deref(), Some("7"));
        assert_eq!(source.chat_type, ChatType::Group);

        // Reaction carrying only actor_chat and no reactions is still normalized.
        let actor_chat = json!({
            "message_reaction": {
                "chat": {"id": 42, "type": "private"},
                "message_id": 1,
                "actor_chat": {"id": -9, "title": "Channel"},
                "new_reaction": []
            }
        });
        let event = normalize_platform_event(&actor_chat).unwrap();
        assert_eq!(event.payload["emojis"], json!([]));
        let source = platform_event_source(&actor_chat).unwrap();
        assert_eq!(source.user_id.as_deref(), Some("-9"));
        assert_eq!(source.user_name.as_deref(), Some("Channel"));
        assert!(!source.is_bot);

        // Malformed shapes are ignored.
        assert!(
            normalize_platform_event(&json!({"message_reaction": {"chat": {"id": 1}}})).is_none()
        );
        assert!(
            normalize_platform_event(&json!({
                "message_reaction": {"chat": {"id": 1}, "message_id": 2, "new_reaction": "bad"}
            }))
            .is_none()
        );
    }

    #[test]
    fn normalizes_edited_message_with_topic_and_timestamp() {
        let update = json!({
            "update_id": 9,
            "edited_message": {
                "message_id": 8,
                "chat": {"id": -100, "type": "supergroup", "is_forum": true, "title": "Forum"},
                "from": {"id": 11, "username": "bob"},
                "message_thread_id": 9,
                "is_topic_message": true,
                "edit_date": 1767225600,
                "text": "edited text"
            }
        });
        let event = normalize_platform_event(&update).unwrap();
        assert_eq!(event.event_type, "message_edited");
        let payload = &event.payload;
        assert_eq!(payload["chat_id"], json!("-100"));
        assert_eq!(payload["message_id"], json!("8"));
        assert_eq!(payload["thread_id"], json!("9"));
        assert_eq!(payload["text"], json!("edited text"));
        assert_eq!(payload["edited_at"], json!("2026-01-01T00:00:00+00:00"));
        let source = platform_event_source(&update).unwrap();
        assert_eq!(source.chat_type, ChatType::Forum);
        assert_eq!(source.thread_id.as_deref(), Some("9"));
        assert_eq!(source.user_id.as_deref(), Some("11"));

        // Plain group message_thread_id is not a topic; caption is used when text is absent;
        // long text is bounded.
        let caption = json!({
            "edited_message": {
                "message_id": 2,
                "chat": {"id": -50, "type": "group"},
                "from": {"id": 3, "first_name": "Ann"},
                "message_thread_id": 4,
                "caption": "x".repeat(MAX_EDITED_TEXT_CHARS + 10)
            }
        });
        let event = normalize_platform_event(&caption).unwrap();
        assert_eq!(event.payload["thread_id"], Value::Null);
        assert_eq!(
            event.payload["text"].as_str().unwrap().chars().count(),
            MAX_EDITED_TEXT_CHARS
        );
        assert_eq!(event.payload["edited_at"], Value::Null);
        let source = platform_event_source(&caption).unwrap();
        assert_eq!(source.chat_type, ChatType::Group);
        assert_eq!(source.thread_id, None);
        assert_eq!(source.user_name.as_deref(), Some("Ann"));

        // Missing editor identity fails the auth-source extractor; ordinary messages have no event.
        assert!(
            platform_event_source(&json!({
                "edited_message": {
                    "message_id": 2, "chat": {"id": 1, "type": "private"}, "text": "x"
                }
            }))
            .is_none()
        );
        assert!(normalize_platform_event(&json!({"message": {"message_id": 1}})).is_none());
    }
}
