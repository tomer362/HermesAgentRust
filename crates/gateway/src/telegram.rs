//! Telegram Bot API platform, the core of upstream `plugins/platforms/telegram/adapter.py`.
//!
//! Inbound: `getUpdates` long polling (after `getMe` and `deleteWebhook`), text and captions of
//! `message` updates, mapped to the gateway's source (`private` → dm, `supergroup` → group or
//! forum with its topic thread, `channel`). Outbound: `sendMessage` as plain text, split to
//! 4096 UTF-16 units by the router, replying to the user's message on the first chunk and
//! keeping the forum topic; `sendChatAction` typing. The bot token comes from
//! `platforms.telegram.token` or `TELEGRAM_BOT_TOKEN`; `base_url` (python-telegram-bot form,
//! ending in `/bot`) points at a local Bot API server.
//!
//! Not ported: MarkdownV2 / rich-message formatting (replies are plain text), media in either
//! direction, edits and streaming drafts, reactions, inline keyboards and approval buttons,
//! `require_mention` and bot-addressing filters, albums, webhooks, proxies and fallback IPs,
//! the polling stall watchdog, and DM topic lanes.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

/// Upstream `TelegramAdapter.MAX_MESSAGE_LENGTH` (UTF-16 code units).
pub const MAX_MESSAGE_LENGTH: usize = 4096;
pub const DEFAULT_BASE_URL: &str = "https://api.telegram.org/bot";
/// Long-poll wait inside `getUpdates`.
const POLL_TIMEOUT_SECS: u64 = 30;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A 429 asking to wait at most this long is retried once inside `send`.
const MAX_INLINE_RETRY_AFTER: f64 = 10.0;

/// Upstream's Telegram authorization env names (`plugins/platforms/telegram/gateway_env.py`).
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("TELEGRAM_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("TELEGRAM_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: None,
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

pub struct TelegramPlatform {
    client: reqwest::Client,
    /// `base_url` with the token appended, without a trailing slash.
    endpoint: String,
    token: String,
    poll_timeout: u64,
    bot: Mutex<Option<BotInfo>>,
}

/// A Bot API failure: `error_code`, `description`, `parameters.retry_after`.
#[derive(Debug)]
struct ApiError {
    code: Option<u16>,
    description: String,
    retry_after: Option<f64>,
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
            Some(400) if text.contains("can't parse") => SendErrorKind::BadFormat,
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

/// The gateway event for a `message` object, or `None` when it carries no text.
pub fn message_event(message: &Value) -> Option<MessageEvent> {
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str)?;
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
        thread_raw.is_some() && (is_topic || forum_chat),
    );
    let thread_id = thread_raw.filter(|_| {
        (kind == ChatType::Forum && (is_topic || forum_chat)) || (kind == ChatType::Dm && is_topic)
    });
    let mut source = SessionSource::new(PlatformId::new("telegram"), chat_id);
    source.chat_type = kind;
    source.chat_name = chat
        .get("title")
        .or_else(|| chat.get("username"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    source.user_id = user_id;
    source.user_name = user_name;
    source.thread_id = thread_id;
    source.is_bot = user
        .and_then(|user| user.get("is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message_id = id_text(message.get("message_id"));
    source.message_id.clone_from(&message_id);
    let mut event = MessageEvent::text(source, text);
    event.message_id = message_id;
    event.reply_to_message_id = message
        .get("reply_to_message")
        .and_then(|reply| id_text(reply.get("message_id")));
    event.reply_to_text = message
        .get("reply_to_message")
        .and_then(|reply| reply.get("text"))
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
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Telegram HTTP client")?;
        Ok(Self {
            client,
            endpoint: format!("{base}{token}"),
            token: token.to_owned(),
            poll_timeout: POLL_TIMEOUT_SECS,
            bot: Mutex::default(),
        })
    }

    /// Shorter long-poll waits, for tests against a local server.
    #[must_use]
    pub fn with_poll_timeout(mut self, seconds: u64) -> Self {
        self.poll_timeout = seconds;
        self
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

    async fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, ApiError> {
        let url = format!("{}/{method}", self.endpoint);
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
}

#[async_trait]
impl Platform for TelegramPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("telegram")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_typing: true,
            supports_threads: true,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Utf16,
            ..PlatformCapabilities::default()
        }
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
        // Polling and a webhook are exclusive; keep queued updates as upstream does.
        self.call(
            "deleteWebhook",
            &json!({"drop_pending_updates": false}),
            Duration::from_secs(30),
        )
        .await
        .context("Telegram deleteWebhook")?;
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let mut offset: Option<i64> = None;
        let mut backoff = Duration::from_secs(1);
        let request_timeout = Duration::from_secs(self.poll_timeout + 15);
        loop {
            let mut body = json!({
                "timeout": self.poll_timeout,
                "allowed_updates": ["message"],
            });
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
            }
            let result = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                result = self.call("getUpdates", &body, request_timeout) => result,
            };
            let updates = match result {
                Ok(updates) => {
                    backoff = Duration::from_secs(1);
                    updates
                }
                Err(error) if error.code == Some(401) => {
                    return Err(
                        anyhow::Error::new(error).context("Telegram rejected the bot token")
                    );
                }
                Err(error) => {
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
                let Some(event) = update.get("message").and_then(message_event) else {
                    continue;
                };
                if inbound.send(event).await.is_err() {
                    return Ok(());
                }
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
        let mut body = json!({"chat_id": chat_id, "text": content});
        if let Some(reply_to) = reply_to.and_then(|id| id.parse::<i64>().ok()) {
            body["reply_parameters"] =
                json!({"message_id": reply_to, "allow_sending_without_reply": true});
        }
        if let Some(thread) = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|thread| id_text(Some(thread)))
            .and_then(|thread| thread.parse::<i64>().ok())
        {
            body["message_thread_id"] = json!(thread);
        }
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
        match result {
            Ok(message) => SendResult::ok(id_text(message.get("message_id"))),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        self.call(
            "sendChatAction",
            &json!({"chat_id": chat_id, "action": "typing"}),
            Duration::from_secs(10),
        )
        .await
        .map(|_| ())
        .map_err(anyhow::Error::new)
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
            let base_url = config.extra.get("base_url").and_then(Value::as_str);
            match TelegramPlatform::new(&token, base_url) {
                Ok(platform) => Some(Box::new(platform) as Box<dyn Platform>),
                Err(error) => {
                    eprintln!("[telegram] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
