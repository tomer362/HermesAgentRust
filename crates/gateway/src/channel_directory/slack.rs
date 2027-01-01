//! Slack channel-directory enumeration (upstream `gateway/channel_directory.py` `_build_slack`).
//!
//! Lists public/private conversations per authenticated workspace through `users.conversations`
//! (paginated, capped at 20 pages), merges session-history DM/group entries, and resolves
//! remaining raw-ID entries (`C0...`/`D0...`/`G0...`) through `conversations.info` + `users.info`
//! once per base conversation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::ChannelEntry;

const SLACK_RAW_ID_PREFIXES: &[&str] = &["C0", "D0", "G0"];

/// Minimal Slack Web API seam used by the directory builder (deterministic fake in tests).
#[async_trait]
pub trait SlackDirectoryApi: Send + Sync {
    async fn post(&self, method: &str, token: &str, body: &Value) -> Result<Value, String>;
}

fn base_id(entry_id: &str) -> &str {
    entry_id.split(':').next().unwrap_or(entry_id)
}

fn has_raw_name(entry: &ChannelEntry) -> bool {
    SLACK_RAW_ID_PREFIXES
        .iter()
        .any(|prefix| entry.name.starts_with(prefix))
}

async fn list_team_channels(
    api: &dyn SlackDirectoryApi,
    token: &str,
    seen_ids: &mut HashSet<String>,
) -> Vec<ChannelEntry> {
    let mut channels = Vec::new();
    let mut cursor: Option<String> = None;
    for _page in 0..20 {
        let mut body = json!({
            "types": "public_channel,private_channel",
            "exclude_archived": true,
            "limit": 200,
        });
        if let Some(cursor) = &cursor {
            body["cursor"] = Value::String(cursor.clone());
        }
        let response = match api.post("users.conversations", token, &body).await {
            Ok(response) => response,
            Err(_) => break,
        };
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            break;
        }
        for channel in response
            .get("channels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(id) = channel
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Some(name) = channel
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            if !seen_ids.insert(id.to_owned()) {
                continue;
            }
            let kind = if channel
                .get("is_private")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "private"
            } else {
                "channel"
            };
            channels.push(ChannelEntry::new(id, name, kind));
        }
        cursor = response
            .get("response_metadata")
            .and_then(|metadata| metadata.get("next_cursor"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|cursor| !cursor.is_empty());
        if cursor.is_none() {
            break;
        }
    }
    channels
}

