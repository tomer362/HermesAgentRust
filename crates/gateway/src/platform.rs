//! Platform abstraction modelled on upstream `gateway/platforms/base.py`
//! (`BasePlatformAdapter`, `MessageEvent`, `SessionSource`, `SendResult`).
//!
//! Platforms deliver inbound messages through [`Platform::listen`] to the router
//! (`crate::router`), which replies through [`Platform::send`]. Upstream's media caching, proxy
//! handling, retry loops and streaming consumers are not ported here.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Lower-case platform name (`"telegram"`, `"api_server"`, `"local"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlatformId(String);

impl PlatformId {
    pub fn new(name: &str) -> Self {
        Self(name.trim().to_ascii_lowercase())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn api_server() -> Self {
        Self::new("api_server")
    }

    pub fn local() -> Self {
        Self::new("local")
    }
}

impl std::fmt::Display for PlatformId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ChatType {
    #[default]
    Dm,
    Group,
    /// A Telegram supergroup with topics.
    Forum,
    Channel,
    Thread,
    /// An internal change-notification / webhook source (`msgraph_webhook`).
    Webhook,
}

impl ChatType {
    /// Upstream's `chat_type` string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dm => "dm",
            Self::Group => "group",
            Self::Forum => "forum",
            Self::Channel => "channel",
            Self::Thread => "thread",
            Self::Webhook => "webhook",
        }
    }
}

/// Where a message came from: routes the reply and namespaces the session
/// (upstream `SessionSource`, common subset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSource {
    pub platform: PlatformId,
    pub chat_id: String,
    pub chat_name: Option<String>,
    pub chat_type: ChatType,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub thread_id: Option<String>,
    pub parent_chat_id: Option<String>,
    pub scope_id: Option<String>,
    pub message_id: Option<String>,
    pub is_bot: bool,
    pub profile: Option<String>,
}

impl SessionSource {
    pub fn new(platform: PlatformId, chat_id: impl Into<String>) -> Self {
        Self {
            platform,
            chat_id: chat_id.into(),
            chat_name: None,
            chat_type: ChatType::Dm,
            user_id: None,
            user_name: None,
            thread_id: None,
            parent_chat_id: None,
            scope_id: None,
            message_id: None,
            is_bot: false,
            profile: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MessageType {
    #[default]
    Text,
    Command,
    Photo,
    Video,
    Audio,
    Voice,
    Document,
    Sticker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAttachment {
    pub kind: MessageType,
    /// Local path or URL, whichever the platform supplied.
    pub location: String,
    pub mime_type: Option<String>,
    pub file_name: Option<String>,
}

/// Normalized inbound message (upstream `MessageEvent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageEvent {
    pub text: String,
    pub message_type: MessageType,
    pub source: SessionSource,
    pub message_id: Option<String>,
    pub media: Vec<MediaAttachment>,
    pub reply_to_message_id: Option<String>,
    pub reply_to_text: Option<String>,
    /// Whether the replied-to message was sent by this bot (upstream `reply_to_is_own_message`).
    #[serde(default)]
    pub reply_to_is_own_message: bool,
    /// Per-channel/topic ephemeral prompt resolved from `platforms.<name>.extra.channel_prompts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_prompt: Option<String>,
    /// Seconds since the Unix epoch, when the platform reports one.
    pub timestamp: Option<f64>,
    /// Durable gateway admission sequence (set by the router; not part of platform payloads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_seq: Option<i64>,
}

impl MessageEvent {
    pub fn text(source: SessionSource, text: impl Into<String>) -> Self {
        let text = text.into();
        let message_type = if text.starts_with('/') {
            MessageType::Command
        } else {
            MessageType::Text
        };
        Self {
            text,
            message_type,
            source,
            message_id: None,
            media: Vec::new(),
            reply_to_message_id: None,
            reply_to_text: None,
            reply_to_is_own_message: false,
            channel_prompt: None,
            timestamp: None,
            admission_seq: None,
        }
    }
}

/// Platform-neutral send failure kinds (upstream `SEND_ERROR_KINDS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendErrorKind {
    TooLong,
    BadFormat,
    Forbidden,
    NotFound,
    RateLimited,
    Transient,
    Unknown,
}

/// Result of an outbound call (upstream `SendResult`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SendResult {
    pub success: bool,
    pub message_id: Option<String>,
    pub error: Option<String>,
    pub error_kind: Option<SendErrorKind>,
    pub retryable: bool,
    pub retry_after_secs: Option<f64>,
    /// Ids of the extra chunks of a split payload; `message_id` is then the last one.
    pub continuation_message_ids: Vec<String>,
    /// Adapter-reported metadata (upstream `SendResult.raw_response`), e.g. a partial split
    /// failure carries `{"partial_overflow": true, "delivered_chunks": 1, "total_chunks": 3}`.
    /// Boxed so the error variant stays small for adapters returning `Result<_, SendResult>`.
    pub raw_response: Box<Value>,
}

impl SendResult {
    pub fn ok(message_id: Option<String>) -> Self {
        Self {
            success: true,
            message_id,
            ..Self::default()
        }
    }

