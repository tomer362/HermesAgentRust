//! Gateway settings read from the profile's `config.yaml`, the subset of upstream
//! `GatewayConfig` (`gateway/config.py`, `gateway/config_loader.py`) the inbound router needs.
//!
//! Top-level keys win over the same key under `gateway:`, as upstream's "presence" bridge does.
//! Platform blocks merge top-level `discord` (Discord gate settings) and `slack` (legacy Slack
//! settings), `gateway.platforms.<name>`, then top-level `platforms.<name>`, then the
//! `gateway.<name>` shorthand; `enabled` is read and every other key (and an `extra` mapping)
//! lands in the platform's extra settings. Legacy `gateway.json` is not read.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use crate::bot_loop_guard::BotLoopGuardSettings;
use crate::platform::PlatformConfig;

/// Platforms whose `gateway.<name>` shorthand block is honoured.
const SHORTHAND_PLATFORMS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "whatsapp_cloud",
    "matrix",
    "signal",
    "mattermost",
    "teams",
    "irc",
    "google_chat",
    "ntfy",
    "webhook",
    "email",
    "sms",
    "api_server",
    "line",
    "simplex",
    "bluebubbles",
    "buzz",
    "photon",
    "raft",
    "a2a",
    "msgraph_webhook",
    "whatsapp",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DmBehavior {
    /// Reply with a pairing code the operator can approve.
    #[default]
    Pair,
    /// Drop the message silently.
    Ignore,
    /// One polite refusal per sender per day, then silence.
    Decline,
}

impl DmBehavior {
    /// Upstream `_normalize_choice`: unknown values fall back to `default`.
    pub fn parse(value: Option<&Value>, default: Self) -> Self {
        match value
            .and_then(Value::as_str)
            .map(|text| text.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("pair") => Self::Pair,
            Some("ignore") => Self::Ignore,
            Some("decline") => Self::Decline,
            _ => default,
        }
    }
}

/// What a message sent while the session's agent is busy does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BusyMode {
    /// Cancel the running turn; the new message runs next (upstream default).
    #[default]
    Interrupt,
    /// Leave the running turn alone; the new message runs after it.
    Queue,
    /// Inject text into the running turn at its next tool boundary; non-text input and turns that
    /// never reach a boundary fall back to the queue.
    Steer,
}

impl BusyMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "queue" => Self::Queue,
            "steer" => Self::Steer,
            _ => Self::Interrupt,
        }
    }
}

/// Upstream `DEFAULT_UNAUTHORIZED_DM_DECLINE_MESSAGE`.
pub const DEFAULT_DECLINE_MESSAGE: &str = "Hi! I'm a personal assistant and can only chat with my owner, so I can't help you directly. Sorry!";

/// Kanban gateway watcher settings. New in this bounded port and deliberately
/// explicit opt-in: both loops stay disabled unless config/env turns them on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanbanRuntimeSettings {
    pub dispatch_enabled: bool,
    pub notify_enabled: bool,
    pub dispatch_interval_seconds: u64,
    pub notify_interval_seconds: u64,
    pub max_spawn: Option<usize>,
    pub max_in_progress: Option<usize>,
    pub max_in_progress_per_profile: Option<usize>,
    pub dispatch_profiles: Option<Vec<String>>,
    pub failure_limit: i64,
    pub claim_ttl_seconds: i64,
    pub stale_timeout_seconds: i64,
    pub reconcile_orphans: bool,
    pub review_dispatch: bool,
    pub default_assignee: Option<String>,
    pub done_sub_retention_days: i64,
    pub worker_program: Option<String>,
}

impl Default for KanbanRuntimeSettings {
    fn default() -> Self {
        Self {
            dispatch_enabled: false,
            notify_enabled: false,
            dispatch_interval_seconds: 60,
            notify_interval_seconds: 5,
            max_spawn: None,
            max_in_progress: None,
            max_in_progress_per_profile: None,
            dispatch_profiles: None,
            failure_limit: 2,
            claim_ttl_seconds: 1800,
            stale_timeout_seconds: 0,
            reconcile_orphans: true,
            review_dispatch: true,
            default_assignee: None,
            done_sub_retention_days: 30,
            worker_program: None,
        }
    }
}

