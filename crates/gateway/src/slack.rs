//! Slack platform adapter, the core text transport of upstream
//! `plugins/platforms/slack/adapter.py`.
//!
//! Inbound: Slack Socket Mode (`apps.connections.open` with the app token, then an authenticated
//! WebSocket that announces `hello` and delivers `events_api` envelopes). Envelopes are acked by
//! `envelope_id`; `message` and `app_mention` events are normalized (channel/DM/MPIM, threads,
//! mention gating, channel allow/ignore/free-response lists, bot filtering, edits, dedupe) and
//! handed to the gateway router, which owns user authorization and pairing. Outbound: Slack Web API
//! `chat.postMessage` with Markdown → mrkdwn conversion, chunked to 39000 characters by the shared
//! markdown chunker, optional thread replies/broadcast and unfurl controls, `chat.update` edits,
//! `reactions.add`, `conversations.open` for bare user targets, and `assistant.threads.setStatus`
//! typing status. Broken sockets reconnect with exponential backoff; reconnects are reset on a
//! successful connection.
//!
//! Implemented extensions: Block Kit rendering (`rich_blocks`/`markdown_blocks`, feedback
//! buttons, sanitizer and block-rejection fallback), approval/clarify/slash-confirm cards,
//! block-action/slash-request envelopes with gateway allowlist authorization, native streaming
//! drafts (`chat.startStream`/`appendStream`/`stopStream` with seal/reopen/fallback),
//! reactions add/remove plus processing lifecycle reactions, inbound file downloads with Slack
//! CDN allowlist/SSRF/redirect/size checks and cache-policy writes, external multipart uploads,
//! forwarded-message projection and reaction-trigger events.
//!
//! Further extensions: Block Kit model-picker drill-down and vault-code modal actions, thread
//! history hydration/rehydration with persisted watermarks and thread-root image recovery,
//! bounded multi-workspace token loading/selection, the cross-process app-token lock, ephemeral
//! refusal on non-requester approval clicks, Deny-only long-command approval cards with shared
//! deadlines, and configurable replay dedup TTL with an injectable clock.
//!
//! Remaining gaps: native Slack voice-note upload (voice clips cache as audio), workspace
//! metadata beyond token/team identity, and local-only slash-confirm decisions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::authz::AuthzNames;
use crate::chunking::chunk_markdown_message_with;
use crate::media::{self, FetchPolicy, MediaKind, MediaPolicy};
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MediaAttachment, MessageEvent, MessageType, Platform,
    PlatformCapabilities, PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

mod audio;
mod block_kit;
mod image_batch;
mod interactions;
mod model_picker;
mod progress;
mod thread_context;
mod vault_code;
mod workspaces;

pub use block_kit::{
    MAX_BLOCKS, MAX_HEADER_TEXT, MAX_MARKDOWN_BLOCK, MAX_SECTION_TEXT, MAX_TABLE_CHARS,
    MAX_TABLE_COLS, MAX_TABLE_ROWS, button, feedback_block, markdown_block_payload, render_blocks,
    sanitize_blocks,
};
pub use interactions::{
    REACTION_MARKER_MAX, SLACK_FORWARDS_MAX_CHARS, append_forwards, files_with_forwarded,
    forward_body, forward_section, is_forward, is_linked_message, is_shared_message,
    shared_message_sections, slack_file_marker, slack_reactions_marker, slash_command_text,
    slash_thread_id,
};
pub use model_picker::{
    MODEL_PICKER_ACTION_IDS, MODEL_PICKER_BACK_ACTION, MODEL_PICKER_CANCEL_ACTION,
    MODEL_PICKER_MODEL_ACTION, MODEL_PICKER_PROVIDER_ACTION, ModelSelectedCallback,
};
pub use vault_code::{
    VAULT_CODE_BLOCK_ID, VAULT_CODE_INPUT_ACTION, VAULT_CODE_OPEN_ACTION, VAULT_CODE_VIEW_CALLBACK,
    VaultCodeSubmit,
};
pub use workspaces::{
    SavedSlackToken, WorkspaceIdentity, apply_saved_token_metadata, configured_bot_tokens,
    saved_profile_token_entries, saved_profile_tokens,
};

const STREAM_CURSOR_GLYPHS: [&str; 4] = ["\u{2589}", "▍", "▌", "…"];
const STREAM_MAX_AGE: Duration = Duration::from_secs(15 * 60);
const NATIVE_STREAM_UNSUPPORTED_MARKERS: [&str; 8] = [
    "not_allowed",
    "missing_scope",
    "feature_not_enabled",
    "invalid_method",
    "unknown_method",
    "method_deprecated",
    "not_authed",
    "streaming_not_allowed",
];
const DEFAULT_INBOUND_MEDIA_BYTES: u64 = 128 * 1024 * 1024;
const SLACK_MAX_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug)]
struct ActiveStream {
    ts: String,
    draft_id: i64,
    sent: String,
    started: Instant,
    base: usize,
}

/// Upstream `SlackAdapter.MAX_MESSAGE_LENGTH`: Slack's API allows 40000, leaving margin.
pub const MAX_MESSAGE_LENGTH: usize = 39_000;
pub const DEFAULT_API_BASE: &str = "https://slack.com/api";
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const DEFAULT_DEDUP_TTL: Duration = Duration::from_secs(3600);
const MAX_DEDUP_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const DEDUP_MAX: usize = 5000;
const PROCESSED_TS_MAX: usize = 5000;
const CACHE_MAX: usize = 5000;

type SlashContextKey = (String, String, String);
type SlashContextMap = HashMap<SlashContextKey, (String, Instant)>;

/// Known gateway slash-command names (upstream `COMMAND_REGISTRY` names and aliases), used to
/// rewrite a leading `!cmd` typed in a Slack thread where slash commands are rejected.
const KNOWN_COMMANDS: &[&str] = &[
    "agents",
    "approvals",
    "approve",
    "autoprune",
    "backup",
    "bg",
    "billing",
    "blueprint",
    "bp",
    "branch",
    "browser",
    "btw",
    "bundles",
    "busy",
    "clear",
    "compact",
    "compose",
    "compress",
    "config",
    "context",
    "copy",
    "cron",
    "ctx",
    "curator",
    "debug",
    "deny",
    "diff",
    "discard",
    "exit",
    "fast",
    "footer",
    "fork",
    "goal",
    "handoff",
    "help",
    "history",
    "image",
    "init",
    "insights",
    "journey",
    "kanban",
    "learn",
    "learning",
    "login",
    "loop",
    "memory",
    "memory-graph",
    "moa",
    "model",
    "mute",
    "new",
    "palette",
    "paste",
    "pause",
    "personality",
    "pet",
    "plan",
    "platforms",
    "plugins",
    "profile",
    "prompt",
    "q",
    "queue",
    "quit",
    "reasoning",
    "redraw",
    "refine",
    "reload",
    "reset",
    "restart",
    "resume",
    "retry",
    "review",
    "rewind",
    "rollback",
    "s",
    "save",
    "sb",
    "sethome",
    "skills",
    "skin",
    "start",
    "status",
    "statusbar",
    "steer",
    "stop",
    "suggest",
    "suggestions",
    "tasks",
    "timestamps",
    "title",
    "tools",
    "toolsets",
    "topic",
    "ts",
    "undo",
    "update",
    "usage",
    "v",
    "verbose",
    "version",
    "voice",
    "wake",
    "whoami",
    "worktree",
    "yolo",
];

/// Upstream Slack authorization env names (`plugins/platforms/slack/gateway_env.py`).
pub fn authz_names() -> AuthzNames {
    AuthzNames {
        allowed_users_env: Some("SLACK_ALLOWED_USERS".to_owned()),
        allow_all_env: Some("SLACK_ALLOW_ALL_USERS".to_owned()),
        allow_bots_env: Some("SLACK_ALLOW_BOTS".to_owned()),
        allowlist_suppresses_pairing: true,
        ..AuthzNames::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BotInfo {
    pub user_id: Option<String>,
    pub bot_id: Option<String>,
    pub team_id: Option<String>,
    pub user: Option<String>,
    pub team: Option<String>,
}

type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// A Slack Web API failure: HTTP status, Slack `error` code, and `Retry-After`.
#[derive(Debug)]
struct ApiError {
    status: Option<u16>,
    code: Option<String>,
    description: String,
    retry_after: Option<f64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = &self.code {
            write!(formatter, "Slack API error {code}")?;
        } else if let Some(status) = self.status {
            write!(formatter, "Slack API request failed (status {status})")?;
        } else {
            write!(formatter, "Slack request failed")?;
        }
        if !self.description.is_empty() && self.code.as_deref() != Some(self.description.as_str()) {
            write!(formatter, ": {}", self.description)?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    fn kind(&self) -> SendErrorKind {
        if self.status == Some(429) {
            return SendErrorKind::RateLimited;
        }
        if self.status.is_some_and(|status| status >= 500) {
            return SendErrorKind::Transient;
        }
        match self.code.as_deref().unwrap_or_default() {
            "ratelimited" | "rate_limited" => SendErrorKind::RateLimited,
            "msg_too_long" => SendErrorKind::TooLong,
            "invalid_blocks" | "invalid_arguments" | "invalid_arg_name" | "no_text"
            | "invalid_form_data" | "bad_response" => SendErrorKind::BadFormat,
            "invalid_auth"
            | "not_authed"
            | "token_revoked"
            | "token_expired"
            | "account_inactive"
            | "missing_scope"
            | "not_allowed"
            | "ekm_access_denied"
            | "user_is_restricted"
            | "cannot_dm_bot"
            | "bot_permission_denied" => SendErrorKind::Forbidden,
            "channel_not_found" | "message_not_found" | "user_not_found" | "not_in_channel"
            | "file_not_found" | "is_archived" => SendErrorKind::NotFound,
            "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout" => {
                SendErrorKind::Transient
            }
            "" => {
                if self.status.is_some_and(|status| status >= 500) {
                    SendErrorKind::Transient
                } else {
                    SendErrorKind::Unknown
                }
            }
            _ => SendErrorKind::Unknown,
        }
    }

    fn retryable(&self) -> bool {
        matches!(
            self.kind(),
            SendErrorKind::Transient | SendErrorKind::RateLimited
        )
    }

    fn is_auth_failure(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some(
                "invalid_auth"
                    | "not_authed"
                    | "token_revoked"
                    | "token_expired"
                    | "account_inactive"
                    | "missing_scope"
            )
        )
    }
}

fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "<redacted>");
        }
    }
    out
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<f64>()
        && seconds >= 0.0
    {
        return Some(seconds);
    }
    let when = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
    let now = chrono::Utc::now().timestamp_millis();
    let wait = (when.timestamp_millis() - now) as f64 / 1000.0;
    Some(wait.max(0.0))
}

fn id_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Null) | None => false,
    }
}

/// Parse `SLACK_DEDUP_TTL_SECONDS` / `dedup_ttl_seconds`; non-finite/negative/zero values fall
/// back to the 3600s default and the window stays bounded to 7 days.
fn parse_dedup_ttl_seconds(seconds: Option<f64>) -> Option<Duration> {
    let seconds = seconds?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let bounded = seconds.min(MAX_DEDUP_TTL.as_secs_f64());
    Some(Duration::from_secs_f64(bounded))
}

fn extra_or_env_flag(
    extra: &BTreeMap<String, Value>,
    env: &EnvFn,
    key: &str,
    env_var: &str,
    strip: bool,
) -> bool {
    let configured = match env(env_var).filter(|value| !value.trim().is_empty()) {
        Some(value) => Some(Value::String(value)),
        None => extra.get(key).cloned(),
    };
    match configured {
        Some(Value::String(text)) => {
            let text = if strip { text.trim() } else { text.as_str() };
            matches!(
                text.to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        }
        Some(value) => truthy(Some(&value)),
        None => false,
    }
}

/// Upstream `_slack_require_mention`: explicit-false parser; unknown/empty stays true.
fn require_mention(extra: &BTreeMap<String, Value>, env: &EnvFn) -> bool {
    let configured = match extra.get("require_mention") {
        Some(value) => Some(value.clone()),
        None => env("SLACK_REQUIRE_MENTION").map(Value::String),
    };
    match configured {
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        Some(value) => truthy(Some(&value)),
        None => true,
    }
}

fn channel_set(
    extra: &BTreeMap<String, Value>,
    env: &EnvFn,
    key: &str,
    env_var: &str,
    coerce_scalar: bool,
) -> HashSet<String> {
    let raw = match env(env_var).filter(|value| !value.trim().is_empty()) {
        Some(value) => Some(Value::String(value)),
        None => extra.get(key).cloned(),
    };
    let Some(raw) = raw else {
        return HashSet::new();
    };
    match raw {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|item| !item.is_empty())
            .collect(),
        Value::String(text) if !text.trim().is_empty() => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::Number(number) if coerce_scalar => HashSet::from([number.to_string()]),
        _ => HashSet::new(),
    }
}

/// Upstream `_slack_unfurl_kwargs`: explicit bool/string bools, junk dropped.
fn unfurl_kwargs(extra: &BTreeMap<String, Value>) -> Vec<(&'static str, bool)> {
    let mut out = Vec::new();
    for (key, field) in [
        ("unfurl_links", "unfurl_links"),
        ("unfurl_media", "unfurl_media"),
    ] {
        match extra.get(key) {
            Some(Value::Bool(flag)) => out.push((field, *flag)),
            Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => out.push((field, true)),
                "0" | "false" | "no" | "off" => out.push((field, false)),
                _ => {}
            },
            _ => {}
        }
    }
    out
}

/// Upstream `_rewrite_known_bang_command`.
pub fn rewrite_known_bang_command(text: &str) -> String {
    let Some(rest) = text.strip_prefix('!') else {
        return text.to_owned();
    };
    let first = rest.split_whitespace().next().unwrap_or("");
    let name = first.split('@').next().unwrap_or("").to_ascii_lowercase();
    if !name.is_empty() && !name.contains('/') && KNOWN_COMMANDS.contains(&name.as_str()) {
        format!("/{rest}")
    } else {
        text.to_owned()
    }
}

/// Slack channel/type resolution: 1:1 IM and MPIM are DMs; everything else is a group channel.
pub fn chat_type_for(channel_id: &str, channel_type: Option<&str>) -> ChatType {
    let kind = channel_type
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if channel_id.starts_with('D') {
                "im"
            } else {
                ""
            }
        });
    if kind == "im" || kind == "mpim" {
        ChatType::Dm
    } else {
        ChatType::Group
    }
}

/// Slack `channel_type` for an event (falls back to the `D` prefix for DMs).
pub fn resolved_channel_type(channel_id: &str, channel_type: Option<&str>) -> String {
    channel_type
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if channel_id.starts_with('D') {
                "im".to_owned()
            } else {
                String::new()
            }
        })
}

struct ChannelGate<'a> {
    channel_id: &'a str,
    routing_text: &'a str,
    bot_uid: Option<&'a str>,
    is_mentioned: bool,
    is_thread_reply: bool,
    event_thread_ts: Option<&'a str>,
    team_id: &'a str,
}

pub struct SlackPlatform {
    client: reqwest::Client,
    api_base: String,
    bot_token: String,
    app_token: String,
    extra: BTreeMap<String, Value>,
    env: EnvFn,
    bot: Mutex<Option<BotInfo>>,
    dedup: Mutex<HashMap<String, Instant>>,
    processed_ts: Mutex<HashMap<String, Instant>>,
    mentioned_threads: Mutex<HashSet<String>>,
    delivered_threads: Mutex<HashSet<String>>,
    bot_message_ts: Mutex<HashSet<String>>,
    user_cache: Mutex<HashMap<String, (String, bool)>>,
    channel_cache: Mutex<HashMap<String, String>>,
    dm_cache: Mutex<HashMap<String, String>>,
    mention_patterns: Mutex<Option<Vec<Regex>>>,
    parent_cache: Mutex<HashMap<String, (String, String)>>,
    last_thread: Mutex<HashMap<String, String>>,
    status_started: Mutex<HashMap<String, Instant>>,
    status_message_ids: Mutex<HashMap<String, String>>,
    native_task_card_streams:
        Mutex<HashMap<(String, String, String), Arc<progress::NativeTaskCardStream>>>,
    stop: Mutex<Option<CancellationToken>>,
    backoff_initial: Duration,
    backoff_max: Duration,
    connected: Mutex<bool>,
    profile: Option<PathBuf>,
    media_policy: Option<MediaPolicy>,
    allow_private_urls: bool,
    native_stream_unsupported: Mutex<bool>,
    active_streams: Mutex<HashMap<(String, String, String), ActiveStream>>,
    approval_resolved: Mutex<HashMap<String, bool>>,
    approval_requests: Mutex<HashMap<String, String>>,
    approval_cards: Mutex<HashMap<String, SlackApprovalCard>>,
    approval_registry: Mutex<Option<std::sync::Arc<crate::approval::ApprovalRegistry>>>,
    clarify_messages: Mutex<HashMap<String, (String, String, String)>>,
    clarify_resolved: Mutex<HashMap<String, bool>>,
    clarify_registry: Mutex<Option<std::sync::Arc<crate::clarify::ClarifyRegistry>>>,
    interaction_decisions: Mutex<Vec<Value>>,
    slash_contexts: Mutex<SlashContextMap>,
    reacting_messages: Mutex<HashSet<String>>,
    assistant_threads: Mutex<HashMap<String, Value>>,
    assistant_titled: Mutex<HashSet<String>>,
    thread_contexts: Mutex<HashMap<String, thread_context::CachedThreadContext>>,
    thread_watermarks: Mutex<HashMap<String, String>>,
    thread_rehydration_checked: Mutex<HashSet<String>>,
    model_picker_state: Mutex<HashMap<String, model_picker::ModelPickerState>>,
    vault_code_requests: Mutex<HashMap<String, vault_code::VaultCodeCard>>,
    workspaces: Mutex<HashMap<String, WorkspaceIdentity>>,
    channel_teams: Mutex<HashMap<String, String>>,
    app_lock: Mutex<Option<crate::platform_lock::ScopedLockGuard>>,
    lock_dir: Option<PathBuf>,
}

#[derive(Clone)]
struct SlackApprovalCard {
    team_id: String,
    channel_id: String,
    message_ts: String,
    original_text: String,
}