    pub fn failed(error: impl Into<String>, kind: SendErrorKind) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            error_kind: Some(kind),
            retryable: matches!(kind, SendErrorKind::Transient | SendErrorKind::RateLimited),
            ..Self::default()
        }
    }

    /// True when earlier chunks of a split payload were delivered before a later chunk failed.
    pub fn is_partial_delivery(&self) -> bool {
        self.raw_response
            .get("partial_overflow")
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// Mark a split send as partly delivered (upstream `send_chunks`: `partial_overflow`,
    /// `delivered_chunks`, `total_chunks`). The visible head must never be re-sent as a whole.
    pub fn mark_partial_delivery(&mut self, delivered_chunks: usize, total_chunks: usize) {
        if delivered_chunks == 0 || delivered_chunks >= total_chunks {
            return;
        }
        let mut raw = match *std::mem::replace(&mut self.raw_response, Box::new(Value::Null)) {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        raw.insert("partial_overflow".to_owned(), Value::Bool(true));
        raw.insert("delivered_chunks".to_owned(), Value::from(delivered_chunks));
        raw.insert("total_chunks".to_owned(), Value::from(total_chunks));
        *self.raw_response = Value::Object(raw);
    }

    /// Number of chunks delivered before a partial failure, when known.
    pub fn delivered_chunks(&self) -> Option<usize> {
        self.raw_response
            .get("delivered_chunks")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
    }

    /// Total chunks of a partial split payload, when known.
    pub fn total_chunks(&self) -> Option<usize> {
        self.raw_response
            .get("total_chunks")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
    }
}

/// What a platform can do; drives chunking and which optional calls the gateway attempts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlatformCapabilities {
    pub supports_edit: bool,
    pub supports_reactions: bool,
    pub supports_typing: bool,
    pub supports_threads: bool,
    pub supports_media: bool,
    pub supports_draft_streaming: bool,
    /// Per-message length cap in [`Self::length_unit`]s. `None` means unbounded.
    pub max_message_length: Option<usize>,
    pub length_unit: LengthUnit,
}

/// How a platform counts message length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LengthUnit {
    #[default]
    Chars,
    /// UTF-16 code units (Telegram).
    Utf16,
    /// UTF-8 bytes (Matrix event content budget).
    Bytes,
}

impl LengthUnit {
    pub fn measure(self, text: &str) -> usize {
        match self {
            Self::Chars => text.chars().count(),
            Self::Utf16 => text.encode_utf16().count(),
            Self::Bytes => text.len(),
        }
    }
}

/// Where a platform's listener hands inbound messages to the gateway router.
pub type InboundSender = tokio::sync::mpsc::Sender<MessageEvent>;

