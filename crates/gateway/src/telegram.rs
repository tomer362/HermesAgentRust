//! Telegram Bot API platform, the core of upstream `plugins/platforms/telegram/adapter.py`.
//!
//! Inbound: `getUpdates` long polling (after `getMe` and `deleteWebhook`), text/captions and media
//! (photo, document, audio, voice, video, sticker), mapped to the gateway's source (`private` →
//! dm, `supergroup` → group or forum with its topic thread, `channel`). Media download uses
//! `getFile` + the file endpoint and caches into `<profile>/cache/...` through the shared SSRF
//! checked media layer. Group/forum routing honours `require_mention`, reply-to-bot and
//! free-response chats/topics. Outbound: `sendMessage`/media multipart uploads (policy checked),
//! `editMessageText` with overflow chunking, `sendMessageDraft` streaming drafts,
//! `setMessageReaction` (+ lifecycle 👀/👍/👎), `sendChatAction` typing, inline-keyboard
//! approval/slash-confirm/clarify prompts with authorized callback-query handling, model/choice
//! pickers (`telegram/pickers.rs`, `picker_labels.rs`), inline-mode command picker
//! (`telegram/inline_picker.rs`), browser-vault ForceReply code capture (`telegram/vault_code.rs`)
//! and command-menu registration with lazy forum scopes (`telegram/menu.rs`). MarkdownV2
//! formatting, albums, webhooks, fallback IPs, the polling watchdog and document text inlining are
//! implemented in `telegram/{format,album,webhook,network,watchdog}.rs`.
//!
//! Remaining gaps: rich-message (`sendRichMessage`) formatting. Telegram expensive-model picker
//! confirmation, live config gate refresh, slash-confirm callback resolution through
//! `slash_confirm.rs`, DM topic seed messages, inbound `edited_message`/`message_reaction`
//! triggers, DM topic creation/lane persistence, pairing-store callback authorization and CLI
//! command-registry projection are implemented (see `docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`,
//! depth slices 5 and 7).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, is_authorized_with_config};
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::pairing::PairingStore;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

mod album;
mod events;
mod format;
mod inline_picker;
mod interactions;
mod live_config;
mod menu;
mod network;
mod picker_labels;
mod pickers;
mod topics;
mod vault_code;
mod watchdog;
mod webhook;
pub mod interactions_api {
    pub use super::interactions::*;
}
use album::{ALBUM_LIMIT, AlbumBuffer};
pub use events::{PlatformEvent, platform_event_source};
use format::markdown_to_markdown_v2;
pub use inline_picker::{InlineCommand, InlineResult, build_inline_results, filter_catalog};
pub use topics::dm_topics_path;
/// Inbound platform-event hook (`edited_message`/`message_reaction` envelopes with an authorized
/// source); ordinary message dispatch stays unchanged.
pub type PlatformEventHandler = Arc<dyn Fn(PlatformEvent, SessionSource) + Send + Sync>;
use interactions::{
    CallbackAction, CallbackQuery, approval_buttons_for, clarify_buttons, inline_keyboard,
    is_stale_query_error, parse_callback_query, slash_confirm_buttons, truncate_utf16,
};
pub use menu::{
    BotCommand, CommandMenuConfig, MenuCandidate, MenuSource, PriorityMode, TelegramMenuSummary,
    build_menu_commands, merge_menu_candidates, process_command_catalog,
    set_process_command_catalog,
};
pub use pickers::{
    ChoiceSelectedCallback, ChoiceSelectedFuture, ModelSelectedCallback, ModelSelectedFuture,
    ModelWarning, ModelWarningCallback,
};
pub use vault_code::{VaultCodeClock, VaultCodeSubmit};
use watchdog::{PollingWatchdog, WatchdogAction};
use webhook::TelegramWebhookConfig;

/// Text-readable document extensions inlined into the inbound event body.
pub const TEXT_INJECT_EXTS: &[&str] = &[
    ".txt", ".md", ".csv", ".json", ".xml", ".yaml", ".yml", ".log", ".py", ".js", ".ts", ".html",
    ".css",
];
/// Cap on inlined inbound document text (100 KiB).
pub const MAX_TEXT_INJECT_BYTES: u64 = 100 * 1024;

/// Upstream `TelegramAdapter.MAX_MESSAGE_LENGTH` (UTF-16 code units).
pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const DEFAULT_BASE_URL: &str = "https://api.telegram.org/bot";
/// Long-poll wait inside `getUpdates`.
const POLL_TIMEOUT_SECS: u64 = 30;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A 429 asking to wait at most this long is retried once inside `send`.
const MAX_INLINE_RETRY_AFTER: f64 = 10.0;
const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;

/// Upstream's Telegram authorization env names (`plugins/platforms/telegram/gateway_env.py`).
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("TELEGRAM_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("TELEGRAM_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: Some("TELEGRAM_ALLOW_BOTS".to_owned()),
        group_users_env: Some("TELEGRAM_GROUP_ALLOWED_USERS".to_owned()),
        group_chats_env: Some("TELEGRAM_GROUP_ALLOWED_CHATS".to_owned()),
        allowlist_suppresses_pairing: true,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    pub id: String,
    pub username: Option<String>,
}

#[derive(Debug, Clone)]
struct PromptState {
    session_key: String,
    choices: Vec<String>,
    resolved: bool,
}

#[derive(Debug, Clone)]
struct TelegramApprovalCard {
    chat_id: String,
    message_id: String,
    prompt_id: String,
    text: String,
}

pub struct TelegramPlatform {
    client: reqwest::Client,
    /// `base_url` with the token appended, without a trailing slash.
    endpoint: String,
    /// `file/bot<token>` endpoint for `getFile` downloads.
    file_endpoint: String,
    token: String,
    base_host: String,
    base_port: u16,
    fallback_ips: Vec<String>,
    fallback_clients: Mutex<Vec<(String, reqwest::Client)>>,
    fallback_sticky: Mutex<Option<String>>,
    webhook: Mutex<Option<TelegramWebhookConfig>>,
    bound_addr: Mutex<Option<std::net::SocketAddr>>,
    poll_timeout: u64,
    bot: Mutex<Option<BotInfo>>,
    config: Option<PlatformConfig>,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    max_download_bytes: u64,
    transcode_tools: Option<media::TranscodeTools>,
    callbacks: bool,
    approval_prompts: Mutex<HashMap<String, PromptState>>,
    approval_requests: Mutex<HashMap<String, String>>,
    approval_cards: Mutex<HashMap<String, TelegramApprovalCard>>,
    approval_registry: Mutex<Option<std::sync::Arc<crate::approval::ApprovalRegistry>>>,
    slash_confirms: Mutex<HashMap<String, PromptState>>,
    clarify_prompts: Mutex<HashMap<String, PromptState>>,
    clarify_registry: Mutex<Option<std::sync::Arc<crate::clarify::ClarifyRegistry>>>,
    interaction_decisions: Mutex<Vec<Value>>,
    next_prompt_id: AtomicU64,
    model_picker_state: Mutex<HashMap<String, pickers::ModelPickerState>>,
    choice_picker_state: Mutex<HashMap<String, pickers::ChoicePickerState>>,
    inline_catalog: Mutex<Vec<InlineCommand>>,
    vault_code_replies: Mutex<HashMap<(String, String), vault_code::CodeReply>>,
    vault_code_retired: Mutex<VecDeque<((String, String), String)>>,
    vault_clock_ms: VaultCodeClock,
    menu_commands_override: Mutex<Option<Vec<MenuCandidate>>>,
    process_command_catalog: Mutex<Vec<MenuCandidate>>,
    command_menu_commands: Mutex<Vec<BotCommand>>,
    menu_fingerprint: Mutex<String>,
    forum_commands_registered: Mutex<HashSet<String>>,
    forum_commands_lock: tokio::sync::Mutex<()>,
    platform_event_handler: Mutex<Option<PlatformEventHandler>>,
    platform_event_hook: Mutex<Option<crate::platform::PlatformEventHook>>,
    topic_lanes: Mutex<HashMap<String, i64>>,
    pairing: Mutex<Option<PairingStore>>,
    live_gates: Mutex<Option<live_config::TelegramLiveGates>>,
    live_config: Mutex<Option<crate::live_config::LiveConfigWatch>>,
    model_warning: Mutex<Option<pickers::ModelWarningCallback>>,
    slash_confirm_registry: Mutex<Option<Arc<crate::slash_confirm::SlashConfirmRegistry>>>,
}

/// A Bot API failure: `error_code`, `description`, `parameters.retry_after`.
#[derive(Debug)]
struct ApiError {
    code: Option<u16>,
    description: String,
    retry_after: Option<f64>,
}

enum PollOutcome {
    Api(ApiError),
    Watchdog(String),
}

impl From<ApiError> for PollOutcome {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(formatter, "Telegram API error {code}: {}", self.description),
            None => write!(formatter, "Telegram request failed: {}", self.description),
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    fn kind(&self) -> SendErrorKind {
        let text = self.description.to_ascii_lowercase();
        match self.code {
            Some(429) => SendErrorKind::RateLimited,
            Some(403) => SendErrorKind::Forbidden,
            Some(400) if text.contains("too long") => SendErrorKind::TooLong,
            Some(400) if text.contains("can't parse") || text.contains("can't find end") => {
                SendErrorKind::BadFormat
            }
            Some(400) if text.contains("not found") => SendErrorKind::NotFound,
            Some(code) if code >= 500 => SendErrorKind::Transient,
            None => SendErrorKind::Transient,
            _ => SendErrorKind::Unknown,
        }
    }
}

/// Remove the token from an error so it never reaches logs.
fn redact(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "<redacted>")
    }
}

/// Telegram chat type → gateway chat type (upstream `_normalize_chat_type`).
pub fn chat_type(kind: &str, is_forum: bool) -> ChatType {
    match kind.trim().to_ascii_lowercase().as_str() {
        "supergroup" if is_forum => ChatType::Forum,
        "group" | "supergroup" => ChatType::Group,
        "channel" => ChatType::Channel,
        _ => ChatType::Dm,
    }
}

fn id_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    }
}

fn media_kind(attachment_kind: MessageType, mime: Option<&str>) -> MediaKind {
    match attachment_kind {
        MessageType::Photo => MediaKind::Image,
        MessageType::Video | MessageType::Sticker => MediaKind::Video,
        MessageType::Audio | MessageType::Voice => MediaKind::Audio,
        _ => mime.map_or(MediaKind::Document, MediaKind::from_mime),
    }
}

fn default_extension(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => ".jpg",
        MediaKind::Audio => ".ogg",
        MediaKind::Video => ".mp4",
        MediaKind::Document => ".bin",
    }
}

fn file_extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| format!(".{ext}"))
}