impl SlackPlatform {
    pub fn new(bot_token: &str, app_token: &str, base_url: Option<&str>) -> Result<Self> {
        let bot_token = bot_token.trim();
        if bot_token.is_empty() {
            bail!("a Slack bot token (xoxb-) is required");
        }
        let app_token = app_token.trim();
        if app_token.is_empty() {
            bail!("a Slack app token (xapp-) is required for Socket Mode");
        }
        let base = base_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                hermes_config::credentials::get("SLACK_API_BASE_URL")
                    .or_else(|| hermes_config::credentials::get("HERMES_STANDIN_SLACK_API"))
                    .map(|url| url.trim().to_owned())
                    .filter(|url| !url.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
        let client = crate::proxy::client_builder("SLACK_PROXY", None)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build the Slack HTTP client")?;
        Ok(Self {
            client,
            api_base: base.trim_end_matches('/').to_owned(),
            bot_token: bot_token.to_owned(),
            app_token: app_token.to_owned(),
            extra: BTreeMap::new(),
            env: Arc::new(hermes_config::credentials::get),
            bot: Mutex::default(),
            dedup: Mutex::default(),
            processed_ts: Mutex::default(),
            mentioned_threads: Mutex::default(),
            delivered_threads: Mutex::default(),
            bot_message_ts: Mutex::default(),
            user_cache: Mutex::default(),
            channel_cache: Mutex::default(),
            dm_cache: Mutex::default(),
            mention_patterns: Mutex::default(),
            parent_cache: Mutex::default(),
            last_thread: Mutex::default(),
            status_started: Mutex::default(),
            status_message_ids: Mutex::default(),
            native_task_card_streams: Mutex::default(),
            stop: Mutex::default(),
            backoff_initial: Duration::from_secs(1),
            backoff_max: MAX_BACKOFF,
            connected: Mutex::new(true),
            profile: None,
            media_policy: None,
            allow_private_urls: false,
            native_stream_unsupported: Mutex::new(false),
            active_streams: Mutex::default(),
            approval_resolved: Mutex::default(),
            approval_requests: Mutex::default(),
            approval_cards: Mutex::default(),
            approval_registry: Mutex::default(),
            clarify_messages: Mutex::default(),
            clarify_resolved: Mutex::default(),
            clarify_registry: Mutex::default(),
            interaction_decisions: Mutex::default(),
            slash_contexts: Mutex::default(),
            reacting_messages: Mutex::default(),
            assistant_threads: Mutex::default(),
            assistant_titled: Mutex::default(),
            thread_contexts: Mutex::default(),
            thread_watermarks: Mutex::default(),
            thread_rehydration_checked: Mutex::default(),
            model_picker_state: Mutex::default(),
            vault_code_requests: Mutex::default(),
            workspaces: Mutex::default(),
            channel_teams: Mutex::default(),
            app_lock: Mutex::default(),
            lock_dir: None,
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

    /// Decisions recorded from authorized interactive button clicks.
    pub fn interaction_decisions(&self) -> Vec<Value> {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
        if let Some(configured) = extra.get("proxy_url").and_then(Value::as_str)
            && !configured.trim().is_empty()
            && let Ok(client) = crate::proxy::client_builder("SLACK_PROXY", Some(configured))
                .connect_timeout(Duration::from_secs(10))
                .build()
        {
            self.client = client;
        }
        self.extra = extra;
        self
    }

    #[must_use]
    pub fn with_env(
        mut self,
        env: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env = Arc::new(env);
        self
    }

    /// Override the scoped lock directory (tests and explicit deployments).
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn with_backoff(mut self, initial: Duration, max: Duration) -> Self {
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

    fn env(&self, name: &str) -> Option<String> {
        (self.env)(name)
    }

    fn secrets(&self) -> [&str; 2] {
        [self.bot_token.as_str(), self.app_token.as_str()]
    }

    fn flag(&self, key: &str, env_var: &str, strip: bool) -> bool {
        extra_or_env_flag(&self.extra, &self.env, key, env_var, strip)
    }

    fn ignored_channels(&self) -> HashSet<String> {
        channel_set(
            &self.extra,
            &self.env,
            "ignored_channels",
            "SLACK_IGNORED_CHANNELS",
            true,
        )
    }

    fn is_ignored_channel(&self, channel_id: &str) -> bool {
        if channel_id.is_empty() {
            return false;
        }
        let ignored = self.ignored_channels();
        ignored.contains("*")
            || ignored.contains(channel_id.split(':').next().unwrap_or(channel_id))
    }

    fn allow_bots(&self) -> String {
        let raw = match self
            .env("SLACK_ALLOW_BOTS")
            .filter(|value| !value.trim().is_empty())
        {
            Some(value) => value,
            None => match self.extra.get("allow_bots") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            },
        };
        let value = raw.trim().to_ascii_lowercase();
        match value.as_str() {
            "none" | "mentions" | "all" => value,
            _ => "none".to_owned(),
        }
    }

    fn api_human_users(&self) -> HashSet<String> {
        match self.extra.get("api_human_users") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.trim().to_owned())
                .collect(),
            Some(Value::String(text)) => text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(_) => HashSet::new(),
            None => self
                .env("SLACK_API_HUMAN_USERS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    fn event_declares_bot_sender(&self, event: &Value) -> bool {
        if event
            .get("bot_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
            || event.get("bot_profile").is_some_and(|v| truthy(Some(v)))
            || event.get("subtype").and_then(Value::as_str) == Some("bot_message")
        {
            return true;
        }
        if event
            .get("user_profile")
            .and_then(|profile| profile.get("is_bot"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return true;
        }
        if event.get("app_id").is_some_and(|v| !v.is_null()) && event.get("client_msg_id").is_none()
        {
            let user = event.get("user").and_then(Value::as_str).unwrap_or("");
            return !self.api_human_users().contains(user);
        }
        false
    }

    fn bot_user_id(&self) -> Option<String> {
        self.bot()
            .and_then(|bot| bot.user_id)
            .filter(|id| !id.is_empty())
    }

    fn bot_team_id(&self) -> Option<String> {
        self.bot()
            .and_then(|bot| bot.team_id)
            .filter(|id| !id.is_empty())
    }

    pub(super) fn bot_user_id_for(&self, team_id: &str) -> Option<String> {
        if !team_id.is_empty()
            && let Some(workspace) = self
                .workspaces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(team_id)
            && !workspace.bot_user_id.is_empty()
        {
            return Some(workspace.bot_user_id.clone());
        }
        self.bot_user_id()
    }

    pub(super) fn own_bot_user_ids(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        if let Some(id) = self.bot_user_id() {
            ids.insert(id);
        }
        for workspace in self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            if !workspace.bot_user_id.is_empty() {
                ids.insert(workspace.bot_user_id.clone());
            }
        }
        ids
    }

    pub(super) fn token_for_team(&self, team_id: Option<&str>) -> String {
        let workspaces = self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(team_id) = team_id.filter(|team| !team.is_empty())
            && let Some(workspace) = workspaces.get(team_id)
        {
            return workspace.token.clone();
        }
        if let Some(primary_team) = self.bot_team_id()
            && let Some(workspace) = workspaces.get(&primary_team)
        {
            return workspace.token.clone();
        }
        if workspaces.len() == 1
            && let Some(workspace) = workspaces.values().next()
        {
            return workspace.token.clone();
        }
        self.bot_token.clone()
    }

    pub(super) fn token_for_channel(&self, channel_id: &str) -> String {
        let team_id = self
            .channel_teams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(channel_id)
            .cloned();
        self.token_for_team(team_id.as_deref())
    }

    pub(super) fn remember_channel_team(&self, channel_id: &str, team_id: &str) {
        if channel_id.is_empty() || team_id.is_empty() {
            return;
        }
        let mut map = self
            .channel_teams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() >= CACHE_MAX && !map.contains_key(channel_id) {
            map.clear();
        }
        map.insert(channel_id.to_owned(), team_id.to_owned());
    }

    fn workspace_team_ids(&self) -> HashSet<String> {
        self.workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    fn metadata_team_id_for_chat(&self, metadata: Option<&Value>, chat_id: &str) -> String {
        if metadata.is_some() {
            let team = self.metadata_team_id(metadata);
            if !team.is_empty() {
                return team;
            }
        }
        if let Some(team) = self
            .channel_teams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned()
        {
            return team;
        }
        self.metadata_team_id(metadata)
    }

    fn remember_lru(map: &mut HashMap<String, Instant>, key: String, max: usize) {
        if map.len() >= max
            && !map.contains_key(&key)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
        map.insert(key, Instant::now());
    }

    fn is_processed(&self, team_id: &str, ts: &str) -> bool {
        if ts.is_empty() {
            return false;
        }
        self.processed_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&self.marker(team_id, ts))
    }

    fn remember_processed(&self, team_id: &str, ts: &str) {
        if ts.is_empty() {
            return;
        }
        let mut map = self
            .processed_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::remember_lru(&mut map, self.marker(team_id, ts), PROCESSED_TS_MAX);
    }

    fn dedup_ttl(&self) -> Duration {
        let parse_value = |value: &Value| -> Option<f64> {
            match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            }
        };
        let env_value = self
            .env("SLACK_DEDUP_TTL_SECONDS")
            .and_then(|raw| raw.trim().parse::<f64>().ok());
        if let Some(ttl) = parse_dedup_ttl_seconds(env_value) {
            return ttl;
        }
        if let Some(ttl) = self
            .extra
            .get("dedup_ttl_seconds")
            .and_then(parse_value)
            .and_then(|seconds| parse_dedup_ttl_seconds(Some(seconds)))
        {
            return ttl;
        }
        DEFAULT_DEDUP_TTL
    }

    fn dedup_duplicate(&self, key: &str) -> bool {
        self.dedup_duplicate_at(key, Instant::now())
    }

    /// Dedup with an injectable clock (fake-clock tests and replay-window checks).
    fn dedup_duplicate_at(&self, key: &str, now: Instant) -> bool {
        if key.is_empty() {
            return false;
        }
        let ttl = self.dedup_ttl();
        let mut seen = self
            .dedup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = seen.get(key) {
            if now.saturating_duration_since(*at) < ttl {
                return true;
            }
            seen.remove(key);
        }
        if seen.len() >= DEDUP_MAX {
            let cutoff = now.checked_sub(ttl);
            if let Some(cutoff) = cutoff {
                seen.retain(|_, at| *at > cutoff);
            }
            if seen.len() >= DEDUP_MAX
                && let Some(oldest) = seen
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(key, _)| key.clone())
            {
                seen.remove(&oldest);
            }
        }
        seen.insert(key.to_owned(), now);
        false
    }

    fn marker(&self, team_id: &str, id: &str) -> String {
        if team_id.is_empty() {
            id.to_owned()
        } else {
            format!("{team_id}:{id}")
        }
    }

    fn register_mentioned_thread(&self, thread_ts: &str, team_id: &str) {
        if thread_ts.is_empty() {
            return;
        }
        let mut set = self
            .mentioned_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if set.len() >= 5000 {
            set.clear();
        }
        set.insert(self.marker(team_id, thread_ts));
    }

    fn register_bot_message_ts(&self, team_id: &str, ts: &str) {
        if ts.is_empty() {
            return;
        }
        let mut set = self
            .bot_message_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if set.len() >= 5000 {
            set.clear();
        }
        set.insert(self.marker(team_id, ts));
    }

    fn remembers_mentioned_thread(&self, team_id: &str, thread_ts: &str) -> bool {
        let set = self
            .mentioned_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.contains(&self.marker(team_id, thread_ts)) || set.contains(thread_ts)
    }

    fn register_delivered_thread(&self, thread_ts: &str, team_id: &str) {
        if thread_ts.is_empty() {
            return;
        }
        let mut set = self
            .delivered_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if set.len() >= 5000 {
            set.clear();
        }
        set.insert(self.marker(team_id, thread_ts));
    }

    fn remembers_delivered_thread(&self, team_id: &str, thread_ts: &str) -> bool {
        let set = self
            .delivered_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.contains(&self.marker(team_id, thread_ts)) || set.contains(thread_ts)
    }

    fn remembers_bot_ts(&self, team_id: &str, ts: &str) -> bool {
        let set = self
            .bot_message_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.contains(&self.marker(team_id, ts)) || set.contains(ts)
    }

    fn reply_in_thread(&self) -> bool {
        match self.extra.get("reply_in_thread") {
            Some(value) => truthy(Some(value)),
            None => true,
        }
    }

    fn dm_top_level_threads(&self) -> bool {
        match self.extra.get("dm_top_level_threads_as_sessions") {
            Some(value) => truthy(Some(value)),
            None => true,
        }
    }

    fn mention_patterns(&self) -> Vec<Regex> {
        let mut cache = self
            .mention_patterns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(patterns) = cache.as_ref() {
            return patterns.clone();
        }
        let raw = match self.extra.get("mention_patterns") {
            Some(Value::String(text)) => vec![text.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(_) => Vec::new(),
            None => {
                let env = self.env("SLACK_MENTION_PATTERNS").unwrap_or_default();
                if env.trim().is_empty() {
                    Vec::new()
                } else if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&env) {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                } else {
                    env.replace('\n', ",")
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect()
                }
            }
        };
        let mut compiled = Vec::new();
        for pattern in raw {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                continue;
            }
            match Regex::new(&format!("(?i){pattern}")) {
                Ok(regex) => compiled.push(regex),
                Err(error) => eprintln!("[slack] Invalid mention pattern {pattern:?}: {error}"),
            }
        }
        *cache = Some(compiled.clone());
        compiled
    }

    fn matches_mention_pattern(&self, text: &str) -> bool {
        !text.is_empty()
            && self
                .mention_patterns()
                .iter()
                .any(|regex| regex.is_match(text))
    }

    async fn call_api(
        &self,
        method: &str,
        token: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let effective_token = if token == self.bot_token.as_str() {
            let channel = body
                .get("channel")
                .and_then(Value::as_str)
                .or_else(|| body.get("channel_id").and_then(Value::as_str));
            match channel {
                Some(channel) => self.token_for_channel(channel),
                None => self.token_for_team(None),
            }
        } else {
            token.to_owned()
        };
        let url = format!("{}/{method}", self.api_base);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {effective_token}"))
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| ApiError {
                status: None,
                code: None,
                description: redact(&error.to_string(), &self.secrets()),
                retry_after: None,
            })?;
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers());
        let text = response.text().await.map_err(|error| ApiError {
            status: Some(status),
            code: None,
            description: redact(&error.to_string(), &self.secrets()),
            retry_after,
        })?;
        let payload: Value = serde_json::from_str(&text).map_err(|error| ApiError {
            status: Some(status),
            code: None,
            description: redact(
                &format!(
                    "invalid JSON response: {error}: {}",
                    text.chars().take(8192).collect::<String>()
                ),
                &self.secrets(),
            ),
            retry_after,
        })?;
        if payload.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(payload);
        }
        let code = payload
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let description = code.clone().unwrap_or_else(|| format!("HTTP {status}"));
        // Slack reports HTTP 200 with ok=false; still remember a non-2xx status if present.
        let status = (status >= 400).then_some(status);
        Err(ApiError {
            status,
            code,
            description,
            retry_after,
        })
    }

    async fn authenticate_token(&self, token: &str) -> Result<BotInfo, ApiError> {
        let payload = self
            .call_api("auth.test", token, &json!({}), Duration::from_secs(30))
            .await?;
        Ok(BotInfo {
            user_id: id_text(payload.get("user_id")),
            bot_id: id_text(payload.get("bot_id")),
            team_id: id_text(payload.get("team_id")),
            user: id_text(payload.get("user")),
            team: id_text(payload.get("team")),
        })
    }

    async fn open_socket_url(&self) -> Result<String, ApiError> {
        let payload = self
            .call_api(
                "apps.connections.open",
                &self.app_token,
                &json!({}),
                Duration::from_secs(30),
            )
            .await?;
        payload
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .map(|url| url.trim().to_owned())
            .ok_or_else(|| ApiError {
                status: None,
                code: Some("no_socket_url".to_owned()),
                description: "apps.connections.open returned no url".to_owned(),
                retry_after: None,
            })
    }

    async fn resolve_user(&self, user_id: &str, team_id: &str) -> (String, bool) {
        if user_id.is_empty() {
            return (String::new(), false);
        }
        let key = format!("{team_id}:{user_id}");
        if let Some(hit) = self
            .user_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return hit;
        }
        let mut name = user_id.to_owned();
        let mut is_bot = false;
        let token = self.token_for_team(Some(team_id));
        match self
            .call_api(
                "users.info",
                &token,
                &json!({"user": user_id}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => {
                let user = payload.get("user").cloned().unwrap_or(Value::Null);
                let profile = user.get("profile").cloned().unwrap_or(Value::Null);
                is_bot = user.get("is_bot").and_then(Value::as_bool) == Some(true)
                    || user.get("is_workflow_bot").and_then(Value::as_bool) == Some(true)
                    || profile
                        .get("bot_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty());
                let pick = [
                    profile.get("display_name"),
                    profile.get("real_name"),
                    user.get("real_name"),
                    user.get("name"),
                ]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|value| !value.is_empty());
                if let Some(found) = pick {
                    name = found.to_owned();
                }
            }
            Err(error) => {
                eprintln!(
                    "[slack] users.info failed for {user_id}: {}",
                    redact(&error.to_string(), &self.secrets())
                );
            }
        }
        let result = (name, is_bot);
        let mut cache = self
            .user_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= CACHE_MAX && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, result.clone());
        result
    }

    async fn resolve_channel_name(&self, channel_id: &str, team_id: &str) -> String {
        if channel_id.is_empty() {
            return String::new();
        }
        let key = format!("{team_id}:{channel_id}");
        if let Some(hit) = self
            .channel_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return hit;
        }
        let mut name = channel_id.to_owned();
        let token = self.token_for_team(Some(team_id));
        match self
            .call_api(
                "conversations.info",
                &token,
                &json!({"channel": channel_id}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => {
                let channel = payload.get("channel").cloned().unwrap_or(Value::Null);
                if channel.get("is_im").and_then(Value::as_bool) == Some(true) {
                    if let Some(peer) = id_text(channel.get("user")) {
                        let (peer_name, _) = self.resolve_user(&peer, team_id).await;
                        if !peer_name.is_empty() {
                            name = peer_name;
                        }
                    }
                } else if let Some(found) = channel
                    .get("name")
                    .or_else(|| channel.get("name_normalized"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    name = found.to_owned();
                }
            }
            Err(error) => {
                eprintln!(
                    "[slack] conversations.info failed for {channel_id}: {}",
                    redact(&error.to_string(), &self.secrets())
                );
            }
        }
        let mut cache = self
            .channel_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= CACHE_MAX && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, name.clone());
        name
    }

    /// Resolve `user_name:<handle>` (via paginated `users.list`, stable handle match only) or a
    /// `user:`/bare `U...`/`W...` target to a Slack `D...` DM conversation id.
    async fn resolve_dm_target(
        &self,
        chat_id: &str,
        team_setting: Option<&str>,
    ) -> Result<String, String> {
        let user_id = if let Some(handle) = chat_id
            .strip_prefix("user_name:")
            .or_else(|| chat_id.trim().strip_prefix('@'))
        {
            self.resolve_user_id_by_name(handle, team_setting).await?
        } else if let Some(user) = chat_id.strip_prefix("user:") {
            user.trim().to_owned()
        } else if chat_id.starts_with('U') || chat_id.starts_with('W') {
            chat_id.trim().to_owned()
        } else {
            return Ok(chat_id.to_owned());
        };
        if user_id.is_empty() {
            return Err("Slack user target is missing a user id".to_owned());
        }
        let team_id = team_setting
            .filter(|team| !team.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.channel_teams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(chat_id)
                    .cloned()
            })
            .or_else(|| {
                self.channel_teams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&user_id)
                    .cloned()
            })
            .or_else(|| self.bot_team_id())
            .unwrap_or_default();
        let cache_key = format!("{team_id}:{user_id}");
        if let Some(hit) = self
            .dm_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&cache_key)
            .cloned()
        {
            return Ok(hit);
        }
        let token = self.token_for_team(Some(&team_id));
        match self
            .call_api(
                "conversations.open",
                &token,
                &json!({"users": user_id}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => {
                let dm_id = payload
                    .get("channel")
                    .and_then(|channel| channel.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                match dm_id {
                    Some(dm_id) => {
                        let mut cache = self
                            .dm_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if cache.len() >= CACHE_MAX && !cache.contains_key(&cache_key) {
                            cache.clear();
                        }
                        cache.insert(cache_key, dm_id.clone());
                        Ok(dm_id)
                    }
                    None => {
                        Err("Slack conversations.open did not return a DM channel ID".to_owned())
                    }
                }
            }
            Err(error) => {
                let code = error
                    .code
                    .clone()
                    .unwrap_or_else(|| redact(&error.to_string(), &self.secrets()));
                Err(format!(
                    "Slack conversations.open error: {code}. Check bot permissions (im:write)."
                ))
            }
        }
    }

    /// Resolve a Slack username (`@handle` / `user_name:<handle>`) to a user id through paginated
    /// `users.list`. Only the stable handle (`member.name`) matches; display/real names are
    /// mutable and non-unique. Missing or ambiguous handles are errors.
    async fn resolve_user_id_by_name(
        &self,
        handle: &str,
        team_setting: Option<&str>,
    ) -> Result<String, String> {
        let display = handle.trim().trim_start_matches('@').to_owned();
        let query = display.to_ascii_lowercase();
        if query.is_empty() {
            return Err(
                "Could not resolve Slack user '@'. Use a Slack user ID instead.".to_owned(),
            );
        }
        let token = self.token_for_team(team_setting);
        let mut matches: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        for _page in 0..20 {
            let mut body = json!({"limit": 200});
            if let Some(cursor) = &cursor {
                body["cursor"] = Value::String(cursor.clone());
            }
            let payload = match self
                .call_api("users.list", &token, &body, Duration::from_secs(15))
                .await
            {
                Ok(payload) => payload,
                Err(error) => {
                    let code = error
                        .code
                        .clone()
                        .unwrap_or_else(|| redact(&error.to_string(), &self.secrets()));
                    return Err(format!("Slack users.list error: {code}"));
                }
            };
            for member in payload
                .get("members")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if member
                    .get("deleted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || member
                        .get("is_bot")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    continue;
                }
                let name = member
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| name.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if name != query {
                    continue;
                }
                if let Some(id) = member
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    && !matches.iter().any(|existing| existing == id)
                {
                    matches.push(id.to_owned());
                }
            }
            cursor = payload
                .get("response_metadata")
                .and_then(|metadata| metadata.get("next_cursor"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|cursor| !cursor.is_empty());
            if cursor.is_none() {
                break;
            }
        }
        if matches.is_empty() {
            return Err(format!("Could not resolve Slack user '@{display}'."));
        }
        if matches.len() > 1 {
            return Err(format!(
                "Slack user '@{display}' matched multiple Slack users. Use a Slack user ID instead."
            ));
        }
        Ok(matches.remove(0))
    }

    async fn dm_target(&self, chat_id: &str, team_setting: Option<&str>) -> String {
        match self.resolve_dm_target(chat_id, team_setting).await {
            Ok(resolved) => resolved,
            Err(error) => {
                eprintln!("[slack] {}", redact(&error, &self.secrets()));
                chat_id.to_owned()
            }
        }
    }

    async fn fetch_thread_parent(
        &self,
        channel_id: &str,
        thread_ts: &str,
        team_id: &str,
    ) -> Option<(String, String)> {
        let key = format!("{team_id}:{channel_id}:{thread_ts}");
        if let Some(cached) = self
            .thread_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&Self::thread_cache_key(team_id, channel_id, thread_ts))
            .cloned()
        {
            return Some((cached.parent_user_id, cached.parent_text));
        }
        if let Some(hit) = self
            .parent_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return Some(hit);
        }
        let token = self.token_for_team(Some(team_id));
        let payload = match self
            .call_api(
                "conversations.replies",
                &token,
                &json!({"channel": channel_id, "ts": thread_ts, "limit": 1}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => payload,
            Err(_) => return None,
        };
        let message = payload
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|messages| {
                messages
                    .iter()
                    .find(|message| message.get("ts").and_then(Value::as_str) == Some(thread_ts))
                    .or_else(|| messages.first())
            })?;
        let parent_user = message
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parent_text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let value = (parent_user, parent_text);
        let mut cache = self
            .parent_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(key, value.clone());
        Some(value)
    }

    fn resolve_team_id(&self, event: &Value, payload: &Value) -> String {
        let workspace_teams = self.workspace_team_ids();
        // Single authenticated workspace: the install workspace wins, as upstream's single-install
        // resolver does (foreign Slack Connect fields must not scope sessions).
        if workspace_teams.len() <= 1
            && let Some(team_id) = self.bot_team_id()
        {
            return team_id;
        }
        let mut candidates = Vec::new();
        if let Some(authorization) = payload
            .get("authorizations")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            && let Some(team_id) = authorization.get("team_id").and_then(Value::as_str)
        {
            candidates.push(team_id.to_owned());
        }
        for source in [payload, event] {
            for key in ["team_id", "team"] {
                if let Some(value) = source.get(key) {
                    if let Some(team_id) = value.as_str().filter(|id| !id.is_empty()) {
                        candidates.push(team_id.to_owned());
                        break;
                    }
                    if let Some(team_id) = value
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    {
                        candidates.push(team_id.to_owned());
                        break;
                    }
                }
            }
        }
        if !workspace_teams.is_empty() {
            for candidate in &candidates {
                if workspace_teams.contains(candidate) {
                    return candidate.clone();
                }
            }
            if workspace_teams.len() == 1 {
                return workspace_teams.into_iter().next().unwrap_or_default();
            }
            // Authenticated multi-workspace install with no matching field: never adopt a
            // foreign workspace id into a session key.
            return String::new();
        }
        candidates.into_iter().next().unwrap_or_default()
    }

    async fn should_wake_on_unmentioned(
        &self,
        event_thread_ts: Option<&str>,
        channel_id: &str,
        team_id: &str,
        is_thread_reply: bool,
        bot_uid: Option<&str>,
    ) -> bool {
        let Some(thread_ts) = event_thread_ts.filter(|ts| !ts.is_empty()) else {
            return false;
        };
        if is_thread_reply && self.remembers_bot_ts(team_id, thread_ts) {
            return true;
        }
        if self.remembers_mentioned_thread(team_id, thread_ts) {
            return true;
        }
        if is_thread_reply && self.remembers_delivered_thread(team_id, thread_ts) {
            return true;
        }
        if is_thread_reply {
            if let Some((parent_user, _)) = self
                .fetch_thread_parent(channel_id, thread_ts, team_id)
                .await
                && let Some(bot_uid) = bot_uid
                && parent_user == bot_uid
            {
                return true;
            }
            if let Some(bot_uid) = bot_uid
                && let Some((_, parent_text)) = self
                    .fetch_thread_parent(channel_id, thread_ts, team_id)
                    .await
                && parent_text.contains(&format!("<@{bot_uid}>"))
            {
                if !self.flag("strict_mention", "SLACK_STRICT_MENTION", false)
                    && !self.flag(
                        "thread_require_mention",
                        "SLACK_THREAD_REQUIRE_MENTION",
                        false,
                    )
                {
                    self.register_mentioned_thread(thread_ts, team_id);
                }
                return true;
            }
        }
        false
    }

    async fn channel_gate_allows(&self, gate: ChannelGate<'_>) -> bool {
        let ChannelGate {
            channel_id,
            routing_text,
            bot_uid,
            is_mentioned,
            is_thread_reply,
            event_thread_ts,
            team_id,
        } = gate;
        let allowed = channel_set(
            &self.extra,
            &self.env,
            "allowed_channels",
            "SLACK_ALLOWED_CHANNELS",
            false,
        );
        if !allowed.is_empty() && !allowed.contains(channel_id) {
            return false;
        }
        let self_uids: HashSet<&str> = bot_uid.into_iter().collect();
        if self.flag(
            "ignore_other_user_mentions",
            "SLACK_IGNORE_OTHER_USER_MENTIONS",
            false,
        ) && !is_mentioned
            && !message_mentions_self(routing_text, &self_uids)
            && addressed_to_other_user(routing_text, &self_uids)
        {
            return false;
        }
        let thread_gated = self.flag(
            "thread_require_mention",
            "SLACK_THREAD_REQUIRE_MENTION",
            false,
        ) && is_thread_reply
            && !is_mentioned;
        let require_mention_channels = channel_set(
            &self.extra,
            &self.env,
            "require_mention_channels",
            "SLACK_REQUIRE_MENTION_CHANNELS",
            false,
        );
        let free_response = channel_set(
            &self.extra,
            &self.env,
            "free_response_channels",
            "SLACK_FREE_RESPONSE_CHANNELS",
            true,
        );
        let free_channel = !require_mention_channels.contains(channel_id)
            && (free_response.contains(channel_id) || !require_mention(&self.extra, &self.env));
        if !free_channel
            && self.flag("strict_mention", "SLACK_STRICT_MENTION", false)
            && !is_mentioned
        {
            return false;
        }
        if thread_gated {
            return false;
        }
        if free_channel {
            return true;
        }
        if !is_mentioned {
            return self
                .should_wake_on_unmentioned(
                    event_thread_ts,
                    channel_id,
                    team_id,
                    is_thread_reply,
                    bot_uid,
                )
                .await;
        }
        true
    }

    fn session_thread_ts(
        &self,
        ts: &str,
        is_dm: bool,
        event_thread_ts: Option<&str>,
    ) -> Option<String> {
        if ts.is_empty() && event_thread_ts.is_none() {
            return None;
        }
        if is_dm {
            let thread = event_thread_ts
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if let Some(thread) = thread {
                return Some(thread);
            }
            if self.dm_top_level_threads() && !ts.is_empty() {
                return Some(ts.to_owned());
            }
            return None;
        }
        if let Some(thread) = event_thread_ts.filter(|thread| *thread != ts && !thread.is_empty()) {
            return Some(thread.to_owned());
        }
        if self.reply_in_thread() && !ts.is_empty() {
            Some(ts.to_owned())
        } else {
            None
        }
    }

    fn assistant_titles_enabled(&self) -> bool {
        let configured = match self
            .env("SLACK_ASSISTANT_THREAD_TITLES")
            .filter(|value| !value.trim().is_empty())
        {
            Some(value) => Some(Value::String(value)),
            None => self.extra.get("assistant_thread_titles").cloned(),
        };
        match configured {
            Some(Value::String(text)) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            Some(value) => truthy(Some(&value)),
            None => true,
        }
    }

    fn assistant_thread_metadata(&self, event: &Value, team_id: &str) -> Option<Value> {
        let assistant = event.get("assistant_thread")?;
        let channel_id = assistant
            .get("channel_id")
            .and_then(Value::as_str)
            .or_else(|| event.get("channel").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        let thread_ts = assistant
            .get("thread_ts")
            .and_then(Value::as_str)
            .or_else(|| event.get("thread_ts").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        let user_id = assistant
            .get("user_id")
            .and_then(Value::as_str)
            .or_else(|| event.get("user").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        let context_channel_id = assistant
            .pointer("/context/channel_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if channel_id.is_empty() || thread_ts.is_empty() {
            return None;
        }
        Some(json!({
            "channel_id": channel_id,
            "thread_ts": thread_ts,
            "user_id": user_id,
            "team_id": team_id,
            "context_channel_id": context_channel_id,
        }))
    }

    fn cache_assistant_thread(&self, metadata: &Value) {
        let Some(channel_id) = metadata.get("channel_id").and_then(Value::as_str) else {
            return;
        };
        let Some(thread_ts) = metadata.get("thread_ts").and_then(Value::as_str) else {
            return;
        };
        let team_id = metadata
            .get("team_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let key = format!("{team_id}:{channel_id}:{thread_ts}");
        let mut cache = self
            .assistant_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= CACHE_MAX && !cache.contains_key(&key) {
            cache.clear();
        }
        let existing = cache.get(&key).cloned().unwrap_or_else(|| json!({}));
        let mut merged = existing.as_object().cloned().unwrap_or_default();
        if let Some(fields) = metadata.as_object() {
            for (field, value) in fields {
                if !value.is_null() && value.as_str() != Some("") {
                    merged.insert(field.clone(), value.clone());
                }
            }
        }
        cache.insert(key, Value::Object(merged));
    }

    fn assistant_thread_for(
        &self,
        team_id: &str,
        channel_id: &str,
        ts: &str,
        event_thread_ts: Option<&str>,
        user_id: &str,
    ) -> Option<(String, String)> {
        let cache = self
            .assistant_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for metadata in cache.values() {
            if metadata.get("channel_id").and_then(Value::as_str) != Some(channel_id) {
                continue;
            }
            let stored_team = metadata
                .get("team_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !stored_team.is_empty() && !team_id.is_empty() && stored_team != team_id {
                continue;
            }
            let stored_thread = metadata
                .get("thread_ts")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stored_user = metadata
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !stored_user.is_empty() && stored_user != user_id {
                continue;
            }
            let matches_thread = event_thread_ts == Some(stored_thread)
                || ts == stored_thread
                || stored_thread.is_empty();
            if matches_thread {
                return Some((stored_thread.to_owned(), stored_user.to_owned()));
            }
        }
        None
    }

    fn assistant_suggested_prompts(&self) -> (String, Vec<Value>) {
        let raw = self.extra.get("suggested_prompts");
        let title = raw
            .and_then(Value::as_object)
            .and_then(|object| object.get("title"))
            .and_then(Value::as_str)
            .map(|text| text.trim().chars().take(75).collect::<String>())
            .unwrap_or_default();
        let rows = raw.and_then(Value::as_array).or_else(|| {
            raw.and_then(|value| value.get("prompts"))
                .and_then(Value::as_array)
        });
        let mut prompts = Vec::new();
        for row in rows.into_iter().flatten() {
            let Some(title) = row.get("title").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            let Some(message) = row.get("message").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if title.is_empty() || message.is_empty() {
                continue;
            }
            prompts.push(json!({
                "title": title.chars().take(75).collect::<String>(),
                "message": message,
            }));
            if prompts.len() >= 4 {
                break;
            }
        }
        (title, prompts)
    }

    async fn set_assistant_suggested_prompts(&self, channel_id: &str, thread_ts: &str) {
        let (title, prompts) = self.assistant_suggested_prompts();
        if channel_id.is_empty() || prompts.is_empty() {
            return;
        }
        let mut body = json!({"channel_id": channel_id, "prompts": prompts});
        if !title.is_empty() {
            body["title"] = json!(title);
        }
        if !thread_ts.is_empty() {
            body["thread_ts"] = json!(thread_ts);
        }
        if let Err(error) = self
            .call_api(
                "assistant.threads.setSuggestedPrompts",
                &self.bot_token,
                &body,
                Duration::from_secs(10),
            )
            .await
        {
            eprintln!(
                "[slack] assistant.threads.setSuggestedPrompts failed: {}",
                redact(&error.to_string(), &self.secrets())
            );
        }
    }

    async fn set_assistant_thread_title(
        &self,
        channel_id: &str,
        thread_ts: &str,
        title_source: &str,
        team_id: &str,
    ) {
        if !self.assistant_titles_enabled()
            || channel_id.is_empty()
            || thread_ts.is_empty()
            || title_source.trim().is_empty()
            || title_source.trim_start().starts_with('/')
        {
            return;
        }
        let key = format!("{team_id}:{channel_id}:{thread_ts}");
        {
            let titled = self
                .assistant_titled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if titled.contains(&key) {
                return;
            }
        }
        static SPACES: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\s+").expect("whitespace regex"));
        let collapsed = SPACES
            .replace_all(title_source.trim(), " ")
            .trim()
            .to_owned();
        let title = if collapsed.chars().count() > 80 {
            let mut shortened: String = collapsed.chars().take(77).collect();
            shortened.push_str("...");
            shortened
        } else {
            collapsed
        };
        if title.is_empty() {
            return;
        }
        let body = json!({
            "channel_id": channel_id,
            "thread_ts": thread_ts,
            "title": title,
        });
        match self
            .call_api(
                "assistant.threads.setTitle",
                &self.bot_token,
                &body,
                Duration::from_secs(10),
            )
            .await
        {
            Ok(_) => {
                let mut titled = self
                    .assistant_titled
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if titled.len() >= CACHE_MAX {
                    titled.clear();
                }
                titled.insert(key);
            }
            Err(error) => {
                eprintln!(
                    "[slack] assistant.threads.setTitle failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
            }
        }
    }

    async fn handle_assistant_thread_lifecycle(&self, event: &Value, payload: &Value) {
        let team_id = self.resolve_team_id(event, payload);
        let Some(metadata) = self.assistant_thread_metadata(event, &team_id) else {
            return;
        };
        self.cache_assistant_thread(&metadata);
        let channel_id = metadata
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let thread_ts = metadata
            .get("thread_ts")
            .and_then(Value::as_str)
            .unwrap_or("");
        self.set_assistant_suggested_prompts(channel_id, thread_ts)
            .await;
    }

    async fn handle_event_payload(&self, payload: &Value, inbound: &InboundSender) -> bool {
        let Some(raw_event) = payload.get("event") else {
            return true;
        };
        let Some(raw_type) = raw_event.get("type").and_then(Value::as_str) else {
            return true;
        };
        if matches!(raw_type, "reaction_added" | "reaction_removed") {
            return self
                .handle_reaction_event(raw_event, raw_type == "reaction_removed", inbound)
                .await;
        }
        if matches!(
            raw_type,
            "assistant_thread_started" | "assistant_thread_context_changed"
        ) {
            self.handle_assistant_thread_lifecycle(raw_event, payload)
                .await;
            return true;
        }
        if !matches!(raw_type, "message" | "app_mention") {
            return true;
        }
        let mut event = raw_event.clone();
        let mut changed_event_ts: Option<String> = None;
        if event.get("subtype").and_then(Value::as_str) == Some("message_changed") {
            let Some(updated) = event.get("message").filter(|message| message.is_object()) else {
                return true;
            };
            let original_ts = updated
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let edit_team_id = self.resolve_team_id(&event, payload);
            if self.is_processed(&edit_team_id, &original_ts) {
                return true;
            }
            let mut normalized = updated.clone();
            if let Some(object) = normalized.as_object_mut() {
                for key in ["channel", "channel_type", "team", "team_id"] {
                    let missing = object
                        .get(key)
                        .is_none_or(|value| value.is_null() || value.as_str() == Some(""));
                    if missing && let Some(value) = event.get(key).filter(|value| !value.is_null())
                    {
                        object.insert(key.to_owned(), value.clone());
                    }
                }
                object.entry("type").or_insert_with(|| json!(raw_type));
            }
            let edited_ts = updated
                .get("edited")
                .and_then(|edited| edited.get("ts"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let outer_ts = event.get("ts").and_then(Value::as_str).unwrap_or("");
            let event_ts = event
                .get("event_ts")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| (!edited_ts.is_empty()).then(|| edited_ts.to_owned()))
                .or_else(|| {
                    (!outer_ts.is_empty() && outer_ts != original_ts).then(|| outer_ts.to_owned())
                })
                .or_else(|| (!original_ts.is_empty()).then(|| format!("{original_ts}:changed")));
            changed_event_ts = event_ts;
            event = normalized;
        }
        let team_id = self.resolve_team_id(&event, payload);
        if let Some(channel_id) = event.get("channel").and_then(Value::as_str) {
            self.remember_channel_team(channel_id, &team_id);
        }
        let event_ts = changed_event_ts
            .or_else(|| event.get("ts").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        if !event_ts.is_empty() {
            let key = self.marker(&team_id, &event_ts);
            if self.dedup_duplicate(&key) {
                return true;
            }
        }
        let channel_id = event
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if channel_id.is_empty() {
            return true;
        }
        if self.is_ignored_channel(&channel_id) {
            return true;
        }
        let channel_type = resolved_channel_type(
            &channel_id,
            event.get("channel_type").and_then(Value::as_str),
        );
        let is_dm = channel_type == "im" || channel_type == "mpim";
        let is_one_to_one_dm = channel_type == "im";
        if is_dm {
            let author_team = event
                .get("user_team")
                .and_then(Value::as_str)
                .or_else(|| event.get("team").and_then(Value::as_str))
                .filter(|team| team.starts_with('T'));
            if let Some(author_team) = author_team
                && !team_id.is_empty()
                && author_team != team_id
            {
                eprintln!(
                    "[slack] Ignoring DM from external-org user {} (team {author_team}) in {channel_id}",
                    event.get("user").and_then(Value::as_str).unwrap_or("")
                );
                return true;
            }
        }
        let user_id = event
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let ts = event
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut sender_is_bot = self.event_declares_bot_sender(&event);
        if !sender_is_bot && !user_id.is_empty() && event.get("client_msg_id").is_none() {
            let (_, is_bot) = self.resolve_user(&user_id, &team_id).await;
            sender_is_bot = is_bot;
        }
        let workspace_bot_uid = self.bot_user_id_for(&team_id);
        if sender_is_bot {
            let allow = self.allow_bots();
            match allow.as_str() {
                "none" => return true,
                "mentions" => {
                    let routing = mention_detection_text(&event);
                    if let Some(bot_uid) = workspace_bot_uid.as_deref()
                        && !routing.contains(&format!("<@{bot_uid}>"))
                    {
                        return true;
                    }
                }
                _ => {}
            }
            if let Some(bot_uid) = workspace_bot_uid.as_deref()
                && user_id == bot_uid
            {
                return true;
            }
        }
        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
        if !matches!(
            subtype,
            "" | "file_share"
                | "thread_broadcast"
                | "me_message"
                | "bot_message"
                | "document_mention"
        ) {
            return true;
        }
        if is_dm && self.flag("disable_dms", "SLACK_DISABLE_DMS", true) {
            return true;
        }
        let mut raw_text = event
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if raw_text.is_empty() {
            raw_text = extract_blocks_text(&event);
        }
        let bot_uid = workspace_bot_uid;
        let routing_text = mention_detection_text(&event);
        let force_process = event
            .get("_hermes_force_process")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_mentioned = force_process
            || bot_uid
                .as_ref()
                .is_some_and(|uid| routing_text.contains(&format!("<@{uid}>")))
            || self.matches_mention_pattern(&routing_text);
        let event_thread_ts = event
            .get("thread_ts")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let is_thread_reply = event_thread_ts
            .as_deref()
            .is_some_and(|thread| thread != ts);
        if event.get("assistant_thread").is_some()
            && let Some(metadata) = self.assistant_thread_metadata(&event, &team_id)
        {
            self.cache_assistant_thread(&metadata);
        }
        if let Some((assistant_thread_ts, _)) = self.assistant_thread_for(
            &team_id,
            &channel_id,
            &ts,
            event_thread_ts.as_deref(),
            &user_id,
        ) {
            self.set_assistant_thread_title(&channel_id, &assistant_thread_ts, &raw_text, &team_id)
                .await;
        }
        if !is_one_to_one_dm
            && bot_uid.is_some()
            && !self
                .channel_gate_allows(ChannelGate {
                    channel_id: &channel_id,
                    routing_text: &routing_text,
                    bot_uid: bot_uid.as_deref(),
                    is_mentioned,
                    is_thread_reply,
                    event_thread_ts: event_thread_ts.as_deref(),
                    team_id: &team_id,
                })
                .await
        {
            return true;
        }
        let session_thread_ts = self.session_thread_ts(&ts, is_dm, event_thread_ts.as_deref());
        // Claim the message ts before enrichment so an edit/unfurl cannot create a second turn.
        self.remember_processed(&team_id, &ts);
        let original_raw = raw_text.clone();
        let mut command_probe = rewrite_known_bang_command(original_raw.trim_start());
        let mut original_text = if command_probe != original_raw.trim_start() {
            command_probe.clone()
        } else {
            original_raw
        };
        let mut is_command_text = command_probe.starts_with('/');
        let mut text = original_text.clone();
        if is_mentioned && let Some(uid) = bot_uid.as_deref() {
            let mention = format!("<@{uid}>");
            text = text.replace(&mention, "").trim().to_owned();
            let mention_stripped = original_text.replace(&mention, "").trim().to_owned();
            let command_text = if mention_stripped.starts_with('/') {
                mention_stripped
            } else {
                rewrite_known_bang_command(&mention_stripped)
            };
            if command_text.starts_with('/') {
                original_text = command_text.clone();
                text = command_text.clone();
                command_probe = command_text;
                is_command_text = true;
            }
            if let Some(thread_ts) = session_thread_ts.as_deref()
                && !self.flag("strict_mention", "SLACK_STRICT_MENTION", false)
                && !self.flag(
                    "thread_require_mention",
                    "SLACK_THREAD_REQUIRE_MENTION",
                    false,
                )
            {
                self.register_mentioned_thread(thread_ts, &team_id);
            }
        }
        let _ = original_text;
        let mut final_text = if is_command_text { command_probe } else { text };
        final_text = self.humanize_user_mentions(&final_text, &team_id).await;
        if event.get("attachments").is_some() {
            let own_ids = self.own_bot_user_ids();
            final_text = append_forwards(&final_text, event.get("attachments"), &own_ids);
        }
        let chat_type_label = if is_dm { "dm" } else { "group" };
        let (thread_context, root_media) = if let Some(thread_ts) = event_thread_ts.as_deref() {
            self.hydrate_thread_context(
                &channel_id,
                thread_ts,
                &ts,
                &user_id,
                &team_id,
                is_thread_reply,
                is_mentioned,
                is_dm,
                chat_type_label,
            )
            .await
        } else {
            (None, Vec::new())
        };
        if let Some(context) = thread_context
            && !is_command_text
        {
            final_text = format!("{context}{final_text}");
        }
        let mut media_items = self.collect_inbound_media(&event, &mut final_text).await;
        media_items.extend(root_media);
        let (user_name, resolved_bot) = self.resolve_user(&user_id, &team_id).await;
        if resolved_bot {
            sender_is_bot = true;
        }
        let channel_name = self.resolve_channel_name(&channel_id, &team_id).await;
        let chat_type = chat_type_for(&channel_id, Some(&channel_type));
        let mut source = SessionSource::new(PlatformId::new("slack"), channel_id.clone());
        source.chat_name = Some(channel_name);
        source.chat_type = chat_type;
        source.user_id = (!user_id.is_empty()).then(|| user_id.clone());
        source.user_name = (!user_name.is_empty()).then_some(user_name);
        source.thread_id = session_thread_ts.clone();
        source.scope_id = (!team_id.is_empty()).then(|| team_id.clone());
        source.message_id = (!ts.is_empty()).then(|| ts.clone());
        source.is_bot = sender_is_bot;
        if (is_one_to_one_dm || is_mentioned) && self.slack_reactions_enabled() && !ts.is_empty() {
            let marker = self.marker(&team_id, &ts);
            let mut tracked = self
                .reacting_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if tracked.len() >= CACHE_MAX {
                tracked.clear();
            }
            tracked.insert(marker);
        }
        let mut msg = MessageEvent::text(source, final_text);
        msg.channel_prompt =
            crate::channel_config::resolve_channel_prompt(&self.extra, &channel_id, None);
        if is_command_text {
            msg.message_type = MessageType::Command;
        } else if let Some(first) = media_items.first() {
            msg.message_type = first.kind;
        }
        msg.media = media_items;
        msg.message_id = (!ts.is_empty()).then(|| ts.clone());
        msg.reply_to_message_id = session_thread_ts
            .clone()
            .filter(|thread| !ts.is_empty() && *thread != ts);
        msg.timestamp = ts.parse::<f64>().ok();
        if let Some(thread_ts) = session_thread_ts.as_deref()
            && !thread_ts.is_empty()
        {
            let mut map = self
                .last_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(self.marker(&team_id, &channel_id), thread_ts.to_owned());
            drop(map);
            self.register_delivered_thread(thread_ts, &team_id);
        }
        inbound.send(msg).await.is_ok()
    }

    fn reaction_triggers(&self) -> Option<HashSet<String>> {
        let raw = match self.extra.get("reaction_triggers") {
            Some(value) => Some(value.clone()),
            None => self.env("SLACK_REACTION_TRIGGERS").map(Value::String),
        }?;
        match raw {
            Value::Bool(false) | Value::Null => None,
            Value::Bool(true) => Some(HashSet::new()),
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|item| item.trim().trim_matches(':').to_owned())
                    .filter(|item| !item.is_empty())
                    .collect(),
            ),
            Value::String(text) => {
                let lower = text.trim().to_ascii_lowercase();
                if lower.is_empty() || matches!(lower.as_str(), "false" | "0" | "no" | "off") {
                    return None;
                }
                if matches!(lower.as_str(), "true" | "1" | "yes" | "on" | "all" | "*") {
                    return Some(HashSet::new());
                }
                Some(
                    text.split(|ch: char| ch == ',' || ch.is_whitespace())
                        .map(|item| item.trim().trim_matches(':').to_owned())
                        .filter(|item| !item.is_empty())
                        .collect(),
                )
            }
            _ => None,
        }
    }

    async fn handle_reaction_event(
        &self,
        event: &Value,
        removed: bool,
        inbound: &InboundSender,
    ) -> bool {
        let Some(triggers) = self.reaction_triggers() else {
            return true;
        };
        let item = event.get("item").cloned().unwrap_or(Value::Null);
        if item.get("type").and_then(Value::as_str) != Some("message") {
            return true;
        }
        let Some(channel_id) = item.get("channel").and_then(Value::as_str) else {
            return true;
        };
        let Some(message_ts) = item.get("ts").and_then(Value::as_str) else {
            return true;
        };
        let Some(user_id) = event.get("user").and_then(Value::as_str) else {
            return true;
        };
        let Some(reaction) = event.get("reaction").and_then(Value::as_str) else {
            return true;
        };
        let reaction_team_id = self.resolve_team_id(event, &Value::Null);
        if self.bot_user_id_for(&reaction_team_id).as_deref() == Some(user_id) {
            return true;
        }
        if !triggers.is_empty() && !triggers.contains(reaction.trim_matches(':')) {
            return true;
        }
        let explicit_allowlist = !triggers.is_empty();
        if !explicit_allowlist {
            let mut item_user = item
                .get("item_user")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if item_user.is_none() || item_user.as_deref() == Some("") {
                let team_id = self.resolve_team_id(event, &Value::Null);
                if let Some((parent_user, _)) = self
                    .fetch_thread_parent(channel_id, message_ts, &team_id)
                    .await
                {
                    let _ = team_id;
                    item_user = Some(parent_user);
                }
            }
            let bot = self.bot_user_id_for(&reaction_team_id);
            if let Some(item_user) = item_user
                && !item_user.is_empty()
                && Some(item_user.as_str()) != bot.as_deref()
            {
                return true;
            }
        }
        let action = if removed { "removed" } else { "added" };
        let target_raw = self
            .extra
            .get("reaction_trigger_target")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.env("SLACK_REACTION_TRIGGER_TARGET"))
            .unwrap_or_default();
        let target_raw = target_raw.trim();
        let target_channel = if target_raw.is_empty() {
            None
        } else {
            let mut parts = target_raw.splitn(2, ':');
            Some((
                parts.next().unwrap_or("").to_owned(),
                parts.next().unwrap_or("").to_owned(),
            ))
        };
        let (channel, thread_ts) = match target_channel {
            Some((target, thread)) if !target.is_empty() => (
                target.clone(),
                if thread.is_empty() {
                    None
                } else {
                    Some(thread)
                },
            ),
            _ => (channel_id.to_owned(), Some(message_ts.to_owned())),
        };
        let ts = event
            .get("event_ts")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("reaction-{message_ts}-{reaction}-{user_id}"));
        let mut synthetic = json!({
            "type": "message",
            "user": user_id,
            "text": format!("reaction:{action}:{}", reaction.trim_matches(':')),
            "channel": channel,
            "channel_type": if channel.starts_with('D') { "im" } else { "channel" },
            "ts": ts,
            "subtype": "",
            "_hermes_force_process": true,
        });
        if let Some(thread) = thread_ts {
            synthetic["thread_ts"] = json!(thread);
        }
        let payload = json!({"event": synthetic});
        Box::pin(self.handle_event_payload(&payload, inbound)).await
    }

    fn slack_reactions_enabled(&self) -> bool {
        match self.extra.get("reactions") {
            Some(value) => match value {
                Value::Bool(flag) => *flag,
                Value::String(text) => !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "off"
                ),
                value => truthy(Some(value)),
            },
            None => self
                .env("SLACK_REACTIONS")
                .or_else(|| hermes_config::credentials::get("SLACK_REACTIONS"))
                .map(|text| {
                    !matches!(
                        text.trim().to_ascii_lowercase().as_str(),
                        "false" | "0" | "no" | "off"
                    )
                })
                .unwrap_or(true),
        }
    }

    async fn reacting_target(&self, event: &MessageEvent) -> Option<(String, String)> {
        if !self.slack_reactions_enabled() {
            return None;
        }
        let ts = event.message_id.clone()?;
        let team_id = event
            .source
            .scope_id
            .clone()
            .unwrap_or_else(|| self.bot_team_id().unwrap_or_default());
        let marker = self.marker(&team_id, &ts);
        let tracked = self
            .reacting_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracked
            .contains(&marker)
            .then_some((event.source.chat_id.clone(), ts))
    }

    async fn react_named(
        &self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> bool {
        let method = if remove {
            "reactions.remove"
        } else {
            "reactions.add"
        };
        self.call_api(
            method,
            &self.bot_token,
            &json!({
                "channel": chat_id,
                "timestamp": message_id,
                "name": emoji.trim_matches(':'),
            }),
            Duration::from_secs(15),
        )
        .await
        .is_ok()
    }

    async fn humanize_user_mentions(&self, text: &str, team_id: &str) -> String {
        if !text.contains("<@") {
            return text.to_owned();
        }
        let re = Regex::new(r"<@([A-Z0-9]+)(?:\|[^>]*)?>").expect("mention pattern");
        let mut uids: Vec<String> = Vec::new();
        for capture in re.captures_iter(text) {
            if let Some(uid) = capture.get(1) {
                let uid = uid.as_str().to_owned();
                if !uids.contains(&uid) {
                    uids.push(uid);
                }
            }
        }
        let mut out = text.to_owned();
        for uid in uids {
            let (name, _) = self.resolve_user(&uid, team_id).await;
            let display = if name.trim().is_empty() {
                uid.clone()
            } else {
                name.trim().to_owned()
            };
            let pattern = Regex::new(&format!(r"<@{}(?:\|[^>]*)?>", regex::escape(&uid)))
                .expect("mention replace pattern");
            out = pattern
                .replace_all(&out, format!("@{display}").as_str())
                .into_owned();
        }
        out
    }

    fn extra_flag(&self, key: &str, default: bool) -> bool {
        match self.extra.get(key) {
            None => default,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Some(value) => truthy(Some(value)),
        }
    }

    /// Upstream `_maybe_blocks`: Block Kit payload for a completed message, opt-in only.
    fn maybe_blocks(&self, content: &str) -> Option<Vec<Value>> {
        let append_feedback = |mut blocks: Vec<Value>| -> Vec<Value> {
            if self.extra_flag("feedback_buttons", false) && blocks.len() < MAX_BLOCKS {
                blocks.push(feedback_block());
            }
            blocks
        };
        if self.extra_flag("markdown_blocks", false)
            && let Some(blocks) = markdown_block_payload(content)
        {
            return sanitize_blocks(Some(append_feedback(blocks)));
        }
        if !self.extra_flag("rich_blocks", false) {
            return None;
        }
        let blocks = render_blocks(content, Some(&format_message))?;
        sanitize_blocks(Some(append_feedback(blocks)))
    }

    fn is_block_rejection(error: &ApiError) -> bool {
        if matches!(
            error.code.as_deref(),
            Some("invalid_blocks" | "msg_too_long" | "too_many_blocks")
        ) {
            return true;
        }
        matches!(
            error.kind(),
            SendErrorKind::BadFormat | SendErrorKind::TooLong
        ) && error.code.as_deref().is_some_and(|code| {
            matches!(code, "invalid_blocks" | "msg_too_long" | "too_many_blocks")
        })
    }

    async fn post_message_body(&self, body: &Value) -> Result<Value, ApiError> {
        match self
            .call_api(
                "chat.postMessage",
                &self.bot_token,
                body,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(payload) => Ok(payload),
            Err(error) if body.get("blocks").is_some() && Self::is_block_rejection(&error) => {
                let mut retry = body.clone();
                if let Some(object) = retry.as_object_mut() {
                    object.remove("blocks");
                }
                self.call_api(
                    "chat.postMessage",
                    &self.bot_token,
                    &retry,
                    Duration::from_secs(30),
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    fn strip_stream_cursor(text: &str) -> String {
        let stripped = text.trim_end();
        if let Some(glyph) = STREAM_CURSOR_GLYPHS
            .iter()
            .find(|glyph| stripped.ends_with(**glyph))
        {
            return stripped[..stripped.len() - glyph.len()]
                .trim_end()
                .to_owned();
        }
        text.to_owned()
    }

    fn metadata_team_id(&self, metadata: Option<&Value>) -> String {
        fn first_team(value: &Value) -> Option<String> {
            for key in [
                "scope_id",
                "slack_team_id",
                "team_id",
                "team",
                "guild_id",
                "workspace_id",
            ] {
                if let Some(found) = value.get(key) {
                    match found {
                        Value::String(text) if !text.trim().is_empty() => {
                            return Some(text.trim().to_owned());
                        }
                        Value::Number(number) => return Some(number.to_string()),
                        _ => {}
                    }
                }
            }
            None
        }
        metadata
            .and_then(|value| {
                first_team(value).or_else(|| {
                    value
                        .get("source")
                        .filter(|source| source.is_object())
                        .and_then(first_team)
                })
            })
            .or_else(|| self.bot_team_id())
            .unwrap_or_default()
    }

    fn stream_key(
        &self,
        chat_id: &str,
        metadata: Option<&Value>,
    ) -> Option<(String, String, String)> {
        let thread_ts = Self::resolve_thread_ts(None, metadata)?;
        if thread_ts.is_empty() {
            return None;
        }
        Some((
            self.metadata_team_id(metadata),
            chat_id.to_owned(),
            thread_ts,
        ))
    }

    fn mrkdwn_insensitive(text: &str) -> String {
        let stripped: String = text
            .chars()
            .filter(|ch| !matches!(ch, '*' | '_' | '~'))
            .collect();
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn stream_relation(sent: &str, text: &str) -> (&'static str, String) {
        let core = sent.trim();
        if core.is_empty() {
            return ("unrelated", String::new());
        }
        if let Some(delta) = text.strip_prefix(sent) {
            return (
                if delta.is_empty() { "equal" } else { "extends" },
                delta.to_owned(),
            );
        }
        let lead = text.len() - text.trim_start().len();
        if let Some(rest) = text[lead..].strip_prefix(core) {
            return (
                if rest.trim().is_empty() {
                    "equal"
                } else {
                    "extends"
                },
                rest.to_owned(),
            );
        }
        ("unrelated", String::new())
    }

    /// Back a continuation cut up to the previous word boundary (upstream `_prose_resume_point`).
    /// Streaming frames land mid-word; resuming from the exact cut splits the last word across two
    /// messages. If the cut sits inside a word, back up to after the last space/newline; when the
    /// preview is a fragment of the first word and the word ends later, return 0 (full resend).
    fn prose_resume_point(final_text: &str, cut: usize) -> usize {
        let chars: Vec<char> = final_text.chars().collect();
        let cut = cut.min(chars.len());
        if cut == 0 || cut >= chars.len() {
            return cut;
        }
        if chars[cut].is_whitespace() || chars[cut - 1].is_whitespace() {
            return cut;
        }
        if let Some(boundary) = chars[..cut]
            .iter()
            .rposition(|ch| *ch == ' ' || *ch == '\n')
        {
            return boundary + 1;
        }
        if chars[cut..].iter().any(|ch| ch.is_whitespace()) {
            0
        } else {
            cut
        }
    }

    fn stream_unsupported(&self, error: &ApiError) -> bool {
        let text = format!(
            "{} {}",
            error.code.as_deref().unwrap_or(""),
            error.description
        )
        .to_ascii_lowercase();
        NATIVE_STREAM_UNSUPPORTED_MARKERS
            .iter()
            .any(|marker| text.contains(marker))
    }

    async fn seal_stream(
        &self,
        key: &(String, String, String),
        stream: &ActiveStream,
        delta: Option<&str>,
    ) -> bool {
        let channel = key.1.as_str();
        let mut body = json!({"channel": channel, "ts": stream.ts});
        if let Some(delta) = delta.filter(|delta| !delta.trim().is_empty()) {
            body["markdown_text"] = json!(delta);
        }
        self.call_api(
            "chat.stopStream",
            &self.bot_token,
            &body,
            Duration::from_secs(30),
        )
        .await
        .is_ok()
    }

    async fn seal_all_streams(&self) {
        let streams: Vec<_> = {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.drain().collect()
        };
        for (key, stream) in streams {
            let _ = self.seal_stream(&key, &stream, None).await;
        }
    }

    async fn seal_stale_streams(&self) {
        let stale: Vec<_> = {
            let mut active = self
                .active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cutoff = Instant::now().checked_sub(STREAM_MAX_AGE);
            let keys: Vec<_> = active
                .iter()
                .filter(|(_, stream)| cutoff.is_some_and(|cutoff| stream.started < cutoff))
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| active.remove(&key).map(|stream| (key, stream)))
                .collect()
        };
        for (key, stream) in stale {
            let _ = self.seal_stream(&key, &stream, None).await;
        }
    }

    async fn start_stream(
        &self,
        key: &(String, String, String),
        draft_id: i64,
        text: &str,
        metadata: Option<&Value>,
        base: usize,
    ) -> Result<SendResult, ApiError> {
        self.seal_stale_streams().await;
        let (team_id, chat_id, thread_ts) = key;
        let mut body = json!({"channel": chat_id, "thread_ts": thread_ts});
        if let Some(user_id) = metadata
            .and_then(|value| value.get("user_id").or_else(|| value.get("sender_id")))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            body["recipient_user_id"] = json!(user_id);
        }
        if !team_id.is_empty() {
            body["recipient_team_id"] = json!(team_id);
        }
        let tail: String = text.chars().skip(base).collect();
        if !tail.trim().is_empty() {
            body["markdown_text"] = json!(tail);
        }
        let response = self
            .call_api(
                "chat.startStream",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await?;
        let Some(ts) = id_text(response.get("ts")) else {
            return Err(ApiError {
                status: None,
                code: Some("no_stream_ts".to_owned()),
                description: "chat.startStream returned no ts".to_owned(),
                retry_after: None,
            });
        };
        self.register_bot_message_ts(team_id, &ts);
        self.active_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                key.clone(),
                ActiveStream {
                    ts: ts.clone(),
                    draft_id,
                    sent: text.to_owned(),
                    started: Instant::now(),
                    base,
                },
            );
        Ok(SendResult::ok(Some(ts)))
    }

    async fn send_draft_frame(
        &self,
        chat_id: &str,
        draft_id: i64,
        content: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        if *self
            .native_stream_unsupported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return SendResult::failed("native streaming unsupported", SendErrorKind::Unknown);
        }
        if !*self
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return SendResult::failed("Not connected", SendErrorKind::Unknown);
        }
        let text = Self::strip_stream_cursor(content);
        let Some(key) = self.stream_key(chat_id, metadata) else {
            return SendResult::failed("no thread_ts for native stream", SendErrorKind::BadFormat);
        };
        let existing = self
            .active_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let stream = if let Some(stream) = existing {
            if stream.draft_id != draft_id {
                {
                    self.active_streams
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&key);
                }
                let _ = self.seal_stream(&key, &stream, None).await;
                None
            } else {
                Some(stream)
            }
        } else {
            None
        };
        let Some(stream) = stream else {
            return match self.start_stream(&key, draft_id, &text, metadata, 0).await {
                Ok(result) => result,
                Err(error) => {
                    if self.stream_unsupported(&error) {
                        *self
                            .native_stream_unsupported
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                    }
                    Self::failure(&error)
                }
            };
        };
        if text == stream.sent {
            return SendResult::ok(Some(stream.ts));
        }
        if !text.starts_with(&stream.sent) {
            {
                self.active_streams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
            }
            let _ = self.seal_stream(&key, &stream, None).await;
            return SendResult::failed("stream prefix mismatch", SendErrorKind::BadFormat);
        }
        let delta = text[stream.sent.len()..].to_owned();
        let body = json!({"channel": chat_id, "ts": stream.ts, "markdown_text": delta});
        match self
            .call_api(
                "chat.appendStream",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(_) => {
                if let Some(active) = self
                    .active_streams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&key)
                {
                    active.sent = text;
                }
                SendResult::ok(Some(stream.ts))
            }
            Err(error) if error.code.as_deref() == Some("message_not_in_streaming_state") => {
                {
                    self.active_streams
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&key);
                }
                let cut = stream.sent.chars().count();
                let base = Self::prose_resume_point(&text, cut);
                match self
                    .start_stream(&key, draft_id, &text, metadata, base)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        if self.stream_unsupported(&error) {
                            *self
                                .native_stream_unsupported
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                        }
                        Self::failure(&error)
                    }
                }
            }
            Err(error) => {
                {
                    self.active_streams
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&key);
                }
                if self.stream_unsupported(&error) {
                    *self
                        .native_stream_unsupported
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                }
                Self::failure(&error)
            }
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
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let formatted = format_message(content);
        let chunks = chunk_markdown_message_with(&formatted, MAX_MESSAGE_LENGTH, |text| {
            text.chars().count()
        });
        let text = chunks.first().cloned().unwrap_or(formatted);
        let mut body = json!({"channel": chat_id, "ts": message_id, "text": text});
        if finalize && let Some(blocks) = self.maybe_blocks(content) {
            body["blocks"] = Value::Array(blocks);
        }
        let result = match self
            .call_api(
                "chat.update",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(payload) => {
                SendResult::ok(id_text(payload.get("ts")).or_else(|| Some(message_id.to_owned())))
            }
            Err(error) if body.get("blocks").is_some() && Self::is_block_rejection(&error) => {
                let mut retry = body.clone();
                if let Some(object) = retry.as_object_mut() {
                    object.insert("blocks".to_owned(), json!([]));
                }
                match self
                    .call_api(
                        "chat.update",
                        &self.bot_token,
                        &retry,
                        Duration::from_secs(30),
                    )
                    .await
                {
                    Ok(payload) => SendResult::ok(
                        id_text(payload.get("ts")).or_else(|| Some(message_id.to_owned())),
                    ),
                    Err(error) => {
                        eprintln!(
                            "[slack] Failed to edit message {message_id} in channel {chat_id}: {}",
                            redact(&error.to_string(), &self.secrets())
                        );
                        Self::failure(&error)
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "[slack] Failed to edit message {message_id} in channel {chat_id}: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        };
        if finalize {
            let thread = Self::resolve_thread_ts(None, metadata);
            if let Some(thread) = thread.as_deref() {
                self.clear_thread_status(chat_id, thread).await;
            }
        }
        result
    }

    async fn commit_stream(
        &self,
        key: &(String, String, String),
        stream: &ActiveStream,
        text: &str,
        metadata: Option<&Value>,
        delta: &str,
        replace: bool,
    ) -> Option<SendResult> {
        {
            self.active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(key);
        }
        let mut sealed = self.seal_stream(key, stream, Some(delta)).await;
        if !sealed && delta.trim().is_empty() {
            sealed = self.seal_stream(key, stream, None).await;
        }
        let wants_blocks = self.maybe_blocks(text).is_some();
        let committed = if sealed && !replace && !wants_blocks {
            true
        } else {
            let shown = if replace {
                text.to_owned()
            } else {
                text.chars().skip(stream.base).collect()
            };
            let edited = self
                .edit_message_inner(&key.1, &stream.ts, &shown, true, metadata)
                .await;
            edited.success || (sealed && !replace)
        };
        if !committed {
            return None;
        }
        let thread = Self::resolve_thread_ts(None, metadata);
        if let Some(thread) = thread.as_deref() {
            self.clear_thread_status(&key.1, thread).await;
        }
        Some(SendResult::ok(Some(stream.ts.clone())))
    }

    async fn try_finalize_stream(
        &self,
        chat_id: &str,
        content: &str,
        metadata: Option<&Value>,
    ) -> Option<SendResult> {
        let md = metadata.unwrap_or(&Value::Null);
        if md.get("_interim_send").and_then(Value::as_bool) == Some(true)
            || md.get("expect_edits").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        let key = self.stream_key(chat_id, metadata)?;
        let stream = self
            .active_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()?;
        let text = Self::strip_stream_cursor(content);
        let (kind, delta) = Self::stream_relation(&stream.sent, &text);
        if kind == "unrelated" {
            let notify = md.get("notify").is_some_and(|value| truthy(Some(value)));
            if !(notify
                && !text.trim().is_empty()
                && !stream.sent.trim().is_empty()
                && Self::mrkdwn_insensitive(&text) == Self::mrkdwn_insensitive(&stream.sent))
            {
                return None;
            }
            return self
                .commit_stream(&key, &stream, &text, metadata, "", true)
                .await;
        }
        if kind == "extends" && delta.chars().count() > MAX_MESSAGE_LENGTH {
            {
                self.active_streams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
            }
            let _ = self.seal_stream(&key, &stream, None).await;
            return self
                .post_stream_continuation(chat_id, &stream, &text, metadata)
                .await;
        }
        let committed = self
            .commit_stream(&key, &stream, &text, metadata, &delta, false)
            .await;
        if committed.is_some() {
            return committed;
        }
        // Finalize/update were both rejected: deliver only the unseen tail from a word boundary
        // (never a second full copy and never a mid-word seam), falling back to the normal split
        // path only when the continuation post itself fails.
        self.post_stream_continuation(chat_id, &stream, &text, metadata)
            .await
    }

    async fn post_stream_continuation(
        &self,
        chat_id: &str,
        stream: &ActiveStream,
        text: &str,
        metadata: Option<&Value>,
    ) -> Option<SendResult> {
        let cut = stream.sent.chars().count();
        let base = Self::prose_resume_point(text, cut);
        let tail: String = text
            .chars()
            .skip(base)
            .collect::<String>()
            .trim_start()
            .to_owned();
        if tail.trim().is_empty() {
            // The streamed message already shows the complete answer.
            return Some(SendResult::ok(Some(stream.ts.clone())));
        }
        let thread_ts = Self::resolve_thread_ts(None, metadata);
        match self.post_chunks(chat_id, &tail, thread_ts.as_deref()).await {
            Ok((ids, _payload)) => {
                let team_id = self.metadata_team_id_for_chat(metadata, chat_id);
                for ts in &ids {
                    self.register_bot_message_ts(&team_id, ts);
                }
                if let Some(thread) = thread_ts.as_deref() {
                    self.register_bot_message_ts(&team_id, thread);
                    let mut map = self
                        .last_thread
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map.insert(self.marker(&team_id, chat_id), thread.to_owned());
                }
                if let Some(thread) = thread_ts.as_deref() {
                    self.clear_thread_status(chat_id, thread).await;
                }
                let mut message_id = ids.last().cloned();
                if message_id.is_none() {
                    message_id = Some(stream.ts.clone());
                }
                let mut continuation = ids;
                continuation.pop();
                Some(SendResult {
                    success: true,
                    message_id,
                    continuation_message_ids: continuation,
                    ..SendResult::default()
                })
            }
            Err(error) => {
                eprintln!(
                    "[slack] Stream continuation send failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                None
            }
        }
    }

    fn download_policy(&self) -> FetchPolicy {
        self.fetch_policy(true)
    }

    fn fetch_policy(&self, require_slack_cdn: bool) -> FetchPolicy {
        let max_bytes = self
            .extra
            .get("max_inbound_media_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_INBOUND_MEDIA_BYTES);
        FetchPolicy {
            allow_private: self.allow_private_urls,
            fake_ip_ranges: Vec::new(),
            max_bytes,
            require_slack_cdn: require_slack_cdn && !self.allow_private_urls,
            max_redirects: 3,
            proxy_platform_env: Some("SLACK_PROXY"),
            configured_proxy: self
                .extra
                .get("proxy_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            ..FetchPolicy::default()
        }
    }

    async fn resolve_slack_file_stub(&self, file: &Value) -> Option<Value> {
        let file_id = file.get("id").and_then(Value::as_str)?;
        let payload = self
            .call_api(
                "files.info",
                &self.bot_token,
                &json!({"file": file_id}),
                Duration::from_secs(15),
            )
            .await
            .ok()?;
        payload
            .get("file")
            .filter(|value| value.is_object())
            .cloned()
    }

    async fn cache_inbound_file(
        &self,
        file: &Value,
        profile: &Path,
    ) -> Result<(PathBuf, String, MediaKind), String> {
        let declared_mimetype = file
            .get("mimetype")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let file_kind = audio::slack_file_kind(file, &declared_mimetype);
        let url = file
            .get("url_private_download")
            .or_else(|| file.get("url_private"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| "file had no download URL".to_owned())?;
        if let Some(size) = file.get("size").and_then(Value::as_u64) {
            let cap = self.download_policy().max_bytes;
            if cap > 0 && size > cap {
                return Err(format!("attachment too large ({size} bytes)"));
            }
        }
        let fetched = media::fetch_media(
            &self.client,
            url,
            Some(self.bot_token.as_str()),
            &self.download_policy(),
        )
        .await?;
        let content_mimetype = fetched
            .content_type
            .clone()
            .unwrap_or_else(|| declared_mimetype.clone());
        let (kind, ext, mut effective_mime) = match file_kind {
            audio::SlackFileKind::Image => {
                let ext = file
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|name| {
                        Path::new(name)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                    })
                    .unwrap_or_else(|| media::extension_for_mime(&content_mimetype, ".png"));
                (MediaKind::Image, ext, content_mimetype)
            }
            audio::SlackFileKind::Audio | audio::SlackFileKind::VoiceClip => {
                let ext = audio::resolve_slack_audio_ext(file, &declared_mimetype);
                let mime = if file_kind == audio::SlackFileKind::VoiceClip {
                    audio::ext_to_audio_mime(&ext)
                } else {
                    content_mimetype
                };
                (MediaKind::Audio, ext, mime)
            }
            audio::SlackFileKind::Video => {
                let ext = file
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|name| {
                        Path::new(name)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                    })
                    .unwrap_or_else(|| media::extension_for_mime(&content_mimetype, ".mp4"));
                (MediaKind::Video, ext, content_mimetype)
            }
            audio::SlackFileKind::Document => {
                let ext = file
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|name| {
                        Path::new(name)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                    })
                    .unwrap_or_else(|| media::extension_for_mime(&content_mimetype, ".bin"));
                (MediaKind::Document, ext, content_mimetype)
            }
        };
        let path = media::cache_media_bytes(profile, kind, &ext, &fetched.bytes)
            .map_err(|error| format!("cache write failed: {error}"))?;
        if file_kind == audio::SlackFileKind::VoiceClip {
            let cached_ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
                .unwrap_or(ext);
            effective_mime = audio::ext_to_audio_mime(&cached_ext);
        }
        Ok((path, effective_mime, kind))
    }

    async fn collect_inbound_media(
        &self,
        event: &Value,
        text: &mut String,
    ) -> Vec<MediaAttachment> {
        let files = files_with_forwarded(event.get("files"), event.get("attachments"));
        let mut media_items = Vec::new();
        let mut notices = Vec::new();
        for mut file in files {
            if file.get("file_access").and_then(Value::as_str) == Some("check_file_info") {
                match self.resolve_slack_file_stub(&file).await {
                    Some(full) => file = full,
                    None => continue,
                }
            }
            let mimetype = file
                .get("mimetype")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned();
            let file_kind = audio::slack_file_kind(&file, &mimetype);
            let message_type = match file_kind {
                audio::SlackFileKind::Image => MessageType::Photo,
                audio::SlackFileKind::Audio | audio::SlackFileKind::VoiceClip => MessageType::Voice,
                audio::SlackFileKind::Video => MessageType::Video,
                audio::SlackFileKind::Document => MessageType::Document,
            };
            let file_name = file.get("name").and_then(Value::as_str).map(str::to_owned);
            let mut effective_mime = mimetype.clone();
            let location = if let Some(profile) = self.profile.as_deref() {
                match self.cache_inbound_file(&file, profile).await {
                    Ok((path, mime, _kind)) => {
                        if !mime.is_empty() {
                            effective_mime = mime;
                        }
                        path.to_string_lossy().into_owned()
                    }
                    Err(error) => {
                        notices.push(format!(
                            "{}: {error}",
                            file_name.as_deref().unwrap_or("attachment")
                        ));
                        file.get("url_private_download")
                            .or_else(|| file.get("url_private"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    }
                }
            } else {
                file.get("url_private_download")
                    .or_else(|| file.get("url_private"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            if location.is_empty() {
                continue;
            }
            media_items.push(MediaAttachment {
                kind: message_type,
                location,
                mime_type: Some(effective_mime),
                file_name,
            });
        }
        if !notices.is_empty() {
            let block = format!(
                "[Slack attachment notice]\n{}",
                notices
                    .iter()
                    .map(|notice| format!("- {notice}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            *text = if text.is_empty() {
                block
            } else {
                format!("{block}\n\n{text}")
            };
        }
        media_items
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

    /// Upload a media attachment with outbound metadata (thread root/reply target). Remote URLs
    /// are fetched and cached under the profile before upload, matching [`Self::upload_file`].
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
        let mut merged = metadata
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(reply_to) = reply_to.map(str::trim).filter(|value| !value.is_empty()) {
            merged
                .entry("thread_id".to_owned())
                .or_insert_with(|| Value::String(reply_to.to_owned()));
        }
        let metadata_value = (!merged.is_empty()).then_some(Value::Object(merged));
        if location.starts_with("http://") || location.starts_with("https://") {
            let policy = self.fetch_policy(false);
            match media::fetch_media(&self.client, location, None, &policy).await {
                Ok(fetched) => {
                    let mime = fetched
                        .content_type
                        .as_deref()
                        .or(media_attachment.mime_type.as_deref())
                        .unwrap_or("application/octet-stream");
                    let kind = MediaKind::from_mime(mime);
                    let file_name = media_attachment.file_name.clone().unwrap_or_else(|| {
                        format!("attachment{}", media::extension_for_mime(mime, ".bin"))
                    });
                    let directory = self.profile.clone().unwrap_or_else(std::env::temp_dir);
                    let ext = Path::new(&file_name)
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .map(|ext| format!(".{ext}"))
                        .unwrap_or_else(|| media::extension_for_mime(mime, ".bin"));
                    let path =
                        match media::cache_media_bytes(&directory, kind, &ext, &fetched.bytes) {
                            Ok(path) => path,
                            Err(error) => {
                                return SendResult::failed(
                                    format!("cache write failed: {error}"),
                                    SendErrorKind::Unknown,
                                );
                            }
                        };
                    return self
                        .upload_file(
                            chat_id,
                            &path.to_string_lossy(),
                            caption,
                            Some(&file_name),
                            metadata_value.as_ref(),
                        )
                        .await;
                }
                Err(error) => return SendResult::failed(error, SendErrorKind::BadFormat),
            }
        }
        let path = location.strip_prefix("file://").unwrap_or(location);
        self.upload_file(
            chat_id,
            path,
            caption,
            media_attachment.file_name.as_deref(),
            metadata_value.as_ref(),
        )
        .await
    }

    /// Upload a local file through Slack's external upload flow (`files_upload_v2` wire protocol),
    /// with a legacy multipart `files.upload` fallback for stand-ins that expose only that method.
    pub async fn upload_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
        file_name: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        if let Some(blocked) = self.validate_outbound_media(file_path) {
            return blocked;
        }
        let Ok(bytes) = std::fs::read(file_path) else {
            return SendResult::failed(
                format!("File not found: {file_path}"),
                SendErrorKind::NotFound,
            );
        };
        if bytes.len() as u64 > SLACK_MAX_UPLOAD_BYTES {
            return SendResult::failed(
                format!(
                    "File too large for Slack upload: {} bytes (limit {})",
                    bytes.len(),
                    SLACK_MAX_UPLOAD_BYTES
                ),
                SendErrorKind::BadFormat,
            );
        }
        let default_name = Path::new(file_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file.bin");
        let filename = file_name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(default_name);
        let team_id = self.metadata_team_id_for_chat(metadata, chat_id);
        self.remember_channel_team(chat_id, &team_id);
        let chat = self.dm_target(chat_id, Some(&team_id)).await;
        let thread_ts = Self::resolve_thread_ts(None, metadata);
        let upload = self
            .call_api(
                "files.getUploadURLExternal",
                &self.bot_token,
                &json!({"filename": filename, "length": bytes.len()}),
                Duration::from_secs(30),
            )
            .await;
        let result = match upload {
            Ok(payload) => {
                let upload_url = payload
                    .get("upload_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let file_id = payload
                    .get("file_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match (upload_url, file_id) {
                    (Some(upload_url), Some(file_id)) => {
                        self.complete_external_upload(
                            &upload_url,
                            &file_id,
                            filename,
                            &bytes,
                            &chat,
                            caption,
                            thread_ts.as_deref(),
                        )
                        .await
                    }
                    _ => {
                        self.upload_legacy_multipart(
                            &chat,
                            filename,
                            &bytes,
                            caption,
                            thread_ts.as_deref(),
                        )
                        .await
                    }
                }
            }
            Err(error)
                if error.code.as_deref() == Some("unknown_method") || error.status == Some(404) =>
            {
                self.upload_legacy_multipart(&chat, filename, &bytes, caption, thread_ts.as_deref())
                    .await
            }
            Err(error) => {
                eprintln!(
                    "[slack] Upload failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        };
        if result.success
            && let Some(thread_ts) = thread_ts.as_deref()
        {
            self.register_bot_message_ts(&self.metadata_team_id(metadata), thread_ts);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_external_upload(
        &self,
        upload_url: &str,
        file_id: &str,
        filename: &str,
        bytes: &[u8],
        chat_id: &str,
        caption: Option<&str>,
        thread_ts: Option<&str>,
    ) -> SendResult {
        let body = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec()).file_name(filename.to_owned()),
        );
        match self
            .client
            .post(upload_url)
            .multipart(body)
            .timeout(Duration::from_secs(60))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                return SendResult::failed(
                    format!("Slack upload endpoint returned HTTP {}", response.status()),
                    SendErrorKind::Transient,
                );
            }
            Err(error) => {
                return SendResult::failed(
                    format!("Slack upload failed: {error}"),
                    SendErrorKind::Transient,
                );
            }
        }
        let mut body = json!({
            "files": [{"id": file_id, "title": filename}],
            "channel_id": chat_id,
        });
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            body["initial_comment"] = json!(caption);
        }
        if let Some(thread_ts) = thread_ts.filter(|value| !value.is_empty()) {
            body["thread_ts"] = json!(thread_ts);
        }
        match self
            .call_api(
                "files.completeUploadExternal",
                &self.bot_token,
                &body,
                Duration::from_secs(30),
            )
            .await
        {
            Ok(payload) => {
                let message_id = payload
                    .pointer("/files/0/id")
                    .or_else(|| payload.get("file").and_then(|f| f.get("id")))
                    .or_else(|| payload.get("ts"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                SendResult::ok(message_id)
            }
            Err(error) => {
                eprintln!(
                    "[slack] Upload complete failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    async fn upload_legacy_multipart(
        &self,
        chat_id: &str,
        filename: &str,
        bytes: &[u8],
        caption: Option<&str>,
        thread_ts: Option<&str>,
    ) -> SendResult {
        let mut form = reqwest::multipart::Form::new()
            .text("channels", chat_id.to_owned())
            .text("filename", filename.to_owned())
            .part(
                "file",
                reqwest::multipart::Part::bytes(bytes.to_vec()).file_name(filename.to_owned()),
            );
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            form = form.text("initial_comment", caption.to_owned());
        }
        if let Some(thread_ts) = thread_ts.filter(|value| !value.is_empty()) {
            form = form.text("thread_ts", thread_ts.to_owned());
        }
        let url = format!("{}/files.upload", self.api_base);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.bot_token))
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                return SendResult::failed(
                    redact(&format!("Slack upload failed: {error}"), &self.secrets()),
                    SendErrorKind::Transient,
                );
            }
        };
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if payload.get("ok").and_then(Value::as_bool) == Some(true) {
            let message_id = payload
                .pointer("/file/id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            SendResult::ok(message_id)
        } else {
            let code = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_method");
            SendResult::failed(
                format!("Slack API error {code}"),
                match code {
                    "invalid_auth" | "not_authed" | "missing_scope" => SendErrorKind::Forbidden,
                    _ => SendErrorKind::Unknown,
                },
            )
        }
    }

    fn format_and_chunks(&self, content: &str) -> Vec<String> {
        let formatted = format_message(content);
        chunk_markdown_message_with(&formatted, MAX_MESSAGE_LENGTH, |text| text.chars().count())
    }

    async fn post_chunks(
        &self,
        chat_id: &str,
        content: &str,
        thread_ts: Option<&str>,
    ) -> Result<(Vec<String>, Value), ApiError> {
        let chunks = self.format_and_chunks(content);
        let unfurl = unfurl_kwargs(&self.extra);
        let broadcast = truthy(self.extra.get("reply_broadcast"));
        let blocks = if chunks.len() == 1 {
            self.maybe_blocks(content)
        } else {
            None
        };
        let mut ids = Vec::new();
        let mut last_payload = Value::Null;
        for (index, chunk) in chunks.iter().enumerate() {
            let mut body = json!({"channel": chat_id, "text": chunk, "mrkdwn": true});
            if let Some(object) = body.as_object_mut() {
                for (key, flag) in &unfurl {
                    object.insert((*key).to_owned(), json!(flag));
                }
                if let Some(thread_ts) = thread_ts {
                    object.insert("thread_ts".to_owned(), json!(thread_ts));
                    if broadcast && index == 0 {
                        object.insert("reply_broadcast".to_owned(), json!(true));
                    }
                }
                if index == 0
                    && let Some(blocks) = blocks.as_ref()
                {
                    object.insert("blocks".to_owned(), Value::Array(blocks.clone()));
                }
            }
            let payload = self.post_message_body(&body).await?;
            if let Some(ts) = id_text(payload.get("ts")) {
                ids.push(ts);
            }
            last_payload = payload;
        }
        Ok((ids, last_payload))
    }

    async fn clear_thread_status(&self, chat_id: &str, thread_ts: &str) {
        if thread_ts.is_empty() || self.is_ignored_channel(chat_id) {
            return;
        }
        let suffix = format!(":{chat_id}:{thread_ts}");
        let legacy = format!("{chat_id}:{thread_ts}");
        self.status_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|key, _| key != &legacy && !key.ends_with(&suffix));
        let _ = self
            .call_api(
                "assistant.threads.setStatus",
                &self.bot_token,
                &json!({"channel_id": chat_id, "thread_ts": thread_ts, "status": ""}),
                Duration::from_secs(10),
            )
            .await;
    }

    fn resolve_thread_ts(reply_to: Option<&str>, metadata: Option<&Value>) -> Option<String> {
        let metadata_thread = metadata.and_then(|metadata| {
            metadata
                .get("thread_id")
                .or_else(|| metadata.get("thread_ts"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
        let metadata_thread = match metadata_thread {
            Some(thread) if reply_to == Some(thread.as_str()) => None,
            other => other,
        };
        metadata_thread.or_else(|| reply_to.map(str::to_owned))
    }

    fn failure(error: &ApiError) -> SendResult {
        let mut failed = SendResult::failed(error.to_string(), error.kind());
        failed.retry_after_secs = error.retry_after;
        failed.retryable = error.retryable();
        failed
    }

    /// Edit with explicit finalize flag and thread metadata (Block Kit only on finalize).
    pub async fn edit_message_with(
        &self,
        chat_id: &str,
        message_id: &str,
        content: &str,
        finalize: bool,
        metadata: Option<&Value>,
    ) -> SendResult {
        self.edit_message_inner(chat_id, message_id, content, finalize, metadata)
            .await
    }

    /// Upstream `_is_interactive_user_authorized`: gateway allowlists applied to a Slack click.
    pub fn interactive_user_authorized(&self, user_id: &str, channel_id: &str) -> bool {
        if user_id.is_empty() {
            return false;
        }
        let is_dm = channel_id.starts_with('D');
        let mut source = SessionSource::new(PlatformId::new("slack"), channel_id);
        source.chat_type = if is_dm { ChatType::Dm } else { ChatType::Group };
        source.user_id = Some(user_id.to_owned());
        let names = authz_names();
        let env = |name: &str| self.env(name);
        crate::authz::is_authorized(&source, &names, None, &env)
    }

    #[allow(clippy::too_many_arguments)]
    fn approval_button_blocks(
        command: &str,
        description: Option<&str>,
        session_key: &str,
        allow_permanent: bool,
        allow_session: bool,
        allow_once: bool,
        smart_denied: bool,
        timeout: Option<Duration>,
    ) -> (String, Vec<Value>) {
        let header = "⚠️ *Approval required*\n";
        let smart = if smart_denied {
            "\n\n*This approval covers one operation only.*"
        } else {
            ""
        };
        let deadline = timeout
            .filter(|timeout| !timeout.is_zero())
            .map(|timeout| {
                format!(
                    "\n\n⏳ {}",
                    crate::approval::format_approval_deadline(timeout)
                )
            })
            .unwrap_or_default();
        let description_text = description
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(500).collect::<String>())
            .unwrap_or_default();
        let compose = |preview: &str, desc: &str, cut_notice: &str| -> String {
            let mut body = format!("{header}\n```\n{preview}\n```");
            if !desc.is_empty() {
                body.push_str(&format!("\n\n{desc}"));
            }
            body.push_str(smart);
            body.push_str(&deadline);
            body.push_str(cut_notice);
            body
        };
        let full = compose(command.trim(), &description_text, "");
        let truncated = full.chars().count() > MAX_SECTION_TEXT;
        let body = if !truncated {
            full
        } else {
            let total = command.chars().count();
            let cut_notice = format!(
                "\n\n⚠️ Command preview truncated (full command is {total} characters) — only Deny is available."
            );
            let mut desc = description_text;
            loop {
                let fixed = compose("", &desc, &cut_notice).chars().count();
                if MAX_SECTION_TEXT.saturating_sub(fixed) >= 64 || desc.is_empty() {
                    break;
                }
                let keep = desc.chars().count().saturating_sub(64);
                desc = desc.chars().take(keep).collect();
                if keep == 0 {
                    desc.clear();
                }
            }
            let fixed = compose("", &desc, &cut_notice).chars().count();
            let room = MAX_SECTION_TEXT.saturating_sub(fixed).max(1);
            let trimmed = command.trim();
            let preview = if trimmed.chars().count() <= room {
                trimmed.to_owned()
            } else {
                let mut out: String = trimmed.chars().take(room.saturating_sub(1)).collect();
                out.push('…');
                out
            };
            let mut body = compose(&preview, &desc, &cut_notice);
            if body.chars().count() > MAX_SECTION_TEXT {
                body = body.chars().take(MAX_SECTION_TEXT - 1).collect();
                body.push('…');
            }
            body
        };
        let allow_once = allow_once && !truncated;
        let allow_session = allow_session && !truncated;
        let allow_permanent = allow_permanent && !truncated;
        let mut actions = Vec::new();
        if allow_once {
            actions.push(button(
                "Allow Once",
                "hermes_approve_once",
                session_key,
                "primary",
                false,
            ));
        }
        if allow_session && !smart_denied {
            actions.push(button(
                "Allow Session",
                "hermes_approve_session",
                session_key,
                "",
                false,
            ));
        }
        if allow_permanent && allow_session && !smart_denied {
            actions.push(button(
                "Always Allow",
                "hermes_approve_always",
                session_key,
                "primary",
                false,
            ));
        }
        actions.push(button("Deny", "hermes_deny", session_key, "danger", false));
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": body}}),
            json!({"type": "actions", "elements": actions}),
        ];
        let fallback = format!(
            "Approval required: {}",
            command.chars().take(100).collect::<String>()
        );
        (fallback, blocks)
    }

    async fn post_interactive_blocks(
        &self,
        chat_id: &str,
        text: &str,
        blocks: Vec<Value>,
        metadata: Option<&Value>,
    ) -> Result<Value, ApiError> {
        let team_id = self.metadata_team_id(metadata);
        let chat = self.dm_target(chat_id, Some(&team_id)).await;
        self.remember_channel_team(&chat, &team_id);
        let mut body = json!({
            "channel": chat,
            "text": text,
            "blocks": sanitize_blocks(Some(blocks)).unwrap_or_default(),
        });
        if let Some(thread_ts) = Self::resolve_thread_ts(None, metadata) {
            body["thread_ts"] = json!(thread_ts);
        }
        self.call_api(
            "chat.postMessage",
            &self.bot_token,
            &body,
            Duration::from_secs(30),
        )
        .await
    }

    /// Send a Block Kit approval prompt with Allow Once/Session/Always/Deny buttons.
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
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let (text, blocks) = Self::approval_button_blocks(
            command,
            description,
            session_key,
            allow_permanent,
            allow_session,
            allow_once,
            smart_denied,
            timeout,
        );
        let original_text = blocks
            .first()
            .and_then(|block| block.pointer("/text/text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let team_id = self.metadata_team_id(metadata);
        match self
            .post_interactive_blocks(chat_id, &text, blocks, metadata)
            .await
        {
            Ok(payload) => {
                let ts = id_text(payload.get("ts"));
                if let Some(ts) = ts.as_deref() {
                    let key = self.marker(&team_id, ts);
                    self.approval_resolved
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(key.clone(), false);
                    if let Some(request_id) = request_id.filter(|id| !id.is_empty()) {
                        let channel_id = self.dm_target(chat_id, Some(&team_id)).await;
                        self.remember_channel_team(&channel_id, &team_id);
                        self.approval_requests
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(key, request_id.to_owned());
                        self.approval_cards
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                request_id.to_owned(),
                                SlackApprovalCard {
                                    team_id: team_id.clone(),
                                    channel_id,
                                    message_ts: ts.to_owned(),
                                    original_text: original_text.clone(),
                                },
                            );
                    }
                }
                SendResult::ok(ts)
            }
            Err(error) => {
                eprintln!(
                    "[slack] send_exec_approval failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    /// Send a shared Block Kit approval card bound to a live gateway approval request.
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

    async fn post_ephemeral_text(
        &self,
        channel_id: &str,
        user_id: &str,
        text: &str,
        thread_ts: Option<&str>,
        team_id: &str,
    ) {
        if channel_id.is_empty() || user_id.is_empty() {
            return;
        }
        let token = self.token_for_team(Some(team_id));
        let mut body = json!({
            "channel": channel_id,
            "user": user_id,
            "text": text,
        });
        if let Some(thread_ts) = thread_ts.filter(|ts| !ts.is_empty()) {
            body["thread_ts"] = json!(thread_ts);
        }
        let _ = self
            .call_api("chat.postEphemeral", &token, &body, Duration::from_secs(15))
            .await;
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
        let key = self.marker(&card.team_id, &card.message_ts);
        self.approval_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        self.approval_resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, true);
        self.finalize_interactive_message(
            &card.channel_id,
            &card.message_ts,
            &card.original_text,
            notice,
            "Command approval request",
        )
        .await;
    }

    /// Send a Block Kit slash-command confirmation card.
    pub async fn send_slash_confirm(
        &self,
        chat_id: &str,
        title: &str,
        message: &str,
        session_key: &str,
        confirm_id: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let title = if title.trim().is_empty() {
            "Confirm action"
        } else {
            title
        };
        let title: String = title.chars().take(150).collect();
        let prefix = format!("*{title}*\n\n");
        let budget = MAX_SECTION_TEXT.saturating_sub(prefix.chars().count() + 3);
        let folded: String = message.chars().take(budget).collect();
        let body = if message.chars().count() > budget {
            format!("{folded}...")
        } else {
            folded
        };
        let value = format!("{session_key}|{confirm_id}");
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("{prefix}{body}")}}),
            json!({"type": "actions", "elements": [
                button("Approve Once", "hermes_confirm_once", &value, "primary", false),
                button("Always Approve", "hermes_confirm_always", &value, "", false),
                button("Cancel", "hermes_confirm_cancel", &value, "danger", false),
            ]}),
        ];
        let fallback = format!("{title}: {}", body.chars().take(100).collect::<String>());
        match self
            .post_interactive_blocks(chat_id, &fallback, blocks, metadata)
            .await
        {
            Ok(payload) => SendResult::ok(id_text(payload.get("ts"))),
            Err(error) => Self::failure(&error),
        }
    }

    /// Send a Block Kit clarify prompt with one button per choice plus "Other".
    pub async fn send_clarify(
        &self,
        chat_id: &str,
        question: &str,
        choices: &[String],
        clarify_id: &str,
        session_key: &str,
        metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let escaped_question = escape_slack_text(question);
        let positional = choices.iter().any(|choice| choice.chars().count() > 40);
        let mut lines = vec![escaped_question];
        for (index, choice) in choices.iter().enumerate() {
            lines.push(format!("{}. {}", index + 1, escape_slack_text(choice)));
        }
        let mut body = lines.join("\n");
        if body.chars().count() > MAX_SECTION_TEXT {
            // Keep every numbered option line visible, trimming lines from the end.
            let mut kept = vec![lines[0].clone()];
            for line in lines.iter().skip(1) {
                let candidate = format!("{}\n{}", kept.join("\n"), line);
                if candidate.chars().count() > MAX_SECTION_TEXT - 1 {
                    let line_trimmed: String = line.chars().take(80).collect();
                    kept.push(format!("{line_trimmed}…"));
                } else {
                    kept.push(line.clone());
                }
            }
            body = kept.join("\n");
            if body.chars().count() > MAX_SECTION_TEXT {
                body = body.chars().take(MAX_SECTION_TEXT - 1).collect();
                body.push('…');
            }
        }
        let mut elements = Vec::new();
        for (index, choice) in choices.iter().enumerate() {
            let label = if positional {
                format!("{}", index + 1)
            } else {
                choice.chars().take(75).collect::<String>()
            };
            elements.push(button(
                &label,
                &format!("hermes_clarify_choice_{index}"),
                &format!("{clarify_id}|{index}"),
                "",
                false,
            ));
        }
        elements.push(button(
            "✏️ Other…",
            "hermes_clarify_other",
            &format!("{clarify_id}|other"),
            "",
            false,
        ));
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": body}}),
            json!({"type": "actions", "elements": elements}),
        ];
        let fallback = question.chars().take(100).collect::<String>();
        match self
            .post_interactive_blocks(chat_id, &fallback, blocks, metadata)
            .await
        {
            Ok(payload) => {
                let ts = id_text(payload.get("ts"));
                if let Some(ts) = ts.as_deref() {
                    let team_id = self.metadata_team_id(metadata);
                    let resolved_chat = self.dm_target(chat_id, Some(&team_id)).await;
                    self.remember_channel_team(&resolved_chat, &team_id);
                    let resolved_key = self.marker(&team_id, ts);
                    self.clarify_resolved
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(resolved_key, false);
                    self.clarify_messages
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            clarify_id.to_owned(),
                            (resolved_chat, ts.to_owned(), question.to_owned()),
                        );
                    let _ = session_key;
                }
                SendResult::ok(ts)
            }
            Err(error) => Self::failure(&error),
        }
    }

    fn section_text(message: &Value) -> String {
        message
            .get("blocks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("section"))
            .and_then(|block| block.get("text"))
            .and_then(|text| text.get("text"))
            .and_then(Value::as_str)
            .map(|text| text.chars().take(MAX_SECTION_TEXT).collect())
            .unwrap_or_default()
    }

    async fn finalize_interactive_message(
        &self,
        channel_id: &str,
        message_ts: &str,
        original_text: &str,
        decision_text: &str,
        placeholder: &str,
    ) {
        let section = if original_text.trim().is_empty() {
            placeholder.to_owned()
        } else {
            original_text.to_owned()
        };
        let blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": section}}),
            json!({"type": "context", "elements": [{"type": "mrkdwn", "text": decision_text}]}),
        ];
        let body = json!({
            "channel": channel_id,
            "ts": message_ts,
            "text": decision_text,
            "blocks": sanitize_blocks(Some(blocks)).unwrap_or_default(),
        });
        if let Err(error) = self
            .call_api(
                "chat.update",
                &self.bot_token,
                &body,
                Duration::from_secs(15),
            )
            .await
        {
            eprintln!(
                "[slack] Failed to update interactive message: {}",
                redact(&error.to_string(), &self.secrets())
            );
        }
    }

    fn record_decision(&self, decision: Value) {
        self.interaction_decisions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(decision);
    }

    /// Handle a Socket Mode `block_actions` payload: authorize the clicker, apply the pending
    /// decision, rewrite the card without buttons, and record the outcome.
    pub async fn handle_block_actions(&self, payload: &Value) -> Option<Value> {
        let body = payload;
        let action = body
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|actions| actions.first())?
            .clone();
        let action_id = action
            .get("action_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let value = action.get("value").and_then(Value::as_str).unwrap_or("");
        let channel_id = body
            .get("channel")
            .and_then(|channel| channel.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_id = body
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_name = body
            .get("user")
            .and_then(|user| user.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let message = body.get("message").cloned().unwrap_or(Value::Null);
        let msg_ts = message
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let team_id = self.resolve_team_id(&Value::Null, body);
        self.remember_channel_team(channel_id, &team_id);
        if !self.interactive_user_authorized(user_id, channel_id) {
            eprintln!("[slack] Unauthorized interactive click by {user_id}");
            return None;
        }
        if action_id == VAULT_CODE_OPEN_ACTION {
            self.handle_vault_code_open(body, &action).await;
            return None;
        }
        if MODEL_PICKER_ACTION_IDS.contains(&action_id) {
            return self.handle_model_picker_action(&action, body).await;
        }
        if action_id == "hermes_feedback" {
            let decision = json!({
                "action_id": action_id,
                "value": value,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_ts": msg_ts,
                "authorized": true,
                "kind": "feedback",
            });
            self.record_decision(decision.clone());
            return Some(decision);
        }
        let original_text = Self::section_text(&message);
        if let Some(choice) = match action_id {
            "hermes_approve_once" => Some("once"),
            "hermes_approve_session" => Some("session"),
            "hermes_approve_always" => Some("always"),
            "hermes_deny" => Some("deny"),
            _ => None,
        } {
            let key = self.marker(&team_id, &msg_ts);
            let request_id = self
                .approval_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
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
                        registry.resolve_request_for_actor(request_id, choice, user_id, &[], true)
                    }
                    None => Ok(None),
                };
                let pending = match resolution {
                    Ok(Some(pending)) => pending,
                    Ok(None) => return None,
                    Err(refusal) => {
                        eprintln!("[slack] Approval refused for {user_id}: {}", refusal.text());
                        let thread_ts = message.get("thread_ts").and_then(Value::as_str);
                        self.post_ephemeral_text(
                            channel_id,
                            user_id,
                            &refusal.text(),
                            thread_ts,
                            &team_id,
                        )
                        .await;
                        return None;
                    }
                };
                self.approval_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key.clone(), true);
                self.approval_requests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
                self.approval_cards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(request_id);
                let label = match choice {
                    "once" => "Approved once",
                    "session" => "Approved for session",
                    "always" => "Approved permanently",
                    _ => "Denied",
                };
                let decision_text = format!("{label} by {user_name}");
                self.finalize_interactive_message(
                    channel_id,
                    &msg_ts,
                    &original_text,
                    &decision_text,
                    "Command approval request",
                )
                .await;
                let decision = json!({
                    "kind": "approval",
                    "action_id": action_id,
                    "choice": choice,
                    "session_key": pending.session_key,
                    "user_id": user_id,
                    "user_name": user_name,
                    "channel_id": channel_id,
                    "message_ts": msg_ts,
                    "decision_text": decision_text,
                    "authorized": true,
                });
                self.record_decision(decision.clone());
                return Some(decision);
            }
            let already = {
                let mut resolved = self
                    .approval_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(flag) = resolved.get_mut(&key) {
                    if *flag {
                        true
                    } else {
                        *flag = true;
                        false
                    }
                } else {
                    resolved.insert(key.clone(), true);
                    false
                }
            };
            if already {
                return None;
            }
            let label = match choice {
                "once" => "Approved once",
                "session" => "Approved for session",
                "always" => "Approved permanently",
                _ => "Denied",
            };
            let decision_text = format!("{label} by {user_name}");
            self.finalize_interactive_message(
                channel_id,
                &msg_ts,
                &original_text,
                &decision_text,
                "Command approval request",
            )
            .await;
            let decision = json!({
                "kind": "approval",
                "action_id": action_id,
                "choice": choice,
                "session_key": value,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_ts": msg_ts,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_decision(decision.clone());
            return Some(decision);
        }
        if let Some(choice) = match action_id {
            "hermes_confirm_once" => Some("once"),
            "hermes_confirm_always" => Some("always"),
            "hermes_confirm_cancel" => Some("cancel"),
            _ => None,
        } {
            let (session_key, confirm_id) = value.split_once('|').unwrap_or((value, ""));
            let label = match choice {
                "once" => "Approved once",
                "always" => "Always approved",
                _ => "Cancelled",
            };
            let decision_text = format!("{label} by {user_name}");
            self.finalize_interactive_message(
                channel_id,
                &msg_ts,
                &original_text,
                &decision_text,
                "Confirmation prompt",
            )
            .await;
            let decision = json!({
                "kind": "slash_confirm",
                "action_id": action_id,
                "choice": choice,
                "session_key": session_key,
                "confirm_id": confirm_id,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_ts": msg_ts,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_decision(decision.clone());
            return Some(decision);
        }
        if action_id == "hermes_clarify_other" || action_id.starts_with("hermes_clarify_choice_") {
            let (clarify_id, index) = value.split_once('|').unwrap_or((value, ""));
            let registry = self
                .clarify_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(registry) = registry.as_ref()
                && let Some(pending) = registry.get_pending(clarify_id)
                && pending.refusal(user_id, &[], true).is_some()
            {
                return None;
            }
            let choice = if action_id == "hermes_clarify_other" {
                "other".to_owned()
            } else {
                index.to_owned()
            };
            let resolved_key = self.marker(&team_id, &msg_ts);
            let already = {
                let mut resolved = self
                    .clarify_resolved
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(flag) = resolved.get_mut(&resolved_key) {
                    if *flag {
                        true
                    } else {
                        *flag = true;
                        false
                    }
                } else {
                    resolved.insert(resolved_key.clone(), true);
                    false
                }
            };
            if already {
                return None;
            }
            if let Some(registry) = registry.as_ref() {
                if choice == "other" {
                    registry.mark_awaiting_text(clarify_id);
                } else if let Ok(index) = index.parse::<usize>() {
                    let label = registry
                        .get_pending(clarify_id)
                        .and_then(|pending| {
                            pending
                                .choices
                                .and_then(|choices| choices.get(index).cloned())
                        })
                        .unwrap_or_else(|| index.to_string());
                    registry.resolve_gateway_clarify(clarify_id, &label);
                } else {
                    registry.mark_awaiting_text(clarify_id);
                }
            }
            let question = self
                .clarify_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(clarify_id)
                .map(|(_, _, question)| question.clone())
                .unwrap_or_else(|| original_text.clone());
            let decision_text = format!("Selected option {choice} by {user_name}");
            self.finalize_interactive_message(
                channel_id,
                &msg_ts,
                &question,
                &decision_text,
                "Clarification",
            )
            .await;
            let decision = json!({
                "kind": "clarify",
                "action_id": action_id,
                "choice": choice,
                "clarify_id": clarify_id,
                "user_id": user_id,
                "user_name": user_name,
                "channel_id": channel_id,
                "message_ts": msg_ts,
                "decision_text": decision_text,
                "authorized": true,
            });
            self.record_decision(decision.clone());
            return Some(decision);
        }
        None
    }

    fn stash_slash_context(&self, team_id: &str, channel_id: &str, user_id: &str, url: &str) {
        if url.is_empty() || channel_id.is_empty() || user_id.is_empty() {
            return;
        }
        let mut contexts = self
            .slash_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if contexts.len() >= CACHE_MAX {
            contexts.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(30 * 60));
            if contexts.len() >= CACHE_MAX
                && let Some(oldest) = contexts
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(key, _)| key.clone())
            {
                contexts.remove(&oldest);
            }
        }
        contexts.insert(
            (
                team_id.to_owned(),
                channel_id.to_owned(),
                user_id.to_owned(),
            ),
            (url.to_owned(), Instant::now()),
        );
    }

    /// Post a slash reply through a stashed `response_url` (ephemeral ack replacement), falling
    /// back to chat.postEphemeral when the response URL fails.
    pub async fn send_slash_reply(
        &self,
        team_id: &str,
        channel_id: &str,
        user_id: &str,
        content: &str,
        replace_original: bool,
    ) -> SendResult {
        let url = self
            .slash_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(
                team_id.to_owned(),
                channel_id.to_owned(),
                user_id.to_owned(),
            ))
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(30 * 60))
            .map(|(url, _)| url.clone());
        if let Some(url) = url {
            let chunks =
                chunk_markdown_message_with(&format_message(content), MAX_MESSAGE_LENGTH, |text| {
                    text.chars().count()
                });
            let mut last_id = None;
            for (index, chunk) in chunks.iter().enumerate() {
                let payload = if index == 0 && replace_original {
                    json!({"text": chunk, "replace_original": true})
                } else {
                    json!({"text": chunk, "response_type": "ephemeral"})
                };
                match self
                    .client
                    .post(&url)
                    .json(&payload)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                {
                    Ok(response) if response.status().is_success() => {}
                    _ => {
                        // Fall back to chat.postEphemeral below.
                        last_id = None;
                        break;
                    }
                }
                last_id = Some("response_url".to_owned());
            }
            if last_id.is_some() {
                return SendResult::ok(last_id);
            }
        }
        match self
            .call_api(
                "chat.postEphemeral",
                &self.bot_token,
                &json!({"channel": channel_id, "user": user_id, "text": format_message(content)}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => SendResult::ok(id_text(payload.get("message_ts"))),
            Err(error) => Self::failure(&error),
        }
    }

    fn slash_channel_gated(&self, channel_id: &str) -> bool {
        if self.is_ignored_channel(channel_id) {
            return true;
        }
        let allowed = channel_set(
            &self.extra,
            &self.env,
            "allowed_channels",
            "SLACK_ALLOWED_CHANNELS",
            false,
        );
        !allowed.is_empty() && !channel_id.starts_with('D') && !allowed.contains(channel_id)
    }

    /// Handle a Socket Mode `slash_commands` payload by normalizing it to a COMMAND event.
    pub async fn handle_slash_payload(&self, payload: &Value, inbound: &InboundSender) -> bool {
        let channel_id = payload
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
        let team_id = payload
            .get("team_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.bot_team_id().unwrap_or_default());
        if channel_id.is_empty() {
            return true;
        }
        self.remember_channel_team(channel_id, &team_id);
        if self.slash_channel_gated(channel_id) {
            return true;
        }
        let is_dm = channel_id.starts_with('D');
        if is_dm && self.flag("disable_dms", "SLACK_DISABLE_DMS", true) {
            return true;
        }
        let text = slash_command_text(payload);
        let thread_id = slash_thread_id(payload);
        if let Some(response_url) = payload.get("response_url").and_then(Value::as_str)
            && text.starts_with('/')
        {
            self.stash_slash_context(&team_id, channel_id, user_id, response_url);
        }
        let (user_name, _) = self.resolve_user(user_id, &team_id).await;
        let channel_name = self.resolve_channel_name(channel_id, &team_id).await;
        let mut source = SessionSource::new(PlatformId::new("slack"), channel_id.to_owned());
        source.chat_type = if is_dm { ChatType::Dm } else { ChatType::Group };
        source.chat_name = (!channel_name.is_empty()).then_some(channel_name);
        source.user_id = (!user_id.is_empty()).then(|| user_id.to_owned());
        source.user_name = (!user_name.is_empty()).then_some(user_name);
        source.thread_id = thread_id;
        source.scope_id = (!team_id.is_empty()).then_some(team_id);
        source.message_id = payload
            .get("trigger_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut event = MessageEvent::text(source, text);
        event.channel_prompt =
            crate::channel_config::resolve_channel_prompt(&self.extra, channel_id, None);
        event.message_type = if event.text.starts_with('/') {
            MessageType::Command
        } else {
            MessageType::Text
        };
        inbound.send(event).await.is_ok()
    }

    fn outbound_blocked(&self, chat_id: &str) -> Option<SendResult> {
        if self.is_ignored_channel(chat_id) {
            eprintln!("[slack] Suppressed outbound send to configured ignored channel {chat_id}");
            return Some(SendResult::failed(
                "ignored_channel",
                SendErrorKind::Unknown,
            ));
        }
        None
    }
}

fn escape_slack_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Slack mention detection text: flat text plus non-quoted Block Kit mentions.
fn mention_detection_text(event: &Value) -> String {
    let flat = event.get("text").and_then(Value::as_str).unwrap_or("");
    let blocks = event.get("blocks");
    let mut extra = Vec::new();
    if let Some(blocks) = blocks {
        collect_block_mentions(blocks, false, &mut extra);
        extra.retain(|mention| !flat.contains(mention.as_str()));
    }
    if extra.is_empty() {
        flat.to_owned()
    } else {
        format!("{}\n{}", flat.trim(), extra.join(" "))
    }
}

fn collect_block_mentions(node: &Value, in_quote: bool, out: &mut Vec<String>) {
    if let Some(items) = node.as_array() {
        for item in items {
            collect_block_mentions(item, in_quote, out);
        }
        return;
    }
    let Some(object) = node.as_object() else {
        return;
    };
    let node_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    let quoted = in_quote || node_type == "rich_text_quote";
    if node_type == "user"
        && !quoted
        && let Some(user_id) = object
            .get("user_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        out.push(format!("<@{user_id}>"));
    }
    for key in ["elements", "element"] {
        if let Some(child) = object.get(key) {
            collect_block_mentions(child, quoted, out);
        }
    }
}

fn extract_blocks_text(event: &Value) -> String {
    fn walk(node: &Value, out: &mut Vec<String>) {
        if let Some(items) = node.as_array() {
            for item in items {
                walk(item, out);
            }
            return;
        }
        let Some(object) = node.as_object() else {
            return;
        };
        let node_type = object.get("type").and_then(Value::as_str).unwrap_or("");
        match node_type {
            "text" => {
                if let Some(text) = object.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(text.to_owned());
                }
            }
            "user" => {
                if let Some(id) = object.get("user_id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    out.push(format!("<@{id}>"));
                }
            }
            "link" => {
                if let Some(url) = object.get("url").and_then(Value::as_str) {
                    out.push(url.to_owned());
                }
            }
            _ => {
                if let Some(text) = object.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(text.to_owned());
                }
                for key in ["fields", "elements", "element"] {
                    if let Some(child) = object.get(key) {
                        walk(child, out);
                    }
                }
            }
        }
    }
    let Some(blocks) = event.get("blocks") else {
        return String::new();
    };
    let mut out = Vec::new();
    walk(blocks, &mut out);
    out.join("\n")
}

fn message_mentions_self(text: &str, self_uids: &HashSet<&str>) -> bool {
    if text.is_empty() {
        return false;
    }
    self_uids.iter().any(|uid| {
        Regex::new(&format!(r"<@{}(?:\|[^>]*)?>", regex::escape(uid)))
            .is_ok_and(|regex| regex.is_match(text))
    })
}

fn addressed_to_other_user(text: &str, self_uids: &HashSet<&str>) -> bool {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix("<@") else {
        return false;
    };
    let Some(close) = rest.find('>') else {
        return false;
    };
    let token = rest[..close].split('|').next().unwrap_or("");
    let id = token.trim();
    !id.is_empty() && !self_uids.contains(id)
}

// ----- Markdown → Slack mrkdwn formatting (upstream `format_message`) -----

fn disp_width(text: &str) -> usize {
    text.chars()
        .map(|character| {
            let code = character as u32;
            let wide = matches!(
                code,
                0x1100..=0x115F
                    | 0x2E80..=0xA4CF
                    | 0xAC00..=0xD7A3
                    | 0xF900..=0xFAFF
                    | 0xFE30..=0xFE6F
                    | 0xFF00..=0xFF60
                    | 0xFFE0..=0xFFE6
                    | 0x1F300..=0x1FAFF
                    | 0x20000..=0x3FFFD
            );
            if wide { 2 } else { 1 }
        })
        .sum()
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut value = line.trim();
    if let Some(rest) = value.strip_prefix('|') {
        value = rest;
    }
    if let Some(rest) = value.strip_suffix('|') {
        value = rest;
    }
    value
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

fn align_table(rows: &[String]) -> Vec<String> {
    if rows.len() < 2 {
        return rows.to_vec();
    }
    let mut parsed: Vec<Vec<String>> = rows.iter().map(|row| split_table_row(row)).collect();
    let columns = parsed.iter().map(Vec::len).max().unwrap_or(0);
    for row in &mut parsed {
        row.resize(columns, String::new());
    }
    if parsed.len() > 1 {
        parsed[1] = vec!["---".to_owned(); columns];
    }
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            parsed
                .iter()
                .map(|row| disp_width(row.get(column).map_or("", String::as_str)))
                .max()
                .unwrap_or(0)
        })
        .collect();
    parsed
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let cells: Vec<String> = (0..columns)
                .map(|column| {
                    if index == 1 {
                        "-".repeat(widths[column])
                    } else {
                        let cell = row.get(column).map_or("", String::as_str);
                        let padding = widths[column].saturating_sub(disp_width(cell));
                        format!("{cell}{}", " ".repeat(padding))
                    }
                })
                .collect();
            format!("| {} |", cells.join(" | "))
        })
        .collect()
}

fn wrap_markdown_tables(text: &str) -> String {
    if text.is_empty() || !text.contains('|') || !text.contains('-') {
        return text.to_owned();
    }
    let separator = Regex::new(r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*){1,}\|?\s*$")
        .expect("table separator pattern");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push(line.to_owned());
            index += 1;
            continue;
        }
        let is_table_start = !in_fence
            && line.contains('|')
            && index + 1 < lines.len()
            && separator.is_match(lines[index + 1]);
        if is_table_start {
            let mut block = vec![line.to_owned(), lines[index + 1].to_owned()];
            let mut next = index + 2;
            while next < lines.len() {
                let candidate = lines[next].trim();
                if !candidate.is_empty() && candidate.contains('|') {
                    block.push(lines[next].to_owned());
                    next += 1;
                } else {
                    break;
                }
            }
            out.push("```".to_owned());
            out.extend(align_table(&block));
            out.push("```".to_owned());
            index = next;
            continue;
        }
        out.push(line.to_owned());
        index += 1;
    }
    out.join("\n")
}

struct Placeholders {
    entries: Vec<(String, String)>,
}

impl Placeholders {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn stash(&mut self, value: String) -> String {
        let key = format!("\u{0}SL{}\u{0}", self.entries.len());
        self.entries.push((key.clone(), value));
        key
    }

    fn restore(mut self, mut text: String) -> String {
        while let Some((key, value)) = self.entries.pop() {
            text = text.replace(&key, &value);
        }
        text
    }
}

fn strip_fence_language(block: &str) -> String {
    let Some(rest) = block.strip_prefix("```") else {
        return block.to_owned();
    };
    let Some((first_line, remainder)) = rest.split_once('\n') else {
        return block.to_owned();
    };
    if first_line.is_empty() || first_line.contains('`') {
        return block.to_owned();
    }
    let tag = first_line.trim_end_matches([' ', '\t', '\r']);
    if tag.is_empty() || tag.chars().any(char::is_whitespace) {
        return block.to_owned();
    }
    // Preserve CRLF if the opening line ended with `\r` before the `\n`.
    let _ = remainder;
    if first_line.ends_with('\r') {
        format!("```\r\n{remainder}")
    } else {
        format!("```\n{remainder}")
    }
}

/// Convert standard Markdown to Slack mrkdwn, ported from upstream `SlackAdapter.format_message`.
pub fn format_message(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let content = wrap_markdown_tables(content);
    let mut placeholders = Placeholders::new();
    // Escape broadcast mentions before entity protection so bots cannot ping the room.
    let broadcast = Regex::new(r"(?i)<!(?:everyone|channel|here)(?:\|[^>\n]*)?>")
        .expect("broadcast mention pattern");
    let content = broadcast
        .replace_all(&content, |captures: &regex::Captures<'_>| {
            let matched = captures.get(0).map_or("", |m| m.as_str());
            matched.replacen('<', "&lt;", 1)
        })
        .into_owned();

    // Protect fenced code blocks (stripping a line-start language tag).
    let fence = Regex::new(r"(?s)(```(?:[^\n]*\n)?[\s\S]*?```)").expect("fence pattern");
    let mut text = String::new();
    let mut last = 0;
    for capture in fence.find_iter(&content) {
        text.push_str(&content[last..capture.start()]);
        let mut block = capture.as_str().to_owned();
        let at_line_start = capture.start() == 0 || content[..capture.start()].ends_with('\n');
        if at_line_start {
            block = strip_fence_language(&block);
        }
        text.push_str(&placeholders.stash(block));
        last = capture.end();
    }
    text.push_str(&content[last..]);

    // Protect inline code.
    let inline = Regex::new(r"(`[^`]+`)").expect("inline code pattern");
    text = inline
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            placeholders.stash(captures[0].to_owned())
        })
        .into_owned();

    // Markdown links -> <url|label> (skip images `![...](...)`).
    let link = Regex::new(r"\[([^\]]+)\]\(([^()]*(?:\([^()]*\)[^()]*)*)\)").expect("link pattern");
    let mut linked = String::new();
    let mut last = 0;
    for capture in link.captures_iter(&text) {
        let Some(full) = capture.get(0) else {
            continue;
        };
        if full.start() > 0 && text.as_bytes()[full.start() - 1] == b'!' {
            continue;
        }
        let Some(label) = capture.get(1) else {
            continue;
        };
        let Some(url) = capture.get(2) else {
            continue;
        };
        let url = url.as_str().trim();
        let url = url
            .strip_prefix('<')
            .and_then(|value| value.strip_suffix('>'))
            .map_or(url, str::trim);
        linked.push_str(&text[last..full.start()]);
        let rendered = format!("<{url}|{}>", label.as_str());
        linked.push_str(&placeholders.stash(rendered));
        last = full.end();
    }
    linked.push_str(&text[last..]);
    text = linked;

    // Protect existing Slack entities/tokens.
    let tokens =
        Regex::new(r"(<(?:[@#!]|(?:https?|mailto|tel):)[^>\n]+>)").expect("slack token pattern");
    text = tokens
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            placeholders.stash(captures[0].to_owned())
        })
        .into_owned();

    // Protect blockquote prefixes.
    let quote = Regex::new(r"(?m)^(>+\s)").expect("quote pattern");
    text = quote
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            placeholders.stash(captures[0].to_owned())
        })
        .into_owned();

    // Unescape one level, then escape entities so pre-escaped text is not double-escaped.
    let entity = Regex::new(r"&(amp|lt|gt);").expect("entity pattern");
    text = entity
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            match captures.get(1).map_or("", |m| m.as_str()) {
                "amp" => "&".to_owned(),
                "lt" => "<".to_owned(),
                "gt" => ">".to_owned(),
                _ => String::new(),
            }
        })
        .into_owned();
    text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    // Headers.
    let header = Regex::new(r"(?m)^#{1,6}\s+(.+)$").expect("header pattern");
    let bold_inner = Regex::new(r"\*\*(.+?)\*\*").expect("bold inner pattern");
    text = header
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            let inner = captures.get(1).map_or("", |m| m.as_str()).trim();
            let inner = bold_inner.replace_all(inner, "$1");
            placeholders.stash(format!("*{inner}*"))
        })
        .into_owned();

    // Bold-italic ***.
    let bold_italic = Regex::new(r"\*\*\*(.+?)\*\*\*").expect("bold italic pattern");
    text = bold_italic
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            placeholders.stash(format!("*_{}_*", captures[1].to_owned()))
        })
        .into_owned();

    // Bold **.
    let bold = Regex::new(r"\*\*(.+?)\*\*").expect("bold pattern");
    text = bold
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            let inner = captures[1].to_owned();
            let last_char = inner.chars().last();
            let zw = if inner.is_empty()
                || last_char
                    .is_some_and(|character| character.is_alphanumeric() || character == '_')
            {
                ""
            } else {
                "\u{200b}"
            };
            placeholders.stash(format!("*{inner}{zw}*"))
        })
        .into_owned();

    // Italic *text* (non-whitespace touching delimiters, not adjacent to another *).
    let italic = Regex::new(r"\*([^\s*](?:[^*\n]*?[^\s*])?)\*").expect("italic pattern");
    let mut italic_out = String::new();
    let mut last = 0;
    for capture in italic.captures_iter(&text) {
        let Some(full) = capture.get(0) else {
            continue;
        };
        let before = full
            .start()
            .checked_sub(1)
            .and_then(|index| text.as_bytes().get(index));
        let after = text.as_bytes().get(full.end());
        if before == Some(&b'*') || after == Some(&b'*') {
            continue;
        }
        italic_out.push_str(&text[last..full.start()]);
        italic_out.push_str(&placeholders.stash(format!("_{}_", capture[1].to_owned())));
        last = full.end();
    }
    italic_out.push_str(&text[last..]);
    text = italic_out;

    // Strikethrough ~~.
    let strike = Regex::new(r"~~(.+?)~~").expect("strikethrough pattern");
    text = strike
        .replace_all(&text, |captures: &regex::Captures<'_>| {
            placeholders.stash(format!("~{}~", captures[1].to_owned()))
        })
        .into_owned();

    placeholders.restore(text)
}