/// Per-platform settings from `gateway.platforms.<name>` (upstream `PlatformConfig`).
#[derive(Debug, Clone, Default)]
pub struct PlatformConfig {
    pub enabled: bool,
    /// Whether some config block set `enabled` (upstream `_enabled_explicit`).
    pub enabled_explicit: bool,
    pub extra: BTreeMap<String, Value>,
}

fn unsupported(what: &str) -> SendResult {
    SendResult::failed(format!("{what} is not supported"), SendErrorKind::Unknown)
}

/// Gateway-owned platform-boundary hook (`gateway_platform_event`). Receives the normalized
/// `{platform, event_type, payload}` envelope and the already-extracted auth source.
pub type PlatformEventHook = std::sync::Arc<dyn Fn(serde_json::Value, SessionSource) + Send + Sync>;

/// A messaging platform (upstream `BasePlatformAdapter`). Inbound events are produced by the
/// platform's own listener; the gateway core consumes them as [`MessageEvent`]s.
#[async_trait]
pub trait Platform: Send + Sync {
    fn id(&self) -> PlatformId;

    fn capabilities(&self) -> PlatformCapabilities;

    /// Connect and start receiving; `Ok(true)` when the platform is ready.
    async fn connect(&self) -> anyhow::Result<bool>;

    async fn disconnect(&self) -> anyhow::Result<()>;

    /// Receive messages until `shutdown` fires, handing each to `inbound`. Platforms without
    /// an inbound transport (the API server) just wait.
    async fn listen(
        &self,
        _inbound: InboundSender,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        shutdown.cancelled().await;
        Ok(())
    }

    /// Send `content` (markdown) to a chat. Callers chunk with [`split_message`] first.
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult;

    async fn edit_message(&self, _chat_id: &str, _message_id: &str, _content: &str) -> SendResult {
        unsupported("edit_message")
    }

    async fn react(&self, _chat_id: &str, _message_id: &str, _emoji: &str) -> SendResult {
        unsupported("react")
    }

    /// Remove the bot's own reaction (upstream `remove_reaction`).
    async fn remove_reaction(&self, _chat_id: &str, _message_id: &str, _emoji: &str) -> SendResult {
        unsupported("remove_reaction")
    }

    /// Delete a bot message (upstream `delete_message`).
    async fn delete_message(&self, _chat_id: &str, _message_id: &str) -> bool {
        false
    }

    /// Stream a draft frame (full accumulated content for `draft_id`). Platforms without a
    /// native stream return an unsupported failure and the consumer falls back to send + edit.
    async fn send_draft(
        &self,
        _chat_id: &str,
        _draft_id: i64,
        _content: &str,
        _metadata: Option<&Value>,
    ) -> SendResult {
        unsupported("send_draft")
    }

    async fn send_typing(&self, _chat_id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Typing indicator with the outbound metadata (`thread_id` for threaded platforms).
    async fn send_typing_in(&self, chat_id: &str, _metadata: Option<&Value>) -> anyhow::Result<()> {
        self.send_typing(chat_id).await
    }

    async fn send_media(
        &self,
        _chat_id: &str,
        _media: &MediaAttachment,
        _caption: Option<&str>,
    ) -> SendResult {
        unsupported("send_media")
    }

    /// Media delivery carrying the same outbound metadata/reply anchor as [`Self::send`]
    /// (Threads, topics, notification flags). Adapters with metadata-aware media APIs override
    /// this; the default falls back to [`Self::send_media`].
    async fn send_media_in(
        &self,
        chat_id: &str,
        media: &MediaAttachment,
        caption: Option<&str>,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media(chat_id, media, caption).await
    }

    /// Deliver a batch of `(location, alt_text)` images. Platforms with a native batch upload
    /// override this; the default sends each image through [`Self::send_media_in`] and reports
    /// success when at least one image was delivered (upstream `BasePlatformAdapter`).
    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        if images.is_empty() {
            return SendResult::failed("no images to send", SendErrorKind::BadFormat);
        }
        let mut delivered = false;
        for (location, alt_text) in images {
            let caption = alt_text.trim();
            let media = MediaAttachment {
                kind: MessageType::Photo,
                location: location.clone(),
                mime_type: None,
                file_name: None,
            };
            let result = self
                .send_media_in(
                    chat_id,
                    &media,
                    (!caption.is_empty()).then_some(caption),
                    None,
                    metadata,
                )
                .await;
            delivered |= result.success;
        }
        if delivered {
            SendResult::ok(None)
        } else {
            SendResult::failed("all images failed to send", SendErrorKind::Unknown)
        }
    }

