//! Inbound authorization, ported from upstream `gateway/authz_mixin.py`
//! (`_is_user_authorized`, `_get_unauthorized_dm_behavior`).
//!
//! Order: `{PLATFORM}_ALLOW_ALL_USERS`, the pairing store, then the platform, group and global
//! (`GATEWAY_ALLOWED_USERS`) allowlists; with no allowlist at all, `GATEWAY_ALLOW_ALL_USERS`
//! decides; default deny. A declared `{PLATFORM}_ALLOW_BOTS` of `all` or `mentions` admits
//! bot-authored senders before the human allowlist (upstream Slack workflow bypass). Not ported:
//! chat-scoped config grants, adapter role auth (Discord), own-policy adapters, the bot loop
//! guard, WhatsApp/SimpleX alias matching, and the legacy Telegram group chat grant.

use serde_json::Value;

use crate::pairing::PairingStore;
use crate::platform::{ChatType, PlatformConfig, SessionSource};
use crate::settings::{DmBehavior, GatewaySettings};

/// Authorization env names a platform declares (upstream `PlatformEntry` authz fields).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthzNames {
    pub allowed_users_env: Option<String>,
    pub allow_all_env: Option<String>,
    /// Bot-sender policy (`SLACK_ALLOW_BOTS`: `none`, `mentions`, `all`).
    pub allow_bots_env: Option<String>,
    /// Group-scoped sender allowlist (`TELEGRAM_GROUP_ALLOWED_USERS`).
    pub group_users_env: Option<String>,
    /// Group chat-id allowlist (`TELEGRAM_GROUP_ALLOWED_CHATS`).
    pub group_chats_env: Option<String>,
    /// Whether a configured platform/group allowlist turns DM pairing off by default.
    pub allowlist_suppresses_pairing: bool,
}

impl AuthzNames {
    /// The generic `{PLATFORM}_ALLOWED_USERS` / `{PLATFORM}_ALLOW_ALL_USERS` pair.
    pub fn for_platform(name: &str) -> Self {
        let upper = name.trim().to_ascii_uppercase();
        Self {
            allowed_users_env: Some(format!("{upper}_ALLOWED_USERS")),
            allow_all_env: Some(format!("{upper}_ALLOW_ALL_USERS")),
            ..Self::default()
        }
    }
}

pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn read(env: Env<'_>, name: Option<&str>) -> String {
    name.filter(|name| !name.is_empty())
        .and_then(env)
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn truthy(env: Env<'_>, name: Option<&str>) -> bool {
    matches!(
        read(env, name).to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Upstream `_coerce_allow_set`: a JSON list literal or a comma-separated list.
pub fn allow_set(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw)
    {
        return items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.trim().to_owned(),
                other => other.to_string(),
            })
            .filter(|item| !item.is_empty())
            .collect();
    }
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_group_or_forum(chat_type: ChatType) -> bool {
    matches!(chat_type, ChatType::Group | ChatType::Forum)
}

/// Whether the sender may use the bot.
pub fn is_authorized(
    source: &SessionSource,
    names: &AuthzNames,
    pairing: Option<&PairingStore>,
    env: Env<'_>,
) -> bool {
    is_authorized_with_config(source, names, pairing, env, None)
}

/// [`is_authorized`] with the platform's config block consulted for the bot policy when the env
/// override is unset (upstream `config.extra.allow_bots` fallback).
pub fn is_authorized_with_config(
    source: &SessionSource,
    names: &AuthzNames,
    pairing: Option<&PairingStore>,
    env: Env<'_>,
    config: Option<&PlatformConfig>,
) -> bool {
    // Webhook senders are authenticated at the HTTP edge by the route HMAC secret; the
    // adapter's opaque per-delivery source is trusted here (upstream webhook adapter).
    if matches!(
        source.platform.as_str(),
        "webhook" | "raft" | "msgraph_webhook" | "a2a"
    ) {
        return true;
    }
    let group = is_group_or_forum(source.chat_type);
    let config_list = config
        .and_then(|config| config.extra.get("allowed_users"))
        .map(|value| match value {
            Value::String(text) => allow_set(text),
            Value::Array(items) => items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.trim().to_owned()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .filter(|item| !item.is_empty())
                .collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
    let config_allow_all = config
        .and_then(|config| config.extra.get("allow_all_users"))
        .is_some_and(|value| match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => false,
        });
    let group_chats = if group {
        read(env, names.group_chats_env.as_deref())
    } else {
        String::new()
    };
    // Chat-scoped group allowlists work with or without a sender id and admit bots before the
    // ALLOW_BOTS block runs (upstream `_chat_scoped_grant`; see `gateway/bot_loop_guard.py`).
    if group && !source.chat_id.is_empty() {
        let chats = allow_set(&group_chats);
        if chats
            .iter()
            .any(|chat| chat == "*" || chat == &source.chat_id)
        {
            return true;
        }
    }
    if source.is_bot {
        if let Some(env_name) = names.allow_bots_env.as_deref() {
            let configured = env(env_name).filter(|value| !value.trim().is_empty());
            let raw = configured.or_else(|| {
                config
                    .and_then(|config| config.extra.get("allow_bots"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let mode = raw.unwrap_or_default().trim().to_ascii_lowercase();
            if matches!(mode.as_str(), "all" | "mentions") {
                return true;
            }
        }
        return false;
    }
    let Some(user_id) = source.user_id.as_deref().filter(|id| !id.is_empty()) else {
        return false;
    };
    if truthy(env, names.allow_all_env.as_deref()) || config_allow_all {
        return true;
    }
    if pairing.is_some_and(|store| store.is_approved(source.platform.as_str(), user_id)) {
        return true;
    }
    let platform_list = read(env, names.allowed_users_env.as_deref());
    let group_users = if group {
        read(env, names.group_users_env.as_deref())
    } else {
        String::new()
    };
    let global = read(env, Some("GATEWAY_ALLOWED_USERS"));
    if platform_list.is_empty()
        && group_chats.is_empty()
        && group_users.is_empty()
        && global.is_empty()
        && config_list.is_empty()
    {
        return truthy(env, Some("GATEWAY_ALLOW_ALL_USERS"));
    }
    if group && !source.chat_id.is_empty() {
        // TELEGRAM_GROUP_ALLOWED_USERS was once misused as a chat-ID allowlist; messages
        // starting with `-` are chat grants for backward compatibility.
        let legacy_chats: Vec<String> = allow_set(&group_users)
            .into_iter()
            .filter(|value| value.starts_with('-'))
            .collect();
        if legacy_chats
            .iter()
            .any(|chat| chat == "*" || chat == &source.chat_id)
        {
            return true;
        }
    }
    let is_buzz = source.platform.as_str() == "buzz";
    let normalized_user = if is_buzz {
        crate::buzz::nostr::normalize_user_ref(user_id).unwrap_or_else(|| user_id.to_owned())
    } else {
        user_id.to_owned()
    };
    let mut platform_entries = if platform_list.is_empty() {
        config_list
    } else {
        allow_set(&platform_list)
    };
    if is_buzz {
        for entry in &mut platform_entries {
            if let Some(normalized) = crate::buzz::nostr::normalize_user_ref(entry) {
                *entry = normalized;
            }
        }
    }
    platform_entries
        .into_iter()
        .chain(allow_set(&group_users))
        .chain(allow_set(&global))
        .any(|allowed| {
            allowed == "*"
                || allowed == normalized_user
                || (allowed == user_id)
                || (is_buzz
                    && crate::buzz::nostr::normalize_user_ref(&allowed).as_deref()
                        == Some(normalized_user.as_str()))
        })
}

/// How an unauthorized DM is answered on `platform` (upstream `_get_unauthorized_dm_behavior`).
pub fn unauthorized_dm_behavior(
    settings: &GatewaySettings,
    platform: &str,
    names: &AuthzNames,
    env: Env<'_>,
) -> DmBehavior {
    let config: Option<&PlatformConfig> = settings.platform(platform);
    if let Some(value) = config.and_then(|config| config.extra.get("unauthorized_dm_behavior")) {
        return DmBehavior::parse(Some(value), settings.unauthorized_dm_behavior);
    }
    if platform == "email" {
        return DmBehavior::Ignore;
    }
    if settings.unauthorized_dm_behavior != DmBehavior::Pair {
        return settings.unauthorized_dm_behavior;
    }
    let dm_policy = config
        .and_then(|config| config.extra.get("dm_policy"))
        .and_then(Value::as_str)
        .map(|policy| policy.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match dm_policy.as_str() {
        "pairing" => return DmBehavior::Pair,
        "allowlist" | "disabled" => return DmBehavior::Ignore,
        _ => {}
    }
    let mut keys = vec![Some("GATEWAY_ALLOWED_USERS")];
    if names.allowlist_suppresses_pairing {
        keys.extend([
            names.allowed_users_env.as_deref(),
            names.group_users_env.as_deref(),
            names.group_chats_env.as_deref(),
        ]);
    }
    if keys.into_iter().any(|key| !read(env, key).is_empty()) {
        DmBehavior::Ignore
    } else {
        DmBehavior::Pair
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformId;
    use serde_json::json;
    use std::collections::HashMap;

    fn telegram() -> AuthzNames {
        AuthzNames {
            group_users_env: Some("TELEGRAM_GROUP_ALLOWED_USERS".into()),
            group_chats_env: Some("TELEGRAM_GROUP_ALLOWED_CHATS".into()),
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        }
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn dm(user: &str) -> SessionSource {
        let mut source = SessionSource::new(PlatformId::new("telegram"), user);
        source.user_id = Some(user.to_owned());
        source
    }

    fn group(chat: &str, user: &str) -> SessionSource {
        let mut source = dm(user);
        source.chat_id = chat.to_owned();
        source.chat_type = ChatType::Group;
        source
    }

    #[test]
    fn default_is_deny_unless_allow_all() {
        let names = telegram();
        assert!(!is_authorized(&dm("1"), &names, None, &env(&[])));
        assert!(is_authorized(
            &dm("1"),
            &names,
            None,
            &env(&[("GATEWAY_ALLOW_ALL_USERS", "true")])
        ));
        assert!(is_authorized(
            &dm("1"),
            &names,
            None,
            &env(&[("TELEGRAM_ALLOW_ALL_USERS", "yes")])
        ));
    }

    #[test]
    fn allowlists_union_and_star() {
        let names = telegram();
        let lists = env(&[
            ("TELEGRAM_ALLOWED_USERS", "1, 2"),
            ("GATEWAY_ALLOWED_USERS", "[\"3\"]"),
        ]);
        assert!(is_authorized(&dm("2"), &names, None, &lists));
        assert!(is_authorized(&dm("3"), &names, None, &lists));
        assert!(!is_authorized(&dm("4"), &names, None, &lists));
        // A configured allowlist means GATEWAY_ALLOW_ALL_USERS no longer applies.
        let mixed = env(&[
            ("TELEGRAM_ALLOWED_USERS", "1"),
            ("GATEWAY_ALLOW_ALL_USERS", "1"),
        ]);
        assert!(!is_authorized(&dm("4"), &names, None, &mixed));
        assert!(is_authorized(
            &dm("4"),
            &names,
            None,
            &env(&[("TELEGRAM_ALLOWED_USERS", "*")])
        ));
    }

    #[test]
    fn group_lists_apply_to_groups_only() {
        let names = telegram();
        let lists = env(&[
            ("TELEGRAM_GROUP_ALLOWED_USERS", "5"),
            ("TELEGRAM_GROUP_ALLOWED_CHATS", "-100"),
        ]);
        assert!(is_authorized(&group("-200", "5"), &names, None, &lists));
        assert!(!is_authorized(&dm("5"), &names, None, &lists));
        assert!(is_authorized(&group("-100", "9"), &names, None, &lists));
        assert!(!is_authorized(&group("-300", "9"), &names, None, &lists));
    }

    #[test]
    fn paired_users_bots_and_anonymous_senders() {
        let dir = tempfile::tempdir().unwrap();
        let store = PairingStore::open(dir.path(), None).unwrap();
        let code = store.generate_code("telegram", "8", "").unwrap().unwrap();
        store.approve_code("telegram", &code).unwrap().unwrap();
        let names = telegram();
        let lists = env(&[("TELEGRAM_ALLOWED_USERS", "1")]);
        assert!(is_authorized(&dm("8"), &names, Some(&store), &lists));
        let mut bot = dm("1");
        bot.is_bot = true;
        assert!(!is_authorized(&bot, &names, Some(&store), &lists));
        let mut anonymous = dm("1");
        anonymous.user_id = None;
        assert!(!is_authorized(
            &anonymous,
            &names,
            Some(&store),
            &env(&[("TELEGRAM_ALLOW_ALL_USERS", "1")])
        ));
    }

    #[test]
    fn allow_bots_and_group_chat_grants_admit_bot_senders() {
        let names = AuthzNames {
            allow_bots_env: Some("TELEGRAM_ALLOW_BOTS".into()),
            group_users_env: Some("TELEGRAM_GROUP_ALLOWED_USERS".into()),
            group_chats_env: Some("TELEGRAM_GROUP_ALLOWED_CHATS".into()),
            allowlist_suppresses_pairing: true,
            ..AuthzNames::for_platform("telegram")
        };
        let mut bot = dm("9");
        bot.is_bot = true;
        assert!(!is_authorized(
            &bot,
            &names,
            None,
            &env(&[("TELEGRAM_ALLOWED_USERS", "1")])
        ));
        for mode in ["all", "mentions", "ALL"] {
            assert!(is_authorized(
                &bot,
                &names,
                None,
                &env(&[
                    ("TELEGRAM_ALLOWED_USERS", "1"),
                    ("TELEGRAM_ALLOW_BOTS", mode)
                ])
            ));
        }
        // YAML `allow_bots` fallback when the env var is unset.
        let config = PlatformConfig {
            enabled: true,
            enabled_explicit: true,
            extra: [("allow_bots".to_owned(), json!("all"))]
                .into_iter()
                .collect(),
        };
        assert!(is_authorized_with_config(
            &bot,
            &names,
            None,
            &env(&[("TELEGRAM_ALLOWED_USERS", "1")]),
            Some(&config)
        ));
        // Chat-scoped group allowlist admits bots before the ALLOW_BOTS block runs.
        let mut group_bot = dm("9");
        group_bot.chat_id = "-100".into();
        group_bot.chat_type = ChatType::Group;
        group_bot.is_bot = true;
        assert!(is_authorized(
            &group_bot,
            &names,
            None,
            &env(&[
                ("TELEGRAM_ALLOWED_USERS", "1"),
                ("TELEGRAM_GROUP_ALLOWED_CHATS", "-100")
            ])
        ));
        assert_eq!(
            crate::telegram::authz_names().allow_bots_env.as_deref(),
            Some("TELEGRAM_ALLOW_BOTS")
        );
    }

    #[test]
    fn dm_behavior_resolution_order() {
        let names = telegram();
        let base = GatewaySettings::default();
        assert_eq!(
            unauthorized_dm_behavior(&base, "telegram", &names, &env(&[])),
            DmBehavior::Pair
        );
        let listed = env(&[("TELEGRAM_ALLOWED_USERS", "1")]);
        assert_eq!(
            unauthorized_dm_behavior(&base, "telegram", &names, &listed),
            DmBehavior::Ignore
        );
        // A platform without allowlist_suppresses_pairing keeps pairing despite its own list.
        let generic = AuthzNames::for_platform("matrix");
        let matrix_list = env(&[("MATRIX_ALLOWED_USERS", "1")]);
        assert_eq!(
            unauthorized_dm_behavior(&base, "matrix", &generic, &matrix_list),
            DmBehavior::Pair
        );
        assert_eq!(
            unauthorized_dm_behavior(&base, "email", &generic, &env(&[])),
            DmBehavior::Ignore
        );

        let global = GatewaySettings {
            unauthorized_dm_behavior: DmBehavior::Decline,
            ..GatewaySettings::default()
        };
        assert_eq!(
            unauthorized_dm_behavior(&global, "telegram", &names, &env(&[])),
            DmBehavior::Decline
        );

        let config = json!({"platforms": {"telegram": {"unauthorized_dm_behavior": "pair", "dm_policy": "disabled"}}});
        let per_platform = GatewaySettings::from_config(&config, &|_| None);
        assert_eq!(
            unauthorized_dm_behavior(&per_platform, "telegram", &names, &listed),
            DmBehavior::Pair
        );
        let config = json!({"platforms": {"telegram": {"dm_policy": "allowlist"}}});
        let policy = GatewaySettings::from_config(&config, &|_| None);
        assert_eq!(
            unauthorized_dm_behavior(&policy, "telegram", &names, &env(&[])),
            DmBehavior::Ignore
        );
    }

    #[test]
    fn buzz_npub_allowlist_matches_hex_sender_and_config_allowlist_fallback() {
        let names = AuthzNames::for_platform("buzz");
        let mut source = SessionSource::new(PlatformId::new("buzz"), "channel");
        source.user_id =
            Some("9fd5c7ba6d3ef224da78f541e0fcb9c50f72cc63edb19aae76ac6a0474dfa860".into());
        let npub = "npub1nl2u0wnd8mezfknc74q7pl9ec58h9nrrakce4tnk434qgaxl4psqe5twr6";
        assert!(is_authorized(
            &source,
            &names,
            None,
            &env(&[("BUZZ_ALLOWED_USERS", npub)])
        ));
        assert!(!is_authorized(
            &source,
            &names,
            None,
            &env(&[(
                "BUZZ_ALLOWED_USERS",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )])
        ));
        let config = PlatformConfig {
            enabled: true,
            enabled_explicit: true,
            extra: [("allowed_users".to_owned(), json!(["U1"]))]
                .into_iter()
                .collect(),
        };
        let line_names = AuthzNames::for_platform("line");
        let mut line_source = SessionSource::new(PlatformId::new("line"), "U1");
        line_source.user_id = Some("U1".into());
        assert!(is_authorized_with_config(
            &line_source,
            &line_names,
            None,
            &env(&[]),
            Some(&config)
        ));
    }
}
