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
//! Extended with: inbound authenticated attachment download/cache and multipart uploads with
//! media-delivery policy checks, edits/overflow splitting and streaming drafts, reactions plus
//! the 👀→✅/❌ processing lifecycle, approval/slash-confirm/clarify cards, slash-command and
//! component interaction envelopes with user/role/channel authorization helpers, and thread
//! participation mention gating.
//!
//! Further extensions: history backfill and missed-message recovery backed by a durable SQLite
//! ledger, forum-channel posting (text and file starters), username-to-ID allowlist resolution,
//! bot-tag debounce continuations, the Gateway WebSocket liveness watchdog, two-stage
//! select-menu model picker, browser-vault one-time-code modal, owner-mention approval cards
//! with Deny-only long-command previews, and public+private archived-thread discovery.
//!
//! Remaining gaps: voice-channel playback, automatic interaction authorization refresh, and
//! platform-specific UI view timers beyond the shared approval registry timeout.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::authz::{AuthzNames, allow_set};
use crate::chunking::chunk_markdown_message;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

mod allowlist;
mod choice_picker;
mod commands;
mod debounce;
mod forum;
mod interactions;
mod live_config;
mod liveness;
mod media_batch;
mod model_picker;
mod recovery;
mod vault_code;

pub use allowlist::clean_discord_id;
pub use choice_picker::{CHOICE_PICKER_SELECT, ChoiceSelectedCallback, ChoiceSelectedFuture};
pub use commands::{
    CommandMutation, CommandSyncPlan, CommandSyncSummary, canonical_command_payload,
    patchable_command_payload, plan_command_sync,
};
pub use debounce::{BotTagDebounce, default_text_batch_delays, parse_delay_seconds};
pub use forum::{DEFAULT_FORUM_TITLE, FORUM_CHANNEL_TYPE, derive_forum_thread_name};
pub use interactions::{
    AuthorizationRefresh, LiveAuth, LiveAuthCallback, approval_card, approval_card_with,
    channel_keys_from_interaction, clarify_card, component_chat_context, component_check_auth,
    interaction_channel_id, interaction_role_ids, interaction_user_id, interaction_user_name,
    slash_authorization, slash_confirm_card,
};
pub use liveness::{
    ConnectionHealth, LivenessConfig, WatchdogState, parse_liveness_f64, parse_liveness_u32,
    read_websocket_health,
};
pub use model_picker::{
    MODEL_PICKER_BACK_BUTTON, MODEL_PICKER_CANCEL_BUTTON, MODEL_PICKER_CANCEL_BUTTON_MODEL,
    MODEL_PICKER_EXPENSIVE_CANCEL, MODEL_PICKER_EXPENSIVE_CONFIRM,
    MODEL_PICKER_MODEL_SELECT_PREFIX, MODEL_PICKER_PROVIDER_SELECT, ModelSelectedCallback,
    ModelSelectedFuture, ModelWarning, ModelWarningCallback,
};
pub use recovery::MissedBackfillConfig;
pub use vault_code::{
    VAULT_CODE_INPUT_ID, VAULT_CODE_OPEN_BUTTON, VAULT_CODE_SUBMIT_MODAL_PREFIX, VaultCodeSubmit,
};

const DISCORD_DEFAULT_UPLOAD_LIMIT_BYTES: u64 = 20 * 1024 * 1024;
const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;
const REACTION_PENDING: &str = "👀";
const REACTION_SUCCESS: &str = "✅";
const REACTION_FAILURE: &str = "❌";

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
        allow_bots_env: Some("DISCORD_ALLOW_BOTS".to_owned()),
        allowlist_suppresses_pairing: true,
        ..AuthzNames::for_platform("discord")
    }
}

/// Per-profile bot-sender policy (`DISCORD_ALLOW_BOTS`: `none` | `mentions` | `all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AllowBots {
    #[default]
    None,
    Mentions,
    All,
}

impl AllowBots {
    pub fn parse(value: Option<&Value>) -> Self {
        match value
            .and_then(Value::as_str)
            .map(|raw| raw.trim().to_ascii_lowercase())
        {
            Some(mode) if mode == "all" => Self::All,
            Some(mode) if mode == "mentions" => Self::Mentions,
            _ => Self::None,
        }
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
    pub reactions: bool,
    pub thread_require_mention: bool,
    pub max_attachment_bytes: u64,
    pub allow_bots: AllowBots,
    pub auto_thread: bool,
    pub free_response_auto_thread: bool,
    pub no_thread_channels: Vec<String>,
    pub approval_mentions: bool,
    pub history_backfill: bool,
    pub history_backfill_limit: usize,
    pub missed_backfill: MissedBackfillConfig,
    pub liveness: LivenessConfig,
    pub text_batch_delay_seconds: f64,
    pub text_batch_split_delay_seconds: f64,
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
            reactions: true,
            thread_require_mention: false,
            max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            allow_bots: AllowBots::None,
            auto_thread: false,
            free_response_auto_thread: false,
            no_thread_channels: Vec::new(),
            approval_mentions: false,
            history_backfill: true,
            history_backfill_limit: 50,
            missed_backfill: MissedBackfillConfig::default(),
            liveness: LivenessConfig::default(),
            text_batch_delay_seconds: default_text_batch_delays().0,
            text_batch_split_delay_seconds: default_text_batch_delays().1,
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
        let reactions = bool_value(
            configured_value(env, "DISCORD_REACTIONS", extra, "reactions").as_ref(),
            defaults.reactions,
        );
        let thread_require_mention = bool_value(
            configured_value(
                env,
                "DISCORD_THREAD_REQUIRE_MENTION",
                extra,
                "thread_require_mention",
            )
            .as_ref(),
            defaults.thread_require_mention,
        );
        let max_attachment_bytes = configured_value(
            env,
            "DISCORD_MAX_ATTACHMENT_BYTES",
            extra,
            "max_attachment_bytes",
        )
        .and_then(|value| match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(defaults.max_attachment_bytes);
        let allow_bots_value = configured_value(env, "DISCORD_ALLOW_BOTS", extra, "allow_bots");
        let allow_bots = AllowBots::parse(allow_bots_value.as_ref());
        let auto_thread = bool_value(
            configured_value(env, "DISCORD_AUTO_THREAD", extra, "auto_thread").as_ref(),
            defaults.auto_thread,
        );
        let free_response_auto_thread = bool_value(
            configured_value(
                env,
                "DISCORD_FREE_RESPONSE_AUTO_THREAD",
                extra,
                "free_response_auto_thread",
            )
            .as_ref(),
            defaults.free_response_auto_thread,
        );
        let no_thread_channels = channel_list(
            configured_value(
                env,
                "DISCORD_NO_THREAD_CHANNELS",
                extra,
                "no_thread_channels",
            )
            .as_ref(),
        );
        let approval_mentions = bool_value(
            configured_value(env, "DISCORD_APPROVAL_MENTIONS", extra, "approval_mentions").as_ref(),
            defaults.approval_mentions,
        );
        let history_backfill = bool_value(
            configured_value(env, "DISCORD_HISTORY_BACKFILL", extra, "history_backfill").as_ref(),
            defaults.history_backfill,
        );
        let history_backfill_limit = extra
            .get("history_backfill_limit")
            .cloned()
            .or_else(|| env_setting(env, "DISCORD_HISTORY_BACKFILL_LIMIT"))
            .and_then(|value| match value {
                Value::Number(number) => number.as_u64().map(|value| value as usize),
                Value::String(text) => text.trim().parse::<usize>().ok(),
                _ => None,
            })
            .unwrap_or(defaults.history_backfill_limit);
        let missed_backfill = MissedBackfillConfig::from_extra(extra, env);
        let liveness_value = |key: &str, env_key: &str| -> Option<Value> {
            extra
                .get(key)
                .filter(|value| !value.is_null() && value.as_str() != Some(""))
                .cloned()
                .or_else(|| env_setting(env, env_key))
        };
        let liveness = LivenessConfig {
            interval_seconds: parse_liveness_f64(
                liveness_value(
                    "websocket_liveness_interval_seconds",
                    "HERMES_DISCORD_LIVENESS_INTERVAL_SECONDS",
                )
                .as_ref(),
                defaults.liveness.interval_seconds,
            ),
            failure_threshold: parse_liveness_u32(
                liveness_value(
                    "websocket_liveness_failure_threshold",
                    "HERMES_DISCORD_LIVENESS_FAILURE_THRESHOLD",
                )
                .as_ref(),
                defaults.liveness.failure_threshold,
            ),
            heartbeat_ack_max_age_seconds: parse_liveness_f64(
                liveness_value("websocket_heartbeat_ack_max_age_seconds", "").as_ref(),
                defaults.liveness.heartbeat_ack_max_age_seconds,
            ),
            max_latency_seconds: parse_liveness_f64(
                liveness_value("websocket_max_latency_seconds", "").as_ref(),
                defaults.liveness.max_latency_seconds,
            ),
            event_max_silence_seconds: parse_liveness_f64(
                liveness_value("websocket_event_max_silence_seconds", "").as_ref(),
                defaults.liveness.event_max_silence_seconds,
            ),
        };
        let text_batch_delay_seconds = parse_delay_seconds(
            configured_value(
                env,
                "HERMES_DISCORD_TEXT_BATCH_DELAY_SECONDS",
                extra,
                "text_batch_delay_seconds",
            )
            .as_ref(),
            defaults.text_batch_delay_seconds,
        );
        let text_batch_split_delay_seconds = parse_delay_seconds(
            configured_value(
                env,
                "HERMES_DISCORD_TEXT_BATCH_SPLIT_DELAY_SECONDS",
                extra,
                "text_batch_split_delay_seconds",
            )
            .as_ref(),
            defaults.text_batch_split_delay_seconds,
        );
        Self {
            require_mention,
            free_response_channels,
            ignored_channels,
            allowed_channels,
            reply_to_mode,
            allowed_mentions,
            reactions,
            thread_require_mention,
            max_attachment_bytes,
            allow_bots,
            auto_thread,
            free_response_auto_thread,
            no_thread_channels,
            approval_mentions,
            history_backfill,
            history_backfill_limit,
            missed_backfill,
            liveness,
            text_batch_delay_seconds,
            text_batch_split_delay_seconds,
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
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    configured_proxy: Option<String>,
    allowed_users: Mutex<HashSet<String>>,
    allowed_roles: Mutex<HashSet<String>>,
    configured_allowed_users: Mutex<HashSet<String>>,
    extra: BTreeMap<String, Value>,
    live_gates: Mutex<live_config::DiscordLiveGates>,
    live_config: Mutex<Option<crate::live_config::LiveConfigWatch>>,
    username_to_id: Mutex<HashMap<String, String>>,
    guilds: Mutex<HashSet<String>>,
    bot_tag_debounce: Mutex<BotTagDebounce>,
    bot_threads: Mutex<HashSet<String>>,
    saturated_previews: Mutex<HashMap<(String, String), String>>,
    drafts: Mutex<HashMap<(String, i64), DraftState>>,
    interaction_decisions: Mutex<Vec<Value>>,
    approval_resolved: Mutex<HashMap<String, bool>>,
    approval_requests: Mutex<HashMap<String, String>>,
    approval_cards: Mutex<HashMap<String, DiscordApprovalCard>>,
    approval_registry: Mutex<Option<std::sync::Arc<crate::approval::ApprovalRegistry>>>,
    clarify_resolved: Mutex<HashMap<String, bool>>,
    pending_confirm: Mutex<HashMap<String, (String, String)>>,
    pending_clarify: Mutex<HashMap<String, String>>,
    clarify_registry: Mutex<Option<std::sync::Arc<crate::clarify::ClarifyRegistry>>>,
    platform_event_hook: Mutex<Option<crate::platform::PlatformEventHook>>,
    message_authors: MessageAuthorCache,
    approval_sessions: Mutex<HashMap<String, String>>,
    model_picker_state: Mutex<HashMap<String, model_picker::ModelPickerState>>,
    model_warning: Mutex<Option<ModelWarningCallback>>,
    choice_picker_state: Mutex<HashMap<String, choice_picker::ChoicePickerState>>,
    vault_code_cards: Mutex<HashMap<String, vault_code::VaultCodeCard>>,
    live_auth: Mutex<Option<LiveAuthCallback>>,
    authorization_refresh: Mutex<Option<AuthorizationRefresh>>,
    pending_reactions: Mutex<HashSet<(String, String)>>,
    app_lock: Mutex<Option<crate::platform_lock::ScopedLockGuard>>,
    lock_dir: Option<PathBuf>,
    transcode_tools: Option<media::TranscodeTools>,
}

#[derive(Clone, Debug)]
struct CachedMessageAuthor {
    id: String,
    name: Option<String>,
}

type MessageAuthorKey = (String, String);
type MessageAuthorCache = Mutex<HashMap<MessageAuthorKey, CachedMessageAuthor>>;

#[derive(Clone, Debug)]
struct DiscordApprovalCard {
    target: String,
    message_id: String,
    content: String,
}

#[derive(Clone, Debug)]
struct DraftState {
    message_id: String,
    target: String,
    thread: Option<String>,
    sent: String,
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

fn event_text(value: Option<&Value>, limit: usize) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(|text| text.chars().take(limit).collect())
}

fn discord_author_name(author: &Value) -> Option<String> {
    author
        .get("global_name")
        .or_else(|| author.get("username"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| name.chars().take(256).collect())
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
    event.reply_to_is_own_message = bot_id.is_some_and(|bot_id| {
        referenced
            .and_then(|referenced| referenced.get("author"))
            .and_then(|author| id_text(author.get("id")))
            .as_deref()
            == Some(bot_id)
    });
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
        let client = crate::proxy::client_builder("DISCORD_PROXY", None)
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
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            configured_proxy: None,
            allowed_users: Mutex::new(HashSet::new()),
            allowed_roles: Mutex::new(HashSet::new()),
            configured_allowed_users: Mutex::new(HashSet::new()),
            extra: BTreeMap::new(),
            live_gates: Mutex::new(live_config::DiscordLiveGates::from_config(
                &DiscordConfig::default(),
                &BTreeMap::new(),
            )),
            live_config: Mutex::default(),
            username_to_id: Mutex::default(),
            guilds: Mutex::default(),
            bot_tag_debounce: Mutex::new(BotTagDebounce::default()),
            bot_threads: Mutex::default(),
            saturated_previews: Mutex::default(),
            drafts: Mutex::default(),
            interaction_decisions: Mutex::default(),
            approval_resolved: Mutex::default(),
            approval_requests: Mutex::default(),
            approval_cards: Mutex::default(),
            approval_registry: Mutex::default(),
            clarify_resolved: Mutex::default(),
            pending_confirm: Mutex::default(),
            pending_clarify: Mutex::default(),
            clarify_registry: Mutex::default(),
            platform_event_hook: Mutex::default(),
            message_authors: Mutex::default(),
            approval_sessions: Mutex::default(),
            model_picker_state: Mutex::default(),
            model_warning: Mutex::default(),
            choice_picker_state: Mutex::default(),
            vault_code_cards: Mutex::default(),
            live_auth: Mutex::default(),
            authorization_refresh: Mutex::default(),
            pending_reactions: Mutex::default(),
            app_lock: Mutex::default(),
            lock_dir: None,
            transcode_tools: None,
        })
    }

    /// Attach the profile root used for inbound media caching.
    #[must_use]
    pub fn with_profile(mut self, profile: impl Into<PathBuf>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    /// Attach the outbound media-delivery policy (local uploads are validated against it).
    #[must_use]
    pub fn with_media_policy(mut self, policy: MediaPolicy) -> Self {
        self.media_policy = Some(policy);
        self
    }

    /// Allow private/loopback download URLs (tests only; production SSRF default is strict).
    #[must_use]
    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    /// Override the scoped lock directory (tests and explicit deployments).
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
    }

    /// Register the live authorization probe used by component/slash interactions.
    #[must_use]
    pub fn with_live_auth(
        mut self,
        callback: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
    ) -> Self {
        self.live_auth = Mutex::new(Some(std::sync::Arc::new(callback)));
        self
    }

    /// Register the pre-interaction authorization snapshot refresh callback.
    #[must_use]
    pub fn with_authorization_refresh(
        mut self,
        callback: impl Fn() -> (HashSet<String>, HashSet<String>) + Send + Sync + 'static,
    ) -> Self {
        self.authorization_refresh = Mutex::new(Some(std::sync::Arc::new(callback)));
        self
    }

    /// Attach the platform `extra` block (live channel gates and per-channel prompts).
    #[must_use]
    pub fn with_platform_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        self.extra = extra;
        let gates = live_config::DiscordLiveGates::from_config(&self.config, &self.extra);
        *self
            .live_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = gates;
        self
    }