    /// Discover reachable channels/contacts for the channel directory (upstream
    /// `adapter.list_channels()` hook). `None` falls back to session/config discovery.
    async fn list_channels(&self) -> Option<Vec<crate::channel_directory::ChannelEntry>> {
        None
    }

    /// Configured targets that must stay sendable even before first traffic (upstream
    /// `adapter.configured_channels()`, e.g. Telegram `extra.dm_topics`).
    fn configured_channels(&self) -> Vec<crate::channel_directory::ChannelEntry> {
        Vec::new()
    }

    /// Chat info with at least `name` and `type` (`dm`, `group`, `channel`).
    async fn chat_info(&self, chat_id: &str) -> Value {
        serde_json::json!({"name": chat_id, "type": "dm"})
    }

    /// Attach the gateway messenger for adapters that deliver cross-platform responses
    /// (webhook response routing). Adapters that do not need it ignore this.
    fn attach_messenger(&self, _messenger: std::sync::Arc<crate::messaging::GatewayMessenger>) {}

    /// Attach the gateway clarify registry so button callbacks resolve live waiters.
    fn attach_clarify_registry(&self, _registry: std::sync::Arc<crate::clarify::ClarifyRegistry>) {}

    /// Attach the gateway approval registry so button callbacks resolve live waiters.
    fn attach_approval_registry(
        &self,
        _registry: std::sync::Arc<crate::approval::ApprovalRegistry>,
    ) {
    }

    /// Attach the gateway platform-boundary observer (`gateway_platform_event`).
    fn attach_platform_event_handler(&self, _handler: PlatformEventHook) {}

    /// Attach the gateway slash-confirm registry so confirmation callbacks run pending handlers.
    fn attach_slash_confirm_registry(
        &self,
        _registry: std::sync::Arc<crate::slash_confirm::SlashConfirmRegistry>,
    ) {
    }

    /// Whether [`Self::send_approval`] renders native approval buttons (Telegram, Discord, Slack).
    /// Adapters that do not override it use the typed `/approve` / `/deny` text fallback.
    fn renders_approval_buttons(&self) -> bool {
        false
    }

    /// Deliver one exec-approval card or typed text prompt bound to `card.request_id`.
    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        let text = crate::approval::format_approval_prompt(
            &card.command,
            card.description.as_deref(),
            card.allow_once,
            card.allow_session,
            card.allow_permanent,
            card.smart_denied,
            card.timeout,
        );
        self.send(chat_id, &text, None, metadata).await
    }

    /// Retire a persistent approval card once it can no longer be answered (answer, timeout,
    /// cancel or interrupt). Adapters without persistent cards ignore this.
    async fn retire_approval_card(&self, _request_id: &str, _notice: &str) {}

    /// Whether [`Self::send_clarify`] renders native choice buttons (Telegram, Discord, Slack).
    /// Adapters that do not override [`Self::send_clarify`] use the numbered text fallback and
    /// let the gateway text intercept capture the reply.
    fn renders_clarify_buttons(&self) -> bool {
        false
    }

    /// Deliver one clarify question. The default renders upstream's numbered text fallback;
    /// button-capable adapters override it and resolve taps through their clarify registry.
    #[allow(clippy::too_many_arguments)]
    async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        multi_select: bool,
        _clarify_id: &str,
        _session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let text = format_clarify_prompt(question, choices, multi_select);
        self.send(chat_id, &text, None, metadata).await
    }

    /// Retire a persistent clarify card once it can no longer be answered (timeout, cancel,
    /// typed reply). Adapters without persistent cards ignore this.
    async fn retire_clarify_card(&self, _clarify_id: &str, _notice: &str) {}

    /// Processing lifecycle hook fired when a turn starts (e.g. 👀 reaction).
    async fn on_processing_start(&self, _event: &MessageEvent) {}

    /// Processing lifecycle hook fired when a turn completes (success or failure).
    async fn on_processing_complete(&self, _event: &MessageEvent, _success: bool) {}
}