/// Media attachments carried by a Telegram `message` object.
pub fn message_media(message: &Value) -> Vec<MediaAttachment> {
    let mut attachments = Vec::new();
    let mut push = |kind: MessageType,
                    source: &Value,
                    default_mime: Option<&str>,
                    default_name: Option<&str>| {
        let Some(file_id) = source
            .get("file_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let mime_type = source
            .get("mime_type")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| default_mime.map(str::to_owned));
        let file_name = source
            .get("file_name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| default_name.map(str::to_owned));
        attachments.push(MediaAttachment {
            kind,
            location: format!("telegram-file:{file_id}"),
            mime_type,
            file_name,
        });
    };
    if let Some(photos) = message.get("photo").and_then(Value::as_array)
        && let Some(largest) = photos
            .iter()
            .max_by_key(|photo| photo.get("file_size").and_then(Value::as_u64).unwrap_or(0))
    {
        push(
            MessageType::Photo,
            largest,
            Some("image/jpeg"),
            Some("photo.jpg"),
        );
    }
    if let Some(document) = message.get("document").filter(|value| value.is_object()) {
        push(MessageType::Document, document, None, None);
    }
    if let Some(video) = message.get("video").filter(|value| value.is_object()) {
        push(
            MessageType::Video,
            video,
            Some("video/mp4"),
            Some("video.mp4"),
        );
    }
    if let Some(video_note) = message.get("video_note").filter(|value| value.is_object()) {
        push(
            MessageType::Video,
            video_note,
            Some("video/mp4"),
            Some("video.mp4"),
        );
    }
    if let Some(animation) = message.get("animation").filter(|value| value.is_object()) {
        push(MessageType::Video, animation, Some("video/mp4"), None);
    }
    if let Some(audio) = message.get("audio").filter(|value| value.is_object()) {
        push(MessageType::Audio, audio, Some("audio/mpeg"), None);
    }
    if let Some(voice) = message.get("voice").filter(|value| value.is_object()) {
        push(
            MessageType::Voice,
            voice,
            Some("audio/ogg"),
            Some("voice.ogg"),
        );
    }
    if let Some(sticker) = message.get("sticker").filter(|value| value.is_object()) {
        push(
            MessageType::Sticker,
            sticker,
            Some("image/webp"),
            Some("sticker.webp"),
        );
    }
    attachments
}

fn event_message_type(media: &[MediaAttachment], text_is_command: bool) -> MessageType {
    if text_is_command {
        return MessageType::Command;
    }
    media
        .first()
        .map_or(MessageType::Text, |attachment| attachment.kind)
}

fn parse_metadata_i64(metadata: Option<&Value>, keys: &[&str]) -> Option<i64> {
    let metadata = metadata?;
    for key in keys {
        let Some(value) = metadata.get(*key) else {
            continue;
        };
        let parsed = match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        if parsed.is_some() {
            return parsed;
        }
    }
    None
}

fn metadata_direct_topic_id(metadata: Option<&Value>) -> Option<i64> {
    parse_metadata_i64(
        metadata,
        &[
            "direct_messages_topic_id",
            "telegram_direct_messages_topic_id",
        ],
    )
}

fn metadata_thread_id(metadata: Option<&Value>) -> Option<i64> {
    let thread = parse_metadata_i64(metadata, &["thread_id", "message_thread_id"])?;
    // A forum's General topic is addressed without `message_thread_id` (Bot API rejects 1).
    (thread != 1).then_some(thread)
}

fn apply_topic_fields_json(body: &mut Value, metadata: Option<&Value>) {
    if let Some(direct) = metadata_direct_topic_id(metadata) {
        body["direct_messages_topic_id"] = json!(direct);
    } else if let Some(thread) = metadata_thread_id(metadata) {
        body["message_thread_id"] = json!(thread);
    }
}

fn apply_topic_fields_form(
    mut form: reqwest::multipart::Form,
    metadata: Option<&Value>,
) -> reqwest::multipart::Form {
    if let Some(direct) = metadata_direct_topic_id(metadata) {
        form = form.text("direct_messages_topic_id", direct.to_string());
    } else if let Some(thread) = metadata_thread_id(metadata) {
        form = form.text("message_thread_id", thread.to_string());
    }
    form
}

/// The gateway event for a `message` object, or `None` when it carries neither text nor media.
pub fn message_event(message: &Value) -> Option<MessageEvent> {
    let media = message_media(message);
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if text.is_empty() && media.is_empty() {
        return None;
    }
    let chat = message.get("chat")?;
    let user = message.get("from");
    let mut user_id = user.and_then(|user| id_text(user.get("id")));
    let mut user_name = user.and_then(|user| {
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
    // A channel post has no sender: authorize the sender chat instead.
    if user_id.is_none()
        && let Some(sender_chat) = message.get("sender_chat")
    {
        user_id = id_text(sender_chat.get("id"));
        if user_name.is_none() {
            user_name = sender_chat
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }
    let chat_id = id_text(chat.get("id")).or_else(|| user_id.clone())?;
    let thread_raw = id_text(message.get("message_thread_id"));
    let is_topic = message
        .get("is_topic_message")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let forum_chat = chat.get("is_forum").and_then(Value::as_bool) == Some(true);
    let kind = chat_type(
        chat.get("type")
            .and_then(Value::as_str)
            .unwrap_or("private"),
        forum_chat,
    );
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
    source.user_id = user_id;
    source.user_name = user_name;
    source.thread_id = thread_id;
    source.parent_chat_id =
        (kind == ChatType::Forum || kind == ChatType::Dm && is_topic).then(|| chat_id.clone());
    source.is_bot = user
        .and_then(|user| user.get("is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message_id = id_text(message.get("message_id"));
    source.message_id.clone_from(&message_id);
    let mut event = MessageEvent::text(source, text);
    event.message_type = event_message_type(&media, event.message_type == MessageType::Command);
    event.media = media;
    event.message_id = message_id;
    event.reply_to_message_id = message
        .get("reply_to_message")
        .and_then(|reply| id_text(reply.get("message_id")));
    event.reply_to_text = message
        .get("reply_to_message")
        .and_then(|reply| reply.get("text").or_else(|| reply.get("caption")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    #[allow(clippy::cast_precision_loss)]
    {
        event.timestamp = message
            .get("date")
            .and_then(Value::as_i64)
            .map(|at| at as f64);
    }
    Some(event)
}

fn text_bytes_utf16_slice(text: &str, offset: usize, length: usize) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = offset.checked_add(length)?;
    if end > units.len() {
        return None;
    }
    String::from_utf16(&units[offset..end]).ok()
}

/// True when `message` explicitly mentions the bot through Telegram entities (or the narrow
/// raw-text fallback when Telegram supplied no entities).
pub fn message_mentions_bot(
    message: &Value,
    bot_username: Option<&str>,
    bot_id: Option<&str>,
) -> bool {
    let username = bot_username
        .map(|name| name.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|name| !name.is_empty());
    let expected = username.as_ref().map(|name| format!("@{name}"));
    let sources = [
        (message.get("text"), message.get("entities")),
        (message.get("caption"), message.get("caption_entities")),
    ];
    for (text, entities) in sources {
        let Some(text) = text.and_then(Value::as_str) else {
            continue;
        };
        let entities = entities
            .and_then(Value::as_array)
            .filter(|array| !array.is_empty());
        if let Some(entities) = entities {
            for entity in entities {
                let kind = entity.get("type").and_then(Value::as_str).unwrap_or("");
                let offset = entity
                    .get("offset")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let length = entity
                    .get("length")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let (Some(offset), Some(length)) = (offset, length) else {
                    continue;
                };
                let Some(span) = text_bytes_utf16_slice(text, offset, length) else {
                    continue;
                };
                match kind {
                    "mention" => {
                        if let Some(expected) = expected.as_deref()
                            && span.trim().to_ascii_lowercase() == expected
                        {
                            return true;
                        }
                    }
                    "text_mention" => {
                        let mentioned_id =
                            entity.get("user").and_then(|user| id_text(user.get("id")));
                        if mentioned_id.is_some()
                            && bot_id.is_some()
                            && mentioned_id.as_deref() == bot_id
                        {
                            return true;
                        }
                    }
                    "bot_command" => {
                        if let Some(expected) = expected.as_deref()
                            && let Some((_, target)) = span.split_once('@')
                            && format!("@{}", target.trim().to_ascii_lowercase()) == expected
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }
        if let Some(username) = username.as_deref() {
            static FALLBACK: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"(?i)@([A-Za-z0-9_]{2,31})\b").unwrap());
            if FALLBACK.captures_iter(text).any(|capture| {
                let Some(full) = capture.get(0) else {
                    return false;
                };
                let preceding = text[..full.start()].chars().next_back();
                if preceding.is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '/')) {
                    return false;
                }
                capture
                    .get(1)
                    .is_some_and(|handle| handle.as_str().eq_ignore_ascii_case(username))
            }) {
                return true;
            }
        }
    }
    false
}

/// Strip the bot's own `@username` handle (and `/cmd@username` suffix) from a trigger text.
pub fn clean_trigger_text(text: &str, bot_username: Option<&str>) -> String {
    let Some(username) = bot_username
        .map(|name| name.trim().trim_start_matches('@'))
        .filter(|name| !name.is_empty())
    else {
        return text.to_owned();
    };
    static SPACING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \t]{2,}").expect("whitespace regex"));
    let escaped = regex::escape(username);
    let mention = Regex::new(&format!(r"(?i)(^|[\s(])@{}", escaped)).ok();
    let mut cleaned = if let Some(mention) = mention {
        mention
            .replace_all(text, |captures: &regex::Captures<'_>| {
                captures
                    .get(1)
                    .map_or(String::new(), |m| m.as_str().to_owned())
            })
            .into_owned()
    } else {
        text.to_owned()
    };
    let command = Regex::new(&format!(r"(?i)^(/[A-Za-z0-9_]+)@{}", escaped)).ok();
    if let Some(command) = command {
        cleaned = command.replace(&cleaned, "$1").into_owned();
    }
    let cleaned = SPACING.replace_all(cleaned.trim(), " ").into_owned();
    cleaned.trim().to_owned()
}

fn message_is_reply_to_bot(message: &Value, bot: &BotInfo) -> bool {
    let Some(reply) = message.get("reply_to_message") else {
        return false;
    };
    // A forum topic's seed message is not a reply to the bot.
    if reply.get("forum_topic_created").is_some()
        && message.get("message_thread_id").is_some_and(|thread| {
            id_text(reply.get("message_id")).as_deref() == id_text(Some(thread)).as_deref()
        })
    {
        return false;
    }
    let from_id = reply.get("from").and_then(|user| id_text(user.get("id")));
    !bot.id.is_empty() && from_id.as_deref() == Some(bot.id.as_str())
}

impl TelegramPlatform {
    pub fn new(token: &str, base_url: Option<&str>) -> Result<Self> {
        let token = token.trim();
        if token.is_empty() {
            bail!("a Telegram bot token is required");
        }
        let base = base_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_BASE_URL);
        let endpoint = format!("{base}{token}");
        let parsed_base = reqwest::Url::parse(&endpoint).ok();
        let base_host = parsed_base
            .as_ref()
            .and_then(reqwest::Url::host_str)
            .unwrap_or("api.telegram.org")
            .to_owned();
        let base_port = parsed_base
            .as_ref()
            .and_then(reqwest::Url::port_or_known_default)
            .unwrap_or(443);
        let client = crate::proxy::client_builder("TELEGRAM_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Telegram HTTP client")?;
        let file_base = base.strip_suffix("bot").map_or_else(
            || format!("{base}file/bot"),
            |prefix| format!("{prefix}file/bot"),
        );
        let env = |name: &str| hermes_config::credentials::get(name);
        let fallback_ips =
            network::fallback_ips_from_config(&std::collections::BTreeMap::new(), &env, false);
        Ok(Self {
            client,
            endpoint,
            file_endpoint: format!("{file_base}{token}"),
            token: token.to_owned(),
            base_host,
            base_port,
            fallback_ips,
            fallback_clients: Mutex::default(),
            fallback_sticky: Mutex::default(),
            webhook: Mutex::default(),
            bound_addr: Mutex::default(),
            poll_timeout: POLL_TIMEOUT_SECS,
            bot: Mutex::default(),
            config: None,
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            transcode_tools: None,
            callbacks: false,
            approval_prompts: Mutex::default(),
            approval_requests: Mutex::default(),
            approval_cards: Mutex::default(),
            approval_registry: Mutex::default(),
            slash_confirms: Mutex::default(),
            clarify_prompts: Mutex::default(),
            clarify_registry: Mutex::default(),
            interaction_decisions: Mutex::default(),
            next_prompt_id: AtomicU64::new(1),
            model_picker_state: Mutex::default(),
            choice_picker_state: Mutex::default(),
            inline_catalog: Mutex::default(),
            vault_code_replies: Mutex::default(),
            vault_code_retired: Mutex::default(),
            vault_clock_ms: vault_code::default_vault_clock(),
            menu_commands_override: Mutex::default(),
            process_command_catalog: Mutex::default(),
            command_menu_commands: Mutex::default(),
            menu_fingerprint: Mutex::default(),
            forum_commands_registered: Mutex::default(),
            forum_commands_lock: tokio::sync::Mutex::new(()),
            platform_event_handler: Mutex::default(),
            platform_event_hook: Mutex::default(),
            topic_lanes: Mutex::default(),
            pairing: Mutex::default(),
            live_gates: Mutex::default(),
            live_config: Mutex::default(),
            model_warning: Mutex::default(),
            slash_confirm_registry: Mutex::default(),
        })
    }

    /// Inject external transcode tools (tests and deterministic deployments).
    #[must_use]
    pub fn with_transcode_tools(mut self, tools: media::TranscodeTools) -> Self {
        self.transcode_tools = Some(tools);
        self
    }

    fn transcode_tools(&self) -> media::TranscodeTools {
        self.transcode_tools
            .clone()
            .unwrap_or_else(media::TranscodeTools::discover)
    }

    /// Override the file download endpoint (defaults to deriving `file/bot<token>` from `base_url`).
    #[must_use]
    pub fn with_file_base_url(mut self, base_file_url: &str) -> Self {
        let base = base_file_url.trim().trim_end_matches('/');
        if !base.is_empty() {
            self.file_endpoint = if base.ends_with("bot") || base.ends_with(&self.token) {
                base.to_owned()
            } else {
                format!("{base}{}", self.token)
            };
        }
        self
    }

    /// Shorter long-poll waits, for tests against a local server.
    #[must_use]
    pub fn with_poll_timeout(mut self, seconds: u64) -> Self {
        self.poll_timeout = seconds;
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: PlatformConfig) -> Self {
        if let Some(configured) = config.extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("TELEGRAM_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.client = client;
        }
        self.config = Some(config);
        self.refresh_fallback_from_config();
        self
    }

    /// Watch the owning profile's `config.yaml` and refresh Telegram gate lists/channel prompts
    /// without a reconnect (upstream `refresh_telegram_gates`). Requires `with_profile`.
    #[must_use]
    pub fn with_live_config_watch(self) -> Self {
        if let Some(profile) = self.profile.clone() {
            let extra = self
                .config
                .as_ref()
                .map(|config| config.extra.clone())
                .unwrap_or_default();
            *self
                .live_gates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(live_config::TelegramLiveGates::from_extra(&extra));
            *self
                .live_config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                crate::live_config::LiveConfigWatch::new(profile, "telegram", extra),
            );
        }
        self
    }

    /// Install the selection-warning guard for the model picker (expensive model confirmation).
    #[must_use]
    pub fn with_model_warning(self, callback: pickers::ModelWarningCallback) -> Self {
        *self
            .model_warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
        self
    }

    /// Attach the live slash-command confirmation registry so callback buttons run the pending
    /// handler and send its result as a follow-up message.
    #[must_use]
    pub fn with_slash_confirm_registry(
        self,
        registry: Arc<crate::slash_confirm::SlashConfirmRegistry>,
    ) -> Self {
        *self
            .slash_confirm_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
        self
    }

    /// Override the hostname-preserving IPv4 fallback list (`TELEGRAM_FALLBACK_IPS`).
    /// Normalized/capped; private/loopback entries require `with_allow_private_urls(true)`.
    #[must_use]
    pub fn with_fallback_ips(mut self, ips: impl IntoIterator<Item = String>) -> Self {
        let allow_private = self.allow_private_urls;
        self.fallback_ips =
            network::cap_fallback_ips(&network::normalize_fallback_ips(ips, allow_private));
        self.rebuild_fallback_clients();
        self
    }

    fn refresh_fallback_from_config(&mut self) {
        let env = |name: &str| hermes_config::credentials::get(name);
        let configured = self
            .config
            .as_ref()
            .map(|config| {
                network::fallback_ips_from_config(&config.extra, &env, self.allow_private_urls)
            })
            .unwrap_or_default();
        if !configured.is_empty() || self.fallback_ips.is_empty() {
            self.fallback_ips = configured;
        }
        self.rebuild_fallback_clients();
    }

    fn configured_proxy_url(&self) -> Option<String> {
        self.config
            .as_ref()
            .and_then(|config| config.extra.get("proxy_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    fn rebuild_fallback_clients(&mut self) {
        let mut clients = Vec::new();
        *self
            .fallback_sticky
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if self.fallback_ips.is_empty() {
            *self
                .fallback_clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = clients;
            return;
        }
        let env = |name: &str| hermes_config::credentials::get(name);
        let proxy = self.configured_proxy_url();
        let targets = network::proxy_target_hosts(Some(&self.endpoint), &self.fallback_ips);
        let target_host = targets
            .first()
            .map_or(network::TELEGRAM_API_HOST, String::as_str);
        let proxied = crate::proxy::resolve_proxy_for_host(
            "TELEGRAM_PROXY",
            proxy.as_deref(),
            target_host,
            &env,
        )
        .is_some();
        let custom_host = self.base_host != network::TELEGRAM_API_HOST;
        if proxied || (custom_host && !self.allow_private_urls) {
            *self
                .fallback_clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = clients;
            return;
        }
        for ip in &self.fallback_ips {
            if let Some(client) = network::fallback_client_builder(
                "TELEGRAM_PROXY",
                None,
                &self.base_host,
                ip,
                self.base_port,
            ) {
                clients.push((ip.clone(), client));
            }
        }
        *self
            .fallback_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = clients;
    }

    fn fallback_attempt_clients(&self) -> Vec<(Option<String>, reqwest::Client)> {
        let clients = self
            .fallback_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if clients.is_empty() {
            return vec![(None, self.client.clone())];
        }
        let sticky = self
            .fallback_sticky
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let available: Vec<String> = clients.iter().map(|(ip, _)| ip.clone()).collect();
        let mut attempts = Vec::new();
        for candidate in network::fallback_attempt_order(sticky.as_deref(), &available) {
            match candidate {
                Some(ip) => {
                    if let Some((_, client)) = clients.iter().find(|(known, _)| known == &ip) {
                        attempts.push((Some(ip), client.clone()));
                    }
                }
                None => attempts.push((None, self.client.clone())),
            }
        }
        attempts
    }

    /// Bound address of the webhook server once `listen` has started it.
    pub fn webhook_addr(&self) -> Option<std::net::SocketAddr> {
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn resolve_webhook_config(&self) -> Result<Option<TelegramWebhookConfig>> {
        let env = |name: &str| hermes_config::credentials::get(name);
        let empty = std::collections::BTreeMap::new();
        let extra = self.config.as_ref().map_or(&empty, |config| &config.extra);
        TelegramWebhookConfig::from_config(extra, &env).map_err(|error| anyhow::anyhow!(error))
    }

    #[must_use]
    pub fn with_allowed_users(mut self, users: impl IntoIterator<Item = String>) -> Self {
        let joined = users.into_iter().collect::<Vec<_>>().join(",");
        let mut config = self.config.take().unwrap_or_default();
        config
            .extra
            .insert("allowed_users".to_owned(), Value::String(joined));
        self.config = Some(config);
        self
    }

    #[must_use]
    pub fn with_callbacks(mut self, enabled: bool) -> Self {
        self.callbacks = enabled;
        self
    }

    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = Some(policy);
        self
    }

    /// Allow private/loopback download URLs and private fallback IPs (tests only; production
    /// SSRF fallback default is strict).
    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self.refresh_fallback_from_config();
        self
    }

    #[must_use]
    pub fn with_max_download_bytes(mut self, bytes: u64) -> Self {
        self.max_download_bytes = bytes;
        self
    }

    /// Inject the inline-mode command catalog (`@bot <query>`); without an injection the
    /// configured command menu is used.
    #[must_use]
    pub fn with_inline_catalog(self, commands: Vec<InlineCommand>) -> Self {
        *self
            .inline_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = commands;
        self
    }

    /// Inject the command menu registered on connect / lazily for forum chats.
    #[must_use]
    pub fn with_command_menu(self, commands: Vec<(String, String)>) -> Self {
        *self
            .menu_commands_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(menu::menu_override(commands));
        self
    }

    /// Project the CLI command registry into the Telegram menu and inline catalog (merged with
    /// configured `command_menu.commands`, which keep precedence).
    #[must_use]
    pub fn with_process_command_catalog(self, commands: Vec<(String, String)>) -> Self {
        *self
            .process_command_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = menu::menu_override(commands);
        self
    }

    /// Register the inbound platform-event hook (`edited_message`/`message_reaction`).
    #[must_use]
    pub fn with_platform_event_handler(
        self,
        handler: impl Fn(PlatformEvent, SessionSource) + Send + Sync + 'static,
    ) -> Self {
        *self
            .platform_event_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Arc::new(handler) as PlatformEventHandler);
        self
    }

    /// Inject the profile pairing store consulted for callback/inline/vault authorization.
    #[must_use]
    pub fn with_pairing_store(self, store: PairingStore) -> Self {
        *self
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
        self
    }

    fn pairing_store(&self) -> Option<PairingStore> {
        if let Some(store) = self
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Some(store);
        }
        let root = self.profile.as_deref()?;
        let store = PairingStore::open(root, None).ok()?;
        *self
            .pairing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store.clone());
        Some(store)
    }

    /// Override the clock used for vault-code prompt expiry (tests / deterministic hosts).
    #[must_use]
    pub fn with_vault_clock_ms(mut self, clock: VaultCodeClock) -> Self {
        self.vault_clock_ms = clock;
        self
    }

    pub fn interaction_decisions(&self) -> Vec<Value> {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record_decision(&self, decision: Value) {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(decision);
    }

    /// Reload Telegram gate keys from the owning profile `config.yaml` when its identity changed.
    fn refresh_live_config(&self) {
        let polled = {
            let mut watch = self
                .live_config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(watch) = watch.as_mut() else {
                return;
            };
            watch.poll()
        };
        match polled {
            crate::live_config::LiveConfigPoll::Unchanged => {}
            crate::live_config::LiveConfigPoll::Failed { error, first_time } => {
                if first_time {
                    eprintln!(
                        "[telegram] config.yaml changed but cannot be loaded; keeping the current gates: {error}"
                    );
                }
            }
            crate::live_config::LiveConfigPoll::Reloaded(extra) => {
                *self
                    .live_gates
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(live_config::TelegramLiveGates::from_extra(&extra));
            }
        }
    }

    fn live_gates_snapshot(&self) -> Option<live_config::TelegramLiveGates> {
        self.live_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Effective platform config for authorization checks: live gate keys override the
    /// connect-time extra snapshot (and keys removed by an edit are cleared).
    fn live_authz_config(&self) -> Option<PlatformConfig> {
        let base = self.config.as_ref()?;
        let Some(gates) = self.live_gates_snapshot() else {
            return Some(base.clone());
        };
        let mut extra = base.extra.clone();
        for key in live_config::LIVE_GATE_KEYS {
            match gates.get(key) {
                Some(value) => {
                    extra.insert((*key).to_owned(), value.clone());
                }
                None => {
                    extra.remove(*key);
                }
            }
        }
        Some(PlatformConfig {
            extra,
            ..base.clone()
        })
    }

    fn channel_prompt_for(&self, channel_id: &str, parent_id: Option<&str>) -> Option<String> {
        if let Some(gates) = self.live_gates_snapshot() {
            return gates.channel_prompt(channel_id, parent_id);
        }
        self.config.as_ref().and_then(|config| {
            crate::channel_config::resolve_channel_prompt(&config.extra, channel_id, parent_id)
        })
    }

    /// Effective `extra` value: live gate keys come from the refreshed snapshot (absent means the
    /// config edit cleared the key), all other keys keep the connect-time platform block.
    fn extra_value(&self, key: &str) -> Option<Value> {
        if live_config::is_live_gate_key(key) {
            let gates = self
                .live_gates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(gates) = gates.as_ref() {
                return gates.get(key).cloned();
            }
        }
        self.config
            .as_ref()
            .and_then(|config| config.extra.get(key))
            .cloned()
    }

    fn extra_str(&self, key: &str, env_name: &str) -> Option<String> {
        self.extra_value(key)
            .and_then(|value| match value {
                Value::String(text) => Some(text),
                Value::Bool(flag) => Some(flag.to_string()),
                Value::Number(number) => Some(number.to_string()),
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(","),
                ),
                _ => None,
            })
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                hermes_config::credentials::get(env_name)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
    }

    fn extra_bool(&self, key: &str, env_name: &str, default: bool) -> bool {
        let raw = self.extra_str(key, env_name);
        match raw {
            None => default,
            Some(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => default,
            },
        }
    }

    fn extra_csv(&self, key: &str, env_name: &str) -> HashSet<String> {
        self.extra_str(key, env_name)
            .map(|raw| {
                crate::authz::allow_set(&raw)
                    .into_iter()
                    .map(|entry| entry.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn reactions_enabled(&self) -> bool {
        self.extra_bool("reactions", "TELEGRAM_REACTIONS", true)
    }

    fn format_markdown_enabled(&self) -> bool {
        self.extra_bool("format_markdown", "TELEGRAM_FORMAT_MARKDOWN", true)
    }

    /// Render one outbound body for Telegram. MarkdownV2 is only attached when the formatter
    /// found actual markup that fits the per-message UTF-16 limit; otherwise the plain body is
    /// sent without `parse_mode`, preserving plain-text behavior.
    fn render_outbound_text(&self, content: &str) -> (String, Option<&'static str>) {
        if self.format_markdown_enabled()
            && let Some(converted) = markdown_to_markdown_v2(content)
            && LengthUnit::Utf16.measure(&converted) <= MAX_MESSAGE_LENGTH
        {
            return (converted, Some("MarkdownV2"));
        }
        (content.to_owned(), None)
    }

    fn require_mention(&self) -> bool {
        self.extra_bool("require_mention", "TELEGRAM_REQUIRE_MENTION", false)
    }

    fn mention_patterns(&self) -> Vec<Regex> {
        let Some(raw) = self.extra_str("mention_patterns", "TELEGRAM_MENTION_PATTERNS") else {
            return Vec::new();
        };
        let entries: Vec<String> = if raw.trim_start().starts_with('[') {
            serde_json::from_str::<Vec<String>>(raw.trim()).unwrap_or_else(|_| vec![raw.clone()])
        } else {
            raw.split(['\n', ','])
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect()
        };
        entries
            .into_iter()
            .filter_map(|pattern| match Regex::new(&pattern) {
                Ok(regex) => Some(regex),
                Err(error) => {
                    eprintln!("[telegram] Invalid mention pattern {pattern:?}: {error}");
                    None
                }
            })
            .collect()
    }

    fn env_for_authz(&self, name: &str) -> Option<String> {
        let key = match name {
            "TELEGRAM_ALLOWED_USERS" => Some("allowed_users"),
            "TELEGRAM_ALLOW_ALL_USERS" => Some("allow_all_users"),
            "TELEGRAM_GROUP_ALLOWED_USERS" => Some("group_allowed_users"),
            "TELEGRAM_GROUP_ALLOWED_CHATS" => Some("group_allowed_chats"),
            _ => None,
        };
        if let Some(value) = key.and_then(|key| self.extra_value(key))
            && let Some(text) = value.as_str()
            && !text.trim().is_empty()
        {
            return Some(text.to_owned());
        }
        hermes_config::credentials::get(name)
    }

    pub fn bot(&self) -> Option<BotInfo> {
        self.bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn token(&self) -> &str {
        &self.token
    }

    fn download_policy(&self) -> FetchPolicy {
        FetchPolicy {
            allow_private: self.allow_private_urls,
            fake_ip_ranges: Vec::new(),
            max_bytes: self.max_download_bytes,
            require_slack_cdn: false,
            max_redirects: 3,
            proxy_platform_env: Some("TELEGRAM_PROXY"),
            configured_proxy: self
                .config
                .as_ref()
                .and_then(|config| config.extra.get("proxy_url"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            ..FetchPolicy::default()
        }
    }

    fn validate_outbound_media(&self, location: &str) -> Option<SendResult> {
        let policy = self.media_policy.as_ref()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        if policy.validate(location, now).is_none() {
            return Some(SendResult::failed(
                format!("media delivery blocked by policy: {location}"),
                SendErrorKind::Forbidden,
            ));
        }
        None
    }

    async fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, ApiError> {
        let url = format!("{}/{method}", self.endpoint);
        let attempts = self.fallback_attempt_clients();
        if attempts.len() <= 1 {
            let response = self
                .client
                .post(&url)
                .json(body)
                .timeout(timeout)
                .send()
                .await
                .map_err(|error| ApiError {
                    code: None,
                    description: redact(&error.to_string(), self.token()),
                    retry_after: None,
                })?;
            return self.parse_response(response).await;
        }
        let mut last_error: Option<ApiError> = None;
        for (ip, client) in attempts {
            match client.post(&url).json(body).timeout(timeout).send().await {
                Ok(response) => {
                    {
                        let mut sticky = self
                            .fallback_sticky
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *sticky = ip;
                    }
                    return self.parse_response(response).await;
                }
                Err(error) if error.is_connect() || error.is_timeout() => {
                    let retryable = ApiError {
                        code: None,
                        description: redact(&error.to_string(), self.token()),
                        retry_after: None,
                    };
                    if let Some(ip) = ip {
                        let mut sticky = self
                            .fallback_sticky
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if sticky.as_deref() == Some(ip.as_str()) {
                            *sticky = None;
                        }
                    }
                    last_error = Some(retryable);
                }
                Err(error) => {
                    return Err(ApiError {
                        code: None,
                        description: redact(&error.to_string(), self.token()),
                        retry_after: None,
                    });
                }
            }
        }
        Err(last_error.unwrap_or(ApiError {
            code: None,
            description: "all Telegram transport paths failed".to_owned(),
            retry_after: None,
        }))
    }

    async fn call_multipart(
        &self,
        method: &str,
        form: reqwest::multipart::Form,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let url = format!("{}/{method}", self.endpoint);
        let response = self
            .client
            .post(&url)
            .multipart(form)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| ApiError {
                code: None,
                description: redact(&error.to_string(), self.token()),
                retry_after: None,
            })?;
        self.parse_response(response).await
    }

    async fn parse_response(&self, response: reqwest::Response) -> Result<Value, ApiError> {
        let status = response.status();
        let payload: Value = response.json().await.map_err(|error| ApiError {
            code: Some(status.as_u16()),
            description: redact(&error.to_string(), self.token()),
            retry_after: None,
        })?;
        if payload.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(payload.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = payload
            .get("error_code")
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .or(Some(status.as_u16()));
        Err(ApiError {
            code,
            description: payload
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
            retry_after: payload
                .get("parameters")
                .and_then(|parameters| parameters.get("retry_after"))
                .and_then(Value::as_f64),
        })
    }

    async fn send_once(&self, body: &Value) -> Result<Value, ApiError> {
        self.call("sendMessage", body, Duration::from_secs(30))
            .await
    }

    fn send_result(&self, result: Result<Value, ApiError>) -> SendResult {
        match result {
            Ok(message) => result_message_id(message)
                .map_or_else(|| SendResult::ok(None), |id| SendResult::ok(Some(id))),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    fn should_process_message(
        &self,
        message: &Value,
        event: &MessageEvent,
        bot: Option<&BotInfo>,
    ) -> bool {
        self.refresh_live_config();
        if let Some(bot) = bot
            && let Some(from_id) = event.source.user_id.as_deref()
            && !bot.id.is_empty()
            && from_id == bot.id
        {
            return false;
        }
        if event.source.chat_type == ChatType::Dm {
            return true;
        }
        let chat_id = event.source.chat_id.to_ascii_lowercase();
        let allowed_chats = self.extra_csv("allowed_chats", "TELEGRAM_ALLOWED_CHATS");
        if !allowed_chats.is_empty() && !allowed_chats.contains(&chat_id) {
            return false;
        }
        let thread_id = event
            .source
            .thread_id
            .clone()
            .unwrap_or_else(|| "1".to_owned());
        let allowed_topics = self.extra_csv("allowed_topics", "TELEGRAM_ALLOWED_TOPICS");
        if !allowed_topics.is_empty() && !allowed_topics.contains(&thread_id) {
            return false;
        }
        let ignored_threads = self.extra_csv("ignored_threads", "TELEGRAM_IGNORED_THREADS");
        if ignored_threads.contains(&thread_id) {
            return false;
        }
        if self
            .extra_csv("free_response_chats", "TELEGRAM_FREE_RESPONSE_CHATS")
            .contains(&chat_id)
            || self
                .extra_csv("free_response_topics", "TELEGRAM_FREE_RESPONSE_TOPICS")
                .contains(&format!("{chat_id}:{thread_id}"))
        {
            return true;
        }
        if !self.require_mention() {
            return true;
        }
        if let Some(bot) = bot {
            if message_is_reply_to_bot(message, bot) {
                return true;
            }
            if self.extra_bool(
                "bots_require_mention",
                "TELEGRAM_BOTS_REQUIRE_MENTION",
                false,
            ) && event.source.is_bot
                && !message_mentions_bot(message, bot.username.as_deref(), Some(&bot.id))
            {
                return false;
            }
            if message_mentions_bot(message, bot.username.as_deref(), Some(&bot.id)) {
                return true;
            }
        }
        let addressing = message
            .get("text")
            .or_else(|| message.get("caption"))
            .and_then(Value::as_str)
            .unwrap_or("");
        self.mention_patterns()
            .iter()
            .any(|pattern| pattern.is_match(addressing))
    }

    fn callback_authorized(&self, query: &CallbackQuery) -> bool {
        let source = query.source();
        if source.user_id.as_deref().is_none_or(str::is_empty) {
            return false;
        }
        self.refresh_live_config();
        let pairing = self.pairing_store();
        is_authorized_with_config(
            &source,
            &authz_names(),
            pairing.as_ref(),
            &|name| self.env_for_authz(name),
            self.live_authz_config().as_ref(),
        )
    }

    fn next_id(&self) -> String {
        self.next_prompt_id
            .fetch_add(1, Ordering::Relaxed)
            .to_string()
    }

    async fn send_prompt(
        &self,
        chat_id: &str,
        text: &str,
        keyboard: Option<Value>,
        metadata: Option<&Value>,
    ) -> (SendResult, Option<String>) {
        let mut body = json!({"chat_id": chat_id, "text": text});
        if let Some(keyboard) = keyboard {
            body["reply_markup"] = keyboard;
        }
        apply_topic_fields_json(&mut body, metadata);
        match self.send_once(&body).await {
            Ok(message) => {
                let id = result_message_id(message);
                (SendResult::ok(id.clone()), id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                (failed, None)
            }
        }
    }

    /// Send an exec-approval prompt with inline approval buttons.
    pub async fn send_exec_approval(
        &self,
        chat_id: &str,
        command: &str,
        session_key: &str,
        description: Option<&str>,
    ) -> SendResult {
        self.send_exec_approval_options(
            chat_id,
            command,
            session_key,
            description,
            true,
            true,
            true,
            false,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_exec_approval_options(
        &self,
        chat_id: &str,
        command: &str,
        session_key: &str,
        description: Option<&str>,
        allow_once: bool,
        allow_session: bool,
        allow_permanent: bool,
        smart_denied: bool,
        request_id: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let prompt_id = self.next_id();
        let mut text = format!("⚠️ Approval required\n\n{command}");
        if let Some(description) = description.filter(|value| !value.trim().is_empty()) {
            text.push_str("\n\n");
            text.push_str(description);
        }
        if smart_denied {
            text.push_str("\n\nThis approval covers one operation only.");
        }
        let keyboard = inline_keyboard(&approval_buttons_for(
            &prompt_id,
            allow_once,
            allow_session,
            allow_permanent,
            smart_denied,
        ));
        let (result, message_id) = self
            .send_prompt(chat_id, &text, Some(keyboard), metadata)
            .await;
        if result.success {
            self.approval_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    prompt_id.clone(),
                    PromptState {
                        session_key: session_key.to_owned(),
                        choices: Vec::new(),
                        resolved: false,
                    },
                );
            if let Some(request_id) = request_id.filter(|id| !id.is_empty()) {
                self.approval_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(prompt_id.clone(), request_id.to_owned());
                if let Some(message_id) = message_id {
                    self.approval_cards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            request_id.to_owned(),
                            TelegramApprovalCard {
                                chat_id: chat_id.to_owned(),
                                message_id,
                                prompt_id,
                                text,
                            },
                        );
                }
            }
        }
        result
    }

    /// Send a shared approval card bound to a live gateway approval request.
    pub async fn send_approval_card(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_exec_approval_options(
            chat_id,
            &card.command,
            &card.session_key,
            card.description.as_deref(),
            card.allow_once,
            card.allow_session,
            card.allow_permanent,
            card.smart_denied,
            Some(&card.request_id),
            metadata,
        )
        .await
    }

    async fn retire_approval_card_inner(&self, request_id: &str, notice: &str) {
        let Some(record) = self
            .approval_cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(request_id)
        else {
            return;
        };
        self.approval_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&record.prompt_id);
        self.approval_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&record.prompt_id);
        let original = record.text.trim_end();
        let text = if original.is_empty() {
            notice.to_owned()
        } else {
            format!("{original}\n\n{notice}")
        };
        let message_id = record
            .message_id
            .parse::<i64>()
            .map_or_else(|_| json!(record.message_id), |id| json!(id));
        let body = json!({
            "chat_id": record.chat_id,
            "message_id": message_id,
            "text": text,
            "reply_markup": {"inline_keyboard": []},
        });
        if let Err(error) = self
            .call("editMessageText", &body, Duration::from_secs(15))
            .await
        {
            let description = error.description.to_ascii_lowercase();
            if !description.contains("not modified") {
                eprintln!(
                    "[telegram] failed to retire approval card: {}",
                    redact(&error.to_string(), self.token())
                );
            }
        }
    }

    /// Send a three-button slash-command confirmation prompt.
    pub async fn send_slash_confirm(
        &self,
        chat_id: &str,
        title: &str,
        message: &str,
        session_key: &str,
        confirm_id: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let text = format!("{title}\n\n{message}");
        let keyboard = inline_keyboard(&slash_confirm_buttons(confirm_id));
        let (result, _message_id) = self
            .send_prompt(chat_id, &text, Some(keyboard), metadata)
            .await;
        if result.success {
            self.slash_confirms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    confirm_id.to_owned(),
                    PromptState {
                        session_key: session_key.to_owned(),
                        choices: Vec::new(),
                        resolved: false,
                    },
                );
        }
        result
    }

    /// Send a clarify prompt with one button per choice plus "Other".
    pub async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let mut text = format!("❓ {question}");
        if !choices.is_empty() {
            text.push_str("\n\n");
            text.push_str(
                &choices
                    .iter()
                    .enumerate()
                    .map(|(index, choice)| format!("{}. {choice}", index + 1))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let keyboard = clarify_buttons(clarify_id, choices)
            .as_deref()
            .map(inline_keyboard);
        let (result, _message_id) = self.send_prompt(chat_id, &text, keyboard, metadata).await;
        if result.success {
            self.clarify_prompts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    clarify_id.to_owned(),
                    PromptState {
                        session_key: session_key.to_owned(),
                        choices: choices.to_vec(),
                        resolved: false,
                    },
                );
        }
        result
    }

    /// Answer a callback query. Returns `false` for a stale query (upstream `answer_callback`).
    pub async fn answer_callback_query(
        &self,
        query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> bool {
        let mut body = json!({"callback_query_id": query_id});
        if let Some(text) = text {
            body["text"] = json!(truncate_utf16(text.to_owned(), interactions::TOAST_LIMIT));
            if show_alert {
                body["show_alert"] = json!(true);
            }
        }
        match self
            .call("answerCallbackQuery", &body, Duration::from_secs(15))
            .await
        {
            Ok(_) => true,
            Err(error) if is_stale_query_error(&error.description) => {
                eprintln!("[telegram] callback answer refused for an expired query");
                false
            }
            Err(error) => {
                eprintln!(
                    "[telegram] answerCallbackQuery failed: {}",
                    redact(&error.to_string(), self.token())
                );
                false
            }
        }
    }

    async fn edit_prompt_card(&self, query: &CallbackQuery, decision_text: &str) {
        let Some(message_id) = query.message_id.as_deref() else {
            return;
        };
        let original = query.message_text.as_deref().unwrap_or("").trim_end();
        let text = if original.is_empty() {
            decision_text.to_owned()
        } else {
            format!("{original}\n\n{decision_text}")
        };
        let mut body = json!({
            "chat_id": query.chat_id,
            "message_id": message_id,
            "text": text,
            "reply_markup": {"inline_keyboard": []},
        });
        if let Some(thread) = query
            .thread_id
            .as_deref()
            .and_then(|thread| thread.parse::<i64>().ok())
        {
            body["message_thread_id"] = json!(thread);
        }
        if let Err(error) = self
            .call("editMessageText", &body, Duration::from_secs(15))
            .await
        {
            let description = error.description.to_ascii_lowercase();
            if !description.contains("not modified") {
                eprintln!(
                    "[telegram] failed to update prompt card: {}",
                    redact(&error.to_string(), self.token())
                );
            }
        }
    }

    /// Handle a `callback_query` update (or bare callback query object): authorize the tapper,
    /// answer the query, resolve approval/slash-confirm/clarify state, update the card and record
    /// a decision. Returns `true` when the tap was claimed.
    pub async fn handle_callback_query(&self, update: &Value) -> bool {
        let Some(query) = parse_callback_query(update) else {
            return false;
        };
        if !self.callback_authorized(&query) {
            self.answer_callback_query(
                &query.id,
                Some("You are not authorized to answer this prompt."),
                true,
            )
            .await;
            return true;
        }
        if self.handle_picker_callback(&query).await {
            return true;
        }
        let Some(action) = CallbackAction::parse(&query.data) else {
            self.answer_callback_query(&query.id, None, false).await;
            return false;
        };
        let decision_text: String;
        let mut decision = json!({
            "kind": action.kind(),
            "data": query.data,
            "user_id": query.user_id,
            "user_name": query.user_name,
            "chat_id": query.chat_id,
            "message_id": query.message_id,
            "authorized": true,
        });
        match action {
            CallbackAction::Approval { choice, prompt_id } => {
                let state_info = {
                    let prompts = self
                        .approval_prompts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match prompts.get(&prompt_id) {
                        None => Err("This prompt has expired."),
                        Some(state) if state.resolved => {
                            Err("This approval has already been resolved.")
                        }
                        Some(state) => Ok(state.session_key.clone()),
                    }
                };
                let mut session_key = match state_info {
                    Ok(key) => key,
                    Err(message) => {
                        self.answer_callback_query(&query.id, Some(message), true)
                            .await;
                        return true;
                    }
                };
                let request_id = self
                    .approval_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&prompt_id)
                    .cloned();
                let registry = self
                    .approval_registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(registry) = registry.as_ref()
                    && let Some(request_id) = request_id.as_deref()
                {
                    let actor = query.user_id.as_deref().unwrap_or_default();
                    let resolution = match crate::approval::prompt_choice(&choice) {
                        Some((_, choice)) => {
                            registry.resolve_request_for_actor(request_id, choice, actor, &[], true)
                        }
                        None => Ok(None),
                    };
                    match resolution {
                        Err(refusal) => {
                            self.answer_callback_query(&query.id, Some(&refusal.text()), true)
                                .await;
                            return true;
                        }
                        Ok(None) => {
                            self.answer_callback_query(
                                &query.id,
                                Some("This approval has already been resolved."),
                                true,
                            )
                            .await;
                            return true;
                        }
                        Ok(Some(pending)) => {
                            session_key = pending.session_key;
                            {
                                let mut prompts = self
                                    .approval_prompts
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if let Some(state) = prompts.get_mut(&prompt_id) {
                                    state.resolved = true;
                                }
                            }
                            self.approval_requests
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&prompt_id);
                            self.approval_cards
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(request_id);
                        }
                    }
                } else {
                    let locked = {
                        let mut prompts = self
                            .approval_prompts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match prompts.get_mut(&prompt_id) {
                            None => Err("This prompt has expired."),
                            Some(state) if state.resolved => {
                                Err("This approval has already been resolved.")
                            }
                            Some(state) => {
                                state.resolved = true;
                                Ok(())
                            }
                        }
                    };
                    if let Err(message) = locked {
                        self.answer_callback_query(&query.id, Some(message), true)
                            .await;
                        return true;
                    }
                }
                let label = match choice.as_str() {
                    "once" => "Approved once",
                    "session" => "Approved for session",
                    "always" => "Approved permanently",
                    _ => "Denied",
                };
                decision_text = format!(
                    "{label} by {}",
                    query.user_name.as_deref().unwrap_or("unknown")
                );
                decision["choice"] = json!(choice);
                decision["session_key"] = json!(session_key);
                decision["decision_text"] = json!(decision_text);
                self.answer_callback_query(&query.id, Some(&decision_text), false)
                    .await;
                self.edit_prompt_card(&query, &decision_text).await;
                self.record_decision(decision);
            }
            CallbackAction::SlashConfirm { choice, confirm_id } => {
                let registry = self
                    .slash_confirm_registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let peek = {
                    let prompts = self
                        .slash_confirms
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match prompts.get(&confirm_id) {
                        None => Err("This confirmation has expired."),
                        Some(state) if state.resolved => {
                            Err("This confirmation has already been resolved.")
                        }
                        Some(state) => Ok(state.session_key.clone()),
                    }
                };
                let session_key = match peek {
                    Ok(key) => key,
                    Err(message) => {
                        self.answer_callback_query(&query.id, Some(message), true)
                            .await;
                        return true;
                    }
                };
                if let Some(registry) = registry.as_ref()
                    && let Err(refusal) = registry.check_answer(
                        &session_key,
                        &confirm_id,
                        query.user_id.as_deref().unwrap_or(""),
                        &[],
                        true,
                    )
                {
                    self.answer_callback_query(&query.id, Some(&refusal.text()), true)
                        .await;
                    return true;
                }
                let locked = {
                    let mut prompts = self
                        .slash_confirms
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match prompts.get_mut(&confirm_id) {
                        None => Err("This confirmation has expired."),
                        Some(state) if state.resolved => {
                            Err("This confirmation has already been resolved.")
                        }
                        Some(state) => {
                            state.resolved = true;
                            Ok(state.session_key.clone())
                        }
                    }
                };
                let session_key = match locked {
                    Ok(key) => key,
                    Err(message) => {
                        self.answer_callback_query(&query.id, Some(message), true)
                            .await;
                        return true;
                    }
                };
                let label = match choice.as_str() {
                    "once" => "Approved once",
                    "always" => "Always approved",
                    _ => "Cancelled",
                };
                decision_text = format!(
                    "{label} by {}",
                    query.user_name.as_deref().unwrap_or("unknown")
                );
                decision["confirm_id"] = json!(confirm_id);
                decision["choice"] = json!(choice);
                decision["session_key"] = json!(session_key.clone());
                decision["decision_text"] = json!(decision_text);
                self.answer_callback_query(&query.id, Some(&decision_text), false)
                    .await;
                self.edit_prompt_card(&query, &decision_text).await;
                self.record_decision(decision);
                if let Some(registry) = registry.as_ref()
                    && let Some(result_text) = registry
                        .resolve(&session_key, &confirm_id, &choice, None)
                        .await
                    && !result_text.trim().is_empty()
                {
                    let metadata = query
                        .thread_id
                        .as_deref()
                        .map(|thread| json!({"thread_id": thread}));
                    let _ = self
                        .send(&query.chat_id, &result_text, None, metadata.as_ref())
                        .await;
                }
            }
            CallbackAction::Clarify {
                clarify_id,
                selection,
            } => {
                let registry = self
                    .clarify_registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(registry) = registry.as_ref()
                    && let Some(pending) = registry.get_pending(&clarify_id)
                    && let Some(refusal) =
                        pending.refusal(query.user_id.as_deref().unwrap_or_default(), &[], true)
                {
                    self.answer_callback_query(&query.id, Some(&refusal.text()), true)
                        .await;
                    return true;
                }
                let locked = {
                    let mut prompts = self
                        .clarify_prompts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match prompts.get_mut(&clarify_id) {
                        None => Err("This question has expired.".to_owned()),
                        Some(state) if state.resolved => {
                            Err("This question has already been answered.".to_owned())
                        }
                        Some(state) => {
                            if selection == "other" {
                                state.resolved = true;
                                Ok((state.session_key.clone(), "other".to_owned(), None))
                            } else if let Ok(index) = selection.parse::<usize>()
                                && let Some(choice) = state.choices.get(index)
                            {
                                state.resolved = true;
                                Ok((state.session_key.clone(), choice.clone(), Some(index)))
                            } else {
                                Err("Invalid choice.".to_owned())
                            }
                        }
                    }
                };
                let (session_key, choice, index) = match locked {
                    Ok(value) => value,
                    Err(message) => {
                        self.answer_callback_query(&query.id, Some(&message), true)
                            .await;
                        return true;
                    }
                };
                if let Some(registry) = registry.as_ref() {
                    if selection == "other" {
                        registry.mark_awaiting_text(&clarify_id);
                    } else {
                        registry.resolve_gateway_clarify(&clarify_id, &choice);
                    }
                }
                decision_text = if selection == "other" {
                    "Other (type answer)".to_owned()
                } else {
                    format!("Selected: {choice}")
                };
                decision["clarify_id"] = json!(clarify_id);
                decision["selection"] = json!(selection);
                decision["choice"] = json!(choice);
                if let Some(index) = index {
                    decision["index"] = json!(index);
                }
                decision["session_key"] = json!(session_key);
                decision["decision_text"] = json!(decision_text);
                self.answer_callback_query(&query.id, Some(&decision_text), false)
                    .await;
                self.edit_prompt_card(&query, &decision_text).await;
                self.record_decision(decision);
            }
        }
        true
    }

    /// Download and cache an event's Telegram attachments into `<profile>/cache/...`, rewriting
    /// locations to cached paths and prepending an attachment notice on failures.
    pub async fn cache_event_media(&self, event: &mut MessageEvent) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let mut notices = Vec::new();
        for attachment in &mut event.media {
            let Some(file_id) = attachment.location.strip_prefix("telegram-file:") else {
                continue;
            };
            let file_id = file_id.trim().to_owned();
            let result = self
                .call(
                    "getFile",
                    &json!({"file_id": file_id}),
                    Duration::from_secs(30),
                )
                .await;
            let file_path = match result {
                Ok(payload) => payload
                    .get("file_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(str::to_owned),
                Err(error) => {
                    notices.push(format!(
                        "{}: {}",
                        attachment.file_name.as_deref().unwrap_or("attachment"),
                        redact(&error.to_string(), self.token())
                    ));
                    continue;
                }
            };
            let Some(file_path) = file_path else {
                notices.push(format!(
                    "{}: Telegram returned no file_path",
                    attachment.file_name.as_deref().unwrap_or("attachment")
                ));
                continue;
            };
            let url = format!(
                "{}/{}",
                self.file_endpoint,
                file_path.trim_start_matches('/')
            );
            match media::fetch_media_with_headers(&self.client, &url, &[], &self.download_policy())
                .await
            {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .as_deref()
                        .or(attachment.mime_type.as_deref())
                        .map(str::to_owned);
                    let kind = media_kind(attachment.kind, mime.as_deref());
                    let ext = attachment
                        .file_name
                        .as_deref()
                        .and_then(file_extension)
                        .or_else(|| file_extension(&file_path))
                        .unwrap_or_else(|| {
                            media::extension_for_mime(
                                mime.as_deref().unwrap_or(""),
                                default_extension(kind),
                            )
                        });
                    match media::cache_media_bytes(&profile, kind, &ext, &fetched.bytes) {
                        Ok(path) => {
                            if attachment.file_name.is_none() {
                                attachment.file_name = Path::new(&file_path)
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                    .map(str::to_owned);
                            }
                            attachment.mime_type = mime;
                            attachment.location = path.to_string_lossy().into_owned();
                        }
                        Err(error) => notices.push(format!(
                            "{}: cache write failed: {error}",
                            attachment.file_name.as_deref().unwrap_or("attachment")
                        )),
                    }
                }
                Err(error) => notices.push(format!(
                    "{}: {error}",
                    attachment.file_name.as_deref().unwrap_or("attachment")
                )),
            }
        }
        if !notices.is_empty() {
            let block = format!(
                "[Telegram attachment notice]\n{}",
                notices
                    .iter()
                    .map(|notice| format!("- {notice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            event.text = if event.text.trim().is_empty() {
                block
            } else {
                format!("{block}\n\n{}", event.text)
            };
        }
        Self::inline_document_text(event);
    }

    /// Upload a media attachment natively via the corresponding Bot API multipart method.
    pub async fn send_media_with(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let location = attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let (mut method, mut field) = match attachment.kind {
            MessageType::Photo => ("sendPhoto", "photo"),
            MessageType::Video => ("sendVideo", "video"),
            MessageType::Audio => ("sendAudio", "audio"),
            MessageType::Voice => ("sendVoice", "voice"),
            MessageType::Sticker => ("sendSticker", "sticker"),
            _ => ("sendDocument", "document"),
        };
        let (mut bytes, mut file_name, mut mime) = if location.starts_with("http://")
            || location.starts_with("https://")
        {
            match media::fetch_media(&self.client, location, None, &self.download_policy()).await {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .or_else(|| attachment.mime_type.clone());
                    let name = attachment
                        .file_name
                        .clone()
                        .unwrap_or_else(|| "attachment".to_owned());
                    (fetched.bytes, name, mime)
                }
                Err(error) => return SendResult::failed(error, SendErrorKind::BadFormat),
            }
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                );
            }
            if let Some(blocked) = self.validate_outbound_media(path_text) {
                return blocked;
            }
            let Ok(bytes) = std::fs::read(path) else {
                return SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                );
            };
            let name = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "attachment".to_owned());
            (bytes, name, attachment.mime_type.clone())
        };
        if attachment.kind == MessageType::Voice && media::ogg_opus_duration(&bytes).is_none() {
            let extension = Path::new(&file_name)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("bin");
            let tools = self.transcode_tools();
            if let Some(converted) = media::transcode_audio_bytes_to_ogg_opus_with_tools(
                &tools,
                &bytes,
                extension,
                "32k",
                Duration::from_secs(60),
            ) {
                bytes = converted;
                file_name = "voice.ogg".to_owned();
                mime = Some("audio/ogg".to_owned());
                method = "sendVoice";
                field = "voice";
            }
        }
        let mut form = reqwest::multipart::Form::new().text("chat_id", chat_id.to_owned());
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            form = form.text("caption", truncate_utf16(caption.to_owned(), 1024));
        }
        if let Some(reply_to) = reply_to.and_then(|id| id.parse::<i64>().ok()) {
            form = form.text("reply_to_message_id", reply_to.to_string());
        }
        form = apply_topic_fields_form(form, metadata);
        let part = match mime.as_deref().filter(|mime| mime.contains('/')) {
            Some(mime) => match reqwest::multipart::Part::bytes(bytes.clone())
                .file_name(file_name.clone())
                .mime_str(mime)
            {
                Ok(part) => part,
                Err(_) => reqwest::multipart::Part::bytes(bytes).file_name(file_name),
            },
            None => reqwest::multipart::Part::bytes(bytes).file_name(file_name),
        };
        form = form.part(field, part);
        let result = self
            .call_multipart(method, form, Duration::from_secs(60))
            .await;
        // Multipart forms cannot be replayed after sending; report the original result.
        self.send_result(result)
    }

    fn watchdog_config(&self) -> watchdog::PollingWatchdogConfig {
        let defaults = watchdog::PollingWatchdogConfig::default();
        let parse = |key: &str, env_name: &str, default: u64| -> u64 {
            self.extra_str(key, env_name)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(default)
                .max(1)
        };
        watchdog::PollingWatchdogConfig {
            heartbeat_ms: parse(
                "polling_heartbeat_ms",
                "TELEGRAM_POLLING_HEARTBEAT_MS",
                defaults.heartbeat_ms,
            ),
            confirm_ms: parse(
                "polling_confirm_ms",
                "TELEGRAM_POLLING_CONFIRM_MS",
                defaults.confirm_ms,
            ),
            stall_timeout_ms: parse(
                "polling_stall_timeout_ms",
                "TELEGRAM_POLLING_STALL_TIMEOUT_MS",
                defaults.stall_timeout_ms,
            ),
            conflict_quiet_ms: parse(
                "polling_conflict_quiet_ms",
                "TELEGRAM_POLLING_CONFLICT_QUIET_MS",
                defaults.conflict_quiet_ms,
            ),
            pending_confirmations: defaults.pending_confirmations,
        }
    }

    fn media_group_wait_ms(&self) -> u64 {
        let seconds = self
            .extra_str(
                "media_group_wait_seconds",
                "TELEGRAM_MEDIA_GROUP_WAIT_SECONDS",
            )
            .and_then(|raw| raw.parse::<f64>().ok());
        AlbumBuffer::wait_ms_from_config(seconds)
    }

    async fn dispatch_update(
        &self,
        update: &Value,
        albums: &mut AlbumBuffer,
        wait_ms: u64,
        inbound: &InboundSender,
    ) -> bool {
        if update.get("callback_query").is_some() {
            let _ = self.handle_callback_query(update).await;
            return true;
        }
        if update.get("inline_query").is_some() {
            self.handle_inline_query(update).await;
            return true;
        }
        if update.get("edited_message").is_some() || update.get("message_reaction").is_some() {
            self.emit_platform_event(update).await;
            return true;
        }
        let Some(message) = update.get("message") else {
            return true;
        };
        if message.get("text").is_some() && self.consume_vault_code_reply(message).await {
            return true;
        }
        self.refresh_live_config();
        let Some(mut event) = message_event(message) else {
            return true;
        };
        let thread_key = event
            .source
            .thread_id
            .as_deref()
            .filter(|id| !id.is_empty());
        let prompt_key = thread_key.unwrap_or(event.source.chat_id.as_str());
        let prompt_parent = thread_key.map(|_| event.source.chat_id.as_str());
        event.channel_prompt = self.channel_prompt_for(prompt_key, prompt_parent);
        let bot = self.bot();
        if !self.should_process_message(message, &event, bot.as_ref()) {
            return true;
        }
        if event.source.chat_type == ChatType::Forum {
            let _ = self.ensure_forum_commands(&event.source.chat_id).await;
        }
        if let Some(bot) = bot.as_ref().filter(|bot| !bot.id.is_empty())
            && message
                .get("reply_to_message")
                .and_then(|reply| reply.get("from"))
                .and_then(|from| id_text(from.get("id")))
                .as_deref()
                == Some(bot.id.as_str())
        {
            event.reply_to_is_own_message = true;
        }
        if event.source.chat_type != ChatType::Dm {
            event.text = clean_trigger_text(
                &event.text,
                bot.as_ref().and_then(|bot| bot.username.as_deref()),
            );
        }
        if !event.media.is_empty() {
            self.cache_event_media(&mut event).await;
        }
        if event.text.trim().is_empty() && event.media.is_empty() {
            return true;
        }
        if let Some(group_id) = album::media_group_id(message) {
            let _ = albums.push(&group_id, event, monotonic_ms(), wait_ms);
            return true;
        }
        inbound.send(event).await.is_ok()
    }

    /// Authorize an inbound edited-message/reaction event fail-closed before the hook handler
    /// sees the normalized envelope; without a handler the update stays ignored.
    async fn emit_platform_event(&self, update: &Value) -> bool {
        let Some(event) = events::normalize_platform_event(update) else {
            return false;
        };
        let Some(source) = events::platform_event_source(update) else {
            return true;
        };
        let handler = self
            .platform_event_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let hook = self
            .platform_event_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if handler.is_none() && hook.is_none() {
            return true;
        }
        self.refresh_live_config();
        let pairing = self.pairing_store();
        if !is_authorized_with_config(
            &source,
            &authz_names(),
            pairing.as_ref(),
            &|name| self.env_for_authz(name),
            self.live_authz_config().as_ref(),
        ) {
            return true;
        }
        if let Some(hook) = hook {
            hook(event.to_value(), source.clone());
        }
        if let Some(handler) = handler {
            handler(event, source);
        }
        true
    }

    fn has_platform_event_handler(&self) -> bool {
        self.platform_event_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
            || self
                .platform_event_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
    }

    async fn flush_albums(
        &self,
        albums: &mut AlbumBuffer,
        inbound: &InboundSender,
        now_ms: u64,
    ) -> bool {
        for event in albums.flush_due(now_ms) {
            if inbound.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    async fn listen_webhook(
        &self,
        config: TelegramWebhookConfig,
        inbound: InboundSender,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let (updates_tx, mut updates_rx) = tokio::sync::mpsc::channel::<Value>(64);
        let server_stop = CancellationToken::new();
        let server_token = server_stop.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            webhook::serve_webhook(&config, updates_tx, ready_tx, server_token).await
        });
        let address = tokio::select! {
            () = shutdown.cancelled() => {
                server_stop.cancel();
                let _ = server.await;
                return Ok(());
            }
            result = ready_rx => match result {
                Ok(address) => address,
                Err(_) => {
                    return match server.await {
                        Ok(Ok(())) => Err(anyhow::anyhow!(
                            "Telegram webhook server stopped before binding"
                        )),
                        Ok(Err(error)) => Err(error),
                        Err(error) => Err(anyhow::Error::new(error)),
                    };
                }
            }
        };
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(address);
        let mut albums = AlbumBuffer::new();
        let wait_ms = self.media_group_wait_ms();
        loop {
            let next = albums
                .next_due_ms()
                .map(|due| Duration::from_millis(due.saturating_sub(monotonic_ms())));
            tokio::select! {
                () = shutdown.cancelled() => break,
                update = updates_rx.recv() => match update {
                    Some(update) => {
                        if !self
                            .dispatch_update(&update, &mut albums, wait_ms, &inbound)
                            .await
                        {
                            break;
                        }
                    }
                    None => break,
                },
                () = async {
                    match next {
                        Some(delay) => tokio::time::sleep(delay).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
            if !self
                .flush_albums(&mut albums, &inbound, monotonic_ms())
                .await
            {
                break;
            }
        }
        server_stop.cancel();
        let _ = server.await;
        *self
            .bound_addr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    fn inline_document_text(event: &mut MessageEvent) {
        if event.text.trim_start().starts_with('/') {
            return;
        }
        let mut injections = Vec::new();
        for attachment in &event.media {
            if attachment.kind != MessageType::Document {
                continue;
            }
            let path = Path::new(&attachment.location);
            if !path.is_file() {
                continue;
            }
            let name = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let extension = Path::new(&name)
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                .unwrap_or_default();
            if !TEXT_INJECT_EXTS.contains(&extension.as_str()) {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            if metadata.len() > MAX_TEXT_INJECT_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let Ok(content) = String::from_utf8(bytes) else {
                continue;
            };
            let content = content.trim_start_matches('\u{feff}');
            injections.push(format!("[Content of {name}]:\n{content}"));
        }
        for injection in injections.into_iter().rev() {
            event.text = if event.text.trim().is_empty() {
                injection
            } else {
                format!("{injection}\n\n{}", event.text)
            };
        }
    }

    async fn album_media_item(
        &self,
        attachment: &MediaAttachment,
    ) -> std::result::Result<(String, Vec<u8>, String, Option<String>), SendResult> {
        let kind = match attachment.kind {
            MessageType::Photo => "photo",
            MessageType::Video => "video",
            MessageType::Audio | MessageType::Voice => "audio",
            _ => "document",
        };
        let location = attachment.location.trim();
        if location.is_empty() {
            return Err(SendResult::failed(
                "media location is empty",
                SendErrorKind::BadFormat,
            ));
        }
        if location.starts_with("http://") || location.starts_with("https://") {
            match media::fetch_media(&self.client, location, None, &self.download_policy()).await {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .or_else(|| attachment.mime_type.clone());
                    let name = attachment
                        .file_name
                        .clone()
                        .unwrap_or_else(|| "attachment".to_owned());
                    Ok((kind.to_owned(), fetched.bytes, name, mime))
                }
                Err(error) => Err(SendResult::failed(error, SendErrorKind::BadFormat)),
            }
        } else {
            let path_text = location.strip_prefix("file://").unwrap_or(location);
            let path = Path::new(path_text);
            if !path.is_file() {
                return Err(SendResult::failed(
                    format!("File not found: {path_text}"),
                    SendErrorKind::NotFound,
                ));
            }
            if let Some(blocked) = self.validate_outbound_media(path_text) {
                return Err(blocked);
            }
            let Ok(bytes) = std::fs::read(path) else {
                return Err(SendResult::failed(
                    format!("Cannot read file {path_text}"),
                    SendErrorKind::Unknown,
                ));
            };
            let name = attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "attachment".to_owned());
            Ok((kind.to_owned(), bytes, name, attachment.mime_type.clone()))
        }
    }

    /// Send up to 10 attachments per `sendMediaGroup` album (10 per chunk), falling back to
    /// individual native uploads when Telegram refuses a chunk. Captions attach to the first item.
    pub async fn send_media_group(
        &self,
        chat_id: &str,
        attachments: &[MediaAttachment],
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if attachments.is_empty() {
            return SendResult::failed("no media attachments", SendErrorKind::BadFormat);
        }
        let mut all_ids: Vec<String> = Vec::new();
        let mut any_success = false;
        let mut last_error: Option<SendResult> = None;
        for chunk in attachments.chunks(ALBUM_LIMIT) {
            let mut resolved = Vec::new();
            for attachment in chunk {
                match self.album_media_item(attachment).await {
                    Ok(item) => resolved.push((attachment, item)),
                    Err(failed) => {
                        if last_error.is_none() {
                            last_error = Some(failed);
                        }
                    }
                }
            }
            if resolved.is_empty() {
                continue;
            }
            let mut media = Vec::new();
            let mut form = reqwest::multipart::Form::new().text("chat_id", chat_id.to_owned());
            if let Some(reply_to) = reply_to.and_then(|id| id.parse::<i64>().ok()) {
                form = form.text("reply_to_message_id", reply_to.to_string());
            }
            form = apply_topic_fields_form(form, metadata);
            for (slot, (_, (kind, bytes, filename, mime))) in resolved.into_iter().enumerate() {
                let mut item = json!({
                    "type": kind,
                    "media": format!("attach://file{slot}"),
                });
                if slot == 0
                    && let Some(caption) = caption.filter(|value| !value.trim().is_empty())
                {
                    item["caption"] = json!(truncate_utf16(caption.to_owned(), 1024));
                }
                media.push(item);
                let part = if let Some(mime) = mime.as_deref().filter(|mime| mime.contains('/')) {
                    match reqwest::multipart::Part::bytes(bytes.clone())
                        .file_name(filename.clone())
                        .mime_str(mime)
                    {
                        Ok(part) => part,
                        Err(_) => reqwest::multipart::Part::bytes(bytes).file_name(filename),
                    }
                } else {
                    reqwest::multipart::Part::bytes(bytes).file_name(filename)
                };
                form = form.part(format!("file{slot}"), part);
            }
            let media_json = serde_json::to_string(&media).unwrap_or_else(|_| "[]".to_owned());
            form = form.text("media", media_json);
            match self
                .call_multipart("sendMediaGroup", form, Duration::from_secs(60))
                .await
            {
                Ok(result) => {
                    any_success = true;
                    collect_message_ids(&result, &mut all_ids);
                }
                Err(error) => {
                    let mut failed_error = SendResult::failed(error.to_string(), error.kind());
                    failed_error.retry_after_secs = error.retry_after;
                    last_error = Some(failed_error);
                    // Telegram refused the group itself: fall back to one upload per attachment.
                    for (index, attachment) in chunk.iter().enumerate() {
                        let item_caption = if index == 0 { caption } else { None };
                        let item_reply = if index == 0 { reply_to } else { None };
                        let result = self
                            .send_media_with(
                                chat_id,
                                attachment,
                                item_caption,
                                item_reply,
                                metadata,
                            )
                            .await;
                        if result.success {
                            any_success = true;
                            if let Some(id) = result.message_id {
                                all_ids.push(id);
                            }
                        } else {
                            last_error = Some(result);
                        }
                    }
                }
            }
        }
        if any_success {
            let message_id = all_ids.pop();
            SendResult {
                success: true,
                message_id,
                continuation_message_ids: all_ids,
                ..SendResult::default()
            }
        } else {
            last_error.unwrap_or_else(|| {
                SendResult::failed("media group send failed", SendErrorKind::Unknown)
            })
        }
    }
}

fn monotonic_ms() -> u64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    u64::try_from(START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn collect_message_ids(result: &Value, ids: &mut Vec<String>) {
    let items: Vec<&Value> = match result {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in items {
        if let Some(id) = result_message_id(item.clone()) {
            ids.push(id);
        }
    }
}

#[async_trait]
impl Platform for TelegramPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("telegram")
    }

    fn attach_platform_event_handler(&self, handler: crate::platform::PlatformEventHook) {
        *self
            .platform_event_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handler);
    }

    fn attach_clarify_registry(&self, registry: std::sync::Arc<crate::clarify::ClarifyRegistry>) {
        *self
            .clarify_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn attach_approval_registry(
        &self,
        registry: std::sync::Arc<crate::approval::ApprovalRegistry>,
    ) {
        *self
            .approval_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn attach_slash_confirm_registry(
        &self,
        registry: std::sync::Arc<crate::slash_confirm::SlashConfirmRegistry>,
    ) {
        *self
            .slash_confirm_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    }

    fn renders_approval_buttons(&self) -> bool {
        true
    }

    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        TelegramPlatform::send_approval_card(self, chat_id, card, metadata).await
    }

    async fn retire_approval_card(&self, request_id: &str, notice: &str) {
        self.retire_approval_card_inner(request_id, notice).await;
    }

    fn renders_clarify_buttons(&self) -> bool {
        true
    }

    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        _multi_select: bool,
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        TelegramPlatform::send_clarify(
            self,
            chat_id,
            question,
            choices,
            clarify_id,
            session_key,
            metadata,
        )
        .await
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: true,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Utf16,
        }
    }

    fn configured_channels(&self) -> Vec<crate::channel_directory::ChannelEntry> {
        crate::channel_directory::telegram_configured_channels(
            self.config.as_ref().map(|config| &config.extra),
        )
    }

    async fn connect(&self) -> Result<bool> {
        let me = self
            .call("getMe", &json!({}), Duration::from_secs(30))
            .await
            .context("Telegram getMe")?;
        let info = BotInfo {
            id: id_text(me.get("id")).unwrap_or_default(),
            username: me
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        *self
            .bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info);
        if let Some(webhook) = self.resolve_webhook_config()? {
            // Webhook mode registers the endpoint with the mandatory secret token; polling and a
            // webhook are exclusive, so no deleteWebhook is sent.
            self.call(
                "setWebhook",
                &webhook.set_webhook_body(),
                Duration::from_secs(30),
            )
            .await
            .context("Telegram setWebhook")?;
            *self
                .webhook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(webhook);
        } else {
            *self
                .webhook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            // Polling and a webhook are exclusive; keep queued updates as upstream does.
            self.call(
                "deleteWebhook",
                &json!({"drop_pending_updates": false}),
                Duration::from_secs(30),
            )
            .await
            .context("Telegram deleteWebhook")?;
        }
        let candidates = self.configured_menu_candidates();
        if !candidates.is_empty() {
            let _ = self.set_command_menu_candidates(&candidates).await;
        }
        if self.has_dm_topics_to_setup() {
            let _ = self.setup_dm_topics().await;
        }
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let webhook = self
            .webhook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let webhook = match webhook {
            Some(webhook) => Some(webhook),
            None => self.resolve_webhook_config()?,
        };
        if let Some(config) = webhook {
            return self.listen_webhook(config, inbound, shutdown).await;
        }
        let mut offset: Option<i64> = None;
        let mut backoff = Duration::from_secs(1);
        let request_timeout = Duration::from_secs(self.poll_timeout + 15);
        let mut albums = AlbumBuffer::new();
        let media_group_wait_ms = self.media_group_wait_ms();
        let mut watchdog = PollingWatchdog::new(self.watchdog_config());
        let mut heartbeat = tokio::time::interval(watchdog.heartbeat_delay());
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let event_updates = self.has_platform_event_handler();
        loop {
            let allowed_updates = match (self.callbacks, event_updates) {
                (true, true) => {
                    json!([
                        "message",
                        "callback_query",
                        "inline_query",
                        "edited_message",
                        "message_reaction"
                    ])
                }
                (true, false) => json!(["message", "callback_query", "inline_query"]),
                (false, true) => json!(["message", "edited_message", "message_reaction"]),
                (false, false) => json!(["message"]),
            };
            let mut body = json!({
                "timeout": self.poll_timeout,
                "allowed_updates": allowed_updates,
            });
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
            }
            watchdog.pause_conflict_quiet_window();
            watchdog.begin_generation(monotonic_ms());
            let poll = self.call("getUpdates", &body, request_timeout);
            tokio::pin!(poll);
            let result: Result<Value, PollOutcome> = loop {
                let next_album = albums
                    .next_due_ms()
                    .map(|due| Duration::from_millis(due.saturating_sub(monotonic_ms())));
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    result = &mut poll => break result.map_err(PollOutcome::from),
                    _ = heartbeat.tick() => {
                        let now = monotonic_ms();
                        if watchdog.is_stalled(now) {
                            break Err(PollOutcome::Watchdog(
                                "getUpdates made no progress (polling stall watchdog)".to_owned(),
                            ));
                        }
                        let probe = self
                            .call("getWebhookInfo", &json!({}), Duration::from_secs(5))
                            .await;
                        if let Ok(info) = probe {
                            let pending = info
                                .get("pending_update_count")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            if watchdog.observe_pending(pending, monotonic_ms())
                                == WatchdogAction::Restart
                            {
                                break Err(PollOutcome::Watchdog(format!(
                                    "getUpdates consumer wedged: {pending} pending update(s) not draining"
                                )));
                            }
                        }
                    }
                    () = async {
                        match next_album {
                            Some(delay) => tokio::time::sleep(delay).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        if !self.flush_albums(&mut albums, &inbound, monotonic_ms()).await {
                            return Ok(());
                        }
                    }
                }
            };
            let updates = match result {
                Ok(updates) => {
                    watchdog.record_progress(monotonic_ms());
                    backoff = Duration::from_secs(1);
                    updates
                }
                Err(PollOutcome::Watchdog(reason)) => {
                    eprintln!("[telegram] {reason}; restarting polling");
                    continue;
                }
                Err(PollOutcome::Api(error)) if error.code == Some(401) => {
                    return Err(
                        anyhow::Error::new(error).context("Telegram rejected the bot token")
                    );
                }
                Err(PollOutcome::Api(error)) => {
                    if error.code == Some(409) {
                        watchdog.note_conflict();
                    }
                    eprintln!("[telegram] getUpdates failed: {error}; retrying in {backoff:?}");
                    let wait = error
                        .retry_after
                        .map_or(backoff, |seconds| Duration::from_secs_f64(seconds.max(1.0)));
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = tokio::time::sleep(wait) => {}
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };
            for update in updates.as_array().into_iter().flatten() {
                if let Some(id) = update.get("update_id").and_then(Value::as_i64) {
                    offset = Some(offset.map_or(id + 1, |current| current.max(id + 1)));
                }
                if !self
                    .dispatch_update(update, &mut albums, media_group_wait_ms, &inbound)
                    .await
                {
                    return Ok(());
                }
            }
            if !self
                .flush_albums(&mut albums, &inbound, monotonic_ms())
                .await
            {
                return Ok(());
            }
        }
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let (text, parse_mode) = self.render_outbound_text(content);
        let mut body = json!({"chat_id": chat_id, "text": text});
        if let Some(parse_mode) = parse_mode {
            body["parse_mode"] = json!(parse_mode);
        }
        if let Some(reply_to) = reply_to.and_then(|id| id.parse::<i64>().ok()) {
            body["reply_parameters"] =
                json!({"message_id": reply_to, "allow_sending_without_reply": true});
        }
        apply_topic_fields_json(&mut body, metadata);
        let mut result = self.send_once(&body).await;
        if let Err(error) = &result
            && error.code == Some(429)
            && let Some(wait) = error
                .retry_after
                .filter(|wait| *wait <= MAX_INLINE_RETRY_AFTER)
        {
            tokio::time::sleep(Duration::from_secs_f64(wait.max(0.0))).await;
            result = self.send_once(&body).await;
        }
        self.send_result(result)
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        let chunks = chunk_markdown_message_with(content, MAX_MESSAGE_LENGTH, |part| {
            LengthUnit::Utf16.measure(part)
        });
        let Some((first, rest)) = chunks.split_first() else {
            return SendResult::ok(None);
        };
        let (rendered_first, parse_mode) = self.render_outbound_text(first);
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id.parse::<i64>().ok().map_or_else(
                || json!(message_id),
                |id| json!(id),
            ),
            "text": rendered_first,
        });
        if let Some(parse_mode) = parse_mode {
            body["parse_mode"] = json!(parse_mode);
        }
        let mut last_id = message_id.to_owned();
        match self
            .call("editMessageText", &body, Duration::from_secs(30))
            .await
        {
            Ok(_) => {}
            Err(error)
                if error
                    .description
                    .to_ascii_lowercase()
                    .contains("not modified") => {}
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                return failed;
            }
        }
        let mut continuation = Vec::new();
        for (index, chunk) in rest.iter().enumerate() {
            let result = self.send(chat_id, chunk, None, None).await;
            if !result.success {
                let mut failed = result;
                failed.mark_partial_delivery(1 + index, chunks.len());
                return failed;
            }
            if let Some(id) = &result.message_id {
                last_id = id.clone();
                continuation.push(id.clone());
            }
        }
        if continuation.is_empty() {
            SendResult::ok(Some(last_id))
        } else {
            let last = continuation.pop();
            SendResult {
                success: true,
                message_id: last.or(Some(last_id)),
                continuation_message_ids: continuation,
                ..SendResult::default()
            }
        }
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let body = json!({
            "chat_id": chat_id,
            "message_id": message_id.parse::<i64>().ok().map_or_else(
                || json!(message_id),
                |id| json!(id),
            ),
            "reaction": [{"type": "emoji", "emoji": emoji}],
            "is_big": false,
        });
        self.send_result(
            self.call("setMessageReaction", &body, Duration::from_secs(15))
                .await
                .map(|_| json!({"message_id": message_id})),
        )
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, _emoji: &str) -> SendResult {
        let body = json!({
            "chat_id": chat_id,
            "message_id": message_id.parse::<i64>().ok().map_or_else(
                || json!(message_id),
                |id| json!(id),
            ),
            "reaction": [],
        });
        self.send_result(
            self.call("setMessageReaction", &body, Duration::from_secs(15))
                .await
                .map(|_| json!({"message_id": message_id})),
        )
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        let body = json!({
            "chat_id": chat_id,
            "message_id": message_id.parse::<i64>().ok().map_or_else(
                || json!(message_id),
                |id| json!(id),
            ),
        });
        self.call("deleteMessage", &body, Duration::from_secs(15))
            .await
            .is_ok()
    }

    async fn send_draft(
        &self,
        chat_id: &str,
        draft_id: i64,
        content: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let text = if LengthUnit::Utf16.measure(content) <= MAX_MESSAGE_LENGTH {
            content.to_owned()
        } else {
            chunk_markdown_message_with(content, MAX_MESSAGE_LENGTH, |part| {
                LengthUnit::Utf16.measure(part)
            })
            .into_iter()
            .next()
            .unwrap_or_default()
        };
        let (text, parse_mode) = self.render_outbound_text(&text);
        let mut body = json!({
            "chat_id": chat_id,
            "draft_id": draft_id,
            "text": text,
        });
        if let Some(parse_mode) = parse_mode {
            body["parse_mode"] = json!(parse_mode);
        }
        apply_topic_fields_json(&mut body, metadata);
        match self
            .call("sendMessageDraft", &body, Duration::from_secs(30))
            .await
        {
            Ok(_) => SendResult::ok(None),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        self.send_typing_in(chat_id, None).await
    }

    async fn send_typing_in(&self, chat_id: &str, metadata: Option<&Value>) -> Result<()> {
        let mut body = json!({"chat_id": chat_id, "action": "typing"});
        if let Some(thread) = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|thread| id_text(Some(thread)))
            .and_then(|thread| thread.parse::<i64>().ok())
        {
            body["message_thread_id"] = json!(thread);
        }
        self.call("sendChatAction", &body, Duration::from_secs(10))
            .await
            .map(|_| ())
            .map_err(anyhow::Error::new)
    }

    async fn send_media(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media_with(chat_id, attachment, caption, reply_to, metadata)
            .await
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        if !self.reactions_enabled() {
            return;
        }
        if let Some(message_id) = event.message_id.as_deref() {
            let _ = self.react(&event.source.chat_id, message_id, "👀").await;
        }
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        if !self.reactions_enabled() {
            return;
        }
        if let Some(message_id) = event.message_id.as_deref() {
            let emoji = if success { "👍" } else { "👎" };
            let _ = self.react(&event.source.chat_id, message_id, emoji).await;
        }
    }
}

