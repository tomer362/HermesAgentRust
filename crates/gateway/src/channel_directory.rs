//! Channel directory: cached map of reachable channels/contacts per platform.
//!
//! Modelled on upstream `gateway/channel_directory.py`: built from connected adapters'
//! `list_channels`/`configured_channels` hooks plus session origins, overlaid with the
//! user-maintained `<profile>/channel_aliases.json`, persisted to
//! `<profile>/channel_directory.json`, and consulted by outbound target resolution. The alias
//! overlay is re-applied on every read so a new friendly name takes effect between rebuilds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::platform::Platform;

pub mod slack;

/// One discoverable send target in the directory (upstream entry dict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEntry {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild: Option<String>,
}

impl ChannelEntry {
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: impl Into<String>) -> Self {
        let id = id.into();
        let mut name = name.into();
        if name.trim().is_empty() {
            name = id.clone();
        }
        let mut kind = kind.into();
        if kind.trim().is_empty() {
            kind = "dm".to_owned();
        }
        Self {
            id,
            name,
            kind,
            thread_id: None,
            guild: None,
        }
    }

    pub fn with_thread_id(mut self, thread_id: Option<String>) -> Self {
        self.thread_id = thread_id.filter(|value| !value.trim().is_empty());
        self
    }

    pub fn with_guild(mut self, guild: Option<String>) -> Self {
        self.guild = guild.filter(|value| !value.trim().is_empty());
        self
    }

    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let text = |key: &str| -> Option<String> {
            match object.get(key) {
                Some(Value::String(text)) => Some(text.trim().to_owned()),
                Some(Value::Number(number)) => Some(number.to_string()),
                _ => None,
            }
            .filter(|text| !text.is_empty())
        };
        let id = text("id")?;
        let name = text("name").unwrap_or_else(|| id.clone());
        let kind = text("type").unwrap_or_else(|| "dm".to_owned());
        Some(Self {
            id,
            name,
            kind,
            thread_id: text("thread_id"),
            guild: text("guild"),
        })
    }

    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("id".to_owned(), Value::String(self.id.clone()));
        object.insert("name".to_owned(), Value::String(self.name.clone()));
        object.insert("type".to_owned(), Value::String(self.kind.clone()));
        if let Some(thread_id) = &self.thread_id {
            object.insert("thread_id".to_owned(), Value::String(thread_id.clone()));
        }
        if let Some(guild) = &self.guild {
            object.insert("guild".to_owned(), Value::String(guild.clone()));
        }
        Value::Object(object)
    }
}

/// Cached directory snapshot (`channel_directory.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDirectory {
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub platforms: BTreeMap<String, Vec<ChannelEntry>>,
}

fn directory_path(profile_root: &Path) -> PathBuf {
    profile_root.join("channel_directory.json")
}

fn aliases_path(profile_root: &Path) -> PathBuf {
    profile_root.join("channel_aliases.json")
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).ok()
}

fn load_aliases(profile_root: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
    let Some(Value::Object(raw)) = read_json_file(&aliases_path(profile_root)) else {
        return BTreeMap::new();
    };
    let mut aliases = BTreeMap::new();
    for (platform, id_map) in raw {
        let Some(id_map) = id_map.as_object() else {
            continue;
        };
        let mut entries = BTreeMap::new();
        for (chat_id, friendly) in id_map {
            let Some(friendly) = friendly.as_str() else {
                continue;
            };
            let friendly = friendly.trim();
            let chat_id = chat_id.trim();
            if chat_id.is_empty() || friendly.is_empty() {
                continue;
            }
            entries.insert(chat_id.to_owned(), friendly.to_owned());
        }
        if !entries.is_empty() {
            aliases.insert(platform.to_ascii_lowercase(), entries);
        }
    }
    aliases
}

/// Overlay friendly names onto directory entries by chat id (in place); an aliased id not yet
/// discovered gets a placeholder entry so a freshly-created group is addressable by name.
pub fn apply_channel_aliases(
    platforms: &mut BTreeMap<String, Vec<ChannelEntry>>,
    aliases: &BTreeMap<String, BTreeMap<String, String>>,
) {
    for (platform, id_map) in aliases {
        let entries = platforms.entry(platform.clone()).or_default();
        for (chat_id, friendly) in id_map {
            let mut matched = false;
            for entry in entries.iter_mut() {
                if entry.id == *chat_id {
                    entry.name = friendly.clone();
                    matched = true;
                }
            }
            if !matched {
                let kind = if chat_id.ends_with("@g.us") {
                    "group"
                } else {
                    "dm"
                };
                entries.push(ChannelEntry {
                    id: chat_id.clone(),
                    name: friendly.clone(),
                    kind: kind.to_owned(),
                    thread_id: None,
                    guild: None,
                });
            }
        }
    }
}

