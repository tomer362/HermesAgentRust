//! Telegram interaction helpers: inline keyboards, approval/slash-confirm/clarify prompt
//! builders, callback-query parsing and stale-tap detection, ported from upstream
//! `plugins/platforms/telegram/adapter.py` (`_send_exec_approval_prompt`, `send_slash_confirm`,
//! `send_clarify`) and `callback_answer.py`.

use serde_json::{Value, json};

use crate::platform::{ChatType, PlatformId, SessionSource};

/// Telegram truncates `answerCallbackQuery` text at 200 characters.
pub const TOAST_LIMIT: usize = 200;
/// Telegram callback_data is capped at 64 bytes in UTF-8.
pub const CALLBACK_DATA_LIMIT: usize = 64;

/// One inline button (label, callback_data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineButton {
    pub label: String,
    pub callback_data: String,
}

impl InlineButton {
    pub fn new(label: impl Into<String>, callback_data: impl Into<String>) -> Self {
        let mut callback_data = callback_data.into();
        if callback_data.len() > CALLBACK_DATA_LIMIT {
            let mut end = CALLBACK_DATA_LIMIT;
            while !callback_data.is_char_boundary(end) {
                end -= 1;
            }
            callback_data.truncate(end);
        }
        Self {
            label: truncate_utf16(label.into(), 64),
            callback_data,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"text": self.label, "callback_data": self.callback_data})
    }
}

/// Trim a string to at most `limit` UTF-16 code units, appending an ellipsis when cut.
pub fn truncate_utf16(text: String, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text;
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width + 1 > limit {
            break;
        }
        out.push(ch);
        units += width;
    }
    out.push('…');
    out
}

/// Telegram `InlineKeyboardMarkup` payload for rows of buttons.
pub fn inline_keyboard(rows: &[Vec<InlineButton>]) -> Value {
    json!({
        "inline_keyboard": rows
            .iter()
            .map(|row| row.iter().map(InlineButton::to_json).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    })
}

/// Split buttons two per row (upstream `_rows_of_two`).
pub fn rows_of_two(buttons: Vec<InlineButton>) -> Vec<Vec<InlineButton>> {
    buttons
        .chunks(2)
        .map(|chunk| chunk.to_vec())
        .collect::<Vec<_>>()
}

pub fn approval_buttons(approval_id: &str) -> Vec<Vec<InlineButton>> {
    approval_buttons_for(approval_id, true, true, true, false)
}

/// Approval buttons honouring the request's offered choices (two per row).
pub fn approval_buttons_for(
    approval_id: &str,
    allow_once: bool,
    allow_session: bool,
    allow_permanent: bool,
    smart_denied: bool,
) -> Vec<Vec<InlineButton>> {
    let mut buttons = Vec::new();
    if allow_once {
        buttons.push(InlineButton::new(
            "✅ Approve once",
            format!("ea:once:{approval_id}"),
        ));
    }
    if allow_session && !smart_denied {
        buttons.push(InlineButton::new(
            "🔁 Approve session",
            format!("ea:session:{approval_id}"),
        ));
    }
    if allow_permanent && allow_session && !smart_denied {
        buttons.push(InlineButton::new(
            "♾️ Approve always",
            format!("ea:always:{approval_id}"),
        ));
    }
    buttons.push(InlineButton::new(
        "❌ Deny",
        format!("ea:deny:{approval_id}"),
    ));
    rows_of_two(buttons)
}

pub fn slash_confirm_buttons(confirm_id: &str) -> Vec<Vec<InlineButton>> {
    vec![
        vec![
            InlineButton::new("✅ Approve once", format!("sc:once:{confirm_id}")),
            InlineButton::new("♾️ Always approve", format!("sc:always:{confirm_id}")),
        ],
        vec![InlineButton::new(
            "Cancel",
            format!("sc:cancel:{confirm_id}"),
        )],
    ]
}

pub fn clarify_buttons(clarify_id: &str, choices: &[String]) -> Option<Vec<Vec<InlineButton>>> {
    if choices.is_empty() {
        return None;
    }
    let mut rows: Vec<Vec<InlineButton>> = choices
        .iter()
        .enumerate()
        .map(|(index, _)| {
            vec![InlineButton::new(
                (index + 1).to_string(),
                format!("cl:{clarify_id}:{index}"),
            )]
        })
        .collect();
    rows.push(vec![InlineButton::new(
        "✏️ Other (type answer)",
        format!("cl:{clarify_id}:other"),
    )]);
    Some(rows)
}

/// Parsed `callback_data` for the prompts this adapter renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    Approval {
        choice: String,
        prompt_id: String,
    },
    SlashConfirm {
        choice: String,
        confirm_id: String,
    },
    Clarify {
        clarify_id: String,
        selection: String,
    },
}