fn positive_usize(value: Option<&Value>) -> Option<usize> {
    value
        .and_then(Value::as_i64)
        .filter(|number| *number >= 1)
        .map(|number| number as usize)
}

fn positive_i64(value: Option<&Value>, default: i64) -> i64 {
    value
        .and_then(Value::as_i64)
        .filter(|number| *number >= 1)
        .unwrap_or(default)
}

/// Persisted home channel address for one platform (upstream `HomeChannel` in gateway config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeChannel {
    pub chat_id: String,
    pub thread_id: Option<String>,
}

/// When a routed gateway session automatically resets (upstream legacy `SessionResetPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionResetMode {
    /// Only compression and explicit `/new`/`/reset` manage context (default).
    #[default]
    None,
    /// Reset after `idle_minutes` without user activity.
    Idle,
    /// Reset once per day at `at_hour` local time.
    Daily,
    /// Reset on either trigger.
    Both,
}

impl SessionResetMode {
    fn parse(value: Option<&Value>) -> Self {
        match value
            .and_then(Value::as_str)
            .map(|text| text.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("idle") => Self::Idle,
            Some("daily") => Self::Daily,
            Some("both") => Self::Both,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Idle => "idle",
            Self::Daily => "daily",
            Self::Both => "both",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionResetPolicy {
    pub mode: SessionResetMode,
    /// 0-23 local time for daily resets.
    pub at_hour: u32,
    pub idle_minutes: u64,
    pub notify: bool,
    pub notify_exclude_platforms: Vec<String>,
}

impl Default for SessionResetPolicy {
    fn default() -> Self {
        Self {
            mode: SessionResetMode::None,
            at_hour: 4,
            idle_minutes: 1440,
            notify: true,
            notify_exclude_platforms: vec!["api_server".to_owned(), "webhook".to_owned()],
        }
    }
}

impl SessionResetPolicy {
    pub fn from_config(config: &Value) -> Self {
        let gateway = config.get("gateway");
        let block = config
            .get("session_reset")
            .or_else(|| gateway.and_then(|section| section.get("session_reset")));
        let defaults = Self::default();
        let Some(block) = block.and_then(Value::as_object) else {
            return defaults;
        };
        let at_hour = block
            .get("at_hour")
            .and_then(Value::as_i64)
            .filter(|hour| (0..=23).contains(hour))
            .map_or(defaults.at_hour, |hour| hour as u32);
        let idle_minutes = block
            .get("idle_minutes")
            .and_then(Value::as_i64)
            .filter(|minutes| *minutes > 0)
            .map_or(defaults.idle_minutes, |minutes| minutes as u64);
        let notify = match block.get("notify") {
            Some(value) => coerce_bool(Some(value), defaults.notify),
            None => defaults.notify,
        };
        let notify_exclude_platforms = match block.get("notify_exclude_platforms") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.trim().to_ascii_lowercase())
                .filter(|item| !item.is_empty())
                .collect(),
            _ => defaults.notify_exclude_platforms,
        };
        Self {
            mode: SessionResetMode::parse(block.get("mode")),
            at_hour,
            idle_minutes,
            notify,
            notify_exclude_platforms,
        }
    }

    /// Reset reason (`idle`/`daily`) when `updated_at` is overdue at `now`, else `None`.
    pub fn reason(
        &self,
        updated_at: chrono::DateTime<chrono::Local>,
        now: chrono::DateTime<chrono::Local>,
    ) -> Option<&'static str> {
        use chrono::{TimeZone as _, Timelike as _};
        if self.mode == SessionResetMode::None {
            return None;
        }
        if matches!(self.mode, SessionResetMode::Idle | SessionResetMode::Both)
            && now.signed_duration_since(updated_at)
                > chrono::Duration::minutes(self.idle_minutes as i64)
        {
            return Some("idle");
        }
        if matches!(self.mode, SessionResetMode::Daily | SessionResetMode::Both) {
            let date = now.date_naive();
            let today_reset = date.and_hms_opt(self.at_hour, 0, 0)?;
            let today_reset = if now.hour() < self.at_hour {
                today_reset - chrono::Duration::days(1)
            } else {
                today_reset
            };
            let reset_at = chrono::Local
                .from_local_datetime(&today_reset)
                .earliest()
                .or_else(|| chrono::Local.from_local_datetime(&today_reset).latest())?;
            if updated_at < reset_at {
                return Some("daily");
            }
        }
        None
    }