fn parse_directory(value: &Value) -> Option<ChannelDirectory> {
    let object = value.as_object()?;
    let updated_at = object
        .get("updated_at")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut platforms = BTreeMap::new();
    if let Some(Value::Object(raw_platforms)) = object.get("platforms") {
        for (platform, entries) in raw_platforms {
            let mut normalized = Vec::new();
            let mut seen = HashSet::new();
            if let Some(entries) = entries.as_array() {
                for entry in entries {
                    let Some(entry) = ChannelEntry::from_value(entry) else {
                        continue;
                    };
                    if entry.id.is_empty() || !seen.insert(entry.id.clone()) {
                        continue;
                    }
                    normalized.push(entry);
                }
            }
            platforms.insert(platform.to_ascii_lowercase(), normalized);
        }
    }
    Some(ChannelDirectory {
        updated_at,
        platforms,
    })
}

/// Load the cached directory from disk with aliases re-applied. A missing/corrupt file yields an
/// empty directory carrying any alias placeholders.
pub fn load_directory(profile_root: &Path) -> ChannelDirectory {
    let mut directory = read_json_file(&directory_path(profile_root))
        .as_ref()
        .and_then(parse_directory)
        .unwrap_or_default();
    let aliases = load_aliases(profile_root);
    apply_channel_aliases(&mut directory.platforms, &aliases);
    if directory.updated_at.is_none() && directory.platforms.is_empty() {
        directory.updated_at = None;
    }
    directory
}

fn normalize_channel_query(value: &str) -> String {
    value.trim_start_matches('#').trim().to_ascii_lowercase()
}

/// Human-facing target label for a channel entry (also accepted by name resolution).
pub fn channel_target_name(platform_name: &str, entry: &ChannelEntry) -> String {
    if platform_name == "discord" && entry.guild.is_some() {
        format!("#{}", entry.name)
    } else if !entry.kind.is_empty() {
        format!("{} ({})", entry.name, entry.kind)
    } else {
        entry.name.clone()
    }
}

fn normalize_adapter_channels(raw: Vec<ChannelEntry>) -> Vec<ChannelEntry> {
    let mut channels = Vec::new();
    let mut seen_ids = HashSet::new();
    for mut entry in raw {
        entry.id = entry.id.trim().to_owned();
        entry.name = entry.name.trim().to_owned();
        let mut kind = entry.kind.trim().to_ascii_lowercase();
        if kind.is_empty() {
            kind = "dm".to_owned();
        }
        entry.kind = kind;
        if entry.id.is_empty() || entry.name.is_empty() || !seen_ids.insert(entry.id.clone()) {
            continue;
        }
        channels.push(entry);
    }
    channels
}

/// Convert raw adapter `list_channels()` JSON entries (`{id, name, type, thread_id, guild}`) into
/// normalized directory entries (invalid/duplicate ids skipped).
pub fn channels_from_values(values: &[Value]) -> Vec<ChannelEntry> {
    normalize_adapter_channels(values.iter().filter_map(ChannelEntry::from_value).collect())
}

fn qualify_label_clashes(
    platform: &str,
    entries: &mut [ChannelEntry],
    added_ids: &HashSet<String>,
) {
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        for label in [
            normalize_channel_query(&entry.name),
            normalize_channel_query(&channel_target_name(platform, entry)),
        ] {
            let group = by_key.entry(label).or_default();
            if !group.contains(&index) {
                group.push(index);
            }
        }
    }
    let mut clashing = BTreeSet::new();
    for indices in by_key.values() {
        let distinct_ids: BTreeSet<&str> = indices
            .iter()
            .map(|index| entries[*index].id.as_str())
            .collect();
        if distinct_ids.len() > 1
            && indices
                .iter()
                .any(|index| added_ids.contains(&entries[*index].id))
        {
            clashing.extend(indices.iter().copied());
        }
    }
    for index in clashing {
        let entry = &mut entries[index];
        entry.name = format!("{} / {}", entry.id, entry.name);
    }
}