/// Registry entry: enabled with a token from config or `TELEGRAM_BOT_TOKEN`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "telegram",
        "Telegram",
        PlatformSource::Builtin,
        &["TELEGRAM_BOT_TOKEN"],
        |config: &PlatformConfig| {
            let token = config
                .extra
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("TELEGRAM_BOT_TOKEN"))?;
            let (normalized_base, normalized_file) = network::bot_api_urls(&config.extra);
            let base_url = normalized_base.or_else(|| {
                hermes_config::credentials::secret("TELEGRAM_BASE_URL").and_then(|raw| {
                    let mut extra = std::collections::BTreeMap::new();
                    extra.insert("base_url".to_owned(), Value::String(raw));
                    network::bot_api_urls(&extra).0
                })
            });
            match TelegramPlatform::new(&token, base_url.as_deref()) {
                Ok(mut platform) => {
                    let file_base = normalized_file
                        .or_else(|| hermes_config::credentials::secret("TELEGRAM_BASE_FILE_URL"));
                    if let Some(file_base) = file_base {
                        platform = platform.with_file_base_url(&file_base);
                    }
                    let callbacks = config
                        .extra
                        .get("callbacks")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    platform = platform.with_callbacks(callbacks);
                    let allow_private = config
                        .extra
                        .get("allow_private_urls")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    platform = platform.with_allow_private_urls(allow_private);
                    if let Some(max_bytes) = config
                        .extra
                        .get("max_attachment_bytes")
                        .and_then(Value::as_u64)
                    {
                        platform = platform.with_max_download_bytes(max_bytes);
                    }
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    platform = platform
                        .with_config(config.clone())
                        .with_live_config_watch();
                    let catalog = process_command_catalog();
                    if !catalog.is_empty() {
                        platform = platform.with_process_command_catalog(catalog);
                    }
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[telegram] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_telegram)
}

fn result_message_id(message: Value) -> Option<String> {
    message
        .get("message_id")
        .and_then(|id| match id {
            Value::Number(number) => Some(number.to_string()),
            Value::String(text) => Some(text.clone()),
            _ => None,
        })
        .or_else(|| {
            message.get("id").and_then(|id| match id {
                Value::Number(number) => Some(number.to_string()),
                Value::String(text) => Some(text.clone()),
                _ => None,
            })
        })
}

#[cfg(test)]
mod tests;