    /// Human-readable cause used in the auto-reset notice.
    pub fn reason_text(&self, reason: &str) -> String {
        match reason {
            "daily" => format!("daily schedule at {}:00", self.at_hour),
            "suspended" => "previous session was stopped or interrupted".to_owned(),
            _ => {
                let hours = self.idle_minutes / 60;
                let minutes = self.idle_minutes % 60;
                if minutes == 0 {
                    format!("inactive for {hours}h")
                } else if hours == 0 {
                    format!("inactive for {minutes}m")
                } else {
                    format!("inactive for {hours}h {minutes}m")
                }
            }
        }
    }

    pub fn excludes_notice(&self, platform: &str) -> bool {
        self.notify_exclude_platforms
            .iter()
            .any(|name| name.eq_ignore_ascii_case(platform))
    }
}

#[derive(Debug, Clone)]
pub struct GatewaySettings {
    pub unauthorized_dm_behavior: DmBehavior,
    pub unauthorized_dm_decline_message: String,
    pub group_sessions_per_user: bool,
    pub thread_sessions_per_user: bool,
    pub reset_triggers: Vec<String>,
    pub busy_input_mode: BusyMode,
    pub bot_loop_guard: BotLoopGuardSettings,
    pub session_reset: SessionResetPolicy,
    /// Mirror the routing index to upstream-compatible `sessions/sessions.json` (default true).
    pub write_sessions_json: bool,
    /// `gateway.unmanaged_idle_exit_seconds`; zero disables the idle-exit hook.
    pub idle_exit_seconds: u64,
    /// Suppress bare silence narration (`*(silent)*`, `🔇`, `.`) on non-cron outbound delivery.
    pub filter_silence_narration: bool,
    /// Auto-transcribe inbound voice notes (`gateway.stt_enabled` / legacy top-level
    /// `stt_enabled` / `stt.enabled`, default true).
    pub stt_enabled: bool,
    /// Echo raw STT transcripts back to the chat (`stt.echo_transcripts`, default true).
    pub stt_echo_transcripts: bool,
    pub platforms: BTreeMap<String, PlatformConfig>,
    pub kanban: KanbanRuntimeSettings,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            unauthorized_dm_behavior: DmBehavior::Pair,
            unauthorized_dm_decline_message: String::new(),
            group_sessions_per_user: true,
            thread_sessions_per_user: false,
            reset_triggers: vec!["/new".to_owned(), "/reset".to_owned()],
            busy_input_mode: BusyMode::Interrupt,
            bot_loop_guard: BotLoopGuardSettings::default(),
            session_reset: SessionResetPolicy::default(),
            write_sessions_json: true,
            idle_exit_seconds: 600,
            filter_silence_narration: true,
            stt_enabled: true,
            stt_echo_transcripts: true,
            platforms: BTreeMap::new(),
            kanban: KanbanRuntimeSettings::default(),
        }
    }
}

fn parse_dispatch_profiles(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value?;
    let names = match value {
        Value::Null => Vec::new(),
        Value::String(text) => text
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        // A malformed present value fails closed (claims nothing).
        _ => Vec::new(),
    };
    Some(names)
}