impl SlackPlatform {
    async fn handle_envelope(&self, value: &Value, inbound: &InboundSender) -> bool {
        let Some(payload) = value.get("payload") else {
            return true;
        };
        if payload.get("type").and_then(Value::as_str) == Some("view_submission")
            || value.get("type").and_then(Value::as_str) == Some("view_submission")
        {
            let _ = self.handle_view_submission(payload).await;
            return true;
        }
        match value.get("type").and_then(Value::as_str) {
            Some("events_api") => self.handle_event_payload(payload, inbound).await,
            Some("interactive") | Some("block_actions") => {
                self.handle_block_actions(payload).await;
                true
            }
            Some("slash_commands") | Some("slash_command") => {
                self.handle_slash_payload(payload, inbound).await
            }
            _ => true,
        }
    }

    async fn run_socket<S>(
        &self,
        mut socket: tokio_tungstenite::WebSocketStream<S>,
        inbound: &InboundSender,
        shutdown: &CancellationToken,
        stop: &CancellationToken,
    ) -> bool
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        loop {
            let next = tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = socket.close(None).await;
                    return false;
                }
                () = stop.cancelled() => {
                    let _ = socket.close(None).await;
                    return false;
                }
                message = socket.next() => message,
            };
            match next {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = match serde_json::from_str(text.as_str()) {
                        Ok(value) => value,
                        Err(_) => continue,
                    };
                    if let Some(envelope_id) = value.get("envelope_id").and_then(Value::as_str) {
                        let ack = json!({"envelope_id": envelope_id}).to_string();
                        if let Err(error) = socket.send(Message::Text(ack.into())).await {
                            eprintln!(
                                "[slack] Socket Mode ack failed: {}",
                                redact(&error.to_string(), &self.secrets())
                            );
                            return true;
                        }
                    }
                    if value.get("type").and_then(Value::as_str) == Some("disconnect") {
                        return true;
                    }
                    if !self.handle_envelope(&value, inbound).await {
                        return false;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    let value: Value = match serde_json::from_str(text) {
                        Ok(value) => value,
                        Err(_) => continue,
                    };
                    if let Some(envelope_id) = value.get("envelope_id").and_then(Value::as_str) {
                        let ack = json!({"envelope_id": envelope_id}).to_string();
                        if socket.send(Message::Text(ack.into())).await.is_err() {
                            return true;
                        }
                    }
                    if value.get("type").and_then(Value::as_str) == Some("disconnect") {
                        return true;
                    }
                    if !self.handle_envelope(&value, inbound).await {
                        return false;
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        return true;
                    }
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                Some(Ok(Message::Close(_))) => return true,
                Some(Err(error)) => {
                    eprintln!(
                        "[slack] Socket Mode read failed: {}",
                        redact(&error.to_string(), &self.secrets())
                    );
                    return true;
                }
                None => return true,
            }
        }
    }
}