fn merge_configured_channels(
    directory: &mut ChannelDirectory,
    platform: &str,
    configured: Vec<ChannelEntry>,
) {
    let normalized = normalize_adapter_channels(configured);
    if normalized.is_empty() {
        return;
    }
    let known = directory.platforms.entry(platform.to_owned()).or_default();
    let seen: HashSet<String> = known.iter().map(|entry| entry.id.clone()).collect();
    let added: Vec<ChannelEntry> = normalized
        .into_iter()
        .filter(|entry| !seen.contains(&entry.id))
        .collect();
    if added.is_empty() {
        return;
    }
    let added_ids: HashSet<String> = added.iter().map(|entry| entry.id.clone()).collect();
    known.extend(added);
    qualify_label_clashes(platform, known, &added_ids);
}

/// Parse Telegram configured topic channels (`extra.dm_topics` / `extra.group_topics`) that carry
/// a `thread_id`; a topic name used in more than one chat is qualified with its chat id.
pub fn telegram_configured_channels(extra: Option<&BTreeMap<String, Value>>) -> Vec<ChannelEntry> {
    let Some(extra) = extra else {
        return Vec::new();
    };
    let mut rows: Vec<(Value, &str)> = Vec::new();
    let dm_topics = extra
        .get("dm_topics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for entry in dm_topics {
        rows.push((entry, "dm"));
    }
    match extra.get("group_topics") {
        Some(Value::Array(items)) => {
            for entry in items.clone() {
                rows.push((entry, "group"));
            }
        }
        Some(Value::Object(map)) => {
            for (chat_id, topics) in map {
                rows.push((json!({"chat_id": chat_id, "topics": topics}), "group"));
            }
        }
        _ => {}
    }
    let mut found: Vec<(String, String, String, &str)> = Vec::new();
    for (entry, kind) in rows {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(chat_id) = object.get("chat_id").and_then(|value| match value {
            Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }) else {
            continue;
        };
        let Some(topics) = object.get("topics").and_then(Value::as_array) else {
            continue;
        };
        for topic in topics {
            let Some(topic) = topic.as_object() else {
                continue;
            };
            let Some(thread_id) = topic.get("thread_id").and_then(|value| match value {
                Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            }) else {
                continue;
            };
            let name = topic
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{chat_id} / topic {thread_id}"));
            found.push((chat_id.clone(), thread_id, name, kind));
        }
    }
    let mut chats_per_name: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (chat_id, _, name, _) in &found {
        chats_per_name
            .entry(normalize_channel_query(name))
            .or_default()
            .insert(chat_id.clone());
    }
    found
        .into_iter()
        .map(|(chat_id, thread_id, name, kind)| {
            let label = if chats_per_name
                .get(&normalize_channel_query(&name))
                .is_none_or(|chats| chats.len() == 1)
            {
                name
            } else {
                format!("{chat_id} / {name}")
            };
            ChannelEntry::new(format!("{chat_id}:{thread_id}"), label, kind)
                .with_thread_id(Some(thread_id))
        })
        .collect()
}

