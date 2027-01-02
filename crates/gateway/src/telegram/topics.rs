//! Telegram DM (private chat) topic creation, rename and durable lane persistence.
//!
//! Modelled on upstream `plugins/platforms/telegram/adapter.py` (`ensure_dm_topic`,
//! `_create_dm_topic`, `rename_dm_topic`, `_persist_dm_topic_thread_id`, `_setup_dm_topics`).
//! Bindings live in `<profile>/gateway/telegram_dm_topics.json` using the same
//! `[{"chat_id", "topics": [{"name", "thread_id", ...}]}]` shape as `extra.dm_topics` so the
//! channel directory and senders can consume either source.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::TelegramPlatform;

pub const DM_TOPICS_DIR: &str = "gateway";
pub const DM_TOPICS_FILENAME: &str = "telegram_dm_topics.json";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// `<profile>/gateway/telegram_dm_topics.json`.
pub fn dm_topics_path(profile: &Path) -> PathBuf {
    profile.join(DM_TOPICS_DIR).join(DM_TOPICS_FILENAME)
}

fn read_entries(profile: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(dm_topics_path(profile)) else {
        return Vec::new();
    };
    let text = text.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(entries)) => entries
            .into_iter()
            .filter(|entry| entry.is_object())
            .collect(),
        _ => Vec::new(),
    }
}

fn write_entries(profile: &Path, entries: &[Value]) -> std::io::Result<()> {
    let path = dm_topics_path(profile);
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    let text = serde_json::to_string_pretty(&Value::Array(entries.to_vec()))
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temporary, text.as_bytes())?;
    std::io::Write::write_all(&mut temporary, b"\n")?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn id_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
}

fn id_number(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn configured_topic<'a>(
    extra: Option<&'a std::collections::BTreeMap<String, Value>>,
    chat_id: &str,
    name: &str,
) -> Option<&'a Map<String, Value>> {
    let entries = extra?.get("dm_topics")?.as_array()?;
    for entry in entries {
        if id_string(entry.get("chat_id")).as_deref() != Some(chat_id) {
            continue;
        }
        let Some(topics) = entry.get("topics").and_then(Value::as_array) else {
            continue;
        };
        for topic in topics {
            if topic.get("name").and_then(Value::as_str).map(str::trim) == Some(name) {
                return topic.as_object();
            }
        }
    }
    None
}

fn persisted_thread_id(profile: Option<&Path>, chat_id: &str, name: &str) -> Option<i64> {
    let entries = read_entries(profile?);
    for entry in entries {
        if id_string(entry.get("chat_id")).as_deref() != Some(chat_id) {
            continue;
        }
        let Some(topics) = entry.get("topics").and_then(Value::as_array) else {
            continue;
        };
        for topic in topics {
            if topic.get("name").and_then(Value::as_str).map(str::trim) == Some(name) {
                return id_number(topic.get("thread_id"));
            }
        }
    }
    None
}

fn persisted_name_for_thread(
    profile: Option<&Path>,
    chat_id: &str,
    thread_id: &str,
) -> Option<String> {
    let entries = read_entries(profile?);
    for entry in entries {
        if id_string(entry.get("chat_id")).as_deref() != Some(chat_id) {
            continue;
        }
        let Some(topics) = entry.get("topics").and_then(Value::as_array) else {
            continue;
        };
        for topic in topics {
            if id_string(topic.get("thread_id")).as_deref() == Some(thread_id) {
                return topic
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
            }
        }
    }
    None
}