    /// Watch the profile's `config.yaml` and refresh gate lists/channel prompts without a reconnect.
    #[must_use]
    pub fn with_live_config_watch(self) -> Self {
        if let Some(profile) = self.profile.clone() {
            *self
                .live_config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                crate::live_config::LiveConfigWatch::new(profile, "discord", self.extra.clone()),
            );
        }
        self
    }

    /// Install a selection-warning guard for the Discord model picker (expensive model, policy).
    #[must_use]
    pub fn with_model_warning(self, callback: ModelWarningCallback) -> Self {
        *self
            .model_warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
        self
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
                        "[discord] config.yaml changed but cannot be loaded; keeping the current gates: {error}"
                    );
                }
            }
            crate::live_config::LiveConfigPoll::Reloaded(extra) => {
                let env = |name: &str| self.env_value(name);
                let gates = live_config::DiscordLiveGates::from_extra(&extra, &env);
                let username_map = self.username_to_id_snapshot();
                let allowlist = live_config::derive_live_allowlist(&extra, &env, &username_map);
                *self
                    .live_gates
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = gates;
                *self
                    .configured_allowed_users
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    allowlist.configured_users;
                *self
                    .allowed_users
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = allowlist.users;
                *self
                    .allowed_roles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = allowlist.roles;
            }
        }
    }

    fn live_gates_snapshot(&self) -> live_config::DiscordLiveGates {
        self.live_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn refresh_authorization_snapshot(&self) {
        self.refresh_live_config();
        let refresh = self
            .authorization_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(refresh) = refresh else {
            return;
        };
        let (users, roles) = refresh();
        *self
            .allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = users;
        *self
            .allowed_roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = roles;
    }

    /// Connect-time allowlist snapshot used by component/slash authorization helpers.
    #[must_use]
    pub fn with_allowed_users(mut self, users: impl IntoIterator<Item = String>) -> Self {
        let users: HashSet<String> = users.into_iter().collect();
        *self
            .configured_allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = users.clone();
        self.allowed_users = Mutex::new(users);
        self
    }

    #[must_use]
    pub fn with_allowed_roles(mut self, roles: impl IntoIterator<Item = String>) -> Self {
        self.allowed_roles = Mutex::new(roles.into_iter().collect());
        self
    }

    /// Decisions recorded from authorized interaction envelopes.
    pub fn interaction_decisions(&self) -> Vec<Value> {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn with_gateway_url(mut self, url: &str) -> Self {
        let url = url.trim();
        if !url.is_empty() {
            self.gateway_url = Some(url.to_owned());
        }
        self
    }

    /// Rebuild the HTTP client with an explicit YAML `platforms.discord.proxy_url`.
    #[must_use]
    pub fn with_proxy_url(mut self, configured: Option<&str>) -> Self {
        if let Some(configured) = configured.map(str::trim).filter(|value| !value.is_empty()) {
            self.configured_proxy = Some(configured.to_owned());
            if let Ok(client) = crate::proxy::client_builder("DISCORD_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
            {
                self.client = client;
            }
        }
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: DiscordConfig) -> Self {
        self.bot_tag_debounce = Mutex::new(BotTagDebounce::new(
            config.text_batch_delay_seconds,
            config.text_batch_split_delay_seconds,
        ));
        let gates = live_config::DiscordLiveGates::from_config(&config, &self.extra);
        *self
            .live_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = gates;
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
        let mut guild_ids = Vec::new();
        if let Some(guilds) = data.get("guilds").and_then(Value::as_array) {
            for guild in guilds {
                if let Some(id) = id_text(guild.get("id")) {
                    guild_ids.push(id);
                }
                Self::cache_guild_into(&mut cache, guild);
            }
        }
        drop(cache);
        if !guild_ids.is_empty() {
            let mut cached = self
                .guilds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cached.extend(guild_ids);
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
        if let Some(id) = id_text(guild.get("id")) {
            self.guilds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id);
        }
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

    /// Derive a readable placeholder thread name from message content (discord mention syntax
    /// stripped, whitespace collapsed, capped at Discord's 100-char thread name limit).
    pub fn derive_thread_name(content: &str) -> String {
        static MENTIONS: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"<@[!&]?\d+>|<#\d+>").expect("discord mention regex"));
        static SPACES: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\s+").expect("whitespace regex"));
        let cleaned = MENTIONS.replace_all(content, "");
        let collapsed = SPACES.replace_all(cleaned.trim(), " ").trim().to_owned();
        if collapsed.is_empty() {
            return "New thread".to_owned();
        }
        if collapsed.chars().count() <= 80 {
            return collapsed;
        }
        let mut shortened: String = collapsed.chars().take(77).collect();
        shortened.push_str("...");
        shortened
    }

    async fn create_thread_from_message_inner(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<Value, ApiError> {
        let path = format!("channels/{channel_id}/messages/{message_id}/threads");
        let body = json!({"name": name, "auto_archive_duration": 1440});
        self.request(
            reqwest::Method::POST,
            &path,
            Some(&body),
            Duration::from_secs(30),
        )
        .await
    }

    /// Create a thread anchored on `message_id` and return the new thread id.
    pub async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> SendResult {
        match self
            .create_thread_from_message_inner(channel_id, message_id, name)
            .await
        {
            Ok(payload) => match id_text(payload.get("id")) {
                Some(id) => SendResult::ok(Some(id)),
                None => {
                    SendResult::failed("Discord thread response missing id", SendErrorKind::Unknown)
                }
            },
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Rename a thread (semantic title rename).
    pub async fn rename_thread(&self, thread_id: &str, name: &str) -> SendResult {
        let name = name.trim();
        if name.is_empty() {
            return SendResult::failed("thread name is empty", SendErrorKind::BadFormat);
        }
        let name: String = name.chars().take(100).collect();
        match self
            .request(
                reqwest::Method::PATCH,
                &format!("channels/{thread_id}"),
                Some(&json!({"name": name})),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(_) => SendResult::ok(Some(thread_id.to_owned())),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn maybe_auto_thread(&self, message: &Value, event: &mut MessageEvent) {
        if !self.config.auto_thread
            || event.source.chat_type != ChatType::Group
            || event.reply_to_message_id.is_some()
            || event.source.parent_chat_id.is_some()
        {
            return;
        }
        let source_channel = event.source.chat_id.clone();
        let parent_channel = event
            .source
            .parent_chat_id
            .clone()
            .or_else(|| id_text(message.get("channel_id")));
        if self
            .config
            .no_thread_channels
            .iter()
            .any(|channel| *channel == source_channel || Some(channel) == parent_channel.as_ref())
        {
            return;
        }
        let is_free_response = self
            .config
            .free_response_channels
            .iter()
            .any(|channel| channel == "*" || *channel == source_channel);
        if is_free_response && !self.config.free_response_auto_thread {
            return;
        }
        let bot_id = self.bot().map(|bot| bot.id).unwrap_or_default();
        if !self_mentioned(message, &bot_id) {
            return;
        }
        let (Some(channel_id), Some(message_id)) = (
            id_text(message.get("channel_id")),
            id_text(message.get("id")),
        ) else {
            return;
        };
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = Self::derive_thread_name(content);
        match self
            .create_thread_from_message_inner(&channel_id, &message_id, &name)
            .await
        {
            Ok(payload) => {
                if let Some(thread_id) = id_text(payload.get("id")) {
                    event.source.parent_chat_id = Some(channel_id);
                    event.source.chat_id = thread_id.clone();
                    event.source.thread_id = Some(thread_id.clone());
                    event.source.chat_type = ChatType::Thread;
                    event.source.chat_name = Some(match event.source.chat_name.take() {
                        Some(parent) if !parent.is_empty() => format!("{parent} / {name}"),
                        _ => name,
                    });
                    self.bot_threads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(thread_id);
                }
            }
            Err(error) => {
                eprintln!(
                    "[discord] auto-thread creation failed for message {message_id}: {}",
                    redact(&error.to_string(), self.token())
                );
            }
        }
    }

    /// Sync the global slash-command registry, mutating only changed/obsolete commands.
    pub async fn sync_slash_commands(
        &self,
        desired: &[Value],
    ) -> Result<CommandSyncSummary, String> {
        commands::sync_global_commands(self, desired).await
    }

    /// Admission and normalization for one live MESSAGE_CREATE dispatch.
    pub fn event_from_payload(&self, message: &Value) -> Option<MessageEvent> {
        self.event_from_payload_inner(message, std::time::Instant::now(), true)
    }

    /// Admission for a recovered message: live gates apply, but ingress owns the dedup write.
    pub(super) fn event_from_payload_recovered(
        &self,
        message: &Value,
        now: std::time::Instant,
    ) -> Option<MessageEvent> {
        self.event_from_payload_inner(message, now, false)
    }

    fn event_from_payload_inner(
        &self,
        message: &Value,
        now: std::time::Instant,
        claim_dedup: bool,
    ) -> Option<MessageEvent> {
        self.refresh_live_config();
        let gates = self.live_gates_snapshot();
        let bot_id = self.bot().map(|bot| bot.id).unwrap_or_default();
        let author_id = message
            .get("author")
            .and_then(|author| id_text(author.get("id")));
        if !bot_id.is_empty() && author_id.as_deref() == Some(bot_id.as_str()) {
            return None;
        }
        let automated = is_automated(message);
        let mut debounce_continuation = false;
        if automated {
            let tagged = self_mentioned(message, &bot_id);
            debounce_continuation = self
                .bot_tag_debounce
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_continuation(message, now);
            match gates.allow_bots {
                AllowBots::None => return None,
                AllowBots::Mentions => {
                    if !tagged && !debounce_continuation {
                        return None;
                    }
                }
                AllowBots::All => {}
            }
        }
        let message_id = id_text(message.get("id"))?;
        {
            let mut dedup = self
                .dedup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if claim_dedup {
                if dedup.duplicate(&message_id) {
                    return None;
                }
            } else if dedup.seen.contains(&message_id) {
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
            let allowed = &gates.allowed_channels;
            if !allowed.is_empty()
                && !allowed.iter().any(|key| key == "*")
                && !parsed.channel_keys.iter().any(|key| allowed.contains(key))
            {
                return None;
            }
            let ignored = &gates.ignored_channels;
            if ignored.iter().any(|key| key == "*")
                || parsed.channel_keys.iter().any(|key| ignored.contains(key))
            {
                return None;
            }
            let free = &gates.free_response_channels;
            let is_free = free.iter().any(|key| key == "*")
                || parsed.channel_keys.iter().any(|key| free.contains(key));
            if gates.require_mention && !is_free && !parsed.mention_prefix && !debounce_continuation
            {
                let participated_thread = parsed.event.source.chat_type == ChatType::Thread
                    && !gates.thread_require_mention
                    && self
                        .bot_threads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(&parsed.event.source.chat_id);
                if !participated_thread {
                    return None;
                }
            }
        }
        if automated && !bot_id.is_empty() && self_mentioned(message, &bot_id) {
            self.bot_tag_debounce
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record(message, &bot_id, now);
        }
        let mut event = parsed.event;
        event.channel_prompt = gates.channel_prompt(
            &event.source.chat_id,
            event.source.parent_chat_id.as_deref(),
        );
        if event.text.trim().is_empty() {
            if event.media.is_empty() {
                return None;
            }
            event.text = PLACEHOLDER_NO_TEXT.to_owned();
        }
        Some(event)
    }

    fn env_value(&self, name: &str) -> Option<String> {
        hermes_config::credentials::get(name)
    }

    fn record_bot_thread(&self, channel_id: &str) {
        if channel_id.is_empty() {
            return;
        }
        let mut threads = self
            .bot_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if threads.len() >= MAX_DEDUP_IDS {
            threads.clear();
        }
        threads.insert(channel_id.to_owned());
    }

    async fn request_multipart(
        &self,
        path: &str,
        form: reqwest::multipart::Form,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let url = format!("{}/{}", self.api_base, path.trim_start_matches('/'));
        let response = self
            .client
            .post(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .multipart(form)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| ApiError {
                status: None,
                code: None,
                message: redact(&error.to_string(), self.token()),
                retry_after: None,
            })?;
        let status = response.status();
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
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| payload.as_str())
            .unwrap_or("unknown error")
            .to_owned();
        Err(ApiError {
            status: Some(status.as_u16()),
            code: payload.get("code").and_then(Value::as_u64),
            message: redact(&message, self.token()),
            retry_after: payload.get("retry_after").and_then(Value::as_f64),
        })
    }

    fn encode_emoji(emoji: &str) -> String {
        let emoji = emoji.trim().trim_matches(':');
        let mut encoded = String::new();
        for byte in emoji.as_bytes() {
            if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
                encoded.push(*byte as char);
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    async fn react_inner(
        &self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> SendResult {
        if !self.config.reactions {
            return SendResult::failed("reactions are disabled", SendErrorKind::Unknown);
        }
        let encoded = Self::encode_emoji(emoji);
        let path = format!("channels/{chat_id}/messages/{message_id}/reactions/{encoded}/@me");
        let method = if remove {
            reqwest::Method::DELETE
        } else {
            reqwest::Method::PUT
        };
        match self
            .request(method, &path, None, Duration::from_secs(15))
            .await
        {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Add the in-progress reaction (👀) when reactions are enabled.
    pub async fn processing_started(&self, chat_id: &str, message_id: &str) -> bool {
        let ok = self
            .react_inner(chat_id, message_id, REACTION_PENDING, false)
            .await
            .success;
        if ok {
            let mut pending = self
                .pending_reactions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.len() >= MAX_DEDUP_IDS {
                pending.clear();
            }
            pending.insert((chat_id.to_owned(), message_id.to_owned()));
        }
        ok
    }

    async fn remove_pending_reaction(&self, chat_id: &str, message_id: &str) {
        // One bounded retry: a transient DELETE failure must not leave 👀 beside the final emoji.
        for _ in 0..2 {
            if self
                .react_inner(chat_id, message_id, REACTION_PENDING, true)
                .await
                .success
            {
                return;
            }
        }
    }

    /// Best-effort removal of all processing lifecycle reactions (disconnect and error cleanup).
    pub async fn cleanup_processing_reactions(&self, chat_id: &str, message_id: &str) -> bool {
        self.pending_reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(chat_id.to_owned(), message_id.to_owned()));
        let mut removed = false;
        for emoji in [REACTION_PENDING, REACTION_SUCCESS, REACTION_FAILURE] {
            removed |= self
                .react_inner(chat_id, message_id, emoji, true)
                .await
                .success;
        }
        removed
    }

    /// Swap 👀 for ✅/❌ when the turn completes. Pending cleanup always runs first; if the final
    /// reaction fails, lifecycle reactions are cleaned up instead of leaving a stuck 👀.
    pub async fn processing_completed(
        &self,
        chat_id: &str,
        message_id: &str,
        success: bool,
    ) -> bool {
        if !self.config.reactions {
            return false;
        }
        self.pending_reactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(chat_id.to_owned(), message_id.to_owned()));
        self.remove_pending_reaction(chat_id, message_id).await;
        let emoji = if success {
            REACTION_SUCCESS
        } else {
            REACTION_FAILURE
        };
        let result = self.react_inner(chat_id, message_id, emoji, false).await;
        if !result.success {
            let _ = self.cleanup_processing_reactions(chat_id, message_id).await;
            return false;
        }
        result.success
    }

    async fn cleanup_pending_reactions(&self) {
        let pending: Vec<(String, String)> = {
            let mut pending = self
                .pending_reactions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.drain().collect()
        };
        for (chat_id, message_id) in pending {
            let _ = self
                .cleanup_processing_reactions(&chat_id, &message_id)
                .await;
        }
    }

    async fn edit_message_inner(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
        metadata: Option<&Value>,
    ) -> SendResult {
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let formatted = format_message(content);
        let chunks = chunk_markdown_message(&formatted, MAX_MESSAGE_LENGTH);
        let key = (target.clone(), message_id.to_owned());
        let mut truncated = false;
        let first = if formatted.chars().count() > MAX_MESSAGE_LENGTH {
            if finalize {
                chunks.first().cloned().unwrap_or_default()
            } else {
                truncated = true;
                chunks.first().cloned().unwrap_or_default()
            }
        } else {
            formatted.clone()
        };
        if !finalize {
            let mut previews = self
                .saturated_previews
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if truncated && previews.get(&key).is_some_and(|last| last == &first) {
                return SendResult::ok(Some(message_id.to_owned()));
            }
            if !truncated {
                previews.remove(&key);
            }
        } else {
            self.saturated_previews
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        let path = format!("channels/{target}/messages/{message_id}");
        let body = json!({
            "content": first,
            "allowed_mentions": self.config.allowed_mentions.payload(),
        });
        match self
            .request(
                reqwest::Method::PATCH,
                &path,
                Some(&body),
                Duration::from_secs(30),
            )
            .await
        {
            Ok(payload) => {
                if truncated && !finalize {
                    self.saturated_previews
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(key, first);
                }
                if finalize && chunks.len() > 1 {
                    let mut continuation = Vec::new();
                    let mut previous =
                        id_text(payload.get("id")).unwrap_or_else(|| message_id.to_owned());
                    for chunk in chunks.iter().skip(1) {
                        match self.send_chunk(&target, chunk, Some(&previous)).await {
                            Ok(Some(id)) => {
                                continuation.push(id.clone());
                                previous = id;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                eprintln!(
                                    "[discord] Overflow continuation send failed: {}",
                                    redact(&error.to_string(), self.token())
                                );
                                break;
                            }
                        }
                    }
                    let mut result = SendResult::ok(Some(previous));
                    result.continuation_message_ids = continuation;
                    return result;
                }
                SendResult::ok(id_text(payload.get("id")).or_else(|| Some(message_id.to_owned())))
            }
            Err(error) => {
                eprintln!(
                    "[discord] Failed to edit message {message_id} in channel {target}: {}",
                    redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn send_draft_frame(
        &self,
        chat_id: &str,
        draft_id: i64,
        content: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let key = (chat_id.to_owned(), draft_id);
        let existing = self
            .drafts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        if let Some(draft) = existing {
            let result = self
                .edit_message_inner(&draft.target, &draft.message_id, content, false, None)
                .await;
            if result.success
                && let Some(entry) = self
                    .drafts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&key)
            {
                entry.sent = content.to_owned();
            }
            return result;
        }
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let formatted = format_message(content);
        let preview = if formatted.chars().count() > MAX_MESSAGE_LENGTH {
            chunk_markdown_message(&formatted, MAX_MESSAGE_LENGTH)
                .into_iter()
                .next()
                .unwrap_or_default()
        } else {
            formatted
        };
        let mut body = json!({
            "content": preview,
            "allowed_mentions": self.config.allowed_mentions.payload(),
        });
        if let Some(reply_to) = metadata
            .and_then(|metadata| {
                metadata
                    .get("reply_to_message_id")
                    .or_else(|| metadata.get("message_id"))
            })
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            body["message_reference"] =
                json!({"message_id": reply_to, "fail_if_not_exists": false});
        }
        match self.send_body(&target, &body).await {
            Ok(message) => {
                let Some(id) = id_text(message.get("id")) else {
                    return SendResult::failed(
                        "Discord returned no message id",
                        SendErrorKind::Unknown,
                    );
                };
                self.record_bot_thread(&target);
                self.drafts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        key,
                        DraftState {
                            message_id: id.clone(),
                            target,
                            thread: metadata
                                .and_then(|value| value.get("thread_id"))
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            sent: content.to_owned(),
                        },
                    );
                SendResult::ok(Some(id))
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn try_finalize_draft(
        &self,
        chat_id: &str,
        target: &str,
        content: &str,
        metadata: Option<&Value>,
    ) -> Option<SendResult> {
        if metadata
            .and_then(|value| {
                value
                    .get("_interim_send")
                    .or_else(|| value.get("expect_edits"))
            })
            .is_some_and(|value| bool_value(Some(value), false))
        {
            return None;
        }
        let entry = {
            let mut drafts = self
                .drafts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = drafts
                .iter()
                .find(|((key_chat, _), draft)| {
                    key_chat == chat_id
                        && (draft.target == target || draft.target == chat_id)
                        && draft.thread.as_deref()
                            == metadata
                                .and_then(|value| value.get("thread_id"))
                                .and_then(Value::as_str)
                })
                .map(|(key, _)| key.clone());
            key.and_then(|key| drafts.remove(&key))
        }?;
        let result = self
            .edit_message_inner(target, &entry.message_id, content, true, metadata)
            .await;
        if result.success {
            Some(result)
        } else {
            // Draft finalization failed: clear it and let send deliver fresh.
            None
        }
    }

    fn attachment_kind_to_media(kind: MessageType, mime: Option<&str>) -> MediaKind {
        match kind {
            MessageType::Photo => MediaKind::Image,
            MessageType::Video | MessageType::Sticker => MediaKind::Video,
            MessageType::Audio | MessageType::Voice => MediaKind::Audio,
            _ => mime.map_or(MediaKind::Document, MediaKind::from_mime),
        }
    }

    fn download_policy(&self) -> FetchPolicy {
        FetchPolicy {
            allow_private: self.allow_private_urls,
            fake_ip_ranges: Vec::new(),
            max_bytes: self.config.max_attachment_bytes,
            require_slack_cdn: false,
            max_redirects: 3,
            proxy_platform_env: Some("DISCORD_PROXY"),
            configured_proxy: self.configured_proxy.clone(),
            ..FetchPolicy::default()
        }
    }

    /// Download and cache an event's remote attachments into `<profile>/cache/...`, rewriting
    /// locations to cached paths and prepending an attachment notice on failures.
    pub async fn cache_event_media(&self, event: &mut MessageEvent) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let mut notices = Vec::new();
        for attachment in &mut event.media {
            if !(attachment.location.starts_with("http://")
                || attachment.location.starts_with("https://"))
            {
                continue;
            }
            let headers = [("Authorization".to_owned(), self.auth_header())];
            let header_refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            match media::fetch_media_with_headers(
                &self.client,
                &attachment.location,
                &header_refs,
                &self.download_policy(),
            )
            .await
            {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .as_deref()
                        .or(attachment.mime_type.as_deref());
                    let kind = Self::attachment_kind_to_media(attachment.kind, mime);
                    let default_ext = match kind {
                        MediaKind::Image => ".png",
                        MediaKind::Audio => ".ogg",
                        MediaKind::Video => ".mp4",
                        MediaKind::Document => ".bin",
                    };
                    let ext = attachment
                        .file_name
                        .as_deref()
                        .and_then(|name| Path::new(name).extension().and_then(|ext| ext.to_str()))
                        .map(|ext| format!(".{ext}"))
                        .unwrap_or_else(|| {
                            media::extension_for_mime(mime.unwrap_or(""), default_ext)
                        });
                    match media::cache_media_bytes(&profile, kind, &ext, &fetched.bytes) {
                        Ok(path) => {
                            attachment.location = path.to_string_lossy().into_owned();
                        }
                        Err(error) => {
                            notices.push(format!(
                                "{}: cache write failed: {error}",
                                attachment.file_name.as_deref().unwrap_or("attachment")
                            ));
                        }
                    }
                }
                Err(error) => {
                    notices.push(format!(
                        "{}: {error}",
                        attachment.file_name.as_deref().unwrap_or("attachment")
                    ));
                }
            }
        }
        if !notices.is_empty() {
            let block = format!(
                "[Discord attachment notice]\n{}",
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

    /// Native Discord voice message (`flags=8192`) for Ogg/Opus audio (or ffmpeg-transcoded input),
    /// including real stream duration and the waveform placeholder upstream sends. Returns `None`
    /// when the bytes cannot become Ogg/Opus or the voice POST fails so the caller falls back to a
    /// regular playable file attachment.
    async fn try_send_voice_message(
        &self,
        target: &str,
        bytes: &[u8],
        extension: &str,
        reply_to: Option<&str>,
    ) -> Option<SendResult> {
        let (ogg, duration) = match media::ogg_opus_duration(bytes) {
            Some(duration) => (bytes.to_vec(), duration),
            None => {
                let tools = self.transcode_tools();
                let converted = media::transcode_audio_bytes_to_ogg_opus_with_tools(
                    &tools,
                    bytes,
                    extension,
                    "48k",
                    Duration::from_secs(30),
                )?;
                let duration = media::ogg_opus_duration(&converted)?;
                (converted, duration)
            }
        };
        let waveform = base64::engine::general_purpose::STANDARD.encode([128u8; 256]);
        let mut payload = json!({
            "flags": 8192,
            "allowed_mentions": self.config.allowed_mentions.payload(),
            "attachments": [{
                "id": "0",
                "filename": "voice-message.ogg",
                "duration_secs": (duration * 100.0).round() / 100.0,
                "waveform": waveform,
            }],
        });
        if let Some(reply_to) = reply_to.filter(|value| !value.trim().is_empty()) {
            payload["message_reference"] = json!({
                "message_id": reply_to.trim(),
                "fail_if_not_exists": false,
            });
        }
        let part = reqwest::multipart::Part::bytes(ogg)
            .file_name("voice-message.ogg")
            .mime_str("audio/ogg")
            .ok()?;
        let form = reqwest::multipart::Form::new()
            .text("payload_json", payload.to_string())
            .part("files[0]", part);
        let path = format!("channels/{target}/messages");
        match self
            .request_multipart(&path, form, Duration::from_secs(60))
            .await
        {
            Ok(message) => {
                let message_id = id_text(message.get("id"));
                self.record_bot_thread(target);
                Some(SendResult::ok(message_id))
            }
            Err(error) => {
                eprintln!(
                    "[discord] Voice message upload failed, falling back to file: {}",
                    redact(&error.to_string(), self.token())
                );
                None
            }
        }
    }

    /// Upload a media attachment natively (multipart `payload_json` + `files[0]`).
    pub async fn send_media_with(
        &self,
        chat_id: &str,
        media_attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let location = media_attachment.location.trim();
        if location.is_empty() {
            return SendResult::failed("media location is empty", SendErrorKind::BadFormat);
        }
        let (bytes, default_name, mime) = if location.starts_with("http://")
            || location.starts_with("https://")
        {
            match media::fetch_media(&self.client, location, None, &self.download_policy()).await {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .clone()
                        .or_else(|| media_attachment.mime_type.clone());
                    let name = media_attachment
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
            let name = media_attachment
                .file_name
                .clone()
                .or_else(|| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "attachment".to_owned());
            (bytes, name, media_attachment.mime_type.clone())
        };
        if bytes.len() as u64 > DISCORD_DEFAULT_UPLOAD_LIMIT_BYTES {
            return SendResult::failed(
                format!(
                    "File too large for Discord upload: {default_name} is {:.1} MB (limit {:.0} MB)",
                    bytes.len() as f64 / (1024.0 * 1024.0),
                    DISCORD_DEFAULT_UPLOAD_LIMIT_BYTES as f64 / (1024.0 * 1024.0)
                ),
                SendErrorKind::BadFormat,
            );
        }
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        if metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .is_none()
            && self.is_forum_channel(&target)
        {
            let result = self
                .forum_post_file(
                    &target,
                    caption,
                    bytes,
                    &default_name,
                    mime.as_deref(),
                    None,
                )
                .await;
            self.record_send_outcome(reply_to, metadata, &result);
            return result;
        }
        if media_attachment.kind == MessageType::Voice {
            let extension = Path::new(&default_name)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("bin");
            if let Some(result) = self
                .try_send_voice_message(&target, &bytes, extension, reply_to)
                .await
            {
                self.record_send_outcome(reply_to, metadata, &result);
                return result;
            }
        }
        let mut payload = json!({
            "content": caption.unwrap_or(""),
            "allowed_mentions": self.config.allowed_mentions.payload(),
        });
        if let Some(reply_to) = reply_to.filter(|value| !value.trim().is_empty()) {
            payload["message_reference"] = json!({
                "message_id": reply_to.trim(),
                "fail_if_not_exists": false,
            });
        }
        let mut part =
            reqwest::multipart::Part::bytes(bytes.clone()).file_name(default_name.clone());
        if let Some(mime) = mime.as_deref()
            && let Ok(with_mime) = reqwest::multipart::Part::bytes(bytes)
                .file_name(default_name.clone())
                .mime_str(mime)
        {
            part = with_mime;
        }
        let form = reqwest::multipart::Form::new()
            .text("payload_json", payload.to_string())
            .part("files[0]", part);
        let path = format!("channels/{target}/messages");
        let result = match self
            .request_multipart(&path, form, Duration::from_secs(60))
            .await
        {
            Ok(message) => {
                let message_id = id_text(message.get("id"));
                let attachments = message
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if attachments == 0 {
                    let mut failed = SendResult::failed(
                        format!(
                            "Discord accepted the message but attached no files ({default_name})"
                        ),
                        SendErrorKind::Unknown,
                    );
                    failed.message_id = message_id;
                    self.record_send_outcome(reply_to, metadata, &failed);
                    return failed;
                }
                self.record_bot_thread(&target);
                SendResult::ok(message_id)
            }
            Err(error) => {
                eprintln!(
                    "[discord] Upload failed: {}",
                    redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        };
        self.record_send_outcome(reply_to, metadata, &result);
        result
    }

    async fn interaction_callback(
        &self,
        id: &str,
        token: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        let path = format!("interactions/{id}/{token}/callback");
        self.request(
            reqwest::Method::POST,
            &path,
            Some(body),
            Duration::from_secs(15),
        )
        .await
    }

    /// Edit the original interaction response after the initial callback has been acknowledged
    /// (`PATCH /webhooks/{application_id}/{interaction_token}/messages/@original`).
    async fn edit_interaction_original(
        &self,
        application_id: &str,
        token: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        let path = format!("webhooks/{application_id}/{token}/messages/@original");
        self.request(
            reqwest::Method::PATCH,
            &path,
            Some(body),
            Duration::from_secs(15),
        )
        .await
    }

    fn slash_text_from_interaction(interaction: &Value) -> Option<String> {
        let data = interaction.get("data")?;
        let name = data.get("name").and_then(Value::as_str)?;
        let mut parts = vec![format!("/{name}")];
        fn append_options(options: Option<&Value>, parts: &mut Vec<String>) {
            let Some(items) = options.and_then(Value::as_array) else {
                return;
            };
            for option in items {
                let kind = option.get("type").and_then(Value::as_i64).unwrap_or(3);
                if matches!(kind, 1 | 2) {
                    if let Some(name) = option.get("name").and_then(Value::as_str) {
                        parts.push(name.to_owned());
                    }
                    append_options(option.get("options"), parts);
                    continue;
                }
                let value = option.get("value");
                let rendered = match value {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Bool(flag)) => flag.to_string(),
                    Some(Value::Number(number)) => number.to_string(),
                    Some(other) => other.to_string(),
                    None => option
                        .get("options")
                        .and_then(Value::as_array)
                        .and_then(|values| values.first())
                        .map(|entry| {
                            entry
                                .get("value")
                                .map(|value| match value {
                                    Value::String(text) => text.clone(),
                                    other => other.to_string(),
                                })
                                .unwrap_or_default()
                        })
                        .unwrap_or_default(),
                };
                if kind == 6 && !rendered.is_empty() {
                    parts.push(format!("<@{rendered}>"));
                } else if !rendered.is_empty() {
                    parts.push(rendered);
                }
                if let Some(options) = option.get("options") {
                    append_options(Some(options), parts);
                }
            }
        }
        append_options(data.get("options"), &mut parts);
        Some(parts.join(" "))
    }

    fn event_from_interaction(&self, interaction: &Value, text: String) -> Option<MessageEvent> {
        let (chat_type_label, chat_id, thread_id) = component_chat_context(interaction);
        let chat_id = chat_id?;
        let user_id = interaction_user_id(interaction);
        let user_name = interaction_user_name(interaction);
        let mut source = SessionSource::new(PlatformId::new("discord"), chat_id.clone());
        source.chat_type = match chat_type_label {
            "dm" => ChatType::Dm,
            "thread" => ChatType::Thread,
            _ => ChatType::Group,
        };
        source.thread_id = thread_id;
        source.parent_chat_id = interaction
            .get("parent_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                interaction
                    .get("channel")
                    .and_then(|channel| channel.get("parent_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        source.chat_name = interaction
            .get("channel")
            .and_then(|channel| channel.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| Some(user_name.clone()));
        source.user_id = user_id;
        source.user_name = Some(user_name);
        source.scope_id = interaction
            .get("guild_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        source.message_id = interaction
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut event = MessageEvent::text(source, text);
        event.message_type = if event.text.starts_with('/') {
            MessageType::Command
        } else {
            MessageType::Text
        };
        event.message_id = event.source.message_id.clone();
        event.channel_prompt = self.live_gates_snapshot().channel_prompt(
            &event.source.chat_id,
            event.source.parent_chat_id.as_deref(),
        );
        Some(event)
    }

    fn record_interaction_decision(&self, decision: Value) {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(decision);
    }

    /// Dispatch one Discord `INTERACTION_CREATE` payload (application command or component).
    pub async fn handle_interaction(&self, payload: &Value, inbound: &InboundSender) -> bool {
        let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
        let token = payload.get("token").and_then(Value::as_str).unwrap_or("");
        let kind = payload.get("type").and_then(Value::as_i64).unwrap_or(0);
        if kind == 2 || kind == 3 || kind == 5 {
            self.refresh_authorization_snapshot();
        }
        let gates = self.live_gates_snapshot();
        let allowed_users = self
            .allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let allowed_roles = self
            .allowed_roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let live_auth_callback = self
            .live_auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let live_auth: Option<LiveAuth<'_>> = live_auth_callback
            .as_deref()
            .map(|callback| callback as LiveAuth<'_>);
        if kind == 2 {
            let env = |name: &str| self.env_value(name);
            let allowed_channels: HashSet<String> =
                gates.allowed_channels.iter().cloned().collect();
            let ignored_channels: HashSet<String> =
                gates.ignored_channels.iter().cloned().collect();
            if let Err(reason) = slash_authorization(
                payload,
                &allowed_users,
                &allowed_roles,
                &allowed_channels,
                &ignored_channels,
                false,
                &env,
                live_auth,
            ) {
                let _ = self
                    .interaction_callback(
                        id,
                        token,
                        &json!({
                            "type": 4,
                            "data": {
                                "content": format!("You are not authorized to use this command: {reason}"),
                                "flags": 64,
                            }
                        }),
                    )
                    .await;
                return true;
            }
            let _ = self
                .interaction_callback(id, token, &json!({"type": 5, "data": {"flags": 64}}))
                .await;
            let Some(text) = Self::slash_text_from_interaction(payload) else {
                return true;
            };
            if let Some(event) = self.event_from_interaction(payload, text)
                && inbound.send(event).await.is_err()
            {
                return false;
            }
            return true;
        }
        if kind != 3 && kind != 5 {
            return true;
        }
        let env = |name: &str| self.env_value(name);
        if !component_check_auth(
            payload,
            &allowed_users,
            &allowed_roles,
            false,
            &env,
            live_auth,
        ) {
            let _ = self
                .interaction_callback(
                    id,
                    token,
                    &json!({
                        "type": 4,
                        "data": {
                            "content": "You are not authorized to use this interaction.",
                            "flags": 64,
                        }
                    }),
                )
                .await;
            return true;
        }
        let data = payload.get("data").cloned().unwrap_or(Value::Null);
        let custom_id = data.get("custom_id").and_then(Value::as_str).unwrap_or("");
        let message_id = payload
            .get("message")
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let channel_id = interaction_channel_id(payload).unwrap_or_default();
        let user_id = interaction_user_id(payload).unwrap_or_default();
        let user_name = interaction_user_name(payload);
        if custom_id.starts_with(VAULT_CODE_SUBMIT_MODAL_PREFIX) {
            return self
                .handle_vault_code_modal_submit(payload, id, token, &user_id)
                .await;
        }
        if kind == 5 {
            return true;
        }
        if custom_id == VAULT_CODE_OPEN_BUTTON {
            return self
                .handle_vault_code_open(payload, id, token, &user_id)
                .await;
        }
        if model_picker::is_model_picker_component(custom_id) {
            let _ = self
                .handle_model_picker_component(payload, id, token, custom_id, &user_id, &user_name)
                .await;
            return true;
        }
        if choice_picker::is_choice_picker_component(custom_id) {
            let _ = self
                .handle_choice_picker_component(payload, id, token, custom_id, &user_id, &user_name)
                .await;
            return true;
        }
        let approval_choice = match custom_id {
            "hermes_approve_once" => Some("once"),
            "hermes_approve_session" => Some("session"),
            "hermes_approve_always" => Some("always"),
            "hermes_deny" => Some("deny"),
            _ => None,
        };
        if let Some(choice) = approval_choice {
            let request_id = self
                .approval_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(message_id)
                .cloned();
            let registry = self
                .approval_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(registry) = registry.as_ref()
                && let Some(request_id) = request_id.as_deref()
            {
                let resolution = match crate::approval::prompt_choice(choice) {
                    Some((_, choice)) => {
                        registry.resolve_request_for_actor(request_id, choice, &user_id, &[], true)
                    }
                    None => Ok(None),
                };
                let pending = match resolution {
                    Ok(Some(pending)) => pending,
                    Ok(None) => {
                        let _ = self
                            .interaction_callback(
                                id,
                                token,
                                &json!({
                                    "type": 4,
                                    "data": {
                                        "content": "This approval has already been resolved.",
                                        "flags": 64,
                                    }
                                }),
                            )
                            .await;
                        return true;
                    }
                    Err(refusal) => {
                        let _ = self
                            .interaction_callback(
                                id,
                                token,
                                &json!({
                                    "type": 4,
                                    "data": {"content": refusal.text(), "flags": 64}
                                }),
                            )
                            .await;
                        return true;
                    }
                };
                self.approval_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(message_id.to_owned(), true);
                self.approval_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(message_id);
                let card = self
                    .approval_cards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(request_id);
                let session_key = pending.session_key;
                let label = match choice {
                    "once" => "Approved once",
                    "session" => "Approved for session",
                    "always" => "Approved permanently",
                    _ => "Denied",
                };
                let decision_text = format!("{label} by {user_name}");
                let callback_result = self
                    .interaction_callback(
                        id,
                        token,
                        &json!({
                            "type": 7,
                            "data": {"content": decision_text, "components": []}
                        }),
                    )
                    .await;
                if let Err(error) = callback_result {
                    // The answer is recorded even when Discord refuses the click edit: retire
                    // through the message so the card cannot keep advertising pending controls.
                    if let Some(card) = card.as_ref() {
                        eprintln!(
                            "[discord] approval click edit failed: {}; patching the card",
                            redact(&error.to_string(), self.token())
                        );
                        self.patch_approval_card_content(card, &decision_text).await;
                    }
                }
                let decision = json!({
                    "kind": "approval",
                    "custom_id": custom_id,
                    "choice": choice,
                    "session_key": session_key,
                    "user_id": user_id,
                    "user_name": user_name,
                    "channel_id": channel_id,
                    "message_id": message_id,
                    "decision_text": decision_text,
                    "authorized": true,
                });
                self.record_interaction_decision(decision.clone());
                return true;
            }
            let already = {
                let mut resolved = self
                    .approval_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(flag) = resolved.get_mut(message_id) {
                    if *flag {
                        true
                    } else {
                        *flag = true;
                        false
                    }
                } else {
                    resolved.insert(message_id.to_owned(), true);
                    false
                }
            };
            if already {
                let _ = self
                    .interaction_callback(
                        id,
                        token,
                        &json!({
                            "type": 4,
                            "data": {
                                "content": "This approval has already been resolved.",
                                "flags": 64,
                            }
                        }),
                    )
                    .await;
                return true;
            }
            let session_key = self
                .approval_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(message_id)
                .cloned()
                .unwrap_or_default();
            let label = match choice {
                "once" => "Approved once",
                "session" => "Approved for session",
                "always" => "Approved permanently",
                _ => "Denied",
            };
            let decision_text = format!("{label} by {user_name}");
            let _ = self
                .interaction_callback(
                    id,
                    token,
                    &json!({
                        "type": 7,
                        "data": {"content": decision_text, "components": []}
                    }),
                )
                .await;
            let decision = json!({
                "kind": "approval",
                "custom_id": custom_id,
                "choice": choice,
                "session_key": session_key,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_id": message_id,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_interaction_decision(decision.clone());
            return true;
        }
        let confirm_choice = match custom_id {
            "hermes_confirm_once" => Some("once"),
            "hermes_confirm_always" => Some("always"),
            "hermes_confirm_cancel" => Some("cancel"),
            _ => None,
        };
        if let Some(choice) = confirm_choice {
            let pending = self
                .pending_confirm
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(message_id)
                .cloned()
                .unwrap_or_default();
            let label = match choice {
                "once" => "Approved once",
                "always" => "Always approved",
                _ => "Cancelled",
            };
            let decision_text = format!("{label} by {user_name}");
            let _ = self
                .interaction_callback(
                    id,
                    token,
                    &json!({
                        "type": 7,
                        "data": {"content": decision_text, "components": []}
                    }),
                )
                .await;
            let decision = json!({
                "kind": "slash_confirm",
                "custom_id": custom_id,
                "choice": choice,
                "session_key": pending.0,
                "confirm_id": pending.1,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_id": message_id,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_interaction_decision(decision.clone());
            return true;
        }
        if custom_id == "hermes_clarify_other" || custom_id.starts_with("hermes_clarify_choice_") {
            let registry = self
                .clarify_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let clarify_pending = self
                .pending_clarify
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(message_id)
                .cloned()
                .unwrap_or_default();
            let (clarify_id, session_key) = clarify_pending
                .split_once('|')
                .unwrap_or((clarify_pending.as_str(), ""));
            if let Some(registry) = registry.as_ref()
                && let Some(pending) = registry.get_pending(clarify_id)
                && let Some(refusal) = pending.refusal(&user_id, &[], true)
            {
                let _ = self
                    .interaction_callback(
                        id,
                        token,
                        &json!({
                            "type": 4,
                            "data": {"content": refusal.text(), "flags": 64}
                        }),
                    )
                    .await;
                return true;
            }
            let already = {
                let mut resolved = self
                    .clarify_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(flag) = resolved.get_mut(message_id) {
                    if *flag {
                        true
                    } else {
                        *flag = true;
                        false
                    }
                } else {
                    resolved.insert(message_id.to_owned(), true);
                    false
                }
            };
            if already {
                return true;
            }
            let choice = if custom_id == "hermes_clarify_other" {
                "other".to_owned()
            } else {
                custom_id
                    .trim_start_matches("hermes_clarify_choice_")
                    .to_owned()
            };
            if let Some(registry) = registry.as_ref() {
                if choice == "other" {
                    registry.mark_awaiting_text(clarify_id);
                } else if let Ok(index) = choice.parse::<usize>() {
                    let label = registry
                        .get_pending(clarify_id)
                        .and_then(|pending| {
                            pending
                                .choices
                                .and_then(|choices| choices.get(index).cloned())
                        })
                        .unwrap_or_else(|| choice.clone());
                    registry.resolve_gateway_clarify(clarify_id, &label);
                } else {
                    registry.mark_awaiting_text(clarify_id);
                }
            }
            let decision_text = format!("Selected option {choice} by {user_name}");
            let _ = self
                .interaction_callback(
                    id,
                    token,
                    &json!({
                        "type": 7,
                        "data": {"content": decision_text, "components": []}
                    }),
                )
                .await;
            let decision = json!({
                "kind": "clarify",
                "custom_id": custom_id,
                "choice": choice,
                "clarify_id": clarify_id,
                "session_key": session_key,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_id": message_id,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_interaction_decision(decision.clone());
            return true;
        }
        let _ = self
            .interaction_callback(
                id,
                token,
                &json!({
                    "type": 4,
                    "data": {"content": "Unsupported interaction.", "flags": 64}
                }),
            )
            .await;
        true
    }

    /// Send a Discord exec-approval card with buttons.
    pub async fn send_exec_approval(
        &self,
        chat_id: &str,
        command: &str,
        session_key: &str,
        description: Option<&str>,
    ) -> SendResult {
        self.send_exec_approval_with(
            chat_id,
            command,
            session_key,
            description,
            true,
            true,
            true,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_exec_approval_with(
        &self,
        chat_id: &str,
        command: &str,
        session_key: &str,
        description: Option<&str>,
        allow_permanent: bool,
        allow_session: bool,
        allow_once: bool,
        smart_denied: bool,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_exec_approval_options(
            chat_id,
            command,
            session_key,
            description,
            allow_permanent,
            allow_session,
            allow_once,
            smart_denied,
            None,
            metadata,
            None,
        )
        .await
    }

    /// Owner mentions prepended to approval cards when `discord.approval_mentions` /
    /// `DISCORD_APPROVAL_MENTIONS` is enabled (upstream `_approval_mention_content`). Only
    /// numeric allowlist entries are mentioned; the line stays bounded so it cannot starve the
    /// command preview.
    fn approval_mentions(&self) -> (Option<String>, Vec<String>) {
        if !self.config.approval_mentions {
            return (None, Vec::new());
        }
        self.refresh_live_config();
        let mut ids: Vec<String> = self
            .allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|id| !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()))
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        let mut line = String::new();
        let mut selected = Vec::new();
        for id in ids {
            let mention = format!("<@{id}>");
            let extra = if line.is_empty() { 0 } else { 1 } + mention.chars().count();
            if line.chars().count() + extra > 500 {
                break;
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&mention);
            selected.push(id);
        }
        if line.is_empty() {
            (None, Vec::new())
        } else {
            (Some(line), selected)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_exec_approval_options(
        &self,
        chat_id: &str,
        command: &str,
        session_key: &str,
        description: Option<&str>,
        allow_permanent: bool,
        allow_session: bool,
        allow_once: bool,
        smart_denied: bool,
        request_id: Option<&str>,
        metadata: Option<&Value>,
        timeout: Option<Duration>,
    ) -> SendResult {
        let (mention_line, mention_ids) = self.approval_mentions();
        let (content, components) = approval_card_with(
            command,
            description,
            allow_once,
            allow_session,
            allow_permanent,
            smart_denied,
            timeout,
            mention_line.as_deref(),
        );
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let mut allowed_mentions = json!({"parse": [], "replied_user": false});
        if !mention_ids.is_empty() {
            allowed_mentions["users"] = json!(mention_ids);
        }
        let body = json!({
            "content": content,
            "components": components,
            "allowed_mentions": allowed_mentions,
        });
        match self.send_body(&target, &body).await {
            Ok(message) => {
                let id = id_text(message.get("id"));
                if let Some(id) = id.as_deref() {
                    self.approval_resolved
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.to_owned(), false);
                    self.approval_sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.to_owned(), session_key.to_owned());
                    if let Some(request_id) = request_id.filter(|id| !id.is_empty()) {
                        self.approval_requests
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(id.to_owned(), request_id.to_owned());
                        self.approval_cards
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                request_id.to_owned(),
                                DiscordApprovalCard {
                                    target: target.clone(),
                                    message_id: id.to_owned(),
                                    content,
                                },
                            );
                    }
                }
                SendResult::ok(id)
            }
            Err(error) => {
                eprintln!(
                    "[discord] send_exec_approval failed: {}",
                    redact(&error.to_string(), self.token())
                );
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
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
            card.allow_permanent,
            card.allow_session,
            card.allow_once,
            card.smart_denied,
            Some(&card.request_id),
            metadata,
            Some(card.timeout),
        )
        .await
    }

    async fn patch_approval_card_content(&self, card: &DiscordApprovalCard, notice: &str) {
        let content = format!("{}\n\n{notice}", card.content.trim_end());
        let content: String = content.chars().take(MAX_MESSAGE_LENGTH).collect();
        let path = format!("channels/{}/messages/{}", card.target, card.message_id);
        let body = json!({
            "content": content,
            "components": [],
            "allowed_mentions": {"parse": [], "replied_user": false},
        });
        if let Err(error) = self
            .request(
                reqwest::Method::PATCH,
                &path,
                Some(&body),
                Duration::from_secs(15),
            )
            .await
        {
            eprintln!(
                "[discord] failed to retire approval card: {}",
                redact(&error.to_string(), self.token())
            );
        }
    }

    async fn retire_approval_card_inner(&self, request_id: &str, notice: &str) {
        let Some(card) = self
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
            .remove(&card.message_id);
        self.approval_resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(card.message_id.clone(), true);
        self.patch_approval_card_content(&card, notice).await;
    }

    /// Send a Discord slash-command confirmation card.
    pub async fn send_slash_confirm(
        &self,
        chat_id: &str,
        title: &str,
        message: &str,
        session_key: &str,
        confirm_id: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let (content, components) = slash_confirm_card(title, message);
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let body = json!({"content": content, "components": components});
        match self.send_body(&target, &body).await {
            Ok(payload) => {
                let id = id_text(payload.get("id"));
                if let Some(id) = id.as_deref() {
                    self.pending_confirm
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            id.to_owned(),
                            (session_key.to_owned(), confirm_id.to_owned()),
                        );
                }
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    /// Send a Discord clarify card with one button per choice plus "Other".
    pub async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        let (content, components, _positional) = clarify_card(question, choices);
        let target = metadata
            .and_then(|metadata| metadata.get("thread_id"))
            .and_then(|value| id_text(Some(value)))
            .unwrap_or_else(|| chat_id.to_owned());
        let body = json!({"content": content, "components": components});
        match self.send_body(&target, &body).await {
            Ok(payload) => {
                let id = id_text(payload.get("id"));
                if let Some(id) = id.as_deref() {
                    self.clarify_resolved
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.to_owned(), false);
                    self.pending_clarify
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.to_owned(), format!("{clarify_id}|{session_key}"));
                }
                SendResult::ok(id)
            }
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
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
        let liveness_config = self.config.liveness;
        let mut health = ConnectionHealth {
            socket_open: true,
            ..ConnectionHealth::default()
        };
        let mut watchdog = WatchdogState::default();
        let liveness_probe_enabled = liveness_config.enabled();
        let liveness_period = if liveness_probe_enabled {
            liveness_config.interval()
        } else {
            Duration::from_secs(365 * 24 * 60 * 60)
        };
        let mut liveness_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + liveness_period,
            liveness_period,
        );
        liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut heartbeat_sent: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = sink.close().await;
                    return ConnectionOutcome::Shutdown;
                }
                _ = liveness_tick.tick(), if liveness_probe_enabled => {
                    let (healthy, reason) = read_websocket_health(
                        &health,
                        &liveness_config,
                        std::time::Instant::now(),
                    );
                    if let Some(reason) =
                        watchdog.observe(healthy, reason, liveness_config.failure_threshold)
                    {
                        eprintln!(
                            "[discord] Gateway WebSocket liveness probe failed ({reason}); forcing reconnect"
                        );
                        return ConnectionOutcome::Reconnect(format!(
                            "gateway websocket health check failed: {reason}"
                        ));
                    }
                }
                _ = heartbeat.tick() => {
                    let beat = json!({"op": 1, "d": session.sequence});
                    if let Err(error) = send_frame(&mut sink, &beat, self.token()).await {
                        return ConnectionOutcome::Reconnect(error);
                    }
                    heartbeat_sent = Some(std::time::Instant::now());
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
                                    if payload.get("t").and_then(Value::as_str).is_some() {
                                        health.last_dispatch = Some(std::time::Instant::now());
                                    }
                                    let event = payload.get("t").and_then(Value::as_str).unwrap_or_default();
                                    let data = payload.get("d").unwrap_or(&Value::Null);
                                    match event {
                                        "READY" => {
                                            health.ready = true;
                                            health.last_dispatch = Some(std::time::Instant::now());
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
                                            let _ = self.resolve_allowed_usernames().await;
                                            if self.config.missed_backfill.enabled {
                                                let _ = self.run_missed_message_backfill(inbound).await;
                                            }
                                        }
                                        "RESUMED" => {
                                            health.ready = true;
                                            health.last_dispatch = Some(std::time::Instant::now());
                                            session.ready = true;
                                            session.ready_this_connection = true;
                                        }
                                        "MESSAGE_CREATE" => {
                                            health.last_dispatch = Some(std::time::Instant::now());
                                            self.remember_message_author(data);
                                            if let Some(mut event) = self.event_from_payload(data) {
                                                self.maybe_live_history_backfill(data, &mut event).await;
                                                self.maybe_auto_thread(data, &mut event).await;
                                                self.cache_event_media(&mut event).await;
                                                if inbound.send(event).await.is_err() {
                                                    return ConnectionOutcome::Shutdown;
                                                }
                                            }
                                        }
                                        "MESSAGE_UPDATE" => {
                                            self.emit_message_edited_event(data);
                                        }
                                        "MESSAGE_DELETE" => {
                                            self.emit_message_deleted_event(data);
                                        }
                                        "INTERACTION_CREATE" => {
                                            if !self.handle_interaction(data, inbound).await {
                                                return ConnectionOutcome::Shutdown;
                                            }
                                        }
                                        "GUILD_CREATE" => self.cache_guild(data),
                                        "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                                            self.cache_channel(data, None, None);
                                        }
                                        "THREAD_CREATE" => {
                                            self.cache_channel(data, None, None);
                                            self.emit_thread_created_event(data);
                                        }
                                        "THREAD_UPDATE" => {
                                            let previous_name = self.cached_channel_name(data);
                                            self.cache_channel(data, None, None);
                                            self.emit_thread_renamed_event(data, previous_name);
                                        }
                                        _ => {}
                                    }
                                }
                                1 => {
                                    let beat = json!({"op": 1, "d": session.sequence});
                                    if let Err(error) = send_frame(&mut sink, &beat, self.token()).await {
                                        return ConnectionOutcome::Reconnect(error);
                                    }
                                    heartbeat_sent = Some(std::time::Instant::now());
                                }
                                11 => {
                                    let now = std::time::Instant::now();
                                    health.last_ack = Some(now);
                                    health.latency = Some(
                                        heartbeat_sent
                                            .map(|sent| now.saturating_duration_since(sent).as_secs_f64())
                                            .unwrap_or(0.0),
                                    );
                                    heartbeat_sent = None;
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

impl DiscordPlatform {
    /// Register the gateway platform-boundary hook (`gateway_platform_event`) directly.
    #[must_use]
    pub fn with_platform_event_handler(
        self,
        handler: impl Fn(Value, SessionSource) + Send + Sync + 'static,
    ) -> Self {
        *self
            .platform_event_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::sync::Arc::new(handler));
        self
    }

    fn has_platform_event_hook(&self) -> bool {
        self.platform_event_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn cached_channel_name(&self, channel: &Value) -> Option<String> {
        let id = id_text(channel.get("id"))?;
        self.channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .and_then(|info| info.name.clone())
    }

    fn event_channel_is_thread(&self, channel_id: &str) -> bool {
        self.channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel_id)
            .is_some_and(|info| info.is_thread)
    }

    fn remember_message_author(&self, message: &Value) {
        if !self.has_platform_event_hook() || is_automated(message) {
            return;
        }
        let (Some(channel_id), Some(message_id), Some(author)) = (
            id_text(message.get("channel_id")),
            id_text(message.get("id")),
            message.get("author"),
        ) else {
            return;
        };
        let Some(author_id) = id_text(author.get("id")) else {
            return;
        };
        let mut cache = self
            .message_authors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(
            (channel_id, message_id),
            CachedMessageAuthor {
                id: author_id,
                name: discord_author_name(author),
            },
        );
    }

    fn discord_source(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        user_id: &str,
        user_name: Option<String>,
        message_id: Option<&str>,
    ) -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("discord"), chat_id);
        source.chat_type = if thread_id.is_some() {
            ChatType::Thread
        } else {
            ChatType::Group
        };
        source.thread_id = thread_id.map(str::to_owned);
        source.user_id = Some(user_id.to_owned());
        source.user_name = user_name;
        source.message_id = message_id.map(str::to_owned);
        source
    }

    fn emit_discord_event(&self, event_type: &str, payload: Value, source: SessionSource) {
        let hook = self
            .platform_event_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(hook) = hook else {
            return;
        };
        let envelope = json!({
            "platform": "discord",
            "event_type": event_type,
            "payload": payload,
        });
        hook(envelope, source);
    }

    fn message_event_parts(&self, message: &Value, extra: Value) -> Option<(Value, SessionSource)> {
        if !self.has_platform_event_hook() || is_automated(message) {
            return None;
        }
        let channel_id = id_text(message.get("channel_id"))?;
        let message_id = id_text(message.get("id"))?;
        let author = message.get("author")?;
        let author_id = id_text(author.get("id"))?;
        if self
            .bot()
            .is_some_and(|bot| !bot.id.is_empty() && bot.id == author_id)
        {
            return None;
        }
        let thread_id = self
            .event_channel_is_thread(&channel_id)
            .then(|| channel_id.clone());
        let mut payload = json!({
            "chat_id": channel_id,
            "message_id": message_id,
            "thread_id": thread_id,
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                payload[key] = value.clone();
            }
        }
        let source = self.discord_source(
            &channel_id,
            thread_id.as_deref(),
            &author_id,
            discord_author_name(author),
            Some(&message_id),
        );
        Some((payload, source))
    }

    fn emit_message_edited_event(&self, message: &Value) {
        let extra = json!({
            "text": event_text(message.get("content"), 8192),
            "edited_at": event_text(message.get("edited_timestamp"), 64),
        });
        if let Some((payload, source)) = self.message_event_parts(message, extra) {
            self.emit_discord_event("message_edited", payload, source);
        }
    }

    fn emit_message_deleted_event(&self, message: &Value) {
        if !self.has_platform_event_hook() {
            return;
        }
        let (Some(channel_id), Some(message_id)) = (
            id_text(message.get("channel_id")),
            id_text(message.get("id")),
        ) else {
            return;
        };
        let key = (channel_id.clone(), message_id.clone());
        let cached = self
            .message_authors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        let (author_id, author_name) = match message.get("author") {
            Some(author) => {
                let Some(author_id) = id_text(author.get("id")) else {
                    return;
                };
                (author_id, discord_author_name(author))
            }
            None => match cached {
                Some(author) => (author.id, author.name),
                None => return,
            },
        };
        let thread_id = self
            .event_channel_is_thread(&channel_id)
            .then(|| channel_id.clone());
        let payload = json!({
            "chat_id": channel_id,
            "message_id": message_id,
            "thread_id": thread_id,
            "author_id": author_id,
        });
        let source = self.discord_source(
            &channel_id,
            thread_id.as_deref(),
            &author_id,
            author_name,
            Some(&message_id),
        );
        self.emit_discord_event("message_deleted", payload, source);
    }

    fn emit_thread_created_event(&self, thread: &Value) {
        if !self.has_platform_event_hook() {
            return;
        }
        let Some(thread_id) = id_text(thread.get("id")) else {
            return;
        };
        let Some(owner_id) = id_text(thread.get("owner_id")) else {
            return;
        };
        let parent_chat_id = id_text(thread.get("parent_id"));
        let name = event_text(thread.get("name"), 256);
        let payload = json!({
            "thread_id": thread_id,
            "parent_chat_id": parent_chat_id,
            "name": name,
            "owner_id": owner_id,
        });
        let source = self.discord_source(&thread_id, Some(&thread_id), &owner_id, None, None);
        self.emit_discord_event("thread_created", payload, source);
    }

    fn emit_thread_renamed_event(&self, thread: &Value, previous_name: Option<String>) {
        if !self.has_platform_event_hook() {
            return;
        }
        let Some(thread_id) = id_text(thread.get("id")) else {
            return;
        };
        let Some(owner_id) = id_text(thread.get("owner_id")) else {
            return;
        };
        let Some(new_name) = event_text(thread.get("name"), 256) else {
            return;
        };
        if previous_name.as_deref() == Some(new_name.as_str()) {
            return;
        }
        let parent_chat_id = id_text(thread.get("parent_id"));
        let old_name = previous_name.map(|name| name.chars().take(256).collect::<String>());
        let payload = json!({
            "thread_id": thread_id,
            "parent_chat_id": parent_chat_id,
            "old_name": old_name,
            "new_name": new_name,
        });
        let source = self.discord_source(&thread_id, Some(&thread_id), &owner_id, None, None);
        self.emit_discord_event("thread_renamed", payload, source);
    }
}

#[async_trait]
impl Platform for DiscordPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("discord")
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

    fn renders_approval_buttons(&self) -> bool {
        true
    }

    async fn send_approval(
        &self,
        chat_id: &str,
        card: &crate::approval::ApprovalCard,
        metadata: Option<&Value>,
    ) -> SendResult {
        DiscordPlatform::send_approval_card(self, chat_id, card, metadata).await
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
        DiscordPlatform::send_clarify(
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
            supports_typing: true,
            supports_threads: true,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Chars,
            ..PlatformCapabilities::default()
        }
    }

    async fn connect(&self) -> Result<bool> {
        let lock_dir = self
            .lock_dir
            .clone()
            .unwrap_or_else(crate::platform_lock::default_lock_dir);
        let already_locked = self
            .app_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let mut acquired_new_lock = false;
        if !already_locked {
            match crate::platform_lock::acquire_scoped_lock(
                &lock_dir,
                crate::platform_lock::DISCORD_BOT_TOKEN_SCOPE,
                &self.token,
                self.profile.as_deref(),
            )? {
                crate::platform_lock::LockOutcome::Acquired(guard) => {
                    *self
                        .app_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(guard);
                    acquired_new_lock = true;
                }
                crate::platform_lock::LockOutcome::Conflict { message, .. } => {
                    anyhow::bail!("Discord bot token is already in use: {message}");
                }
            }
        }
        let result: Result<()> = async {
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
            let _ = self.resolve_allowed_usernames().await;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if acquired_new_lock {
                self.app_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
            }
            return Err(error);
        }
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        self.cleanup_pending_reactions().await;
        self.app_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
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
            let result = SendResult::failed(
                "Refusing to send an empty message",
                SendErrorKind::BadFormat,
            );
            self.record_send_outcome(reply_to, metadata, &result);
            return result;
        }
        // Forum channels reject channel.send(): create a thread post with the starter instead.
        if self.is_forum_channel(&target) {
            let result = self.send_to_forum(&target, content).await;
            self.record_send_outcome(reply_to, metadata, &result);
            return result;
        }
        if let Some(committed) = self
            .try_finalize_draft(chat_id, &target, content, metadata)
            .await
        {
            self.record_send_outcome(reply_to, metadata, &committed);
            return committed;
        }
        self.record_bot_thread(&target);
        let formatted = format_message(content);
        let chunks = if formatted.chars().count() > MAX_MESSAGE_LENGTH {
            chunk_markdown_message(&formatted, MAX_MESSAGE_LENGTH)
        } else {
            vec![formatted]
        };
        let mut ids = Vec::new();
        let mut failure: Option<SendResult> = None;
        for (index, chunk) in chunks.iter().enumerate() {
            let use_reply = self.config.reply_to_mode != ReplyToMode::Off
                && (index == 0 || self.config.reply_to_mode == ReplyToMode::All);
            let reply = reply_to.filter(|_| use_reply);
            match self.send_chunk(&target, chunk, reply).await {
                Ok(id) => ids.extend(id),
                Err(error) => {
                    let mut failed = SendResult::failed(error.to_string(), error.kind());
                    failed.retry_after_secs = error.retry_after;
                    failed.mark_partial_delivery(ids.len(), chunks.len());
                    failure = Some(failed);
                    break;
                }
            }
        }
        let result = if let Some(failed) = failure {
            failed
        } else {
            let mut result = SendResult::ok(ids.first().cloned());
            result.continuation_message_ids = ids.iter().skip(1).cloned().collect();
            result
        };
        self.record_send_outcome(reply_to, metadata, &result);
        result
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        self.edit_message_inner(chat_id, message_id, content, true, None)
            .await
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        self.react_inner(chat_id, message_id, emoji, false).await
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        self.react_inner(chat_id, message_id, emoji, true).await
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        let path = format!("channels/{chat_id}/messages/{message_id}");
        self.request(
            reqwest::Method::DELETE,
            &path,
            None,
            Duration::from_secs(15),
        )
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
        self.send_draft_frame(chat_id, draft_id, content, metadata)
            .await
    }

    async fn send_media(
        &self,
        chat_id: &str,
        media_attachment: &MediaAttachment,
        caption: Option<&str>,
    ) -> SendResult {
        self.send_media_with(chat_id, media_attachment, caption, None, None)
            .await
    }

    async fn send_media_in(
        &self,
        chat_id: &str,
        media_attachment: &MediaAttachment,
        caption: Option<&str>,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.send_media_with(chat_id, media_attachment, caption, reply_to, metadata)
            .await
    }

    async fn send_multiple_images(
        &self,
        chat_id: &str,
        images: &[(String, String)],
        metadata: Option<&Value>,
    ) -> SendResult {
        DiscordPlatform::send_multiple_images(self, chat_id, images, metadata).await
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

    async fn on_processing_start(&self, event: &MessageEvent) {
        let Some(message_id) = event.message_id.as_deref() else {
            return;
        };
        let acknowledged = self
            .processing_started(&event.source.chat_id, message_id)
            .await;
        self.record_processing_start(event, acknowledged);
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        let Some(message_id) = event.message_id.as_deref() else {
            return;
        };
        let _ = self
            .processing_completed(&event.source.chat_id, message_id, success)
            .await;
        self.record_processing_complete(event, success);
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
                    let proxy_url = config.extra.get("proxy_url").and_then(Value::as_str);
                    let mut platform = platform
                        .with_proxy_url(proxy_url)
                        .with_config(discord_config)
                        .with_platform_extra(config.extra.clone());
                    if let Some(url) = gateway_url {
                        platform = platform.with_gateway_url(&url);
                    }
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = std::path::PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root)
                            .with_live_config_watch();
                    }
                    let allowed_users = config
                        .extra
                        .get("allowed_users")
                        .and_then(Value::as_str)
                        .map(allow_set)
                        .or_else(|| env("DISCORD_ALLOWED_USERS").map(|raw| allow_set(&raw)))
                        .unwrap_or_default();
                    let allowed_roles = config
                        .extra
                        .get("allowed_roles")
                        .and_then(Value::as_str)
                        .map(allow_set)
                        .or_else(|| env("DISCORD_ALLOWED_ROLES").map(|raw| allow_set(&raw)))
                        .unwrap_or_default();
                    platform = platform
                        .with_allowed_users(allowed_users)
                        .with_allowed_roles(allowed_roles);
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
    .with_target_syntax(crate::target_syntax::parse_discord)
}

#[cfg(test)]
mod tests;