impl CallbackAction {
    pub fn parse(data: &str) -> Option<Self> {
        let mut parts = data.splitn(3, ':');
        let prefix = parts.next()?;
        let middle = parts.next()?.to_owned();
        let last = parts.next()?.to_owned();
        if last.is_empty() {
            return None;
        }
        match prefix {
            "ea" if matches!(middle.as_str(), "once" | "session" | "always" | "deny") => {
                Some(Self::Approval {
                    choice: middle,
                    prompt_id: last,
                })
            }
            "sc" if matches!(middle.as_str(), "once" | "always" | "cancel") => {
                Some(Self::SlashConfirm {
                    choice: middle,
                    confirm_id: last,
                })
            }
            "cl" => Some(Self::Clarify {
                clarify_id: middle,
                selection: last,
            }),
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Approval { .. } => "approval",
            Self::SlashConfirm { .. } => "slash_confirm",
            Self::Clarify { .. } => "clarify",
        }
    }
}

/// Normalized callback query (upstream `CallbackQuery` fields used by the gateway).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackQuery {
    pub id: String,
    pub data: String,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub chat_id: String,
    pub message_id: Option<String>,
    pub thread_id: Option<String>,
    pub chat_type: ChatType,
    pub chat_name: Option<String>,
    pub message_text: Option<String>,
    pub is_topic: bool,
}

/// Parse an update's `callback_query` (or a bare callback query object).
pub fn parse_callback_query(value: &Value) -> Option<CallbackQuery> {
    let query = value.get("callback_query").unwrap_or(value);
    let id = query.get("id").and_then(Value::as_str)?.trim().to_owned();
    if id.is_empty() {
        return None;
    }
    let data = query
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let from = query.get("from");
    let user_id = from.and_then(|user| id_text(user.get("id")));
    let user_name = from.and_then(|user| {
        user.get("username")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                let first = user.get("first_name").and_then(Value::as_str)?;
                let last = user.get("last_name").and_then(Value::as_str);
                Some(last.map_or_else(|| first.to_owned(), |last| format!("{first} {last}")))
            })
            .filter(|name| !name.trim().is_empty())
    });
    let message = query.get("message");
    let chat = message.and_then(|message| message.get("chat"));
    let chat_id = chat
        .and_then(|chat| id_text(chat.get("id")))
        .or_else(|| user_id.clone())?;
    let thread_raw = message.and_then(|message| id_text(message.get("message_thread_id")));
    let is_topic = message
        .and_then(|message| message.get("is_topic_message"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_forum = chat
        .and_then(|chat| chat.get("is_forum"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kind = super::chat_type(
        chat.and_then(|chat| chat.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("private"),
        thread_raw.is_some() && (is_topic || is_forum),
    );
    let thread_id = thread_raw.filter(|_| {
        (kind == ChatType::Forum && (is_topic || is_forum)) || (kind == ChatType::Dm && is_topic)
    });
    Some(CallbackQuery {
        id,
        data,
        user_id,
        user_name,
        chat_id,
        message_id: message.and_then(|message| id_text(message.get("message_id"))),
        thread_id,
        chat_type: kind,
        chat_name: chat
            .and_then(|chat| chat.get("title").or_else(|| chat.get("username")))
            .and_then(Value::as_str)
            .map(str::to_owned),
        message_text: message
            .and_then(|message| message.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_topic,
    })
}

impl CallbackQuery {
    pub fn source(&self) -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("telegram"), self.chat_id.clone());
        source.chat_type = self.chat_type;
        source.chat_name.clone_from(&self.chat_name);
        source.user_id.clone_from(&self.user_id);
        source.user_name.clone_from(&self.user_name);
        source.thread_id.clone_from(&self.thread_id);
        source.message_id.clone_from(&self.message_id);
        source
    }
}

fn id_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    }
}

/// True when `answerCallbackQuery` failed because the query is older than its window.
pub fn is_stale_query_error(description: &str) -> bool {
    let text = description.to_ascii_lowercase();
    [
        "query is too old",
        "query id is invalid",
        "response timeout expired",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
}
