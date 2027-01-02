//! Discord live gate re-derivation from a profile's merged platform `extra`
//! (upstream `plugins/platforms/discord/adapter_live_gates.py`).
//!
//! Gates copied at connect time are refreshed whenever the owning profile's `config.yaml` changes:
//! channel allow/ignore/free-response lists, mention/bot gates, per-channel prompts, and the
//! interaction user/role allowlist. Operator env values keep winning over YAML edits.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use super::allowlist::clean_discord_id;
use super::{AllowBots, DiscordConfig};
use crate::channel_config::resolve_channel_prompt;

/// Live Discord channel/mention/bot gates plus the raw platform `extra` (for channel prompts).
#[derive(Debug, Clone)]
pub(super) struct DiscordLiveGates {
    pub require_mention: bool,
    pub thread_require_mention: bool,
    pub allow_bots: AllowBots,
    pub allowed_channels: Vec<String>,
    pub ignored_channels: Vec<String>,
    pub free_response_channels: Vec<String>,
    pub extra: BTreeMap<String, Value>,
}

impl DiscordLiveGates {
    pub(super) fn from_config(config: &DiscordConfig, extra: &BTreeMap<String, Value>) -> Self {
        Self {
            require_mention: config.require_mention,
            thread_require_mention: config.thread_require_mention,
            allow_bots: config.allow_bots,
            allowed_channels: config.allowed_channels.clone(),
            ignored_channels: config.ignored_channels.clone(),
            free_response_channels: config.free_response_channels.clone(),
            extra: extra.clone(),
        }
    }

    pub(super) fn from_extra(
        extra: &BTreeMap<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let config = DiscordConfig::from_extra(extra, env);
        Self::from_config(&config, extra)
    }

    pub(super) fn channel_prompt(
        &self,
        channel_id: &str,
        parent_id: Option<&str>,
    ) -> Option<String> {
        resolve_channel_prompt(&self.extra, channel_id, parent_id)
    }
}

fn env_nonempty(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Parse a gate value from the env-first / extra-fallback upstream precedence.
fn gate_entries(
    extra: &BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
    env_name: &str,
    extra_keys: &[&str],
) -> Vec<String> {
    let raw = env_nonempty(env, env_name).or_else(|| {
        extra_keys.iter().find_map(|key| {
            extra.get(*key).and_then(|value| match value {
                Value::Null => None,
                other => scalar_text(other),
            })
        })
    });
    let Some(raw) = raw else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(raw.trim()) {
        Ok(Value::Array(items)) => items
            .iter()
            .filter_map(scalar_text)
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        _ => raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
    }
}

/// Effective interaction allowlist after a live refresh: configured entries (env wins over config
/// `allow_from`/`allowed_users`/`allowed_roles`) with previously resolved usernames mapped to IDs
/// and every numeric ID / `*` preserved. `configured_users` keeps the cleaned raw entries for a
/// later username-resolution pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LiveAllowlist {
    pub configured_users: HashSet<String>,
    pub users: HashSet<String>,
    pub roles: HashSet<String>,
}

pub(super) fn derive_live_allowlist(
    extra: &BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
    username_to_id: &HashMap<String, String>,
) -> LiveAllowlist {
    let raw_users = gate_entries(
        extra,
        env,
        "DISCORD_ALLOWED_USERS",
        &["allow_from", "allowed_users"],
    );
    let mut configured = HashSet::new();
    let mut users = HashSet::new();
    for entry in raw_users {
        let cleaned = clean_discord_id(&entry);
        if cleaned.is_empty() {
            continue;
        }
        configured.insert(cleaned.clone());
        if let Some(id) = username_to_id.get(&cleaned.to_ascii_lowercase()) {
            users.insert(id.clone());
        } else {
            users.insert(cleaned);
        }
    }
    let roles: HashSet<String> =
        gate_entries(extra, env, "DISCORD_ALLOWED_ROLES", &["allowed_roles"])
            .into_iter()
            .map(|role| clean_discord_id(&role))
            .filter(|role| !role.is_empty())
            .collect();
    LiveAllowlist {
        configured_users: configured,
        users,
        roles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn extra() -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("allowed_roles".to_owned(), json!(["2", "9"])),
            ("allowed_users".to_owned(), json!(["alice", "777"])),
            ("allowed_channels".to_owned(), json!(["100", "#general"])),
            (
                "channel_prompts".to_owned(),
                json!({"100": "Research mode"}),
            ),
            ("require_mention".to_owned(), json!(false)),
        ])
    }

    #[test]
    fn allowlist_resolves_usernames_and_lets_env_win() {
        let extra = extra();
        let mut resolved = HashMap::new();
        resolved.insert("alice".to_owned(), "111".to_owned());
        let allowlist = derive_live_allowlist(&extra, &|_| None, &resolved);
        assert!(allowlist.users.contains("111"));
        assert!(allowlist.users.contains("777"));
        assert!(!allowlist.users.contains("alice"));
        assert!(allowlist.configured_users.contains("alice"));
        assert!(allowlist.roles.contains("2") && allowlist.roles.contains("9"));

        let env = |name: &str| match name {
            "DISCORD_ALLOWED_USERS" => Some("bob".to_owned()),
            "DISCORD_ALLOWED_ROLES" => Some("5".to_owned()),
            _ => None,
        };
        let allowlist = derive_live_allowlist(&extra, &env, &resolved);
        assert!(allowlist.users.contains("bob"));
        assert!(!allowlist.users.contains("111"));
        assert_eq!(allowlist.roles, HashSet::from(["5".to_owned()]));
    }

    #[test]
    fn gates_and_channel_prompts_rebuild_from_extra() {
        let extra = extra();
        let gates = DiscordLiveGates::from_extra(&extra, &|_| None);
        assert!(!gates.require_mention);
        assert!(gates.allowed_channels.contains(&"100".to_owned()));
        assert_eq!(
            gates.channel_prompt("100", None).as_deref(),
            Some("Research mode")
        );

        let env = |name: &str| (name == "DISCORD_REQUIRE_MENTION").then(|| "true".to_owned());
        let gates = DiscordLiveGates::from_extra(&extra, &env);
        assert!(gates.require_mention);
    }
}