impl SlackPlatform {
    async fn listen_loop(
        &self,
        inbound: InboundSender,
        shutdown: CancellationToken,
        stop: CancellationToken,
    ) -> Result<()> {
        let stopped = |shutdown: &CancellationToken, stop: &CancellationToken| {
            shutdown.is_cancelled() || stop.is_cancelled()
        };
        let mut backoff = self.backoff_initial;
        loop {
            if stopped(&shutdown, &stop) {
                return Ok(());
            }
            let url = match self.open_socket_url().await {
                Ok(url) => url,
                Err(error) if error.is_auth_failure() => {
                    return Err(anyhow::Error::new(error).context("Slack rejected the app token"));
                }
                Err(error) => {
                    eprintln!(
                        "[slack] apps.connections.open failed: {}; retrying in {backoff:?}",
                        redact(&error.to_string(), &self.secrets())
                    );
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(self.backoff_max);
                    continue;
                }
            };
            let connected = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                result = tokio::time::timeout(
                    Duration::from_secs(15),
                    tokio_tungstenite::connect_async(&url),
                ) => result,
            };
            let socket = match connected {
                Ok(Ok((socket, _response))) => socket,
                Ok(Err(error)) => {
                    eprintln!(
                        "[slack] Socket Mode connect failed: {}; retrying in {backoff:?}",
                        redact(&error.to_string(), &self.secrets())
                    );
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(self.backoff_max);
                    continue;
                }
                Err(_) => {
                    eprintln!("[slack] Socket Mode connect timed out; retrying in {backoff:?}");
                    tokio::select! {
                        () = shutdown.cancelled() => return Ok(()),
                        () = stop.cancelled() => return Ok(()),
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(self.backoff_max);
                    continue;
                }
            };
            backoff = self.backoff_initial;
            let reconnect = self.run_socket(socket, &inbound, &shutdown, &stop).await;
            if stopped(&shutdown, &stop) {
                return Ok(());
            }
            if !reconnect {
                return Ok(());
            }
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(self.backoff_max);
        }
    }
}