/// Upstream `BasePlatformAdapter.send_clarify` text fallback: numbered options plus a hint.
pub fn format_clarify_prompt(question: &str, choices: &[String], multi_select: bool) -> String {
    if choices.is_empty() {
        return question.to_owned();
    }
    let numbered = choices
        .iter()
        .enumerate()
        .map(|(index, choice)| format!("{}. {choice}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let hint = if multi_select {
        "Select one or more by number or label (comma- or space-separated), or reply \"skip\" to skip."
    } else {
        "Reply with a number, a label, or type your own answer (or \"skip\" to skip)."
    };
    format!("❓ {question}\n\n{numbered}\n\n{hint}")
}

/// Split `text` into chunks of at most `limit` characters, preferring newline then space
/// boundaries (upstream `truncate_message` behaviour for plain text; code-fence carry-over and
/// chunk indicators are not ported). `limit == 0` is treated as 1.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let mut chunks = Vec::new();
    let mut rest = text;
    while rest.chars().count() > limit {
        let cut_byte = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(index, _)| index);
        let window = &rest[..cut_byte];
        let split = window
            .rfind('\n')
            .or_else(|| window.rfind(' '))
            .filter(|index| *index > 0)
            .unwrap_or(cut_byte);
        let (head, tail) = rest.split_at(split);
        chunks.push(head.to_owned());
        rest = tail.trim_start_matches(['\n', ' ']);
        if rest.is_empty() {
            return chunks;
        }
    }
    chunks.push(rest.to_owned());
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_ids_are_case_insensitive() {
        assert_eq!(PlatformId::new(" Telegram "), PlatformId::new("telegram"));
        assert_eq!(PlatformId::api_server().as_str(), "api_server");
    }

    #[test]
    fn slash_text_is_a_command_event() {
        let source = SessionSource::new(PlatformId::new("telegram"), "42");
        assert_eq!(
            MessageEvent::text(source.clone(), "/new").message_type,
            MessageType::Command
        );
        assert_eq!(
            MessageEvent::text(source, "hi").message_type,
            MessageType::Text
        );
    }

    #[test]
    fn failed_results_classify_retryability() {
        assert!(SendResult::failed("x", SendErrorKind::Transient).retryable);
        assert!(!SendResult::failed("x", SendErrorKind::Forbidden).retryable);
        assert!(SendResult::ok(None).success);
    }

    #[test]
    fn split_keeps_short_text_whole() {
        assert_eq!(split_message("hello", 10), vec!["hello"]);
    }

    #[test]
    fn split_prefers_newline_then_space_and_respects_limit() {
        let chunks = split_message("aaaa bbbb\ncccc dddd", 10);
        assert_eq!(chunks, vec!["aaaa bbbb", "cccc dddd"]);
        let chunks = split_message("aaaa bbbb cccc", 9);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 9));
        assert_eq!(chunks.join(" "), "aaaa bbbb cccc");
    }

    #[test]
    fn split_hard_cuts_unbroken_text_on_char_boundaries() {
        let chunks = split_message("ééééé", 2);
        assert_eq!(chunks, vec!["éé", "éé", "é"]);
    }
}
