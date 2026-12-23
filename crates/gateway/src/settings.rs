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

use crate::platform::PlatformConfig;

/// Platforms whose `gateway.<name>` shorthand block is honoured.
const SHORTHAND_PLATFORMS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "whatsapp_cloud",
    "matrix",
    "webhook",
    "email",
    "sms",
    "api_server",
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
    /// Leave the running turn alone; the new message runs after it. Upstream's `steer` (inject
    /// into the running turn) is served as `queue` here.
    Queue,
}

impl BusyMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "queue" | "steer" => Self::Queue,
            _ => Self::Interrupt,
        }
    }
}

/// Upstream `DEFAULT_UNAUTHORIZED_DM_DECLINE_MESSAGE`.
pub const DEFAULT_DECLINE_MESSAGE: &str = "Hi! I'm a personal assistant and can only chat with my owner, so I can't help you directly. Sorry!";

#[derive(Debug, Clone)]
pub struct GatewaySettings {
    pub unauthorized_dm_behavior: DmBehavior,
    pub unauthorized_dm_decline_message: String,
    pub group_sessions_per_user: bool,
    pub thread_sessions_per_user: bool,
    pub reset_triggers: Vec<String>,
    pub busy_input_mode: BusyMode,
    pub platforms: BTreeMap<String, PlatformConfig>,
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
            platforms: BTreeMap::new(),
        }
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
            platforms: merge_platforms(config, gateway),
        }
    }

    pub fn platform(&self, name: &str) -> Option<&PlatformConfig> {
        self.platforms.get(name)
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
        assert_eq!(settings.decline_message(), DEFAULT_DECLINE_MESSAGE);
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
}
