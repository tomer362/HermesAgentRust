//! Discord username-to-ID allowlist resolution.
//!
//! Ports `_resolve_allowed_usernames` and `_clean_discord_id` from upstream
//! `plugins/platforms/discord/adapter.py`: numeric IDs and `*` pass through, while configured
//! usernames are resolved against guild member usernames (the unique account username only;
//! display names and server nicknames are user-chosen and must never satisfy an allowlist entry).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::DiscordPlatform;

/// Upstream `_clean_discord_id`: strip pasted prefixes (`user:123`, `<@123>`, `<@!123>`).
pub fn clean_discord_id(raw: &str) -> String {
    let mut entry = raw.trim().to_owned();
    if entry.starts_with("<@") && entry.ends_with('>') {
        entry = entry
            .trim_start_matches('<')
            .trim_start_matches('@')
            .trim_start_matches('!')
            .trim_end_matches('>')
            .to_owned();
    }
    if entry.to_ascii_lowercase().starts_with("user:") {
        entry = entry[5..].to_owned();
    }
    entry.trim().to_owned()
}

fn is_numeric_id(entry: &str) -> bool {
    !entry.is_empty() && entry.chars().all(|ch| ch.is_ascii_digit())
}

fn member_username(member: &Value) -> Option<(String, String)> {
    let user = member.get("user").unwrap_or(member);
    let id = user.get("id")?;
    let id = match id {
        Value::String(text) if !text.trim().is_empty() => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    let username = user
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?
        .to_ascii_lowercase();
    Some((username, id))
}

impl DiscordPlatform {
    async fn member_guild_ids(&self) -> Vec<String> {
        let mut ids: HashSet<String> = self
            .guilds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        {
            let channels = self
                .channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for info in channels.values() {
                if let Some(guild_id) = info.guild_id.as_deref().filter(|id| !id.is_empty()) {
                    ids.insert(guild_id.to_owned());
                }
            }
        }
        if ids.is_empty()
            && let Ok(payload) = self
                .request(
                    reqwest::Method::GET,
                    "users/@me/guilds",
                    None,
                    std::time::Duration::from_secs(15),
                )
                .await
        {
            let guilds = payload
                .as_array()
                .cloned()
                .or_else(|| payload.get("guilds").and_then(Value::as_array).cloned())
                .unwrap_or_default();
            for guild in guilds {
                if let Some(id) = guild
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    ids.insert(id.to_owned());
                }
            }
            let mut cache = self
                .guilds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.extend(ids.iter().cloned());
        }
        let mut sorted: Vec<String> = ids.into_iter().collect();
        sorted.sort();
        sorted
    }

    /// Resolve configured usernames to numeric IDs and update the effective `allowed_users`
    /// snapshot used by slash-command and component authorization. Returns the resolved IDs.
    pub async fn resolve_allowed_usernames(&self) -> Vec<String> {
        let configured_entries: HashSet<String> = self
            .configured_allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|entry| clean_discord_id(entry))
            .filter(|entry| !entry.is_empty())
            .collect();
        if configured_entries.is_empty() {
            return Vec::new();
        }

        let configured_names: HashSet<String> = configured_entries
            .iter()
            .filter(|entry| entry.as_str() != "*" && !is_numeric_id(entry))
            .map(|entry| entry.to_ascii_lowercase())
            .collect();

        let prior = self
            .username_to_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut resolved: HashMap<String, String> = prior
            .into_iter()
            .filter(|(name, _)| configured_names.contains(name))
            .collect();

        if !configured_names.is_empty() {
            let mut to_resolve: HashSet<String> = configured_names
                .iter()
                .filter(|name| !resolved.contains_key(*name))
                .cloned()
                .collect();
            if !to_resolve.is_empty() {
                for guild_id in self.member_guild_ids().await {
                    let mut after: Option<String> = None;
                    for _page in 0..10 {
                        let mut path = format!("guilds/{guild_id}/members?limit=1000");
                        if let Some(after) = after.as_deref() {
                            path.push_str(&format!("&after={after}"));
                        }
                        let Ok(payload) = self
                            .request(
                                reqwest::Method::GET,
                                &path,
                                None,
                                std::time::Duration::from_secs(30),
                            )
                            .await
                        else {
                            break;
                        };
                        let members = payload
                            .as_array()
                            .cloned()
                            .or_else(|| payload.get("members").and_then(Value::as_array).cloned())
                            .unwrap_or_default();
                        let page_len = members.len();
                        let mut last_id = None;
                        for member in &members {
                            if let Some((username, id)) = member_username(member) {
                                last_id = Some(id.clone());
                                if to_resolve.remove(&username) {
                                    resolved.insert(username, id);
                                }
                            }
                        }
                        if page_len < 1000 {
                            break;
                        }
                        match last_id {
                            Some(id) if after.as_deref() != Some(id.as_str()) => after = Some(id),
                            _ => break,
                        }
                    }
                    if to_resolve.is_empty() {
                        break;
                    }
                }
            }
        }

        let mut effective = HashSet::new();
        for entry in &configured_entries {
            if entry == "*" || is_numeric_id(entry) {
                effective.insert(entry.clone());
            } else if let Some(id) = resolved.get(&entry.to_ascii_lowercase()) {
                effective.insert(id.clone());
            }
        }
        let resolved_ids: Vec<String> = effective
            .iter()
            .filter(|entry| entry.as_str() != "*" && is_numeric_id(entry))
            .cloned()
            .collect();
        {
            let mut allowed = self
                .allowed_users
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *allowed = effective;
        }
        *self
            .username_to_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = resolved;
        resolved_ids
    }

    /// Current effective allowlist snapshot (post username resolution).
    pub fn allowed_users_snapshot(&self) -> HashSet<String> {
        self.allowed_users
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Username -> ID mappings resolved for this connection.
    pub fn username_to_id_snapshot(&self) -> HashMap<String, String> {
        self.username_to_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_cleaned_and_recognized() {
        assert_eq!(clean_discord_id(" user:123 "), "123");
        assert_eq!(clean_discord_id("<@123>"), "123");
        assert_eq!(clean_discord_id("<@!123>"), "123");
        assert_eq!(clean_discord_id(" Alice "), "Alice");
        assert!(is_numeric_id("123"));
        assert!(!is_numeric_id("alice"));
        assert!(!is_numeric_id("12a"));
    }
}
