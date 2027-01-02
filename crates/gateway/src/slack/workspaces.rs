//! Slack multi-workspace token loading and workspace identity.
//!
//! Ports the bounded config slice of upstream `_load_slack_bot_tokens` and
//! `_authenticate_workspace`: the configured bot token may be a comma-separated list, and
//! `<profile>/slack_tokens.json` supplies saved per-workspace OAuth bot tokens
//! (`{team_id: {token, team_name}}`). Each token is authenticated with `auth.test` so inbound
//! events and outbound sends can select the owning workspace's token and bot identity.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

/// Authenticated workspace identity (`auth.test` result plus its bot token).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceIdentity {
    pub team_id: String,
    pub token: String,
    pub bot_user_id: String,
    pub bot_name: Option<String>,
    pub team_name: Option<String>,
}

fn push_tokens(tokens: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    for token in raw.split(',') {
        let token = token.trim();
        if !token.is_empty() && seen.insert(token.to_owned()) {
            tokens.push(token.to_owned());
        }
    }
}

fn push_value_tokens(tokens: &mut Vec<String>, seen: &mut HashSet<String>, value: &Value) {
    match value {
        Value::String(text) => push_tokens(tokens, seen, text),
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push_tokens(tokens, seen, text);
                }
            }
        }
        _ => {}
    }
}

/// One saved `slack_tokens.json` entry: the team key plus optional workspace metadata written by
/// the OAuth/setup flow (`team_id`, `team_name`, `bot_user_id`/`user_id`, `bot_name`/`user_name`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSlackToken {
    pub team_key: String,
    pub token: String,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    pub bot_user_id: Option<String>,
    pub bot_name: Option<String>,
}

fn nonempty_field(entry: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        entry
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// Saved `slack_tokens.json` entries in file/team-key order (entries with a non-empty `token`).
pub fn saved_profile_token_entries(profile: Option<&Path>) -> Vec<SavedSlackToken> {
    let Some(profile) = profile else {
        return Vec::new();
    };
    let path = profile.join("slack_tokens.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let text = text.trim_start_matches('\u{feff}');
    let Ok(Value::Object(saved)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for (team_key, value) in saved {
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty());
        let Some(token) = token else {
            continue;
        };
        if !seen.insert(token.to_owned()) {
            continue;
        }
        let team_id = nonempty_field(&value, &["team_id"]).or_else(|| {
            let key = team_key.trim();
            (!key.is_empty()).then(|| key.to_owned())
        });
        entries.push(SavedSlackToken {
            team_key,
            token: token.to_owned(),
            team_id,
            team_name: nonempty_field(&value, &["team_name"]),
            bot_user_id: nonempty_field(&value, &["bot_user_id", "user_id"]),
            bot_name: nonempty_field(&value, &["bot_name", "user_name"]),
        });
    }
    entries
}

/// Saved `slack_tokens.json` tokens in file/team-key order.
pub fn saved_profile_tokens(profile: Option<&Path>) -> Vec<String> {
    saved_profile_token_entries(profile)
        .into_iter()
        .map(|entry| entry.token)
        .collect()
}

/// Fill missing `auth.test` identity fields from saved token metadata (workspace key/team_id and
/// team/bot labels) so a sparse auth response does not lose workspace identity.
pub fn apply_saved_token_metadata(info: &mut crate::slack::BotInfo, saved: &SavedSlackToken) {
    let empty = |value: &Option<String>| value.as_deref().map(str::trim).is_none_or(str::is_empty);
    if empty(&info.team_id) {
        info.team_id = saved.team_id.clone();
    }
    if empty(&info.team) {
        info.team = saved.team_name.clone();
    }
    if empty(&info.user_id) {
        info.user_id = saved.bot_user_id.clone();
    }
    if empty(&info.user) {
        info.user = saved.bot_name.clone();
    }
}

/// Every configured bot token: comma-separated primary, explicit `bot_tokens`/`tokens` extra,
/// then saved profile tokens, deduplicated in order.
pub fn configured_bot_tokens(
    primary: &str,
    extra: &BTreeMap<String, Value>,
    profile: Option<&Path>,
) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();
    push_tokens(&mut tokens, &mut seen, primary);
    for key in ["bot_tokens", "tokens"] {
        if let Some(value) = extra.get(key) {
            push_value_tokens(&mut tokens, &mut seen, value);
        }
    }
    for token in saved_profile_tokens(profile) {
        push_tokens(&mut tokens, &mut seen, &token);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tokens_load_from_comma_extra_and_saved_file_in_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("slack_tokens.json"),
            r#"{"T2": {"token": "xoxb-saved", "team_name": "Two"}}"#,
        )
        .unwrap();
        let extra = BTreeMap::from([
            ("bot_tokens".to_owned(), json!(["xoxb-extra"])),
            ("tokens".to_owned(), json!("xoxb-extra,xoxb-extra-2")),
        ]);
        let tokens = configured_bot_tokens("xoxb-primary, xoxb-extra", &extra, Some(dir.path()));
        assert_eq!(
            tokens,
            vec!["xoxb-primary", "xoxb-extra", "xoxb-extra-2", "xoxb-saved"]
        );
    }

    #[test]
    fn missing_or_malformed_saved_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("slack_tokens.json"), "not json").unwrap();
        assert!(saved_profile_tokens(Some(dir.path())).is_empty());
        assert!(saved_profile_tokens(None).is_empty());
    }

    #[test]
    fn saved_token_metadata_parses_and_fills_sparse_auth_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("slack_tokens.json"),
            r#"{
                "A_META": {"token": "xoxb-meta", "team_name": "Meta Team", "bot_user_id": "UBOT9", "bot_name": "meta-bot"},
                "B_DUP": {"token": "xoxb-meta", "team_name": "Duplicate"},
                "C_EMPTY": {"token": "  ", "team_name": "No token"}
            }"#,
        )
        .unwrap();
        let entries = saved_profile_token_entries(Some(dir.path()));
        assert_eq!(entries.len(), 1);
        let saved = &entries[0];
        assert_eq!(saved.team_key, "A_META");
        assert_eq!(saved.team_id.as_deref(), Some("A_META"));
        assert_eq!(saved.team_name.as_deref(), Some("Meta Team"));
        assert_eq!(saved.bot_user_id.as_deref(), Some("UBOT9"));
        assert_eq!(saved.bot_name.as_deref(), Some("meta-bot"));

        let mut info = crate::slack::BotInfo {
            user_id: None,
            bot_id: None,
            team_id: None,
            user: Some("auth-name".to_owned()),
            team: None,
        };
        apply_saved_token_metadata(&mut info, saved);
        assert_eq!(info.team_id.as_deref(), Some("A_META"));
        assert_eq!(info.team.as_deref(), Some("Meta Team"));
        assert_eq!(info.user_id.as_deref(), Some("UBOT9"));
        // auth.test identity always wins over saved metadata.
        assert_eq!(info.user.as_deref(), Some("auth-name"));
    }
}
