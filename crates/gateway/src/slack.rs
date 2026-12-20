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
//! Not ported: Block Kit rendering/approval/clarify/model-picker actions, slash-command and
//! interactive envelopes, native streaming/draft edits, media and file downloads/uploads, thread
//! history hydration/rehydration, reactions-as-messages, assistant lifecycle/title APIs, multiple
//! workspaces per adapter, proxy controls, and the cross-process app-token lock.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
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
use crate::platform::{
    ChatType, InboundSender, LengthUnit, MessageEvent, MessageType, Platform, PlatformCapabilities,
    PlatformConfig, PlatformId, SendErrorKind, SendResult, SessionSource,
};
use crate::registry::{PlatformEntry, PlatformSource};

/// Upstream `SlackAdapter.MAX_MESSAGE_LENGTH`: Slack's API allows 40000, leaving margin.
pub const MAX_MESSAGE_LENGTH: usize = 39_000;
pub const DEFAULT_API_BASE: &str = "https://slack.com/api";
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const DEDUP_TTL: Duration = Duration::from_secs(3600);
const DEDUP_MAX: usize = 5000;
const PROCESSED_TS_MAX: usize = 5000;
const CACHE_MAX: usize = 5000;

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

/// Upstream `_extra_or_env_flag`: a non-blank env value beats config extra (default false).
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
    stop: Mutex<Option<CancellationToken>>,
    backoff_initial: Duration,
    backoff_max: Duration,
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
        let client = reqwest::Client::builder()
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
            stop: Mutex::default(),
            backoff_initial: Duration::from_secs(1),
            backoff_max: MAX_BACKOFF,
        })
    }

    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, Value>) -> Self {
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

    fn is_processed(&self, ts: &str) -> bool {
        if ts.is_empty() {
            return false;
        }
        self.processed_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(ts)
    }

    fn remember_processed(&self, ts: &str) {
        if ts.is_empty() {
            return;
        }
        let mut map = self
            .processed_ts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::remember_lru(&mut map, ts.to_owned(), PROCESSED_TS_MAX);
    }

    fn dedup_duplicate(&self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut seen = self
            .dedup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = seen.get(key) {
            if now.duration_since(*at) < DEDUP_TTL {
                return true;
            }
            seen.remove(key);
        }
        if seen.len() >= DEDUP_MAX {
            let cutoff = now.checked_sub(DEDUP_TTL);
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
        let url = format!("{}/{method}", self.api_base);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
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

    async fn authenticate(&self) -> Result<BotInfo, ApiError> {
        let payload = self
            .call_api(
                "auth.test",
                &self.bot_token,
                &json!({}),
                Duration::from_secs(30),
            )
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
        match self
            .call_api(
                "users.info",
                &self.bot_token,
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
        match self
            .call_api(
                "conversations.info",
                &self.bot_token,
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

    async fn dm_target(&self, chat_id: &str) -> String {
        if !chat_id.starts_with('U') && !chat_id.starts_with('W') {
            return chat_id.to_owned();
        }
        if let Some(hit) = self
            .dm_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .cloned()
        {
            return hit;
        }
        match self
            .call_api(
                "conversations.open",
                &self.bot_token,
                &json!({"users": chat_id}),
                Duration::from_secs(15),
            )
            .await
        {
            Ok(payload) => {
                if let Some(dm_id) = payload
                    .get("channel")
                    .and_then(|channel| channel.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    {
                        let mut cache = self
                            .dm_cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if cache.len() >= CACHE_MAX && !cache.contains_key(chat_id) {
                            cache.clear();
                        }
                        cache.insert(chat_id.to_owned(), dm_id.to_owned());
                    }
                    return dm_id.to_owned();
                }
            }
            Err(error) => {
                eprintln!(
                    "[slack] conversations.open failed for user target {chat_id}: {}",
                    redact(&error.to_string(), &self.secrets())
                );
            }
        }
        chat_id.to_owned()
    }

    async fn fetch_thread_parent(
        &self,
        channel_id: &str,
        thread_ts: &str,
    ) -> Option<(String, String)> {
        let key = format!("{channel_id}:{thread_ts}");
        if let Some(hit) = self
            .parent_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return Some(hit);
        }
        let payload = match self
            .call_api(
                "conversations.replies",
                &self.bot_token,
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
        // Single authenticated workspace: the install workspace wins, as upstream's single-install
        // resolver does (foreign Slack Connect fields must not scope sessions).
        if let Some(team_id) = self.bot_team_id() {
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
            if let Some((parent_user, _)) = self.fetch_thread_parent(channel_id, thread_ts).await
                && let Some(bot_uid) = bot_uid
                && parent_user == bot_uid
            {
                return true;
            }
            if let Some(bot_uid) = bot_uid
                && let Some((_, parent_text)) =
                    self.fetch_thread_parent(channel_id, thread_ts).await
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

    async fn handle_event_payload(&self, payload: &Value, inbound: &InboundSender) -> bool {
        let Some(raw_event) = payload.get("event") else {
            return true;
        };
        let Some(raw_type) = raw_event.get("type").and_then(Value::as_str) else {
            return true;
        };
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
            if self.is_processed(&original_ts) {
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
        if sender_is_bot {
            let allow = self.allow_bots();
            match allow.as_str() {
                "none" => return true,
                "mentions" => {
                    let routing = mention_detection_text(&event);
                    if let Some(bot_uid) = self.bot_user_id()
                        && !routing.contains(&format!("<@{bot_uid}>"))
                    {
                        return true;
                    }
                }
                _ => {}
            }
            if let Some(bot_uid) = self.bot_user_id()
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
        let bot_uid = self.bot_user_id();
        let routing_text = mention_detection_text(&event);
        let is_mentioned = bot_uid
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
        self.remember_processed(&ts);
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
        let mut msg = MessageEvent::text(source, final_text);
        if is_command_text {
            msg.message_type = MessageType::Command;
        }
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
            map.insert(channel_id.clone(), thread_ts.to_owned());
            drop(map);
            self.register_delivered_thread(thread_ts, &team_id);
        }
        inbound.send(msg).await.is_ok()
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
            }
            let payload = self
                .call_api(
                    "chat.postMessage",
                    &self.bot_token,
                    &body,
                    Duration::from_secs(30),
                )
                .await?;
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
        self.status_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&format!("{chat_id}:{thread_ts}"));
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
                    if value.get("type").and_then(Value::as_str) == Some("events_api")
                        && let Some(payload) = value.get("payload")
                        && !self.handle_event_payload(payload, inbound).await
                    {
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
                    if value.get("type").and_then(Value::as_str) == Some("events_api")
                        && let Some(payload) = value.get("payload")
                        && !self.handle_event_payload(payload, inbound).await
                    {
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

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            supports_edit: true,
            supports_reactions: true,
            supports_typing: true,
            supports_threads: true,
            supports_media: false,
            supports_draft_streaming: false,
            max_message_length: Some(MAX_MESSAGE_LENGTH),
            length_unit: LengthUnit::Chars,
        }
    }

    async fn connect(&self) -> Result<bool> {
        let info = self.authenticate().await.map_err(|error| {
            let message = redact(&error.to_string(), &self.secrets());
            if error.is_auth_failure() {
                anyhow::anyhow!("Slack rejected the bot token: {message}")
            } else {
                anyhow::anyhow!("Slack auth.test failed: {message}")
            }
        })?;
        *self
            .bot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info);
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
        self.bot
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
        let chat_id = self.dm_target(chat_id).await;
        let thread_ts = Self::resolve_thread_ts(reply_to, metadata);
        if content.trim().is_empty() {
            if let Some(thread_ts) = thread_ts.as_deref() {
                self.clear_thread_status(&chat_id, thread_ts).await;
            }
            return SendResult::ok(None);
        }
        let result = self
            .post_chunks(&chat_id, content, thread_ts.as_deref())
            .await;
        if let Some(thread_ts) = thread_ts.as_deref() {
            self.clear_thread_status(&chat_id, thread_ts).await;
        }
        match result {
            Ok((ids, _payload)) => {
                let team_id = self.bot_team_id().unwrap_or_default();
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
                    map.insert(chat_id.clone(), thread_ts.to_owned());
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
        if let Some(blocked) = self.outbound_blocked(chat_id) {
            return blocked;
        }
        let formatted = format_message(content);
        let chunks = chunk_markdown_message_with(&formatted, MAX_MESSAGE_LENGTH, |text| {
            text.chars().count()
        });
        let text = chunks.first().cloned().unwrap_or(formatted);
        let body = json!({"channel": chat_id, "ts": message_id, "text": text});
        match self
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
            Err(error) => {
                eprintln!(
                    "[slack] Failed to edit message {message_id} in channel {chat_id}: {}",
                    redact(&error.to_string(), &self.secrets())
                );
                Self::failure(&error)
            }
        }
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

    async fn send_typing(&self, chat_id: &str) -> anyhow::Result<()> {
        let thread = self
            .last_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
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
            let key = format!("{chat_id}:{thread_ts}");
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
                    Some(Box::new(platform.with_extra(config.extra.clone())) as Box<dyn Platform>)
                }
                Err(error) => {
                    eprintln!("[slack] {error:#}");
                    None
                }
            }
        },
    )
    .with_authz(authz_names())
}

#[cfg(test)]
mod tests;