fn persist_thread_id(
    profile: Option<&Path>,
    chat_id: &str,
    name: &str,
    thread_id: i64,
    replace_existing: bool,
    icon_color: Option<&Value>,
    icon_custom_emoji_id: Option<&str>,
) {
    let Some(profile) = profile else {
        return;
    };
    let mut entries = read_entries(profile);
    let chat_id_number = chat_id.parse::<i64>().ok();
    let chat_position = entries.iter().position(|entry| {
        id_string(entry.get("chat_id")).as_deref() == Some(chat_id)
            || (chat_id_number.is_some() && id_number(entry.get("chat_id")) == chat_id_number)
    });
    let chat_index = match chat_position {
        Some(index) => index,
        None => {
            entries.push(json!({
                "chat_id": chat_id_number.map_or_else(|| json!(chat_id), |id| json!(id)),
                "topics": [],
            }));
            entries.len() - 1
        }
    };
    let Some(chat_entry) = entries.get_mut(chat_index).and_then(Value::as_object_mut) else {
        return;
    };
    let topics = chat_entry
        .entry("topics".to_owned())
        .or_insert_with(|| json!([]));
    if !topics.is_array() {
        *topics = json!([]);
    }
    let Some(topics_array) = topics.as_array_mut() else {
        return;
    };
    let topic_conf = topics_array.iter_mut().find_map(|topic| {
        (topic.get("name").and_then(Value::as_str).map(str::trim) == Some(name))
            .then(|| topic.as_object_mut())
            .flatten()
    });
    if let Some(topic_conf) = topic_conf {
        let existing = id_number(topic_conf.get("thread_id"));
        if existing.is_none() || (replace_existing && existing != Some(thread_id)) {
            topic_conf.insert("thread_id".to_owned(), json!(thread_id));
            topic_conf.insert("name".to_owned(), json!(name));
            if let Some(color) = icon_color {
                topic_conf.insert("icon_color".to_owned(), color.clone());
            }
            if let Some(custom) = icon_custom_emoji_id {
                topic_conf.insert("icon_custom_emoji_id".to_owned(), json!(custom));
            }
        }
    } else {
        let mut topic = Map::new();
        topic.insert("name".to_owned(), json!(name));
        topic.insert("thread_id".to_owned(), json!(thread_id));
        if let Some(color) = icon_color {
            topic.insert("icon_color".to_owned(), color.clone());
        }
        if let Some(custom) = icon_custom_emoji_id {
            topic.insert("icon_custom_emoji_id".to_owned(), json!(custom));
        }
        topics_array.push(Value::Object(topic));
    }
    if let Err(error) = write_entries(profile, &entries) {
        eprintln!("[telegram] failed to persist DM topic thread_id: {error}");
    }
}

fn persist_rename(profile: Option<&Path>, chat_id: &str, thread_id: &str, name: &str) {
    let Some(profile) = profile else {
        return;
    };
    let mut entries = read_entries(profile);
    let mut changed = false;
    for entry in &mut entries {
        if id_string(entry.get("chat_id")).as_deref() != Some(chat_id) {
            continue;
        }
        let Some(topics) = entry.get_mut("topics").and_then(Value::as_array_mut) else {
            continue;
        };
        for topic in topics {
            if id_string(topic.get("thread_id")).as_deref() == Some(thread_id)
                && let Some(object) = topic.as_object_mut()
            {
                object.insert("name".to_owned(), json!(name));
                changed = true;
            }
        }
    }
    if changed && let Err(error) = write_entries(profile, &entries) {
        eprintln!("[telegram] failed to persist DM topic rename: {error}");
    }
}

#[derive(Debug, Clone)]
struct ConfiguredTopic {
    chat_id: String,
    name: String,
    thread_id: Option<i64>,
}