fn kanban_runtime_settings(
    config: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> KanbanRuntimeSettings {
    let defaults = KanbanRuntimeSettings::default();
    let section = config.get("kanban");
    let get = |key: &str| section.and_then(|value| value.get(key));
    let env_flag = |name: &str| match env(name).map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if matches!(value.as_str(), "0" | "false" | "no" | "off") => Some(false),
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "on") => Some(true),
        _ => None,
    };
    // Explicit opt-in: absent config/env stays disabled even though upstream defaults
    // these watchers on; enabling requires kanban.* true or the env override.
    let dispatch_enabled = env_flag("HERMES_KANBAN_DISPATCH_IN_GATEWAY")
        .or_else(|| match get("dispatch_in_gateway") {
            Some(Value::Bool(flag)) => Some(*flag),
            _ => None,
        })
        .unwrap_or(false);
    let notify_enabled = env_flag("HERMES_KANBAN_NOTIFY_IN_GATEWAY")
        .or_else(|| match get("notify_in_gateway") {
            Some(Value::Bool(flag)) => Some(*flag),
            _ => None,
        })
        .unwrap_or(false);
    let dispatch_interval_seconds = get("dispatch_interval_seconds")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .unwrap_or(defaults.dispatch_interval_seconds);
    let notify_interval_seconds = get("notify_interval_seconds")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .unwrap_or(defaults.notify_interval_seconds);
    let max_spawn = positive_usize(get("max_spawn"));
    let max_in_progress = positive_usize(get("max_in_progress"));
    let max_in_progress_per_profile = positive_usize(get("max_in_progress_per_profile"));
    let dispatch_profiles = parse_dispatch_profiles(get("dispatch_profiles"));
    let failure_limit = get("failure_limit")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 1)
        .unwrap_or(defaults.failure_limit);
    let claim_ttl_seconds = positive_i64(get("claim_ttl_seconds"), defaults.claim_ttl_seconds);
    let stale_timeout_seconds = get("dispatch_stale_timeout_seconds")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
        .unwrap_or(defaults.stale_timeout_seconds);
    let reconcile_orphans = match get("reconcile_orphans") {
        Some(Value::Bool(flag)) => *flag,
        _ => defaults.reconcile_orphans,
    };
    let review_dispatch = match get("review_dispatch") {
        Some(Value::Bool(flag)) => *flag,
        _ => defaults.review_dispatch,
    };
    let default_assignee = get("default_assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let done_sub_retention_days = get("done_sub_retention_days")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
        .unwrap_or(defaults.done_sub_retention_days);
    let worker_program = get("worker_command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    KanbanRuntimeSettings {
        dispatch_enabled,
        notify_enabled,
        dispatch_interval_seconds,
        notify_interval_seconds,
        max_spawn,
        max_in_progress,
        max_in_progress_per_profile,
        dispatch_profiles,
        failure_limit,
        claim_ttl_seconds,
        stale_timeout_seconds,
        reconcile_orphans,
        review_dispatch,
        default_assignee,
        done_sub_retention_days,
        worker_program,
    }
}

/// Python-style truthiness for a YAML bool or a string flag.
fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().map_or(default, |value| value != 0.0),
        _ => default,
    }
}

impl GatewaySettings {
    pub fn load(profile_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        let text = hermes_tools::profile_config::read_config(profile_root)?;
        let config = hermes_config::document::parse_document(&text)
            .context("read the gateway settings in config.yaml")?;
        Ok(Self::from_config(&config, env))
    }