fn session_entry_name(origin: &Value) -> String {
    let text = |key: &str| {
        origin
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let base = text("chat_name")
        .or_else(|| text("user_name"))
        .or_else(|| text("chat_id"))
        .unwrap_or_default();
    if let Some(thread_id) = text("thread_id") {
        let topic = text("chat_topic").unwrap_or_else(|| format!("topic {thread_id}"));
        format!("{base} / {topic}")
    } else {
        base
    }
}

fn entries_from_origins(rows: &[(Value, String)]) -> Vec<ChannelEntry> {
    let mut entries = Vec::new();
    let mut seen_ids = HashSet::new();
    for (origin, chat_type) in rows {
        let Some(object) = origin.as_object() else {
            continue;
        };
        let field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let Some(chat_id) = field("chat_id") else {
            continue;
        };
        let thread_id = field("thread_id").map(str::to_owned);
        let entry_id = match thread_id.as_deref() {
            Some(thread_id) => format!("{chat_id}:{thread_id}"),
            None => chat_id.to_owned(),
        };
        if !seen_ids.insert(entry_id.clone()) {
            continue;
        }
        let mut kind = chat_type.trim().to_ascii_lowercase();
        if kind.is_empty() {
            kind = "dm".to_owned();
        }
        entries.push(
            ChannelEntry::new(entry_id, session_entry_name(origin), kind).with_thread_id(thread_id),
        );
    }
    entries
}

fn build_from_sessions_json(profile_root: &Path, platform_name: &str) -> Vec<ChannelEntry> {
    let Some(Value::Object(entries)) =
        read_json_file(&profile_root.join("sessions").join("sessions.json"))
    else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let platform_lower = platform_name.to_ascii_lowercase();
    for (key, session) in entries {
        if key.starts_with('_') {
            continue;
        }
        let Some(session) = session.as_object() else {
            continue;
        };
        let Some(origin) = session.get("origin").filter(|value| value.is_object()) else {
            continue;
        };
        if origin
            .get("platform")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            != Some(platform_lower.clone())
        {
            continue;
        }
        let chat_type = session
            .get("chat_type")
            .or_else(|| origin.get("chat_type"))
            .and_then(Value::as_str)
            .unwrap_or("dm")
            .to_owned();
        rows.push((origin.clone(), chat_type));
    }
    entries_from_origins(&rows)
}

/// Discover channels/contacts for `platform` from session origins (SQLite metadata first,
/// `sessions.json` fallback).
pub fn build_from_sessions(profile_root: &Path, platform_name: &str) -> Vec<ChannelEntry> {
    let sqlite_rows: Vec<(Value, String)> =
        hermes_sqlite::list_gateway_session_origins(profile_root, platform_name)
            .into_iter()
            .filter_map(|row| {
                let origin = row.get("origin")?.clone();
                let chat_type = row
                    .get("chat_type")
                    .and_then(Value::as_str)
                    .unwrap_or("dm")
                    .to_owned();
                Some((origin, chat_type))
            })
            .collect();
    if !sqlite_rows.is_empty() {
        return entries_from_origins(&sqlite_rows);
    }
    build_from_sessions_json(profile_root, platform_name)
}

/// Platforms whose historical session origins must never become send targets.
pub fn skips_session_discovery(platform_name: &str) -> bool {
    matches!(platform_name, "local" | "api_server" | "webhook")
}

fn persist_directory(profile_root: &Path, directory: &ChannelDirectory) -> std::io::Result<()> {
    let path = directory_path(profile_root);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(directory)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let temporary = path.with_extension("json.tmp");
    let write_result = (|| -> std::io::Result<()> {
        fs::write(&temporary, payload.as_bytes())?;
        fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

fn titled(platform: &str) -> String {
    let mut out = String::new();
    let mut new_word = true;
    for ch in platform.chars() {
        if ch.is_alphabetic() {
            if new_word {
                out.extend(ch.to_uppercase());
                new_word = false;
            } else {
                out.extend(ch.to_lowercase());
            }
        } else {
            out.push(ch);
            new_word = true;
        }
    }
    out
}

/// Build the directory from connected adapters + session data, apply aliases and persist it.
/// A failed write leaves the previous cache untouched (atomic temp+rename).
pub async fn build_channel_directory(
    profile_root: &Path,
    platforms: &[Arc<dyn Platform>],
) -> ChannelDirectory {
    let mut directory = ChannelDirectory {
        updated_at: None,
        platforms: BTreeMap::new(),
    };
    let mut adapter_names = HashSet::new();
    for platform in platforms {
        let name = platform.id().as_str().to_owned();
        adapter_names.insert(name.clone());
        if let Some(channels) = platform.list_channels().await {
            directory
                .platforms
                .insert(name, normalize_adapter_channels(channels));
        }
    }
    let session_platforms: Vec<String> = adapter_names
        .iter()
        .filter(|name| !skips_session_discovery(name))
        .cloned()
        .collect();
    for name in session_platforms {
        if directory.platforms.contains_key(&name) {
            continue;
        }
        let entries = build_from_sessions(profile_root, &name);
        directory.platforms.insert(name, entries);
    }
    for platform in platforms {
        let configured = platform.configured_channels();
        if !configured.is_empty() {
            merge_configured_channels(&mut directory, platform.id().as_str(), configured);
        }
    }
    let aliases = load_aliases(profile_root);
    apply_channel_aliases(&mut directory.platforms, &aliases);
    directory.updated_at = Some(chrono::Utc::now().to_rfc3339());
    if let Err(error) = persist_directory(profile_root, &directory) {
        eprintln!("[channel_directory] failed to write the directory: {error}");
    }
    directory
}

/// Resolve a friendly channel name (`#channel`, exact id, `Guild/channel`, unique prefix) against
/// one directory snapshot.
pub fn resolve_channel_name_in(
    directory: &ChannelDirectory,
    platform_name: &str,
    name: &str,
) -> Option<String> {
    let channels = directory
        .platforms
        .get(&platform_name.to_ascii_lowercase())?;
    if channels.is_empty() {
        return None;
    }
    let raw = name.trim();
    // 0. Exact ID match (case-sensitive, no normalization).
    if let Some(entry) = channels.iter().find(|entry| entry.id == raw) {
        return Some(entry.id.clone());
    }
    let query = normalize_channel_query(name);
    // 1. Exact name (or display label) match.
    for entry in channels {
        if query == normalize_channel_query(&entry.name)
            || query == normalize_channel_query(&channel_target_name(platform_name, entry))
        {
            return Some(entry.id.clone());
        }
    }
    // 2. Guild-qualified Discord match ("GuildName/channel").
    if let Some((guild_part, channel_part)) = query.rsplit_once('/') {
        for entry in channels {
            let guild = entry
                .guild
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if guild == guild_part && normalize_channel_query(&entry.name) == channel_part {
                return Some(entry.id.clone());
            }
        }
    }
    // 3. Partial prefix match only when unambiguous.
    let matches: Vec<&ChannelEntry> = channels
        .iter()
        .filter(|entry| normalize_channel_query(&entry.name).starts_with(&query))
        .collect();
    if matches.len() == 1 {
        return Some(matches[0].id.clone());
    }
    None
}

pub fn resolve_channel_name(
    profile_root: &Path,
    platform_name: &str,
    name: &str,
) -> Option<String> {
    resolve_channel_name_in(&load_directory(profile_root), platform_name, name)
}

pub fn lookup_channel_type_in(
    directory: &ChannelDirectory,
    platform_name: &str,
    chat_id: &str,
) -> Option<String> {
    directory
        .platforms
        .get(&platform_name.to_ascii_lowercase())?
        .iter()
        .find(|entry| entry.id == chat_id)
        .map(|entry| entry.kind.clone())
}

pub fn lookup_channel_type(
    profile_root: &Path,
    platform_name: &str,
    chat_id: &str,
) -> Option<String> {
    lookup_channel_type_in(&load_directory(profile_root), platform_name, chat_id)
}

impl ChannelDirectory {
    pub fn resolve_channel_name(&self, platform_name: &str, name: &str) -> Option<String> {
        resolve_channel_name_in(self, platform_name, name)
    }

    pub fn lookup_channel_type(&self, platform_name: &str, chat_id: &str) -> Option<String> {
        lookup_channel_type_in(self, platform_name, chat_id)
    }

    pub fn format_for_display(&self) -> String {
        format_directory_for_display(Some(&self.platforms))
    }
}

/// Format a directory/platform map as the human-readable list shown by `hermes send --list`
/// and model target listings.
pub fn format_directory_for_display(
    platforms: Option<&BTreeMap<String, Vec<ChannelEntry>>>,
) -> String {
    let empty = BTreeMap::new();
    let platforms = platforms.unwrap_or(&empty);
    if platforms.is_empty() {
        return "No messaging platforms connected or no channels discovered yet.".to_owned();
    }
    let mut lines = vec!["Available messaging targets:\n".to_owned()];
    for (platform_name, channels) in platforms {
        if channels.is_empty() {
            lines.push(format!("{}:", titled(platform_name)));
            lines.push(format!(
                "  (no channels discovered yet — send directly with {platform_name}:<chat_id>, or bare '{platform_name}' for the home channel)"
            ));
        } else if platform_name == "discord" {
            let mut guilds: BTreeMap<String, Vec<&ChannelEntry>> = BTreeMap::new();
            let mut dms: Vec<&ChannelEntry> = Vec::new();
            for entry in channels {
                match entry.guild.as_deref().filter(|guild| !guild.is_empty()) {
                    Some(guild) => guilds.entry(guild.to_owned()).or_default().push(entry),
                    None => dms.push(entry),
                }
            }
            let mut groups: Vec<(String, Vec<&ChannelEntry>)> = guilds
                .into_iter()
                .map(|(guild, mut entries)| {
                    entries.sort_by(|left, right| left.name.cmp(&right.name));
                    (format!("Discord ({guild}):"), entries)
                })
                .collect();
            if !dms.is_empty() {
                groups.push(("Discord (DMs):".to_owned(), dms));
            }
            for (header, entries) in groups {
                lines.push(header);
                for entry in entries {
                    lines.push(format!(
                        "  discord:{}",
                        channel_target_name(platform_name, entry)
                    ));
                }
            }
        } else {
            lines.push(format!("{}:", titled(platform_name)));
            for entry in channels {
                lines.push(format!(
                    "  {platform_name}:{}",
                    channel_target_name(platform_name, entry)
                ));
            }
        }
        lines.push(String::new());
    }
    lines.push("Use these as the \"target\" parameter when sending.".to_owned());
    lines.push("Bare platform name (e.g. \"telegram\") sends to home channel.".to_owned());
    lines.join("\n")
}

/// Merge a loaded channel directory into the CLI's configured-home target map (`--list`).
/// Configured home entries stay first; discovered entries with distinct ids are appended.
pub fn merge_list_targets(
    profile_root: &Path,
    configured: BTreeMap<String, Vec<Value>>,
) -> BTreeMap<String, Vec<Value>> {
    let directory = load_directory(profile_root);
    let mut merged = configured;
    for (platform, entries) in directory.platforms {
        let target = merged.entry(platform).or_default();
        let existing: HashSet<String> = target
            .iter()
            .filter_map(|entry| {
                entry
                    .get("id")
                    .or_else(|| entry.get("chat_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        for entry in entries {
            if !existing.contains(&entry.id) {
                target.push(entry.to_value());
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PlatformCapabilities, PlatformId, SendResult};
    use async_trait::async_trait;

    struct FakePlatform {
        id: &'static str,
        channels: Option<Vec<ChannelEntry>>,
        configured: Vec<ChannelEntry>,
    }

    #[async_trait]
    impl Platform for FakePlatform {
        fn id(&self) -> PlatformId {
            PlatformId::new(self.id)
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::default()
        }
        async fn connect(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn disconnect(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(&self, _: &str, _: &str, _: Option<&str>, _: Option<&Value>) -> SendResult {
            SendResult::ok(None)
        }
        async fn list_channels(&self) -> Option<Vec<ChannelEntry>> {
            self.channels.clone()
        }
        fn configured_channels(&self) -> Vec<ChannelEntry> {
            self.configured.clone()
        }
    }

    fn write_json(path: &Path, value: Value) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    }

    fn seed_directory(root: &Path, platforms: Value) -> PathBuf {
        let path = root.join("channel_directory.json");
        write_json(
            &path,
            json!({"updated_at": "2026-01-01T00:00:00", "platforms": platforms}),
        );
        path
    }

    #[test]
    fn missing_directory_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let directory = load_directory(dir.path());
        assert_eq!(directory.updated_at, None);
        assert!(directory.platforms.is_empty());
    }

    #[test]
    fn aliases_inject_placeholders_and_apply_on_read_and_build() {
        let dir = tempfile::tempdir().unwrap();
        seed_directory(dir.path(), json!({"whatsapp": []}));
        write_json(
            &dir.path().join("channel_aliases.json"),
            json!({"whatsapp": {"999@g.us": "marketing", "123@s.whatsapp.net": "  "}}),
        );
        let directory = load_directory(dir.path());
        let entries = &directory.platforms["whatsapp"];
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "999@g.us");
        assert_eq!(entries[0].name, "marketing");
        assert_eq!(entries[0].kind, "group");
        assert_eq!(
            directory.resolve_channel_name("whatsapp", "marketing"),
            Some("999@g.us".to_owned())
        );
    }

    #[test]
    fn resolve_matches_id_name_hashtag_case_guild_and_unique_prefix() {
        let dir = tempfile::tempdir().unwrap();
        seed_directory(
            dir.path(),
            json!({
                "discord": [
                    {"id": "111", "name": "bot-home", "guild": "MyServer", "type": "channel"},
                    {"id": "222", "name": "general", "guild": "MyServer", "type": "channel"}
                ],
                "slack": [
                    {"id": "C01", "name": "engineering-backend", "type": "channel"},
                    {"id": "C02", "name": "design-team", "type": "channel"}
                ],
                "telegram": [{"id": "123", "name": "John", "type": "dm"}]
            }),
        );
        let directory = load_directory(dir.path());
        assert_eq!(
            directory
                .resolve_channel_name("discord", "bot-home")
                .as_deref(),
            Some("111")
        );
        assert_eq!(
            directory
                .resolve_channel_name("discord", "#bot-home")
                .as_deref(),
            Some("111")
        );
        assert_eq!(
            directory
                .resolve_channel_name("discord", "MyServer/general")
                .as_deref(),
            Some("222")
        );
        assert_eq!(
            directory.resolve_channel_name("discord", "111").as_deref(),
            Some("111")
        );
        assert_eq!(
            directory
                .resolve_channel_name("slack", "ENGINEERING-backend")
                .as_deref(),
            Some("C01")
        );
        assert_eq!(
            directory
                .resolve_channel_name("slack", "engineering")
                .as_deref(),
            Some("C01")
        );
        assert_eq!(directory.resolve_channel_name("slack", "b"), None);
        assert_eq!(
            directory.resolve_channel_name("telegram", "nonexistent"),
            None
        );
        assert_eq!(
            directory.lookup_channel_type("discord", "222").as_deref(),
            Some("channel")
        );
        assert_eq!(directory.lookup_channel_type("discord", "999"), None);
    }

    #[test]
    fn formats_directory_with_guild_grouping_and_empty_hint() {
        let platform_map = BTreeMap::from([
            (
                "discord".to_owned(),
                vec![
                    ChannelEntry::new("111", "zeta", "channel").with_guild(Some("Server".into())),
                    ChannelEntry::new("222", "alpha", "channel").with_guild(Some("Server".into())),
                    ChannelEntry::new("333", "Alice", "dm"),
                ],
            ),
            ("simplex".to_owned(), Vec::new()),
        ]);
        let rendered = format_directory_for_display(Some(&platform_map));
        assert!(rendered.contains("Discord (Server):"));
        assert!(rendered.contains("Discord (DMs):"));
        assert!(rendered.contains("discord:#alpha"));
        assert!(rendered.contains("  discord:Alice (dm)"));
        assert!(rendered.contains("Simplex:"));
        assert!(rendered.contains("(no channels discovered yet"));
        assert!(!rendered.contains("telegram:home"));
        assert_eq!(
            format_directory_for_display(None),
            "No messaging platforms connected or no channels discovered yet."
        );
        let with_telegram = BTreeMap::from([(
            "telegram".to_owned(),
            vec![ChannelEntry::new("1", "home", "dm")],
        )]);
        assert!(format_directory_for_display(Some(&with_telegram)).contains("telegram:home (dm)"));
    }

    #[tokio::test]
    async fn build_uses_adapter_channels_normalizes_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform {
            id: "telegram",
            channels: Some(vec![
                ChannelEntry::new("default", "主对话", "dm"),
                ChannelEntry::new("family_1", "达拉崩吧", "group"),
                ChannelEntry::new("", "ignored", "dm"),
                ChannelEntry::new("family_1", "duplicate", "group"),
            ]),
            configured: Vec::new(),
        });
        let platforms: Vec<Arc<dyn Platform>> = vec![platform];
        let directory = build_channel_directory(dir.path(), &platforms).await;
        assert_eq!(directory.platforms["telegram"].len(), 2);
        assert_eq!(directory.platforms["telegram"][0].id, "default");
        assert!(directory.updated_at.is_some());
        let on_disk = load_directory(dir.path());
        assert_eq!(
            on_disk.platforms["telegram"],
            directory.platforms["telegram"]
        );
    }

    #[tokio::test]
    async fn build_merges_sessions_and_configured_channels_and_qualifies_clashes() {
        let dir = tempfile::tempdir().unwrap();
        write_json(
            &dir.path().join("sessions").join("sessions.json"),
            json!({
                "_README": "ignored",
                "s1": {"origin": {"platform": "telegram", "chat_id": "12345", "chat_name": "Alice"}, "chat_type": "dm"},
                "s2": {"origin": {"platform": "telegram", "chat_id": "67890", "user_name": "Bob", "thread_id": "7"}, "chat_type": "group"},
                "s3": {"origin": {"platform": "discord", "chat_id": "99999"}}
            }),
        );
        let platform = Arc::new(FakePlatform {
            id: "telegram",
            channels: None,
            configured: vec![
                ChannelEntry::new("555:9", "Debug", "dm").with_thread_id(Some("9".into())),
                ChannelEntry::new("666:9", "Debug", "group").with_thread_id(Some("9".into())),
            ],
        });
        let platforms: Vec<Arc<dyn Platform>> = vec![platform];
        let directory = build_channel_directory(dir.path(), &platforms).await;
        let entries = &directory.platforms["telegram"];
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"Alice"), "{names:?}");
        assert!(names.contains(&"Bob / topic 7"), "{names:?}");
        assert!(names.contains(&"555:9 / Debug"), "{names:?}");
        assert!(names.contains(&"666:9 / Debug"), "{names:?}");
        let bob = entries.iter().find(|entry| entry.id == "67890:7").unwrap();
        assert_eq!(bob.kind, "group");
        assert_eq!(bob.thread_id.as_deref(), Some("7"));
        // Discord not connected in this process => no session resurfacing.
        assert!(!directory.platforms.contains_key("discord"));
    }

    #[tokio::test]
    async fn build_merges_telegram_configured_topics_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let extra = BTreeMap::from([
            (
                "dm_topics".to_owned(),
                json!([{"chat_id": 42, "topics": [{"name": "Debug", "thread_id": 9}]}]),
            ),
            (
                "group_topics".to_owned(),
                json!({"100": [{"name": "Debug", "thread_id": 11}, {"thread_id": 12}]}),
            ),
        ]);
        let configured = telegram_configured_channels(Some(&extra));
        assert_eq!(configured.len(), 3);
        let platform = Arc::new(FakePlatform {
            id: "telegram",
            channels: None,
            configured,
        });
        let platforms: Vec<Arc<dyn Platform>> = vec![platform];
        let directory = build_channel_directory(dir.path(), &platforms).await;
        let entries = &directory.platforms["telegram"];
        assert!(
            entries
                .iter()
                .any(|entry| entry.id == "42:9" && entry.name == "42 / Debug")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.id == "100:11" && entry.name == "100 / Debug")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.id == "100:12" && entry.name == "100 / topic 12")
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.thread_id.as_deref().is_some())
        );
    }

    #[tokio::test]
    async fn build_discovers_sqlite_gateway_origins() {
        let dir = tempfile::tempdir().unwrap();
        let seed = hermes_sqlite::NewSession {
            id: Some("dm-42".into()),
            source: "telegram".into(),
            ..Default::default()
        };
        hermes_sqlite::create_session_api(dir.path(), seed).unwrap();
        hermes_sqlite::record_gateway_session_identity(
            dir.path(),
            "dm-42",
            &hermes_sqlite::GatewaySessionIdentity {
                session_key: "agent:main:telegram:dm:42".into(),
                platform: "telegram".into(),
                chat_id: "42".into(),
                chat_type: "dm".into(),
                thread_id: None,
                user_id: Some("42".into()),
                profile: None,
            },
        )
        .unwrap();
        let platform = Arc::new(FakePlatform {
            id: "telegram",
            channels: None,
            configured: Vec::new(),
        });
        let platforms: Vec<Arc<dyn Platform>> = vec![platform];
        let directory = build_channel_directory(dir.path(), &platforms).await;
        let entries = &directory.platforms["telegram"];
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "42");
        assert_eq!(entries[0].kind, "dm");
    }

    #[test]
    fn merge_list_targets_keeps_configured_homes_and_appends_discovered() {
        let dir = tempfile::tempdir().unwrap();
        seed_directory(
            dir.path(),
            json!({"telegram": [
                {"id": "42", "name": "Alice", "type": "dm"},
                {"id": "77", "name": "Ops", "type": "group"}
            ]}),
        );
        let configured = BTreeMap::from([(
            "telegram".to_owned(),
            vec![json!({"id": "42", "name": "home"})],
        )]);
        let merged = merge_list_targets(dir.path(), configured);
        let entries = &merged["telegram"];
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "42");
        assert_eq!(entries[0]["name"], "home");
        assert_eq!(entries[1]["id"], "77");
        assert_eq!(entries[1]["name"], "Ops");
    }
}
