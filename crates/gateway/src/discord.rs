//! Discord platform, the core text subset of upstream `plugins/platforms/discord/adapter.py`.
//!
//! Inbound: the Discord Gateway v10 WebSocket (Hello → Identify/Resume, heartbeats, READY,
//! MESSAGE_CREATE dispatch) with reconnect and exponential backoff, deduplicating replayed message
//! ids. Raw messages normalize DMs, guild channels and threads onto the gateway's source, with
//! `<@bot>` / `<@!bot>` mention stripping, mention gating (`require_mention`,
//! `free_response_channels`, `allowed_channels`, `ignored_channels`), reply references and
//! attachment metadata. Outbound: REST `POST /channels/{id}/messages` as JSON, split into chunks
//! of at most 2 000 characters (through the router's chunker, or inside `send` for direct
//! callers), with reply references, safe `allowed_mentions`, 429 pacing and one retry without the
//! reference when Discord rejects the reply anchor; `POST /channels/{id}/typing` typing and
//! `GET /channels/{id}` chat info. The bot token comes from `platforms.discord.token` or
//! `DISCORD_BOT_TOKEN`.
//!
//! Not ported: media download/caching and attachment uploads, edits and streaming drafts,
//! reactions, slash commands and interaction components/buttons, auto-threading and thread
//! participation tracking, history backfill and missed-message recovery, forum channel posting,
//! voice, role-based authorization and username resolution, `DISCORD_ALLOW_BOTS` and the bot
//! loop guard, proxies, the Gateway liveness watchdog, and the Discord recovery ledger.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, allow_set};
use crate::chunking::chunk_markdown_message;
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

/// Upstream `DiscordAdapter.MAX_MESSAGE_LENGTH`.
pub const MAX_MESSAGE_LENGTH: usize = 2000;
pub const DEFAULT_API_BASE: &str = "https://discord.com/api/v10";
pub const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg";
/// GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT.
const GATEWAY_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const MAX_RATE_LIMIT_RETRIES: usize = 5;
const MAX_RETRY_AFTER_SECS: f64 = 60.0;
const MAX_DEDUP_IDS: usize = 1000;
const PLACEHOLDER_NO_TEXT: &str = "(The user sent a message with no text content)";

/// Upstream's Discord authorization env names (`plugins/platforms/discord/gateway_env.py`).
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowlist_suppresses_pairing: true,
        ..AuthzNames::for_platform("discord")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    pub id: String,
    pub username: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyToMode {
    Off,
    #[default]
    First,
    All,
}

impl ReplyToMode {
    pub fn parse(value: Option<&Value>) -> Self {
        match value {
            Some(Value::Bool(false)) => Self::Off,
            Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "off" | "false" | "0" | "no" => Self::Off,
                "all" => Self::All,
                _ => Self::First,
            },
            _ => Self::First,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedMentions {
    pub everyone: bool,
    pub roles: bool,
    pub users: bool,
    pub replied_user: bool,
}

impl Default for AllowedMentions {
    fn default() -> Self {
        Self {
            everyone: false,
            roles: false,
            users: true,
            replied_user: true,
        }
    }
}

impl AllowedMentions {
    fn payload(&self) -> Value {
        let mut parse = Vec::new();
        if self.everyone {
            parse.push("everyone");
        }
        if self.roles {
            parse.push("roles");
        }
        if self.users {
            parse.push("users");
        }
        json!({"parse": parse, "replied_user": self.replied_user})
    }
}

/// Per-adapter gates from `config.extra`, overridden by the matching `DISCORD_*` env vars.
#[derive(Debug, Clone)]
pub struct DiscordConfig {
    pub require_mention: bool,
    pub free_response_channels: Vec<String>,
    pub ignored_channels: Vec<String>,
    pub allowed_channels: Vec<String>,
    pub reply_to_mode: ReplyToMode,
    pub allowed_mentions: AllowedMentions,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            require_mention: true,
            free_response_channels: Vec::new(),
            ignored_channels: Vec::new(),
            allowed_channels: Vec::new(),
            reply_to_mode: ReplyToMode::First,
            allowed_mentions: AllowedMentions::default(),
        }
    }
}

fn env_setting(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<Value> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(Value::String)
}

fn configured_value(
    env: &dyn Fn(&str) -> Option<String>,
    env_name: &str,
    extra: &BTreeMap<String, Value>,
    key: &str,
) -> Option<Value> {
    env_setting(env, env_name).or_else(|| extra.get(key).cloned())
}

fn bool_value(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => default,
    }
}

fn channel_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .flat_map(|item| match item {
                Value::String(text) => allow_set(text),
                other => allow_set(&other.to_string()),
            })
            .collect(),
        Value::String(text) => allow_set(text),
        other => allow_set(&other.to_string()),
    }
}