    pub fn from_config(config: &Value, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let gateway = config.get("gateway").and_then(Value::as_object);
        let pick = |key: &str| {
            config
                .get(key)
                .or_else(|| gateway.and_then(|section| section.get(key)))
        };
        let defaults = Self::default();
        let reset_triggers = match pick("reset_triggers") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect(),
            _ => defaults.reset_triggers,
        };
        let idle_exit_seconds = pick("unmanaged_idle_exit_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(defaults.idle_exit_seconds);
        let busy = env("HERMES_GATEWAY_BUSY_INPUT_MODE")
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                config
                    .get("display")
                    .and_then(|display| display.get("busy_input_mode"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let stt_section = config.get("stt");
        let stt_flag = |flat: &str, nested: &str, default: bool| {
            coerce_bool(
                pick(flat).or_else(|| stt_section.and_then(|section| section.get(nested))),
                default,
            )
        };
        Self {
            unauthorized_dm_behavior: DmBehavior::parse(
                pick("unauthorized_dm_behavior"),
                DmBehavior::Pair,
            ),
            unauthorized_dm_decline_message: pick("unauthorized_dm_decline_message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            group_sessions_per_user: coerce_bool(pick("group_sessions_per_user"), true),
            thread_sessions_per_user: coerce_bool(pick("thread_sessions_per_user"), false),
            reset_triggers,
            busy_input_mode: BusyMode::parse(&busy),
            bot_loop_guard: BotLoopGuardSettings::from_config(config),
            session_reset: SessionResetPolicy::from_config(config),
            write_sessions_json: coerce_bool(pick("write_sessions_json"), true),
            idle_exit_seconds,
            filter_silence_narration: coerce_bool(pick("filter_silence_narration"), true),
            stt_enabled: stt_flag("stt_enabled", "enabled", true),
            stt_echo_transcripts: stt_flag("stt_echo_transcripts", "echo_transcripts", true),
            platforms: merge_platforms(config, gateway),
            kanban: kanban_runtime_settings(config, env),
        }
    }

    pub fn platform(&self, name: &str) -> Option<&PlatformConfig> {
        self.platforms.get(name)
    }

    /// The platform's persisted home channel from `platforms.<name>.home_channel`
    /// (`{chat_id, thread_id}` or a bare chat-id string) or the flat `home_chat_id` key.
    pub fn home_channel(&self, name: &str) -> Option<HomeChannel> {
        let platform = self.platforms.get(&name.trim().to_ascii_lowercase())?;
        let extra = &platform.extra;
        let chat = |value: &Value| match value {
            Value::String(text) => {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            }
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        let thread = |value: &Value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        if let Some(home) = extra.get("home_channel").filter(|value| !value.is_null()) {
            if let Some(chat_id) = chat(home) {
                return Some(HomeChannel {
                    chat_id,
                    thread_id: None,
                });
            }
            if let Some(object) = home.as_object() {
                let chat_id = ["chat_id", "id", "chat"]
                    .iter()
                    .find_map(|key| object.get(*key).and_then(&chat))?;
                let thread_id = ["thread_id", "thread"]
                    .iter()
                    .find_map(|key| object.get(*key).and_then(&thread));
                return Some(HomeChannel { chat_id, thread_id });
            }
        }
        let chat_id = ["home_chat_id", "home_channel_id", "home_channel"]
            .iter()
            .find_map(|key| extra.get(*key).and_then(&chat))?;
        let thread_id = ["home_thread_id", "home_channel_thread_id"]
            .iter()
            .find_map(|key| extra.get(*key).and_then(&thread));
        Some(HomeChannel { chat_id, thread_id })
    }

    /// The decline text, or upstream's default when none is configured.
    pub fn decline_message(&self) -> &str {
        if self.unauthorized_dm_decline_message.is_empty() {
            DEFAULT_DECLINE_MESSAGE
        } else {
            &self.unauthorized_dm_decline_message
        }
    }
}

fn merge_platforms(
    config: &Value,
    gateway: Option<&Map<String, Value>>,
) -> BTreeMap<String, PlatformConfig> {
    let mut merged: BTreeMap<String, (Option<bool>, BTreeMap<String, Value>)> = BTreeMap::new();
    let mut merge_block = |name: &str, block: &Value| {
        let Some(block) = block.as_object() else {
            return;
        };
        let slot = merged.entry(name.trim().to_ascii_lowercase()).or_default();
        for (key, value) in block {
            match key.as_str() {
                "enabled" => slot.0 = Some(coerce_bool(Some(value), false)),
                "extra" => {
                    if let Some(extra) = value.as_object() {
                        for (extra_key, extra_value) in extra {
                            slot.1.insert(extra_key.clone(), extra_value.clone());
                        }
                    }
                }
                _ => {
                    slot.1.insert(key.clone(), value.clone());
                }
            }
        }
    };
    // Upstream's top-level `discord:` section holds the platform's gate settings; fold it in
    // below the explicit platform block.
    if let Some(block) = config.get("discord") {
        merge_block("discord", block);
    }
    // Legacy top-level `slack:` settings block, lowest precedence.
    if let Some(block) = config.get("slack") {
        merge_block("slack", block);
    }
    if let Some(blocks) = gateway
        .and_then(|section| section.get("platforms"))
        .and_then(Value::as_object)
    {
        for (name, block) in blocks {
            merge_block(name, block);
        }
    }
    if let Some(blocks) = config.get("platforms").and_then(Value::as_object) {
        for (name, block) in blocks {
            merge_block(name, block);
        }
    }
    if let Some(section) = gateway {
        for name in SHORTHAND_PLATFORMS {
            if let Some(block) = section.get(*name) {
                merge_block(name, block);
            }
        }
    }
    merged
        .into_iter()
        .map(|(name, (enabled, extra))| {
            let config = PlatformConfig {
                enabled: enabled.unwrap_or(false),
                enabled_explicit: enabled.is_some(),
                extra,
            };
            (name, config)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn defaults_match_upstream() {
        let settings = GatewaySettings::from_config(&json!({}), &no_env);
        assert_eq!(settings.unauthorized_dm_behavior, DmBehavior::Pair);
        assert!(settings.group_sessions_per_user);
        assert!(!settings.thread_sessions_per_user);
        assert_eq!(settings.reset_triggers, vec!["/new", "/reset"]);
        assert_eq!(settings.busy_input_mode, BusyMode::Interrupt);
        assert_eq!(settings.idle_exit_seconds, 600);
        assert_eq!(settings.decline_message(), DEFAULT_DECLINE_MESSAGE);
        assert_eq!(BusyMode::parse("steer"), BusyMode::Steer);
        assert_eq!(BusyMode::parse("queue"), BusyMode::Queue);
        let configured = GatewaySettings::from_config(
            &json!({"gateway": {"unmanaged_idle_exit_seconds": 0}}),
            &no_env,
        );
        assert_eq!(configured.idle_exit_seconds, 0);

        let silenced =
            GatewaySettings::from_config(&json!({"filter_silence_narration": false}), &no_env);
        assert!(!silenced.filter_silence_narration);
        let gateway_silenced = GatewaySettings::from_config(
            &json!({"gateway": {"filter_silence_narration": "off"}}),
            &no_env,
        );
        assert!(!gateway_silenced.filter_silence_narration);
        assert!(GatewaySettings::default().filter_silence_narration);
    }

    #[test]
    fn top_level_keys_win_over_the_gateway_section() {
        let config = json!({
            "unauthorized_dm_behavior": "Decline",
            "gateway": {"unauthorized_dm_behavior": "ignore", "group_sessions_per_user": "no",
                        "unauthorized_dm_decline_message": "  go away  "},
            "display": {"busy_input_mode": "queue"},
        });
        let settings = GatewaySettings::from_config(&config, &no_env);
        assert_eq!(settings.unauthorized_dm_behavior, DmBehavior::Decline);
        assert!(!settings.group_sessions_per_user);
        assert_eq!(settings.decline_message(), "go away");
        assert_eq!(settings.busy_input_mode, BusyMode::Queue);
        let env =
            |name: &str| (name == "HERMES_GATEWAY_BUSY_INPUT_MODE").then(|| "interrupt".to_owned());
        assert_eq!(
            GatewaySettings::from_config(&config, &env).busy_input_mode,
            BusyMode::Interrupt
        );
    }

    #[test]
    fn platform_blocks_merge_in_upstream_order() {
        let config = json!({
            "gateway": {
                "platforms": {"telegram": {"enabled": false, "extra": {"a": 1, "b": 1}}},
                "telegram": {"c": 3},
            },
            "platforms": {"Telegram": {"enabled": true, "b": 2}},
        });
        let settings = GatewaySettings::from_config(&config, &no_env);
        let telegram = settings.platform("telegram").unwrap();
        assert!(telegram.enabled);
        assert!(telegram.enabled_explicit);
        assert_eq!(telegram.extra["a"], json!(1));
        assert_eq!(telegram.extra["b"], json!(2));
        assert_eq!(telegram.extra["c"], json!(3));
    }

    #[test]
    fn whatsapp_cloud_and_matrix_config_blocks_parse() {
        let config = json!({
            "gateway": {
                "whatsapp_cloud": {"verify_token": "verify"},
                "matrix": {"homeserver": "https://matrix.example"},
            },
            "platforms": {
                "whatsapp_cloud": {
                    "enabled": true,
                    "phone_number_id": "123",
                    "access_token": "tok",
                    "app_secret": "sec",
                    "webhook_host": "127.0.0.1",
                    "webhook_port": 9000,
                },
                "matrix": {
                    "enabled": "yes",
                    "access_token": "mat",
                    "user_id": "@bot:example.org",
                    "require_mention": false,
                },
            },
        });
        let settings = GatewaySettings::from_config(&config, &no_env);
        let whatsapp = settings.platform("whatsapp_cloud").unwrap();
        assert!(whatsapp.enabled);
        assert_eq!(whatsapp.extra["phone_number_id"], json!("123"));
        assert_eq!(whatsapp.extra["verify_token"], json!("verify"));
        assert_eq!(whatsapp.extra["webhook_port"], json!(9000));
        let matrix = settings.platform("matrix").unwrap();
        assert!(matrix.enabled);
        assert_eq!(matrix.extra["homeserver"], json!("https://matrix.example"));
        assert_eq!(matrix.extra["user_id"], json!("@bot:example.org"));
    }
    #[test]
    fn home_channel_parses_config_object_and_flat_keys() {
        let config = json!({
            "platforms": {
                "telegram": {"home_channel": {"chat_id": 42, "thread_id": "7"}},
                "slack": {"home_channel": "C123"},
                "discord": {"home_chat_id": "D1", "home_thread_id": "9"},
            }
        });
        let settings = GatewaySettings::from_config(&config, &no_env);
        let telegram = settings.home_channel("telegram").unwrap();
        assert_eq!(telegram.chat_id, "42");
        assert_eq!(telegram.thread_id.as_deref(), Some("7"));
        let slack = settings.home_channel("slack").unwrap();
        assert_eq!(slack.chat_id, "C123");
        assert_eq!(slack.thread_id, None);
        let discord = settings.home_channel("discord").unwrap();
        assert_eq!(discord.chat_id, "D1");
        assert_eq!(discord.thread_id.as_deref(), Some("9"));
        assert!(settings.home_channel("matrix").is_none());
    }

    #[test]
    fn bot_loop_guard_and_session_reset_policy_parse() {
        let config = json!({
            "gateway": {
                "bot_loop_guard": {"enabled": true, "max_events": 5, "max_hops": 2,
                    "window_seconds": 60, "cooldown_seconds": 120,
                    "bot_replies_expect_reply": true}
            },
            "session_reset": {"mode": "both", "idle_minutes": 30, "at_hour": 6,
                "notify": false, "notify_exclude_platforms": ["api_server"]}
        });
        let settings = GatewaySettings::from_config(&config, &no_env);
        assert_eq!(settings.bot_loop_guard.max_events, 5);
        assert_eq!(settings.bot_loop_guard.max_hops, 2);
        assert!(settings.bot_loop_guard.bot_replies_expect_reply);
        assert_eq!(settings.session_reset.mode, SessionResetMode::Both);
        assert_eq!(settings.session_reset.idle_minutes, 30);
        assert_eq!(settings.session_reset.at_hour, 6);
        assert!(!settings.session_reset.notify);
        assert!(settings.session_reset.excludes_notice("api_server"));
        assert!(settings.write_sessions_json);

        let defaults = GatewaySettings::from_config(&json!({}), &no_env);
        assert_eq!(defaults.session_reset.mode, SessionResetMode::None);
        assert_eq!(defaults.session_reset.at_hour, 4);
        assert_eq!(defaults.session_reset.idle_minutes, 1440);
        assert!(defaults.session_reset.notify);
        let invalid = GatewaySettings::from_config(
            &json!({"gateway": {"session_reset": {"mode": "daily", "at_hour": 99, "idle_minutes": 0},
                "write_sessions_json": false}}),
            &no_env,
        );
        assert_eq!(invalid.session_reset.mode, SessionResetMode::Daily);
        assert_eq!(invalid.session_reset.at_hour, 4);
        assert_eq!(invalid.session_reset.idle_minutes, 1440);
        assert!(!invalid.write_sessions_json);
    }

    #[test]
    fn session_reset_reason_honours_idle_and_daily_boundaries() {
        use chrono::{Local, TimeZone};
        let policy = SessionResetPolicy {
            mode: SessionResetMode::Both,
            at_hour: 4,
            idle_minutes: 120,
            notify: true,
            notify_exclude_platforms: Vec::new(),
        };
        let now = Local.with_ymd_and_hms(2026, 12, 25, 5, 0, 0).unwrap();
        let fresh = Local.with_ymd_and_hms(2026, 12, 25, 4, 30, 0).unwrap();
        let before_daily = Local.with_ymd_and_hms(2026, 12, 25, 3, 59, 0).unwrap();
        let stale_idle = Local.with_ymd_and_hms(2026, 12, 24, 20, 0, 0).unwrap();
        assert_eq!(policy.reason(fresh, now), None);
        assert_eq!(policy.reason(before_daily, now), Some("daily"));
        assert_eq!(policy.reason(stale_idle, now), Some("idle"));
        let idle_only = SessionResetPolicy {
            mode: SessionResetMode::Idle,
            ..policy.clone()
        };
        assert_eq!(idle_only.reason(before_daily, now), None);
        let none = SessionResetPolicy::default();
        assert_eq!(none.reason(stale_idle, now), None);
    }

    #[test]
    fn kanban_watchers_are_explicit_opt_in_and_env_can_override() {
        let defaults = GatewaySettings::from_config(&json!({}), &no_env);
        assert!(!defaults.kanban.dispatch_enabled);
        assert!(!defaults.kanban.notify_enabled);
        let enabled = GatewaySettings::from_config(
            &json!({"kanban": {
                "dispatch_in_gateway": true,
                "notify_in_gateway": true,
                "dispatch_interval_seconds": 15,
                "max_spawn": 3,
                "max_in_progress": 5,
                "max_in_progress_per_profile": 2,
                "dispatch_profiles": ["worker", " reviewer "],
                "failure_limit": 4,
                "dispatch_stale_timeout_seconds": 300,
                "reconcile_orphans": false,
                "review_dispatch": false,
                "default_assignee": "worker",
                "done_sub_retention_days": 7,
                "worker_command": "/bin/true"
            }}),
            &no_env,
        );
        assert!(enabled.kanban.dispatch_enabled);
        assert!(enabled.kanban.notify_enabled);
        assert_eq!(enabled.kanban.dispatch_interval_seconds, 15);
        assert_eq!(enabled.kanban.max_spawn, Some(3));
        assert_eq!(enabled.kanban.max_in_progress, Some(5));
        assert_eq!(enabled.kanban.max_in_progress_per_profile, Some(2));
        assert_eq!(
            enabled.kanban.dispatch_profiles,
            Some(vec!["worker".to_owned(), "reviewer".to_owned()])
        );
        let csv_profiles = GatewaySettings::from_config(
            &json!({"kanban": {"dispatch_profiles": "ops, coder"}}),
            &no_env,
        );
        assert_eq!(
            csv_profiles.kanban.dispatch_profiles,
            Some(vec!["ops".to_owned(), "coder".to_owned()])
        );
        let empty_profiles =
            GatewaySettings::from_config(&json!({"kanban": {"dispatch_profiles": null}}), &no_env);
        assert_eq!(empty_profiles.kanban.dispatch_profiles, Some(Vec::new()));
        assert_eq!(enabled.kanban.failure_limit, 4);
        assert_eq!(enabled.kanban.stale_timeout_seconds, 300);
        assert!(!enabled.kanban.reconcile_orphans);
        assert!(!enabled.kanban.review_dispatch);
        assert_eq!(enabled.kanban.default_assignee.as_deref(), Some("worker"));
        assert_eq!(enabled.kanban.done_sub_retention_days, 7);
        assert_eq!(enabled.kanban.worker_program.as_deref(), Some("/bin/true"));
        let disabled = GatewaySettings::from_config(
            &json!({"kanban": {"dispatch_in_gateway": true}}),
            &|name| (name == "HERMES_KANBAN_DISPATCH_IN_GATEWAY").then(|| "false".to_owned()),
        );
        assert!(!disabled.kanban.dispatch_enabled);
        let env_on = GatewaySettings::from_config(
            &json!({"kanban": {"notify_in_gateway": false}}),
            &|name| (name == "HERMES_KANBAN_NOTIFY_IN_GATEWAY").then(|| "1".to_owned()),
        );
        assert!(env_on.kanban.notify_enabled);
    }
}
