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

/// Saved `slack_tokens.json` tokens in file/team-key order (`[_]token` entries only).
pub fn saved_profile_tokens(profile: Option<&Path>) -> Vec<String> {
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
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();
    for value in saved.values() {
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty());
        if let Some(token) = token
            && seen.insert(token.to_owned())
        {
            tokens.push(token.to_owned());
        }
    }
    tokens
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
}