/// Extract configured `extra.dm_topics` lane entries.
fn configured_topics(
    extra: Option<&std::collections::BTreeMap<String, Value>>,
) -> Vec<ConfiguredTopic> {
    let Some(entries) = extra
        .and_then(|extra| extra.get("dm_topics"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries {
        let Some(chat_id) = id_string(entry.get("chat_id")) else {
            continue;
        };
        let Some(topics) = entry.get("topics").and_then(Value::as_array) else {
            continue;
        };
        for topic in topics {
            let Some(name) = topic
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            out.push(ConfiguredTopic {
                chat_id: chat_id.clone(),
                name: name.to_owned(),
                thread_id: id_number(topic.get("thread_id")),
            });
        }
    }
    out
}

impl TelegramPlatform {
    fn topic_cache_key(chat_id: i64, name: &str) -> String {
        format!("{chat_id}:{name}")
    }

    fn cached_topic(&self, chat_id: i64, name: &str) -> Option<i64> {
        let key = Self::topic_cache_key(chat_id, name);
        self.topic_lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .copied()
    }

    fn cache_topic(&self, chat_id: i64, name: &str, thread_id: i64) {
        let key = Self::topic_cache_key(chat_id, name);
        self.topic_lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, thread_id);
    }

    pub(super) fn has_dm_topics_to_setup(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| !configured_topics(Some(&config.extra)).is_empty())
            || self
                .profile
                .as_deref()
                .is_some_and(|profile| dm_topics_path(profile).is_file())
    }

    /// Load persisted/config lane ids into the in-memory cache and create configured topics that
    /// have no saved `thread_id` yet. Returns the resolved topic thread ids.
    pub async fn setup_dm_topics(&self) -> Vec<String> {
        let mut resolved = Vec::new();
        if let Some(profile) = self.profile.as_deref() {
            for entry in read_entries(profile) {
                let Some(chat_id) = id_string(entry.get("chat_id")) else {
                    continue;
                };
                let Some(chat_id_int) = chat_id.parse::<i64>().ok() else {
                    continue;
                };
                let Some(topics) = entry.get("topics").and_then(Value::as_array) else {
                    continue;
                };
                for topic in topics {
                    let Some(name) = topic
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    else {
                        continue;
                    };
                    if let Some(thread_id) = id_number(topic.get("thread_id")) {
                        self.cache_topic(chat_id_int, name, thread_id);
                    }
                }
            }
        }
        let extra = self.config.as_ref().map(|config| &config.extra);
        for configured in configured_topics(extra) {
            if let Some(thread_id) = configured.thread_id {
                if let Ok(chat_id_int) = configured.chat_id.parse::<i64>() {
                    self.cache_topic(chat_id_int, &configured.name, thread_id);
                    resolved.push(thread_id.to_string());
                }
                continue;
            }
            if let Some(thread_id) = self
                .ensure_dm_topic(&configured.chat_id, &configured.name, false)
                .await
            {
                resolved.push(thread_id);
            }
        }
        resolved
    }

    /// Return a private-chat topic thread id, creating and persisting it through
    /// `createForumTopic` when no cached/config/persisted lane exists. Returns `None` for
    /// non-numeric chat ids, blank names or Telegram creation errors (duplicate/not-a-forum are
    /// swallowed and logged, matching upstream).
    pub async fn ensure_dm_topic(
        &self,
        chat_id: &str,
        topic_name: &str,
        force_create: bool,
    ) -> Option<String> {
        let name = topic_name.trim();
        if name.is_empty() {
            return None;
        }
        let chat_id_int = chat_id.trim().parse::<i64>().ok()?;
        let chat_key = chat_id_int.to_string();
        if !force_create && let Some(thread_id) = self.cached_topic(chat_id_int, name) {
            return Some(thread_id.to_string());
        }
        let extra = self.config.as_ref().map(|config| &config.extra);
        let topic_conf = configured_topic(extra, &chat_key, name);
        if !force_create
            && let Some(configured) = topic_conf.and_then(|topic| id_number(topic.get("thread_id")))
        {
            self.cache_topic(chat_id_int, name, configured);
            return Some(configured.to_string());
        }
        if !force_create
            && let Some(persisted) = persisted_thread_id(self.profile.as_deref(), &chat_key, name)
        {
            self.cache_topic(chat_id_int, name, persisted);
            return Some(persisted.to_string());
        }
        let mut body = json!({"chat_id": chat_id_int, "name": name});
        if let Some(topic_conf) = topic_conf {
            if let Some(color) = topic_conf.get("icon_color") {
                body["icon_color"] = color.clone();
            }
            if let Some(custom) = topic_conf
                .get("icon_custom_emoji_id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                body["icon_custom_emoji_id"] = json!(custom.trim());
            }
        }
        match self.call("createForumTopic", &body, REQUEST_TIMEOUT).await {
            Ok(result) => {
                let thread_id = id_number(result.get("message_thread_id"))?;
                self.cache_topic(chat_id_int, name, thread_id);
                persist_thread_id(
                    self.profile.as_deref(),
                    &chat_key,
                    name,
                    thread_id,
                    force_create,
                    topic_conf.and_then(|topic| topic.get("icon_color")),
                    topic_conf
                        .and_then(|topic| topic.get("icon_custom_emoji_id"))
                        .and_then(Value::as_str),
                );
                // Seed message: Telegram clients hide an empty private topic until it has content.
                let seed = json!({
                    "chat_id": chat_id_int,
                    "message_thread_id": thread_id,
                    "text": format!("📌 {name}"),
                });
                if let Err(error) = self.call("sendMessage", &seed, REQUEST_TIMEOUT).await {
                    eprintln!(
                        "[telegram] Could not send seed message to topic '{name}': {}",
                        super::redact(&error.to_string(), self.token())
                    );
                }
                Some(thread_id.to_string())
            }
            Err(error) => {
                let text = error.to_string();
                let lower = text.to_ascii_lowercase();
                if lower.contains("topic_name_duplicate") || lower.contains("already") {
                    eprintln!(
                        "[telegram] DM topic '{name}' already exists in chat {chat_key} (will be mapped from incoming messages)"
                    );
                } else if lower.contains("not a forum") || lower.contains("forums_disabled") {
                    eprintln!(
                        "[telegram] Cannot create DM topic '{name}' in chat {chat_key}: Threaded Mode is not enabled in BotFather Threads Settings"
                    );
                } else {
                    eprintln!(
                        "[telegram] Failed to create DM topic '{name}' in chat {chat_key}: {}",
                        super::redact(&text, self.token())
                    );
                }
                None
            }
        }
    }

    /// Rename a private-chat topic through `editForumTopic` and update the persisted lane store.
    pub async fn rename_dm_topic(&self, chat_id: &str, thread_id: &str, name: &str) -> bool {
        let name = name.trim();
        let Some(chat_id_int) = chat_id.trim().parse::<i64>().ok() else {
            return false;
        };
        let Some(thread_id_int) = thread_id.trim().parse::<i64>().ok() else {
            return false;
        };
        if name.is_empty() {
            return false;
        }
        let body = json!({
            "chat_id": chat_id_int,
            "message_thread_id": thread_id_int,
            "name": name,
        });
        match self.call("editForumTopic", &body, REQUEST_TIMEOUT).await {
            Ok(_) => {
                let chat_key = chat_id_int.to_string();
                let thread_key = thread_id_int.to_string();
                let old_name =
                    persisted_name_for_thread(self.profile.as_deref(), &chat_key, &thread_key)
                        .or_else(|| {
                            let lanes = self
                                .topic_lanes
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            lanes
                                .iter()
                                .find(|(key, value)| {
                                    key.starts_with(&format!("{chat_key}:"))
                                        && **value == thread_id_int
                                })
                                .map(|(key, _)| {
                                    key.split_once(':').map_or("", |(_, name)| name).to_owned()
                                })
                        });
                if let Some(old_name) = old_name {
                    let old_key = Self::topic_cache_key(chat_id_int, &old_name);
                    self.topic_lanes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&old_key);
                }
                self.cache_topic(chat_id_int, name, thread_id_int);
                persist_rename(self.profile.as_deref(), &chat_key, &thread_key, name);
                true
            }
            Err(error) => {
                eprintln!(
                    "[telegram] Failed to rename DM topic in chat {chat_id_int} thread {thread_id_int}: {}",
                    super::redact(&error.to_string(), self.token())
                );
                false
            }
        }
    }

    /// Resolve a lane by `(chat_id, topic_name)` from configured topics, the persisted store or
    /// an injected cache (exposed for tests and host handoff code).
    pub fn dm_topic_thread_id(&self, chat_id: &str, topic_name: &str) -> Option<String> {
        let chat_id_int = chat_id.trim().parse::<i64>().ok()?;
        let name = topic_name.trim();
        if name.is_empty() {
            return None;
        }
        if let Some(thread_id) = self.cached_topic(chat_id_int, name) {
            return Some(thread_id.to_string());
        }
        let chat_key = chat_id_int.to_string();
        let extra = self.config.as_ref().map(|config| &config.extra);
        if let Some(configured) = configured_topic(extra, &chat_key, name)
            .and_then(|topic| id_number(topic.get("thread_id")))
        {
            self.cache_topic(chat_id_int, name, configured);
            return Some(configured.to_string());
        }
        let persisted = persisted_thread_id(self.profile.as_deref(), &chat_key, name)?;
        self.cache_topic(chat_id_int, name, persisted);
        Some(persisted.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistence_upserts_replaces_and_renames_lanes() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        persist_thread_id(Some(profile), "42", "Debug", 9, false, None, None);
        persist_thread_id(Some(profile), "42", "Logs", 10, false, None, None);
        assert_eq!(persisted_thread_id(Some(profile), "42", "Debug"), Some(9));
        assert_eq!(persisted_thread_id(Some(profile), "42", "Logs"), Some(10));
        // Non-forced duplicate write keeps the original id; forced replaces it.
        persist_thread_id(Some(profile), "42", "Debug", 99, false, None, None);
        assert_eq!(persisted_thread_id(Some(profile), "42", "Debug"), Some(9));
        persist_thread_id(Some(profile), "42", "Debug", 99, true, None, None);
        assert_eq!(persisted_thread_id(Some(profile), "42", "Debug"), Some(99));
        persist_rename(Some(profile), "42", "99", "Renamed");
        assert_eq!(
            persisted_thread_id(Some(profile), "42", "Renamed"),
            Some(99)
        );
        assert_eq!(
            persisted_name_for_thread(Some(profile), "42", "99").as_deref(),
            Some("Renamed")
        );
        // Malformed files degrade to empty.
        fs::write(dm_topics_path(profile), "not json").unwrap();
        assert_eq!(persisted_thread_id(Some(profile), "42", "Renamed"), None);
    }

    #[test]
    fn configured_topics_and_filenames_are_parsed() {
        let extra = std::collections::BTreeMap::from([(
            "dm_topics".to_owned(),
            json!([{"chat_id": 42, "topics": [{"name": "Debug", "thread_id": 9, "icon_color": 7}, {"name": "New"}]}]),
        )]);
        let topics = configured_topics(Some(&extra));
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].chat_id, "42");
        assert_eq!(topics[0].name, "Debug");
        assert_eq!(topics[0].thread_id, Some(9));
        assert_eq!(topics[1].thread_id, None);
    }
}
