//! Profile-based routing (`gateway.profile_routes` in config.yaml).
//!
//! Bounded port of upstream `gateway/profile_routing.py`: matching is conjunctive and the highest
//! additive specificity wins (user_id 16, thread_id 8, chat_id 4, guild_id 2). A route applies only
//! to messages received by the bot of its `bot_profile` (default: the shared default-profile bot).

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRoute {
    pub name: String,
    pub platform: String,
    pub profile: String,
    pub guild_id: Option<String>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub user_id: Option<String>,
    pub enabled: bool,
    pub bot_profile: Option<String>,
}

impl ProfileRoute {
    pub fn specificity(&self) -> u8 {
        2 * u8::from(self.guild_id.is_some())
            + 4 * u8::from(self.chat_id.is_some())
            + 8 * u8::from(self.thread_id.is_some())
            + 16 * u8::from(self.user_id.is_some())
    }

    /// Whether every discriminator this route declares matches the inbound source.
    #[allow(clippy::too_many_arguments)]
    pub fn matches(
        &self,
        platform: &str,
        guild_id: Option<&str>,
        chat_id: Option<&str>,
        thread_id: Option<&str>,
        parent_chat_id: Option<&str>,
        adapter_profile: Option<&str>,
        user_id: Option<&str>,
    ) -> bool {
        if !self.enabled || self.platform != platform {
            return false;
        }
        if self.bot_profile.as_deref() != normalize_bot_profile(adapter_profile) {
            return false;
        }
        if let Some(expected) = &self.user_id
            && (expected.trim().is_empty() || Some(expected.as_str()) != user_id)
        {
            return false;
        }
        if self
            .thread_id
            .as_deref()
            .is_some_and(|expected| Some(expected) != thread_id)
        {
            return false;
        }
        if let Some(expected) = &self.chat_id
            && Some(expected.as_str()) != chat_id
            && Some(expected.as_str()) != parent_chat_id
        {
            return false;
        }
        if let Some(expected) = &self.guild_id
            && Some(expected.as_str()) != guild_id
        {
            return false;
        }
        true
    }
}

fn normalize_bot_profile(name: Option<&str>) -> Option<&str> {
    name.map(str::trim)
        .filter(|name| !name.is_empty() && *name != "default")
}

fn coerce_route_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(number.to_string())
        }
        Some(Value::Bool(_)) | Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

fn valid_profile_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    if name == "default" {
        return Some(name);
    }
    let bytes = name.as_bytes();
    if bytes.len() > 64
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    if matches!(name.as_str(), "hermes" | "test" | "tmp" | "root" | "sudo") {
        return None;
    }
    Some(name)
}

/// Parse `gateway.profile_routes` (or top-level `profile_routes`) sorted most-specific-first.
pub fn parse_profile_routes(config: &Value) -> Vec<ProfileRoute> {
    let raw = config
        .get("gateway")
        .and_then(|gateway| gateway.get("profile_routes"))
        .or_else(|| config.get("profile_routes"));
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut routes = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let platform = object
            .get("platform")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let profile = object
            .get("profile")
            .and_then(Value::as_str)
            .and_then(valid_profile_name);
        let (Some(platform), Some(profile)) = (platform, profile) else {
            continue;
        };
        if object.get("user_id").is_some_and(|value| match value {
            Value::Null => true,
            Value::String(text) => text.trim().is_empty(),
            _ => false,
        }) {
            continue;
        }
        let enabled = match object.get("enabled") {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            _ => true,
        };
        let bot_profile = object
            .get("bot_profile")
            .and_then(Value::as_str)
            .map(|name| name.trim().to_owned())
            .and_then(|name| {
                (!name.is_empty() && name != "default").then(|| name.to_ascii_lowercase())
            });
        routes.push(ProfileRoute {
            name: object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            platform: platform.to_ascii_lowercase(),
            profile,
            guild_id: coerce_route_id(object.get("guild_id")),
            chat_id: coerce_route_id(object.get("chat_id")),
            thread_id: coerce_route_id(object.get("thread_id")),
            user_id: coerce_route_id(object.get("user_id")),
            enabled,
            bot_profile,
        });
    }
    routes.sort_by_key(|route| std::cmp::Reverse(route.specificity()));
    routes
}