impl DiscordConfig {
    pub fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let defaults = Self::default();
        let require_mention = bool_value(
            configured_value(env, "DISCORD_REQUIRE_MENTION", extra, "require_mention").as_ref(),
            defaults.require_mention,
        );
        let free_response_channels = channel_list(
            configured_value(
                env,
                "DISCORD_FREE_RESPONSE_CHANNELS",
                extra,
                "free_response_channels",
            )
            .as_ref(),
        );
        let ignored_channels = channel_list(
            configured_value(env, "DISCORD_IGNORED_CHANNELS", extra, "ignored_channels").as_ref(),
        );
        let allowed_channels = channel_list(
            configured_value(env, "DISCORD_ALLOWED_CHANNELS", extra, "allowed_channels").as_ref(),
        );
        let reply_to_mode = ReplyToMode::parse(
            configured_value(env, "DISCORD_REPLY_TO_MODE", extra, "reply_to_mode").as_ref(),
        );
        let allow_mentions = extra.get("allow_mentions").and_then(Value::as_object);
        let mention_flag = |key: &str, env_name: &str, default: bool| {
            let env_value = env_setting(env, env_name);
            if env_value.is_some() {
                return bool_value(env_value.as_ref(), default);
            }
            let value = allow_mentions.and_then(|map| map.get(key)).cloned();
            bool_value(value.as_ref(), default)
        };
        let allowed_mentions = AllowedMentions {
            everyone: mention_flag(
                "everyone",
                "DISCORD_ALLOW_MENTION_EVERYONE",
                defaults.allowed_mentions.everyone,
            ),
            roles: mention_flag(
                "roles",
                "DISCORD_ALLOW_MENTION_ROLES",
                defaults.allowed_mentions.roles,
            ),
            users: mention_flag(
                "users",
                "DISCORD_ALLOW_MENTION_USERS",
                defaults.allowed_mentions.users,
            ),
            replied_user: mention_flag(
                "replied_user",
                "DISCORD_ALLOW_MENTION_REPLIED_USER",
                defaults.allowed_mentions.replied_user,
            ),
        };
        Self {
            require_mention,
            free_response_channels,
            ignored_channels,
            allowed_channels,
            reply_to_mode,
            allowed_mentions,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ChannelInfo {
    name: Option<String>,
    guild_id: Option<String>,
    guild_name: Option<String>,
    parent_id: Option<String>,
    channel_type: Option<i64>,
    is_thread: bool,
}

#[derive(Default)]
struct Dedup {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl Dedup {
    /// `true` when `id` was already seen; otherwise records it (bounded FIFO).
    fn duplicate(&mut self, id: &str) -> bool {
        if self.seen.contains(id) {
            return true;
        }
        self.seen.insert(id.to_owned());
        self.order.push_back(id.to_owned());
        while self.order.len() > MAX_DEDUP_IDS {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        false
    }
}

pub struct DiscordPlatform {
    client: reqwest::Client,
    /// REST API base without a trailing slash (`https://discord.com/api/v10`).
    api_base: String,
    gateway_url: Option<String>,
    resolved_gateway_url: Mutex<Option<String>>,
    token: String,
    bot: Mutex<Option<BotInfo>>,
    config: DiscordConfig,
    channels: Mutex<HashMap<String, ChannelInfo>>,
    dedup: Mutex<Dedup>,
    backoff_initial: Duration,
    backoff_max: Duration,
}

/// A Discord REST failure: HTTP status, Discord error code, message, and retry delay.
#[derive(Debug)]
struct ApiError {
    status: Option<u16>,
    code: Option<u64>,
    message: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.status, self.code) {
            (Some(status), Some(code)) => {
                write!(
                    formatter,
                    "Discord API error {status} (code {code}): {}",
                    self.message
                )
            }
            (Some(status), None) => {
                write!(formatter, "Discord API error {status}: {}", self.message)
            }
            _ => write!(formatter, "Discord request failed: {}", self.message),
        }
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    fn kind(&self) -> SendErrorKind {
        let text = self.message.to_ascii_lowercase();
        match self.status {
            Some(429) => return SendErrorKind::RateLimited,
            Some(401 | 403) => return SendErrorKind::Forbidden,
            Some(404) => return SendErrorKind::NotFound,
            Some(code) if code >= 500 => return SendErrorKind::Transient,
            None => return SendErrorKind::Transient,
            _ => {}
        }
        match self.code {
            Some(10008) => SendErrorKind::NotFound,
            Some(50035) if text.contains("2000 or fewer") || text.contains("fewer in length") => {
                SendErrorKind::TooLong
            }
            Some(50035) => SendErrorKind::BadFormat,
            _ if text.contains("too long") || text.contains("2000 or fewer") => {
                SendErrorKind::TooLong
            }
            _ => SendErrorKind::Unknown,
        }
    }

    fn is_reply_reference_rejected(&self) -> bool {
        self.code == Some(10008)
            || (self.code == Some(50035)
                && self
                    .message
                    .to_ascii_lowercase()
                    .contains("cannot reply to a system message"))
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

fn id_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        _ => None,
    }
}

fn is_automated(message: &Value) -> bool {
    message
        .get("author")
        .and_then(|author| author.get("bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || message
            .get("webhook_id")
            .is_some_and(|value| value.is_number() || value.is_string())
}

/// Raw mention token check (`<@ID>` or legacy `<@!ID>`).
pub fn raw_mention(content: &str, bot_id: &str) -> bool {
    !bot_id.is_empty()
        && (content.contains(&format!("<@{bot_id}>")) || content.contains(&format!("<@!{bot_id}>")))
}

/// Whether the message mentions `bot_id` in its `mentions` array or raw content.
pub fn self_mentioned(message: &Value, bot_id: &str) -> bool {
    if bot_id.is_empty() {
        return false;
    }
    let in_mentions = message
        .get("mentions")
        .and_then(Value::as_array)
        .is_some_and(|mentions| {
            mentions
                .iter()
                .any(|mention| id_text(mention.get("id")).as_deref() == Some(bot_id))
        });
    in_mentions
        || message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| raw_mention(content, bot_id))
}

fn strip_mention(content: &str, bot_id: &str) -> String {
    if bot_id.is_empty() {
        return content.trim().to_owned();
    }
    content
        .replace(&format!("<@!{bot_id}>"), "")
        .replace(&format!("<@{bot_id}>"), "")
        .trim()
        .to_owned()
}

fn parse_timestamp(value: Option<&Value>) -> Option<f64> {
    let text = value?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| {
        #[allow(clippy::cast_precision_loss)]
        {
            at.timestamp_millis() as f64 / 1000.0
        }
    })
}

fn attachment_kind(content_type: Option<&str>) -> MessageType {
    let kind = content_type.unwrap_or_default().to_ascii_lowercase();
    if kind.starts_with("image/") {
        MessageType::Photo
    } else if kind.starts_with("video/") {
        MessageType::Video
    } else if kind.starts_with("audio/") {
        MessageType::Audio
    } else {
        MessageType::Document
    }
}

fn parse_attachments(message: &Value) -> Vec<MediaAttachment> {
    let mut attachments = Vec::new();
    let mut push = |attachment: &Value| {
        let Some(location) = attachment
            .get("url")
            .or_else(|| attachment.get("proxy_url"))
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
        else {
            return;
        };
        let mime_type = attachment
            .get("content_type")
            .and_then(Value::as_str)
            .map(str::to_owned);
        attachments.push(MediaAttachment {
            kind: attachment_kind(mime_type.as_deref()),
            location: location.to_owned(),
            mime_type,
            file_name: attachment
                .get("filename")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    };
    for attachment in message
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        push(attachment);
    }
    if let Some(referenced) = message.get("referenced_message") {
        for attachment in referenced
            .get("attachments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            push(attachment);
        }
    }
    attachments
}

struct ParsedMessage {
    event: MessageEvent,
    mention_prefix: bool,
    is_dm: bool,
    channel_keys: HashSet<String>,
}

fn format_thread_name(
    info: Option<&ChannelInfo>,
    payload: &Value,
    guild_name: Option<&str>,
    parent: Option<&ChannelInfo>,
    channel_id: &str,
) -> String {
    let thread_name = info
        .and_then(|info| info.name.as_deref())
        .or_else(|| payload.get("channel_name").and_then(Value::as_str))
        .unwrap_or(channel_id);
    let parent_name = parent.and_then(|parent| parent.name.as_deref());
    let parent_is_forum = parent.is_some_and(|parent| parent.channel_type == Some(15));
    match (guild_name, parent_name) {
        (Some(guild), Some(parent)) if parent_is_forum => {
            format!("{guild} / {parent} / {thread_name}")
        }
        (Some(guild), Some(parent)) => format!("{guild} / #{parent} / {thread_name}"),
        (None, Some(parent)) => format!("{parent} / {thread_name}"),
        _ => thread_name.to_owned(),
    }
}

fn parse_message(
    message: &Value,
    bot_id: Option<&str>,
    cache: Option<&HashMap<String, ChannelInfo>>,
) -> Option<ParsedMessage> {
    if let Some(kind) = message.get("type").and_then(Value::as_i64)
        && !matches!(kind, 0 | 19)
    {
        return None;
    }
    let author = message.get("author")?;
    let user_id = id_text(author.get("id"))?;
    let channel_id = id_text(message.get("channel_id"))?;
    let message_id = id_text(message.get("id"));
    let guild_id = id_text(message.get("guild_id"));
    let info = cache.and_then(|cache| cache.get(&channel_id));
    let parent_id =
        id_text(message.get("parent_id")).or_else(|| info.and_then(|info| info.parent_id.clone()));
    let parent_info = parent_id
        .as_deref()
        .and_then(|id| cache.and_then(|cache| cache.get(id)));
    let guild_name = info
        .and_then(|info| info.guild_name.clone())
        .or_else(|| parent_info.and_then(|parent| parent.guild_name.clone()))
        .or_else(|| {
            message
                .get("guild_name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let guild_id = guild_id
        .or_else(|| info.and_then(|info| info.guild_id.clone()))
        .or_else(|| parent_info.and_then(|parent| parent.guild_id.clone()));
    let payload_type = message.get("channel_type").and_then(Value::as_i64);
    let is_thread = info.is_some_and(|info| info.is_thread)
        || payload_type.is_some_and(|kind| matches!(kind, 10..=12))
        || message
            .get("thread_id")
            .is_some_and(|value| !value.is_null());
    let is_dm = guild_id.is_none() && !is_thread;
    let chat_type = if is_thread {
        ChatType::Thread
    } else if is_dm {
        ChatType::Dm
    } else {
        ChatType::Group
    };
    let author_username = author
        .get("username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let author_global_name = author
        .get("global_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let display_name = message
        .get("member")
        .and_then(|member| member.get("nick"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| author_global_name.clone())
        .or_else(|| author_username.clone())
        .unwrap_or_else(|| user_id.clone());
    let channel_name = info
        .and_then(|info| info.name.as_deref())
        .or_else(|| message.get("channel_name").and_then(Value::as_str));
    let chat_name = if chat_type == ChatType::Dm {
        author_username.or(author_global_name)
    } else if chat_type == ChatType::Thread {
        Some(format_thread_name(
            info,
            message,
            guild_name.as_deref(),
            parent_info,
            &channel_id,
        ))
    } else {
        let channel_label = channel_name.unwrap_or(&channel_id);
        Some(match guild_name.as_deref() {
            Some(guild) => format!("{guild} / #{channel_label}"),
            None => channel_label.to_owned(),
        })
    };
    let thread_id = if is_thread {
        id_text(message.get("thread_id")).or_else(|| Some(channel_id.clone()))
    } else {
        None
    };
    let mut source = SessionSource::new(PlatformId::new("discord"), channel_id.clone());
    source.chat_type = chat_type;
    source.chat_name = chat_name.filter(|name| !name.trim().is_empty());
    source.user_id = Some(user_id.clone());
    source.user_name = Some(display_name);
    source.thread_id = thread_id;
    source.parent_chat_id = if is_thread { parent_id } else { None };
    source.scope_id = guild_id;
    source.message_id = message_id.clone();
    source.is_bot = is_automated(message);

    let mut content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if content.is_empty()
        && let Some(snapshots) = message.get("message_snapshots").and_then(Value::as_array)
    {
        let mut parts = Vec::new();
        for snapshot in snapshots {
            if let Some(text) = snapshot
                .get("message")
                .and_then(|inner| inner.get("content"))
                .or_else(|| snapshot.get("content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                parts.push(text.to_owned());
            }
        }
        if !parts.is_empty() {
            content = parts.join("\n");
        }
    }
    let mention_prefix = bot_id.is_some_and(|bot_id| self_mentioned(message, bot_id));
    if mention_prefix && let Some(bot_id) = bot_id {
        content = strip_mention(&content, bot_id);
    }
    let media = parse_attachments(message);
    if content.is_empty() && media.is_empty() {
        return None;
    }
    let mut event = MessageEvent::text(source, content);
    if !event.text.starts_with('/')
        && let Some(first) = media.first()
    {
        event.message_type = first.kind;
    }
    event.message_id = message_id;
    event.media = media;
    if let Some(reference) = message.get("message_reference") {
        event.reply_to_message_id = id_text(reference.get("message_id"));
    }
    let referenced = message.get("referenced_message").or_else(|| {
        message
            .get("message_reference")
            .and_then(|r| r.get("resolved"))
    });
    event.reply_to_text = referenced
        .and_then(|referenced| referenced.get("content"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    event.timestamp = parse_timestamp(message.get("timestamp"));

    let mut channel_keys = HashSet::new();
    channel_keys.insert(channel_id.clone());
    if let Some(info) = info {
        if let Some(name) = info.name.as_deref().filter(|name| !name.is_empty()) {
            channel_keys.insert(name.to_owned());
            channel_keys.insert(format!("#{name}"));
        }
        if let Some(parent_id) = info.parent_id.as_deref() {
            channel_keys.insert(parent_id.to_owned());
        }
    }
    if let Some(parent_info) = parent_info
        && let Some(name) = parent_info.name.as_deref().filter(|name| !name.is_empty())
    {
        channel_keys.insert(name.to_owned());
        channel_keys.insert(format!("#{name}"));
    }
    if let Some(name) = message.get("channel_name").and_then(Value::as_str) {
        channel_keys.insert(name.to_owned());
        channel_keys.insert(format!("#{name}"));
    }
    Some(ParsedMessage {
        event,
        mention_prefix,
        is_dm,
        channel_keys,
    })
}

/// Normalize one raw Discord MESSAGE_CREATE payload into a gateway event. Mentions are left
/// intact (the adapter knows the bot id and strips them in [`DiscordPlatform`]).
pub fn message_event(message: &Value) -> Option<MessageEvent> {
    parse_message(message, None, None).map(|parsed| parsed.event)
}

fn websocket_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return DEFAULT_GATEWAY_URL.to_owned();
    }
    let mut url = base.to_owned();
    if url.contains('?') {
        if !url.contains("v=") {
            url.push_str("&v=10");
        }
        if !url.contains("encoding=") {
            url.push_str("&encoding=json");
        }
    } else {
        url.push_str("?v=10&encoding=json");
    }
    url
}

enum ConnectionOutcome {
    Shutdown,
    Reconnect(String),
    Fatal(anyhow::Error),
}

#[derive(Default)]
struct GatewaySession {
    session_id: Option<String>,
    sequence: Option<u64>,
    resume_url: Option<String>,
    ready: bool,
    ready_this_connection: bool,
}

impl GatewaySession {
    fn clear(&mut self) {
        self.session_id = None;
        self.sequence = None;
        self.resume_url = None;
        self.ready = false;
    }
}

impl DiscordPlatform {
    pub fn new(token: &str, base_url: Option<&str>) -> Result<Self> {
        let token = token.trim();
        if token.is_empty() {
            bail!("a Discord bot token is required");
        }
        let api_base = base_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_API_BASE)
            .trim_end_matches('/')
            .to_owned();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Discord HTTP client")?;
        Ok(Self {
            client,
            api_base,
            gateway_url: None,
            resolved_gateway_url: Mutex::new(None),
            token: token.to_owned(),
            bot: Mutex::new(None),
            config: DiscordConfig::default(),
            channels: Mutex::new(HashMap::new()),
            dedup: Mutex::new(Dedup::default()),
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
        })
    }

    #[must_use]
    pub fn with_gateway_url(mut self, url: &str) -> Self {
        let url = url.trim();
        if !url.is_empty() {
            self.gateway_url = Some(url.to_owned());
        }
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: DiscordConfig) -> Self {
        self.config = config;
        self
    }

    /// Shorter reconnect delays, for tests against a local server.
    #[must_use]
    pub fn with_reconnect_backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.backoff_initial = initial;
        self.backoff_max = max.max(initial);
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

    fn auth_header(&self) -> String {
        format!("Bot {}", self.token)
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let url = format!("{}/{}", self.api_base, path.trim_start_matches('/'));
        let mut builder = self
            .client
            .request(method, &url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .timeout(timeout);
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await.map_err(|error| ApiError {
            status: None,
            code: None,
            message: redact(&error.to_string(), self.token()),
            retry_after: None,
        })?;
        let status = response.status();
        let headers = response.headers().clone();
        let retry_header = headers
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok())
            .or_else(|| {
                headers
                    .get("x-ratelimit-reset-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<f64>().ok())
            });
        let text = response.text().await.map_err(|error| ApiError {
            status: Some(status.as_u16()),
            code: None,
            message: redact(&error.to_string(), self.token()),
            retry_after: None,
        })?;
        let payload: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()))
        };
        if status.is_success() {
            return Ok(payload);
        }
        let mut message = payload
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| payload.as_str())
            .unwrap_or("unknown error")
            .to_owned();
        if let Some(errors) = payload.get("errors")
            && !errors.is_null()
        {
            message.push_str(": ");
            message.push_str(&errors.to_string());
        }
        let retry_after = payload
            .get("retry_after")
            .and_then(Value::as_f64)
            .or(retry_header);
        Err(ApiError {
            status: Some(status.as_u16()),
            code: payload.get("code").and_then(Value::as_u64),
            message: redact(&message, self.token()),
            retry_after,
        })
    }

    fn cache_channel(&self, channel: &Value, guild_id: Option<&str>, guild_name: Option<&str>) {
        let mut cache = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::cache_channel_into(&mut cache, channel, guild_id, guild_name);
    }

    fn cache_channel_into(
        cache: &mut HashMap<String, ChannelInfo>,
        channel: &Value,
        guild_id: Option<&str>,
        guild_name: Option<&str>,
    ) {
        let Some(id) = id_text(channel.get("id")) else {
            return;
        };
        let existing = cache.get(&id).cloned().unwrap_or_default();
        let kind = channel.get("type").and_then(Value::as_i64);
        let parent_id = id_text(channel.get("parent_id")).or(existing.parent_id);
        let parent = parent_id
            .as_deref()
            .and_then(|parent_id| cache.get(parent_id))
            .cloned();
        let name = channel
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                channel
                    .get("recipients")
                    .and_then(Value::as_array)
                    .and_then(|recipients| recipients.first())
                    .and_then(|recipient| {
                        recipient
                            .get("username")
                            .or_else(|| recipient.get("global_name"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
            })
            .or(existing.name);
        let guild_id = guild_id
            .map(str::to_owned)
            .or_else(|| id_text(channel.get("guild_id")))
            .or(existing.guild_id)
            .or_else(|| parent.as_ref().and_then(|parent| parent.guild_id.clone()));
        let guild_name = guild_name
            .map(str::to_owned)
            .or(existing.guild_name)
            .or_else(|| parent.as_ref().and_then(|parent| parent.guild_name.clone()));
        let channel_type = kind.or(existing.channel_type);
        cache.insert(
            id,
            ChannelInfo {
                name,
                guild_id,
                guild_name,
                parent_id,
                channel_type,
                is_thread: channel_type.is_some_and(|kind| matches!(kind, 10..=12)),
            },
        );
    }

    fn cache_ready(&self, data: &Value) {
        let mut cache = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(channels) = data.get("private_channels").and_then(Value::as_array) {
            for channel in channels {
                Self::cache_channel_into(&mut cache, channel, None, None);
            }
        }
        if let Some(guilds) = data.get("guilds").and_then(Value::as_array) {
            for guild in guilds {
                Self::cache_guild_into(&mut cache, guild);
            }
        }
    }

    fn cache_guild_into(cache: &mut HashMap<String, ChannelInfo>, guild: &Value) {
        let guild_id = id_text(guild.get("id"));
        let guild_name = guild.get("name").and_then(Value::as_str);
        for key in ["channels", "threads"] {
            if let Some(channels) = guild.get(key).and_then(Value::as_array) {
                for channel in channels {
                    Self::cache_channel_into(cache, channel, guild_id.as_deref(), guild_name);
                }
            }
        }
    }

    fn cache_guild(&self, guild: &Value) {
        let mut cache = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::cache_guild_into(&mut cache, guild);
    }

    fn update_bot_user(&self, user: &Value) {
        let Some(id) = id_text(user.get("id")) else {
            return;
        };
        let info = BotInfo {
            id,
            username: user
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        *self
            .bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info);
    }

    fn gateway_base(&self, session: &GatewaySession) -> String {
        if let Some(url) = self.gateway_url.as_ref() {
            return url.clone();
        }
        if session.session_id.is_some()
            && let Some(url) = session.resume_url.as_ref()
        {
            return url.clone();
        }
        self.resolved_gateway_url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| DEFAULT_GATEWAY_URL.to_owned())
    }

    fn register_bot_from_ready(&self, data: &Value) {
        if let Some(user) = data.get("user") {
            self.update_bot_user(user);
        }
    }

    /// Admission and normalization for one live MESSAGE_CREATE dispatch.
    pub fn event_from_payload(&self, message: &Value) -> Option<MessageEvent> {
        let bot_id = self.bot().map(|bot| bot.id).unwrap_or_default();
        let author_id = message
            .get("author")
            .and_then(|author| id_text(author.get("id")));
        if !bot_id.is_empty() && author_id.as_deref() == Some(bot_id.as_str()) {
            return None;
        }
        if is_automated(message) {
            return None;
        }
        let message_id = id_text(message.get("id"))?;
        {
            let mut dedup = self
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if dedup.duplicate(&message_id) {
                return None;
            }
        }
        let parsed = {
            let cache = self
                .channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            parse_message(message, Some(&bot_id), Some(&cache))?
        };
        if !parsed.is_dm {
            let allowed = &self.config.allowed_channels;
            if !allowed.is_empty()
                && !allowed.iter().any(|key| key == "*")
                && !parsed.channel_keys.iter().any(|key| allowed.contains(key))
            {
                return None;
            }
            let ignored = &self.config.ignored_channels;
            if ignored.iter().any(|key| key == "*")
                || parsed.channel_keys.iter().any(|key| ignored.contains(key))
            {
                return None;
            }
            let free = &self.config.free_response_channels;
            let is_free = free.iter().any(|key| key == "*")
                || parsed.channel_keys.iter().any(|key| free.contains(key));
            if self.config.require_mention && !is_free && !parsed.mention_prefix {
                return None;
            }
        }
        let mut event = parsed.event;
        if event.text.trim().is_empty() {
            if event.media.is_empty() {
                return None;
            }
            event.text = PLACEHOLDER_NO_TEXT.to_owned();
        }
        Some(event)
    }

    async fn send_body(&self, channel_id: &str, body: &Value) -> Result<Value, ApiError> {
        let path = format!("channels/{channel_id}/messages");
        let mut attempt = 0;
        loop {
            match self
                .request(
                    reqwest::Method::POST,
                    &path,
                    Some(body),
                    Duration::from_secs(30),
                )
                .await
            {
                Ok(message) => return Ok(message),
                Err(error) if error.status == Some(429) && attempt < MAX_RATE_LIMIT_RETRIES => {
                    let wait = error
                        .retry_after
                        .unwrap_or(1.0)
                        .clamp(0.0, MAX_RETRY_AFTER_SECS);
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn send_chunk(
        &self,
        channel_id: &str,
        content: &str,
        reply_to: Option<&str>,
    ) -> Result<Option<String>, ApiError> {
        let mut body = json!({
            "content": content,
            "allowed_mentions": self.config.allowed_mentions.payload(),
        });
        if let Some(reply_to) = reply_to.filter(|id| !id.trim().is_empty()) {
            body["message_reference"] = json!({
                "message_id": reply_to.trim(),
                "fail_if_not_exists": false,
            });
        }
        let had_reference = body.get("message_reference").is_some();
        let mut result = self.send_body(channel_id, &body).await;
        if had_reference
            && let Err(error) = &result
            && error.is_reply_reference_rejected()
        {
            if let Some(object) = body.as_object_mut() {
                object.remove("message_reference");
            }
            result = self.send_body(channel_id, &body).await;
        }
        result.map(|message| id_text(message.get("id")))
    }

    async fn run_connection(
        &self,
        session: &mut GatewaySession,
        inbound: &InboundSender,
        shutdown: &CancellationToken,
    ) -> ConnectionOutcome {
        let base = self.gateway_base(session);
        let url = websocket_url(&base);
        let connect = tokio_tungstenite::connect_async(url);
        tokio::pin!(connect);
        let ws = tokio::select! {
            () = shutdown.cancelled() => return ConnectionOutcome::Shutdown,
            result = &mut connect => match result {
                Ok((stream, _)) => stream,
                Err(error) => return ConnectionOutcome::Reconnect(format!("connect failed: {}", redact(&error.to_string(), self.token()))),
            },
        };
        let (mut sink, mut stream) = ws.split();
        let hello = tokio::select! {
            () = shutdown.cancelled() => return ConnectionOutcome::Shutdown,
            frame = stream.next() => frame,
        };
        let heartbeat_interval = match hello {
            Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(text.as_str())
                .ok()
                .filter(|payload| payload.get("op").and_then(Value::as_u64) == Some(10))
                .and_then(|payload| {
                    payload
                        .get("d")
                        .and_then(|data| data.get("heartbeat_interval"))
                        .and_then(Value::as_f64)
                })
                .map(|ms| Duration::from_millis(ms.max(1.0) as u64))
                .unwrap_or(Duration::from_millis(41_250)),
            Some(Err(error)) => {
                return ConnectionOutcome::Reconnect(format!(
                    "gateway handshake failed: {}",
                    redact(&error.to_string(), self.token())
                ));
            }
            _ => return ConnectionOutcome::Reconnect("gateway closed before Hello".to_owned()),
        };
        let identify = if let (Some(session_id), Some(sequence)) =
            (session.session_id.as_ref(), session.sequence)
        {
            json!({
                "op": 6,
                "d": {"token": self.token, "session_id": session_id, "seq": sequence},
            })
        } else {
            json!({
                "op": 2,
                "d": {
                    "token": self.token,
                    "intents": GATEWAY_INTENTS,
                    "properties": {
                        "os": std::env::consts::OS,
                        "browser": "hermes",
                        "device": "hermes",
                    },
                },
            })
        };
        if let Err(error) = send_frame(&mut sink, &identify, self.token()).await {
            return ConnectionOutcome::Reconnect(error);
        }
        session.ready_this_connection = false;
        let start = tokio::time::Instant::now() + heartbeat_interval;
        let mut heartbeat = tokio::time::interval_at(start, heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = sink.close().await;
                    return ConnectionOutcome::Shutdown;
                }
                _ = heartbeat.tick() => {
                    let beat = json!({"op": 1, "d": session.sequence});
                    if let Err(error) = send_frame(&mut sink, &beat, self.token()).await {
                        return ConnectionOutcome::Reconnect(error);
                    }
                }
                frame = stream.next() => {
                    let frame = match frame {
                        Some(Ok(frame)) => frame,
                        Some(Err(error)) => return ConnectionOutcome::Reconnect(format!(
                            "gateway read failed: {}",
                            redact(&error.to_string(), self.token())
                        )),
                        None => return ConnectionOutcome::Reconnect("gateway closed".to_owned()),
                    };
                    match frame {
                        Message::Close(close) => {
                            let code = close.as_ref().map(|frame| u16::from(frame.code));
                            let reason = close
                                .as_ref()
                                .map(|frame| frame.reason.to_string())
                                .unwrap_or_default();
                            if code == Some(4004) {
                                return ConnectionOutcome::Fatal(anyhow::anyhow!(
                                    "Discord rejected the bot token"
                                ));
                            }
                            if matches!(code, Some(4007 | 4009)) {
                                session.clear();
                            }
                            return ConnectionOutcome::Reconnect(format!(
                                "gateway closed (code {}){}",
                                code.map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
                                if reason.is_empty() { String::new() } else { format!(": {reason}") }
                            ));
                        }
                        Message::Ping(payload) => {
                            if let Err(error) = sink.send(Message::Pong(payload)).await {
                                return ConnectionOutcome::Reconnect(format!(
                                    "gateway pong failed: {}",
                                    redact(&error.to_string(), self.token())
                                ));
                            }
                        }
                        Message::Text(text) => {
                            let Ok(payload) = serde_json::from_str::<Value>(text.as_str()) else {
                                continue;
                            };
                            if let Some(sequence) = payload.get("s").and_then(Value::as_u64) {
                                session.sequence = Some(sequence);
                            }
                            match payload.get("op").and_then(Value::as_u64).unwrap_or(0) {
                                0 => {
                                    let event = payload.get("t").and_then(Value::as_str).unwrap_or_default();
                                    let data = payload.get("d").unwrap_or(&Value::Null);
                                    match event {
                                        "READY" => {
                                            if let Some(id) = data.get("session_id").and_then(Value::as_str) {
                                                session.session_id = Some(id.to_owned());
                                            }
                                            session.resume_url = data
                                                .get("resume_gateway_url")
                                                .and_then(Value::as_str)
                                                .map(str::to_owned);
                                            session.ready = true;
                                            session.ready_this_connection = true;
                                            self.register_bot_from_ready(data);
                                            self.cache_ready(data);
                                        }
                                        "RESUMED" => {
                                            session.ready = true;
                                            session.ready_this_connection = true;
                                        }
                                        "MESSAGE_CREATE" => {
                                            if let Some(event) = self.event_from_payload(data)
                                                && inbound.send(event).await.is_err()
                                            {
                                                return ConnectionOutcome::Shutdown;
                                            }
                                        }
                                        "GUILD_CREATE" => self.cache_guild(data),
                                        "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                                            self.cache_channel(data, None, None);
                                        }
                                        "THREAD_CREATE" | "THREAD_UPDATE" => {
                                            self.cache_channel(data, None, None);
                                        }
                                        _ => {}
                                    }
                                }
                                1 => {
                                    let beat = json!({"op": 1, "d": session.sequence});
                                    if let Err(error) = send_frame(&mut sink, &beat, self.token()).await {
                                        return ConnectionOutcome::Reconnect(error);
                                    }
                                }
                                7 => {
                                    return ConnectionOutcome::Reconnect("gateway requested reconnect".to_owned());
                                }
                                9 => {
                                    let resumable = payload.get("d").and_then(Value::as_bool).unwrap_or(false);
                                    if !resumable {
                                        session.clear();
                                    }
                                    return ConnectionOutcome::Reconnect("gateway invalid session".to_owned());
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

async fn send_frame<S>(
    sink: &mut S,
    payload: &Value,
    token: &str,
) -> std::result::Result<(), String>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    sink.send(Message::text(payload.to_string()))
        .await
        .map_err(|error| format!("gateway send failed: {}", redact(&error.to_string(), token)))
}

#[async_trait]
impl Platform for DiscordPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("discord")
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_typing: true,
            supports_threads: true,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Chars,
            ..PlatformCapabilities::default()
        }
    }

    async fn connect(&self) -> Result<bool> {
        let me = match self
            .request(
                reqwest::Method::GET,
                "users/@me",
                None,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(me) => me,
            Err(error) if error.status == Some(401) => {
                return Err(anyhow::Error::new(error).context("Discord rejected the bot token"));
            }
            Err(error) => return Err(anyhow::Error::new(error).context("Discord users/@me")),
        };
        let id = id_text(me.get("id")).context("Discord users/@me returned no user id")?;
        let info = BotInfo {
            id,
            username: me
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        *self
            .bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info);
        if self.gateway_url.is_none()
            && let Ok(gateway) = self
                .request(
                    reqwest::Method::GET,
                    "gateway/bot",
                    None,
                    Duration::from_secs(15),
                )
                .await
            && let Some(url) = gateway
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.trim().is_empty())
        {
            *self
                .resolved_gateway_url
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(url.to_owned());
        }
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let mut session = GatewaySession::default();
        let mut backoff = self.backoff_initial;
        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let outcome = self.run_connection(&mut session, &inbound, &shutdown).await;
            if shutdown.is_cancelled() && matches!(outcome, ConnectionOutcome::Shutdown) {
                return Ok(());
            }
            let ready = session.ready_this_connection;
            match outcome {
                ConnectionOutcome::Shutdown => return Ok(()),
                ConnectionOutcome::Fatal(error) => return Err(error),
                ConnectionOutcome::Reconnect(reason) => {
                    eprintln!("[discord] {reason}; reconnecting");
                }
            }
            let wait = if ready { self.backoff_initial } else { backoff };
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = tokio::time::sleep(wait) => {}
            }
            if ready {
                backoff = self.backoff_initial;
            } else {
                backoff = (backoff * 2).min(self.backoff_max);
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
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        if content.trim().is_empty() {
            return SendResult::failed(
                "Refusing to send an empty message",
                SendErrorKind::BadFormat,
            );
        }
        let formatted = format_message(content);
        let chunks = if formatted.chars().count() > MAX_MESSAGE_LENGTH {
            chunk_markdown_message(&formatted, MAX_MESSAGE_LENGTH)
        } else {
            vec![formatted]
        };
        let mut ids = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let use_reply = self.config.reply_to_mode != ReplyToMode::Off
                && (index == 0 || self.config.reply_to_mode == ReplyToMode::All);
            let reply = reply_to.filter(|_| use_reply);
            match self.send_chunk(&target, chunk, reply).await {
                Ok(id) => ids.extend(id),
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    return failed;
                }
            }
        }
        let mut result = SendResult::ok(ids.first().cloned());
        result.continuation_message_ids = ids.iter().skip(1).cloned().collect();
        result
    }

    async fn send_typing(&self, chat_id: &str) -> Result<()> {
        let path = format!("channels/{chat_id}/typing");
        self.request(reqwest::Method::POST, &path, None, Duration::from_secs(10))
            .await
            .map(|_| ())
            .map_err(anyhow::Error::new)
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        let path = format!("channels/{chat_id}");
        match self
            .request(reqwest::Method::GET, &path, None, Duration::from_secs(10))
            .await
        {
            Ok(channel) => {
                let kind = channel.get("type").and_then(Value::as_i64);
                let chat_type = match kind {
                    Some(1) => "dm",
                    Some(10..=12) => "thread",
                    _ => "channel",
                };
                let name = match chat_type {
                    "dm" => channel
                        .get("recipients")
                        .and_then(Value::as_array)
                        .and_then(|recipients| recipients.first())
                        .and_then(|recipient| {
                            recipient
                                .get("username")
                                .or_else(|| recipient.get("global_name"))
                                .and_then(Value::as_str)
                        })
                        .map(str::to_owned)
                        .unwrap_or_else(|| chat_id.to_owned()),
                    "channel" => channel
                        .get("name")
                        .and_then(Value::as_str)
                        .map_or_else(|| chat_id.to_owned(), |name| format!("#{name}")),
                    _ => channel
                        .get("name")
                        .and_then(Value::as_str)
                        .map_or_else(|| chat_id.to_owned(), str::to_owned),
                };
                let guild_id = id_text(channel.get("guild_id"));
                let guild_name = self
                    .channels
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(chat_id)
                    .and_then(|info| info.guild_name.clone());
                json!({
                    "name": name,
                    "type": chat_type,
                    "guild_id": guild_id,
                    "guild_name": guild_name,
                })
            }
            Err(error) => json!({
                "name": chat_id,
                "type": "dm",
                "error": error.to_string(),
            }),
        }
    }
}

static TABLE_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*){1,}\|?\s*$")
        .expect("table separator pattern")
});

fn is_table_row(line: &str) -> bool {
    line.contains('|')
}

/// Split a GFM table row on unescaped pipes outside inline-code spans.
fn split_table_row(row: &str) -> Vec<String> {
    let mut separators = Vec::new();
    let mut code_ticks: Option<usize> = None;
    let mut chars = row.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == '`' {
            let mut width = 1;
            while chars.peek().is_some_and(|(_, next)| *next == '`') {
                chars.next();
                width += 1;
            }
            code_ticks = match code_ticks {
                None => Some(width),
                Some(open) if open == width => None,
                Some(open) => Some(open),
            };
            continue;
        }
        if ch == '|' && code_ticks.is_none() {
            separators.push(index);
        }
    }
    let mut start = 0;
    let mut end = row.len();
    if let Some(first) = separators.first()
        && row[..*first].trim().is_empty()
    {
        start = first + 1;
    }
    if let Some(last) = separators.last()
        && row[last + 1..].trim().is_empty()
    {
        end = *last;
    }
    if start > end {
        return vec![String::new()];
    }
    let mut cells = Vec::new();
    let mut cell_start = start;
    for separator in separators {
        if separator >= start && separator < end {
            cells.push(row[cell_start..separator].trim().to_owned());
            cell_start = separator + 1;
        }
    }
    cells.push(row[cell_start..end].trim().to_owned());
    cells
}

fn render_table_block(lines: &[&str]) -> String {
    let headers = if lines.len() >= 3 {
        split_table_row(lines[0])
    } else {
        Vec::new()
    };
    if headers.len() < 2 {
        return lines.join("\n");
    }
    let has_row_label_col = split_table_row(lines[2]).len() == headers.len() + 1;
    let mut groups = Vec::new();
    for (offset, row) in lines[2..].iter().enumerate() {
        let index = offset + 1;
        let cells = split_table_row(row);
        let (heading, data_cells): (String, Vec<String>) = if has_row_label_col {
            (
                cells
                    .first()
                    .filter(|cell| !cell.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Row {index}")),
                cells.iter().skip(1).cloned().collect(),
            )
        } else {
            (
                cells
                    .iter()
                    .find(|cell| !cell.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("Row {index}")),
                cells.clone(),
            )
        };
        let mut bullets = Vec::new();
        for (column, header) in headers.iter().enumerate() {
            let value = data_cells.get(column).map(String::as_str).unwrap_or("");
            if has_row_label_col || value != heading {
                bullets.push(format!("• {header}: {value}"));
            }
        }
        let mut group = vec![format!("**{heading}**")];
        group.extend(bullets);
        groups.push(group.join("\n"));
    }
    groups.join("\n\n")
}

/// Upstream `convert_table_to_bullets`: Discord does not render GFM pipe tables, so rewrite them
/// into bold-heading bullet groups; fenced code is left untouched.
pub fn format_message(content: &str) -> String {
    if !content.contains('|') || !content.contains('-') {
        return content.to_owned();
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let mut output = Vec::new();
    let mut in_fence = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let is_fence_line = line.trim_start().starts_with("```");
        in_fence ^= is_fence_line;
        if !(in_fence || is_fence_line)
            && is_table_row(line)
            && index + 1 < lines.len()
            && TABLE_SEPARATOR_RE.is_match(lines[index + 1])
        {
            let mut end = index + 2;
            while end < lines.len() && is_table_row(lines[end]) {
                end += 1;
            }
            output.push(render_table_block(&lines[index..end]));
            index = end;
        } else {
            output.push(line.to_owned());
            index += 1;
        }
    }
    output.join("\n")
}

/// Registry entry: enabled with a token from config or `DISCORD_BOT_TOKEN`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "discord",
        "Discord",
        PlatformSource::Builtin,
        &["DISCORD_BOT_TOKEN"],
        |config: &PlatformConfig| {
            let token = config
                .extra
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("DISCORD_BOT_TOKEN"))?;
            let base_url = config
                .extra
                .get("api_base")
                .or_else(|| config.extra.get("base_url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("DISCORD_API_BASE"))
                .or_else(|| hermes_config::credentials::secret("HERMES_STANDIN_DISCORD_API"));
            let gateway_url = config
                .extra
                .get("gateway_url")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("DISCORD_GATEWAY_URL"))
                .or_else(|| hermes_config::credentials::secret("HERMES_STANDIN_DISCORD_GATEWAY"));
            let env = |name: &str| hermes_config::credentials::get(name);
            let discord_config = DiscordConfig::from_extra(&config.extra, &env);
            match DiscordPlatform::new(&token, base_url.as_deref()) {
                Ok(platform) => {
                    let mut platform = platform.with_config(discord_config);
                    if let Some(url) = gateway_url {
                        platform = platform.with_gateway_url(&url);
                    }
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[discord] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