async fn resolve_base_name(
    api: &dyn SlackDirectoryApi,
    token: &str,
    base: &str,
) -> Option<(String, Option<String>)> {
    let response = api
        .post("conversations.info", token, &json!({"channel": base}))
        .await
        .ok()?;
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let info = response.get("channel")?;
    if info.get("is_im").and_then(Value::as_bool) != Some(true) {
        let name = info
            .get("name")
            .or_else(|| info.get("name_normalized"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())?;
        return Some((name.to_owned(), None));
    }
    let user = info
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|user| !user.is_empty())?;
    let user_response = api
        .post("users.info", token, &json!({"user": user}))
        .await
        .ok()?;
    if user_response.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let user_info = user_response.get("user")?;
    let name = user_info
        .get("profile")
        .and_then(|profile| profile.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            user_info
                .get("real_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
        .or_else(|| {
            user_info
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })?;
    Some((name.to_owned(), Some("dm".to_owned())))
}

/// Build Slack directory entries across `team_tokens` (`(team_id, bot_token)`) plus session
/// history entries (existing DM/group origins with thread-qualified ids).
pub async fn build_slack_channels(
    api: &dyn SlackDirectoryApi,
    team_tokens: &[(String, String)],
    session_entries: Vec<ChannelEntry>,
) -> Vec<ChannelEntry> {
    let mut channels: Vec<ChannelEntry> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for (_team_id, token) in team_tokens {
        if token.trim().is_empty() {
            continue;
        }
        channels.extend(list_team_channels(api, token, &mut seen_ids).await);
    }
    let api_name_lookup: HashMap<String, String> = channels
        .iter()
        .map(|entry| (entry.id.clone(), entry.name.clone()))
        .collect();
    for mut entry in session_entries {
        if entry.id.trim().is_empty() || !seen_ids.insert(entry.id.clone()) {
            continue;
        }
        if has_raw_name(&entry)
            && let Some(name) = api_name_lookup.get(base_id(&entry.id))
        {
            entry.name = name.clone();
        }
        channels.push(entry);
    }
    let Some((_, token)) = team_tokens
        .iter()
        .find(|(_, token)| !token.trim().is_empty())
    else {
        return channels;
    };
    let mut unresolved_bases: Vec<String> = Vec::new();
    for entry in &channels {
        if has_raw_name(entry) {
            let base = base_id(&entry.id).to_owned();
            if !unresolved_bases.contains(&base) {
                unresolved_bases.push(base);
            }
        }
    }
    for base in unresolved_bases {
        let Some((name, resolved_type)) = resolve_base_name(api, token, &base).await else {
            continue;
        };
        for entry in channels.iter_mut() {
            if has_raw_name(entry) && base_id(&entry.id) == base {
                entry.name = name.clone();
                if let Some(kind) = &resolved_type {
                    entry.kind = kind.clone();
                }
            }
        }
    }
    channels
}

/// Shared helper for Slack's `Platform::list_channels` implementation.
pub async fn slack_directory_from_platform(
    api: &dyn SlackDirectoryApi,
    team_tokens: &[(String, String)],
    profile: Option<&std::path::Path>,
) -> Vec<ChannelEntry> {
    let session_entries = profile
        .map(|root| super::build_from_sessions(root, "slack"))
        .unwrap_or_default();
    build_slack_channels(api, team_tokens, session_entries).await
}

/// Convert a dynamic set of `(method, token, body)` calls into a deterministic fake API result.
pub type SlackDirectoryHandler =
    Arc<dyn Fn(&str, &str, &Value) -> Result<Value, String> + Send + Sync>;

pub struct SlackDirectoryClosureApi {
    handler: SlackDirectoryHandler,
}

impl SlackDirectoryClosureApi {
    pub fn new(
        handler: impl Fn(&str, &str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Arc::new(handler),
        }
    }
}

#[async_trait]
impl SlackDirectoryApi for SlackDirectoryClosureApi {
    async fn post(&self, method: &str, token: &str, body: &Value) -> Result<Value, String> {
        (self.handler)(method, token, body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeSlackApi {
        calls: Mutex<Vec<(String, String, Value)>>,
        pages: Mutex<Vec<Value>>,
        info: Mutex<HashMap<String, Value>>,
        users: Mutex<HashMap<String, Value>>,
    }

    impl FakeSlackApi {
        fn new(pages: Vec<Value>) -> Self {
            Self {
                calls: Mutex::default(),
                pages: Mutex::new(pages),
                info: Mutex::default(),
                users: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl SlackDirectoryApi for FakeSlackApi {
        async fn post(&self, method: &str, token: &str, body: &Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), token.to_owned(), body.clone()));
            match method {
                "users.conversations" => {
                    let mut pages = self.pages.lock().unwrap();
                    if pages.is_empty() {
                        Ok(json!({"ok": true, "channels": [], "response_metadata": {}}))
                    } else {
                        Ok(pages.remove(0))
                    }
                }
                "conversations.info" => {
                    let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .info
                        .lock()
                        .unwrap()
                        .get(channel)
                        .cloned()
                        .unwrap_or_else(|| json!({"ok": false, "error": "channel_not_found"})))
                }
                "users.info" => {
                    let user = body.get("user").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .users
                        .lock()
                        .unwrap()
                        .get(user)
                        .cloned()
                        .unwrap_or_else(|| json!({"ok": false, "error": "user_not_found"})))
                }
                _ => Ok(json!({"ok": false, "error": "unknown_method"})),
            }
        }
    }

    #[tokio::test]
    async fn lists_channels_paginates_and_dedupes_across_teams() {
        let api = FakeSlackApi::new(vec![
            json!({
                "ok": true,
                "channels": [
                    {"id": "C0B0QV5434G", "name": "engineering", "is_private": false},
                    {"id": "G123ABCDEF", "name": "secret-chat", "is_private": true},
                    {"id": "", "name": "invalid"}
                ],
                "response_metadata": {"next_cursor": "cur1"}
            }),
            json!({
                "ok": true,
                "channels": [{"id": "C002", "name": "second", "is_private": false}],
                "response_metadata": {"next_cursor": ""}
            }),
        ]);
        let entries =
            build_slack_channels(&api, &[("T1".to_owned(), "xoxb-1".to_owned())], Vec::new()).await;
        let ids: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, HashSet::from(["C0B0QV5434G", "G123ABCDEF", "C002"]));
        let kinds: HashMap<&str, &str> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.kind.as_str()))
            .collect();
        assert_eq!(kinds["C0B0QV5434G"], "channel");
        assert_eq!(kinds["G123ABCDEF"], "private");
        let calls = api.calls.lock().unwrap();
        let list_calls: Vec<&Value> = calls
            .iter()
            .filter(|(method, _, _)| method == "users.conversations")
            .map(|(_, token, body)| {
                assert_eq!(token, "xoxb-1");
                body
            })
            .collect();
        assert_eq!(list_calls.len(), 2);
        assert_eq!(list_calls[0]["types"], "public_channel,private_channel");
        assert_eq!(list_calls[1]["cursor"], "cur1");
    }

    #[tokio::test]
    async fn merges_sessions_and_resolves_raw_names_once_per_base() {
        let api = FakeSlackApi::new(vec![json!({
            "ok": true,
            "channels": [{"id": "C001", "name": "engineering", "is_private": false}],
            "response_metadata": {}
        })]);
        {
            let mut info = api.info.lock().unwrap();
            info.insert(
                "C002".to_owned(),
                json!({"ok": true, "channel": {"name": "support"}}),
            );
            info.insert(
                "D003".to_owned(),
                json!({"ok": true, "channel": {"is_im": true, "user": "U003"}}),
            );
        }
        {
            let mut users = api.users.lock().unwrap();
            users.insert(
                "U003".to_owned(),
                json!({"ok": true, "user": {"profile": {"display_name": "Ann"}, "real_name": "Ann Smith"}}),
            );
        }
        let sessions = vec![
            ChannelEntry::new("C001:111", "C001:111", "channel"),
            ChannelEntry::new("C001:222", "C001:222", "channel"),
            ChannelEntry::new("C002:333", "C002:333", "channel"),
            ChannelEntry::new("D003:444", "D003:444", "channel"),
            ChannelEntry::new("D004", "D004", "channel"),
            ChannelEntry::new("C001", "already", "channel"),
        ];
        let entries =
            build_slack_channels(&api, &[("T1".to_owned(), "xoxb-1".to_owned())], sessions).await;
        let by_id: HashMap<&str, &ChannelEntry> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        assert_eq!(by_id["C001:111"].name, "engineering");
        assert_eq!(by_id["C001:222"].name, "engineering");
        assert_eq!(by_id["C002:333"].name, "support");
        assert_eq!(by_id["D003:444"].name, "Ann");
        assert_eq!(by_id["D003:444"].kind, "dm");
        assert_eq!(by_id["D004"].name, "D004");
        let calls = api.calls.lock().unwrap();
        let info_channels: Vec<&str> = calls
            .iter()
            .filter(|(method, _, _)| method == "conversations.info")
            .map(|(_, _, body)| body["channel"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(info_channels, vec!["C002", "D003", "D004"]);
        assert_eq!(
            calls
                .iter()
                .filter(|(method, _, _)| method == "users.info")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn missing_team_tokens_falls_back_to_session_entries() {
        let api = FakeSlackApi::new(Vec::new());
        let entries =
            build_slack_channels(&api, &[], vec![ChannelEntry::new("D123", "Alice", "dm")]).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "D123");
        assert!(api.calls.lock().unwrap().is_empty());
    }
}