/// Return the first (most specific) matching route.
#[allow(clippy::too_many_arguments)]
pub fn match_profile_route<'a>(
    routes: &'a [ProfileRoute],
    platform: &str,
    guild_id: Option<&str>,
    chat_id: Option<&str>,
    thread_id: Option<&str>,
    parent_chat_id: Option<&str>,
    adapter_profile: Option<&str>,
    user_id: Option<&str>,
) -> Option<&'a ProfileRoute> {
    routes.iter().find(|route| {
        route.matches(
            platform,
            guild_id,
            chat_id,
            thread_id,
            parent_chat_id,
            adapter_profile,
            user_id,
        )
    })
}

/// Whether a profile home carries the `gateway.parked` stop marker (`hermes -p X gateway stop`).
/// The marker contents are irrelevant; a parked profile is not served and webhook deliveries to
/// it answer retryable 503 so the provider redelivers after a rescan.
pub fn profile_is_parked(profile_root: &std::path::Path) -> bool {
    profile_root.join("gateway.parked").exists()
}

/// Resolve a bare webhook delivery's routed profile from its base profile config. An explicit
/// `/p/<profile>/` prefix wins and is resolved by the caller before this check.
pub fn webhook_profile_for_route(
    profile_root: &std::path::Path,
    route_name: &str,
) -> Option<String> {
    let raw = hermes_config::profile_config::read_config(profile_root).ok()?;
    let config = hermes_config::document::parse_document(&raw).ok()?;
    let routes = parse_profile_routes(&config);
    let user_id = format!("webhook:{route_name}");
    let matched = match_profile_route(
        &routes,
        "webhook",
        None,
        None,
        None,
        None,
        None,
        Some(&user_id),
    )?;
    (matched.profile != "default").then(|| matched.profile.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn specificity_wins_and_routes_match_conjunctively() {
        let config = json!({"gateway": {"profile_routes": [
            {"name": "platform-wide", "platform": "webhook", "profile": "default"},
            {"name": "ops-route", "platform": "webhook", "profile": "Ops", "user_id": "webhook:deploy"},
            {"name": "chat-route", "platform": "discord", "profile": "work", "chat_id": 123},
            {"name": "thread-route", "platform": "discord", "profile": "deep", "chat_id": "123", "thread_id": "t1"},
            {"name": "disabled", "platform": "webhook", "profile": "off", "user_id": "webhook:deploy", "enabled": false},
            {"name": "bad", "platform": "webhook", "profile": "../escape", "user_id": "webhook:deploy"},
            {"name": "bad-user", "platform": "webhook", "profile": "ok", "user_id": "  "},
        ]}});
        let routes = parse_profile_routes(&config);
        assert_eq!(routes.len(), 5);
        // user_id route (16) beats platform-wide (0).
        let matched = match_profile_route(
            &routes,
            "webhook",
            None,
            None,
            None,
            None,
            None,
            Some("webhook:deploy"),
        )
        .unwrap();
        assert_eq!(matched.profile, "ops");
        // Thread route (12) beats chat route (4); numeric chat ids coerce to strings.
        let matched = match_profile_route(
            &routes,
            "discord",
            None,
            Some("123"),
            Some("t1"),
            None,
            None,
            Some("user"),
        )
        .unwrap();
        assert_eq!(matched.profile, "deep");
        let matched = match_profile_route(
            &routes,
            "discord",
            None,
            Some("123"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(matched.profile, "work");
        // bot_profile scopes the route to the bot that received the message.
        assert!(
            match_profile_route(
                &routes,
                "discord",
                None,
                Some("123"),
                None,
                None,
                Some("other"),
                None,
            )
            .is_none()
        );
        // Disabled route does not match; main webhook profile still resolves to default.
        let matched = match_profile_route(
            &routes,
            "webhook",
            None,
            None,
            None,
            None,
            None,
            Some("webhook:other"),
        )
        .unwrap();
        assert_eq!(matched.profile, "default");
    }

    #[test]
    fn webhook_bare_route_resolves_routed_profile_from_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "gateway:\n  profile_routes:\n    - platform: webhook\n      profile: ops\n      user_id: webhook:deploy\n",
        )
        .unwrap();
        assert_eq!(
            webhook_profile_for_route(dir.path(), "deploy").as_deref(),
            Some("ops")
        );
        assert_eq!(webhook_profile_for_route(dir.path(), "other"), None);
    }
}