#[async_trait]
impl Platform for SlackPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("slack")
    }

    async fn list_channels(&self) -> Option<Vec<crate::channel_directory::ChannelEntry>> {
        struct SlackDirectoryApiAdapter<'a>(&'a SlackPlatform);
        #[async_trait]
        impl crate::channel_directory::slack::SlackDirectoryApi for SlackDirectoryApiAdapter<'_> {
            async fn post(&self, method: &str, token: &str, body: &Value) -> Result<Value, String> {
                self.0
                    .call_api(method, token, body, Duration::from_secs(30))
                    .await
                    .map_err(|error| redact(&error.to_string(), &self.0.secrets()))
            }
        }
        let workspaces = self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut team_tokens: Vec<(String, String)> = workspaces
            .into_iter()
            .map(|(team_id, workspace)| (team_id, workspace.token))
            .collect();
        team_tokens.sort_by(|left, right| left.0.cmp(&right.0));
        if team_tokens.is_empty() {
            return None;
        }
        let adapter = SlackDirectoryApiAdapter(self);
        Some(
            crate::channel_directory::slack::slack_directory_from_platform(
                &adapter,
                &team_tokens,
                self.profile.as_deref(),
            )
            .await,
        )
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
        SlackPlatform::send_approval_card(self, chat_id, card, metadata).await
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
        SlackPlatform::send_clarify(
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
        let connected = *self
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unsupported = *self
            .native_stream_unsupported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: true,
            supports_media: true,
            supports_draft_streaming: connected
                && !unsupported
                && unfurl_kwargs(&self.extra).is_empty(),
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Chars,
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
                crate::platform_lock::SLACK_APP_TOKEN_SCOPE,
                &self.app_token,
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
                    anyhow::bail!("Slack app token is already in use: {message}");
                }
            }
        }
        let tokens = configured_bot_tokens(&self.bot_token, &self.extra, self.profile.as_deref());
        let saved_metadata: HashMap<String, SavedSlackToken> =
            saved_profile_token_entries(self.profile.as_deref())
                .into_iter()
                .map(|entry| (entry.token.clone(), entry))
                .collect();
        let mut workspaces: HashMap<String, WorkspaceIdentity> = HashMap::new();
        let mut primary: Option<BotInfo> = None;
        for (index, token) in tokens.iter().enumerate() {
            let mut info = match self.authenticate_token(token).await {
                Ok(info) => info,
                Err(error) => {
                    if acquired_new_lock {
                        self.app_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                    }
                    let message = redact(&error.to_string(), &self.secrets());
                    if error.is_auth_failure() {
                        anyhow::bail!("Slack rejected the bot token: {message}");
                    }
                    anyhow::bail!("Slack auth.test failed: {message}");
                }
            };
            if let Some(saved) = saved_metadata.get(token) {
                apply_saved_token_metadata(&mut info, saved);
            }
            let team_key = info
                .team_id
                .clone()
                .filter(|team| !team.is_empty())
                .unwrap_or_else(|| format!("workspace-{index}"));
            workspaces.insert(
                team_key.clone(),
                WorkspaceIdentity {
                    team_id: team_key,
                    token: token.clone(),
                    bot_user_id: info.user_id.clone().unwrap_or_default(),
                    bot_name: info.user.clone(),
                    team_name: info.team.clone(),
                },
            );
            if primary.is_none() {
                primary = Some(info);
            }
        }
        let Some(info) = primary else {
            if acquired_new_lock {
                self.app_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
            }
            anyhow::bail!("Slack auth.test failed: no bot tokens configured");
        };
        *self
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = workspaces;
        *self
            .bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info);
        *self
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        Ok(true)
    }

    async fn disconnect(&self) -> Result<()> {
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            stop.cancel();
        }
        *self
            .connected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.stop_all_native_task_cards().await;
        self.seal_all_streams().await;
        self.bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.app_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Ok(())
    }

    async fn listen(&self, inbound: InboundSender, shutdown: CancellationToken) -> Result<()> {
        let stop = CancellationToken::new();
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stop.clone());
        let result = self.listen_loop(inbound, shutdown, stop).await;
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        result
    }

    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let team_id = self.metadata_team_id_for_chat(metadata, chat_id);
        self.remember_channel_team(chat_id, &team_id);
        let chat_id = match self.resolve_dm_target(chat_id, Some(&team_id)).await {
            Ok(chat_id) => chat_id,
            Err(error) => {
                eprintln!("[slack] Send failed: {}", redact(&error, &self.secrets()));
                return SendResult::failed(error, SendErrorKind::Unknown);
            }
        };
        self.remember_channel_team(&chat_id, &team_id);
        let thread_ts = Self::resolve_thread_ts(reply_to, metadata);
        if content.trim().is_empty() {
            if let Some(thread_ts) = thread_ts.as_deref() {
                self.clear_thread_status(&chat_id, thread_ts).await;
            }
            return SendResult::ok(None);
        }
        if let Some(committed) = self.try_finalize_stream(&chat_id, content, metadata).await {
            return committed;
        }
        let result = self
            .post_chunks(&chat_id, content, thread_ts.as_deref())
            .await;
        if let Some(thread_ts) = thread_ts.as_deref() {
            self.clear_thread_status(&chat_id, thread_ts).await;
        }
        match result {
            Ok((ids, _payload)) => {
                let message_id = ids.last().cloned();
                for ts in &ids {
                    self.register_bot_message_ts(&team_id, ts);
                }
                if let Some(thread_ts) = thread_ts.as_deref() {
                    self.register_bot_message_ts(&team_id, thread_ts);
                    let mut map = self
                        .last_thread
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map.insert(self.marker(&team_id, &chat_id), thread_ts.to_owned());
                }
                let mut continuation = ids;
                continuation.pop();
                SendResult {
                    success: true,
                    message_id,
                    continuation_message_ids: continuation,
                    ..SendResult::default()
                }
            }
            Err(error) => {
                eprintln!(
                    "[slack] Send failed: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
    }

    async fn edit_message(&self, chat_id: &str, message_id: &str, content: &str) -> SendResult {
        self.edit_message_inner(chat_id, message_id, content, true, None)
            .await
    }

    async fn react(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let body = json!({
            "channel": chat_id,
            "timestamp": message_id,
            "name": emoji.trim_matches(':'),
        });
        match self
            .call_api(
                "reactions.add",
                &self.bot_token,
                &body,
                Duration::from_secs(15),
            )
            .await
        {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => Self::failure(&error),
        }
    }

    async fn remove_reaction(&self, chat_id: &str, message_id: &str, emoji: &str) -> SendResult {
        let body = json!({
            "channel": chat_id,
            "timestamp": message_id,
            "name": emoji.trim_matches(':'),
        });
        match self
            .call_api(
                "reactions.remove",
                &self.bot_token,
                &body,
                Duration::from_secs(15),
            )
            .await
        {
            Ok(_) => SendResult::ok(Some(message_id.to_owned())),
            Err(error) => Self::failure(&error),
        }
    }

    async fn delete_message(&self, chat_id: &str, message_id: &str) -> bool {
        self.call_api(
            "chat.delete",
            &self.bot_token,
            &json!({"channel": chat_id, "ts": message_id}),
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
        SlackPlatform::send_multiple_images(self, chat_id, images, metadata).await
    }

    async fn send_typing(&self, chat_id: &str) -> anyhow::Result<()> {
        let team_id = self.metadata_team_id_for_chat(None, chat_id);
        let key = self.marker(&team_id, chat_id);
        let thread = self
            .last_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let metadata = thread.as_deref().map(|thread| json!({"thread_id": thread}));
        self.send_typing_in(chat_id, metadata.as_ref()).await
    }

    async fn send_typing_in(&self, chat_id: &str, metadata: Option<&Value>) -> anyhow::Result<()> {
        if self.is_ignored_channel(chat_id) {
            return Ok(());
        }
        let Some(thread_ts) = Self::resolve_thread_ts(None, metadata) else {
            return Ok(());
        };
        let elapsed = {
            let team_id = self.metadata_team_id_for_chat(metadata, chat_id);
            let key = format!("{team_id}:{chat_id}:{thread_ts}");
            let mut started = self
                .status_started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if started.len() >= CACHE_MAX && !started.contains_key(&key) {
                started.clear();
            }
            started.entry(key).or_insert_with(Instant::now).elapsed()
        };
        let configured = self
            .extra
            .get("typing_status_text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let status = if let Some(configured) = configured {
            configured.to_owned()
        } else if elapsed.as_secs() < 30 {
            "is thinking...".to_owned()
        } else {
            let total = elapsed.as_secs();
            let minutes = total / 60;
            let seconds = total % 60;
            let shown = if minutes > 0 {
                format!("{minutes}m{seconds:02}s")
            } else {
                format!("{seconds}s")
            };
            format!("still working… ({shown})")
        };
        let result = self
            .call_api(
                "assistant.threads.setStatus",
                &self.bot_token,
                &json!({"channel_id": chat_id, "thread_ts": thread_ts, "status": status}),
                Duration::from_secs(10),
            )
            .await;
        if let Err(error) = result {
            // Upstream logs status failures at debug and never fails the turn.
            eprintln!(
                "[slack] assistant.threads.setStatus failed: {}",
                redact(&error.to_string(), &self.secrets())
            );
        }
        Ok(())
    }

    async fn chat_info(&self, chat_id: &str) -> Value {
        match self
            .call_api(
                "conversations.info",
                &self.bot_token,
                &json!({"channel": chat_id}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => {
                let channel = payload.get("channel").cloned().unwrap_or(Value::Null);
                let is_dm = channel.get("is_im").and_then(Value::as_bool) == Some(true);
                let name = channel
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(chat_id);
                json!({"name": name, "type": if is_dm { "dm" } else { "group" }})
            }
            Err(_) => json!({"name": chat_id, "type": "unknown"}),
        }
    }

    async fn on_processing_start(&self, event: &MessageEvent) {
        let Some((chat_id, ts)) = self.reacting_target(event).await else {
            return;
        };
        let _ = self.react_named(&chat_id, &ts, "eyes", false).await;
    }

    async fn on_processing_complete(&self, event: &MessageEvent, success: bool) {
        let Some((chat_id, ts)) = self.reacting_target(event).await else {
            return;
        };
        let team_id = event
            .source
            .scope_id
            .clone()
            .unwrap_or_else(|| self.bot_team_id().unwrap_or_default());
        self.reacting_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.marker(&team_id, &ts));
        let _ = self.react_named(&chat_id, &ts, "eyes", true).await;
        let _ = self
            .react_named(
                &chat_id,
                &ts,
                if success { "white_check_mark" } else { "x" },
                false,
            )
            .await;
    }
}

/// Registry entry: enabled with `SLACK_BOT_TOKEN` (or `platforms.slack.token`) and an app token
/// from `platforms.slack.app_token` or `SLACK_APP_TOKEN`.
pub fn entry() -> PlatformEntry {
    PlatformEntry::new(
        "slack",
        "Slack",
        PlatformSource::Builtin,
        &["SLACK_BOT_TOKEN"],
        |config: &PlatformConfig| {
            let bot_token = config
                .extra
                .get("token")
                .or_else(|| config.extra.get("bot_token"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("SLACK_BOT_TOKEN"))?;
            let app_token = config
                .extra
                .get("app_token")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hermes_config::credentials::secret("SLACK_APP_TOKEN"))?;
            let base_url = config
                .extra
                .get("base_url")
                .or_else(|| config.extra.get("api_base_url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    hermes_config::credentials::secret("SLACK_API_BASE_URL")
                        .or_else(|| hermes_config::credentials::secret("HERMES_STANDIN_SLACK_API"))
                });
            match SlackPlatform::new(&bot_token, &app_token, base_url.as_deref()) {
                Ok(platform) => {
                    let mut platform = platform.with_extra(config.extra.clone());
                    if let Some(root) = config.extra.get("profile_root").and_then(Value::as_str) {
                        let root = std::path::PathBuf::from(root);
                        platform = platform
                            .with_media_policy(MediaPolicy::from_profile(&root))
                            .with_profile(root);
                    }
                    Some(Box::new(platform) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[slack] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
    .with_target_syntax(crate::target_syntax::parse_slack)
}

#[cfg(test)]
mod tests;
