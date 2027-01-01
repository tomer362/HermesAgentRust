//! Messaging-channel settings a profile clone must not inherit (`hermes_cli/profile_channels.py`).
//!
//! A `--clone`d profile that keeps the source's bot tokens, allowlists and platform state makes two
//! gateways fight over one bot or blocks a multiplexed gateway with duplicate credentials. The
//! inventory here is the bounded Rust counterpart: every known messaging platform owns its
//! canonical `<PLATFORM>_` env prefix, historical alias prefixes (`TWILIO_` for `sms`, `QQ_` for
//! `qqbot`, `GATEWAY_RELAY_` for `relay`), gateway-wide channel policy keys and its config
//! sections. Prefixes shared with a tool capability (`EMAIL_`, `TWILIO_`, `HASS_`) are stripped
//! only when the source actually runs that adapter; otherwise they are tool keys and survive.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use saphyr::Scalar;
use serde_json::Value;

use crate::credentials::parse_env_map;

/// Pseudo-platform for gateway-wide channel policy (`GATEWAY_ALLOW_ALL_USERS` / `GATEWAY_ALLOWED_USERS`).
pub const GATEWAY_POLICY_ID: &str = "gateway";

/// Every messaging platform id known to the pinned upstream (core members, platforms that left
/// core for catalog plugins, and bundled plugin platforms). `local` is not a channel.
pub const PLATFORM_IDS: [&str; 33] = [
    "a2a",
    "api_server",
    "bluebubbles",
    "buzz",
    "dingtalk",
    "discord",
    "email",
    "feishu",
    "google_chat",
    "homeassistant",
    "irc",
    "line",
    "matrix",
    "mattermost",
    "msgraph_webhook",
    "ntfy",
    "photon",
    "qqbot",
    "raft",
    "relay",
    "signal",
    "simplex",
    "slack",
    "sms",
    "teams",
    "telegram",
    "webhook",
    "wecom",
    "wecom_callback",
    "weixin",
    "whatsapp",
    "whatsapp_cloud",
    "yuanbao",
];

/// Historical env prefixes that supplement a platform's canonical `<PLATFORM>_` prefix.
fn platform_env_prefixes(platform_id: &str) -> Vec<String> {
    let canonical = format!("{}_", platform_id.to_ascii_uppercase().replace('-', "_"));
    let mut prefixes = vec![canonical];
    match platform_id {
        "email" => prefixes.push("EMAIL_".to_owned()),
        "qqbot" => prefixes.push("QQ_".to_owned()),
        "relay" => prefixes.push("GATEWAY_RELAY_".to_owned()),
        "sms" => prefixes.push("TWILIO_".to_owned()),
        _ => {}
    }
    prefixes
}

/// Prefixes an adapter shares with a non-channel capability. Their credentials belong to the
/// channel only while the source actually runs that adapter; policy keys are always stripped.
fn shared_prefixes(platform_id: &str) -> &'static [&'static str] {
    match platform_id {
        "email" => &["EMAIL_"],
        "homeassistant" => &["HASS_"],
        "sms" => &["TWILIO_"],
        _ => &[],
    }
}

/// Credential set that enables a shared-prefix adapter when no explicit `enabled` key is set.
fn shared_enable_credentials(platform_id: &str) -> &'static [&'static str] {
    match platform_id {
        "email" => &[
            "EMAIL_ADDRESS",
            "EMAIL_PASSWORD",
            "EMAIL_IMAP_HOST",
            "EMAIL_SMTP_HOST",
        ],
        "homeassistant" => &["HASS_TOKEN"],
        "sms" => &["TWILIO_ACCOUNT_SID"],
        _ => &[],
    }
}

const GATEWAY_POLICY_KEYS: [&str; 2] = ["GATEWAY_ALLOW_ALL_USERS", "GATEWAY_ALLOWED_USERS"];
const POLICY_MARKERS: [&str; 5] = [
    "_ALLOWED_USERS",
    "_ALLOW_ALL_USERS",
    "_ALLOWED_CHATS",
    "_HOME_CHANNEL",
    "_HOME_ADDRESS",
];
const GATEWAY_OWNER_KEYS: [&str; 2] = ["multiplex_profiles", "profile_routes"];

fn fold_prefix(prefix: &str) -> String {
    prefix.to_ascii_uppercase()
}

fn is_policy_key(key: &str) -> bool {
    GATEWAY_POLICY_KEYS.contains(&key) || POLICY_MARKERS.iter().any(|marker| key.contains(marker))
}

/// Channel ownership index evaluated in a source profile scope.
#[derive(Clone, Debug)]
pub struct ChannelKeyIndex {
    platforms: Vec<String>,
    /// Longest prefix first: a longer platform prefix wins over a shorter sibling.
    prefixes: Vec<(String, String)>,
    shared: BTreeMap<String, Vec<String>>,
    shared_active: BTreeSet<String>,
}

fn truthy_flag(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

fn yaml_bool(node: &saphyr::Yaml<'_>) -> Option<bool> {
    match crate::yaml::scalar(node)? {
        Scalar::Boolean(flag) => Some(flag),
        Scalar::String(text) => Some(matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )),
        Scalar::Integer(number) => Some(number != 0),
        _ => None,
    }
}

/// `platforms.<pid>.enabled` in either nesting (and the `gateway.<pid>` shorthand when present).
fn explicit_enabled(config: &Value, pid: &str) -> Option<bool> {
    let gateway = config.get("gateway");
    let platforms = [
        config.get("platforms"),
        gateway.and_then(|gateway| gateway.get("platforms")),
    ];
    for section in platforms {
        let Some(block) = section.and_then(|section| section.get(pid)) else {
            continue;
        };
        if let Some(enabled) = block.get("enabled") {
            return Some(truthy_flag(enabled));
        }
    }
    for block in [
        config.get(pid),
        gateway.and_then(|gateway| gateway.get(pid)),
    ] {
        if let Some(enabled) = block.and_then(|block| block.get("enabled")) {
            return Some(truthy_flag(enabled));
        }
    }
    None
}

fn explicit_enabled_document(config_text: &str, pid: &str) -> Option<bool> {
    let root = crate::yaml::document_for(config_text).ok().flatten()?;
    let gateway = crate::yaml::field(&root, "gateway");
    if let Some(section) = crate::yaml::field(&root, "platforms")
        && let Some(block) = crate::yaml::field(section, pid)
        && let Some(node) = crate::yaml::field(block, "enabled")
    {
        return yaml_bool(node);
    }
    if let Some(section) = gateway.and_then(|gateway| crate::yaml::field(gateway, "platforms"))
        && let Some(block) = crate::yaml::field(section, pid)
        && let Some(node) = crate::yaml::field(block, "enabled")
    {
        return yaml_bool(node);
    }
    if let Some(block) = crate::yaml::field(&root, pid)
        && let Some(node) = crate::yaml::field(block, "enabled")
    {
        return yaml_bool(node);
    }
    if let Some(block) = gateway.and_then(|gateway| crate::yaml::field(gateway, pid))
        && let Some(node) = crate::yaml::field(block, "enabled")
    {
        return yaml_bool(node);
    }
    None
}

impl ChannelKeyIndex {
    /// Build the ownership index for `source_dir` (or ambient when `None`). Reads only the
    /// bounded platform table and the source `.env` / `config.yaml` for shared-prefix activity.
    pub fn for_source(source_dir: Option<&Path>) -> Self {
        let mut env_map = BTreeMap::new();
        let mut config_text = String::new();
        if let Some(source) = source_dir {
            let env_path = source.join(".env");
            if let Ok(bytes) = fs::read(&env_path) {
                let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
                env_map = parse_env_map(&String::from_utf8_lossy(bytes));
            }
            config_text = fs::read_to_string(source.join("config.yaml")).unwrap_or_default();
        }
        let config_text = config_text.trim_start_matches('\u{feff}');
        let config = crate::document::parse_document(config_text).unwrap_or(Value::Null);
        let platforms: Vec<String> = PLATFORM_IDS.iter().map(|id| (*id).to_owned()).collect();
        let mut shared: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for platform in &platforms {
            let prefixes = shared_prefixes(platform);
            if !prefixes.is_empty() {
                shared.insert(
                    platform.clone(),
                    prefixes.iter().map(|prefix| (*prefix).to_owned()).collect(),
                );
            }
        }
        let mut shared_active = BTreeSet::new();
        for platform in shared.keys() {
            let explicit = if config_text.is_empty() {
                None
            } else {
                explicit_enabled_document(config_text, platform)
                    .or_else(|| explicit_enabled(&config, platform))
            };
            let active = match explicit {
                Some(enabled) => enabled,
                None => {
                    let required = shared_enable_credentials(platform);
                    !required.is_empty()
                        && required.iter().all(|name| {
                            env_map
                                .get(*name)
                                .is_some_and(|value| !value.trim().is_empty())
                        })
                }
            };
            if active {
                shared_active.insert(platform.clone());
            }
        }
        let mut prefixes: Vec<(String, String)> = Vec::new();
        for platform in &platforms {
            for prefix in platform_env_prefixes(platform) {
                prefixes.push((fold_prefix(&prefix), platform.clone()));
            }
            if let Some(extra) = shared.get(platform) {
                for prefix in extra {
                    prefixes.push((fold_prefix(prefix), platform.clone()));
                }
            }
        }
        prefixes.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
        prefixes.dedup();
        Self {
            platforms,
            prefixes,
            shared,
            shared_active,
        }
    }

    pub fn platforms(&self) -> &[String] {
        &self.platforms
    }

    /// Resolve an env key to the messaging platform that owns it (`None` = not a channel key).
    pub fn platform_for(&self, key: &str) -> Option<&str> {
        if GATEWAY_POLICY_KEYS.contains(&key) {
            return Some(GATEWAY_POLICY_ID);
        }
        if let Some((_, platform)) = self
            .prefixes
            .iter()
            .find(|(prefix, _)| key.starts_with(prefix.as_str()))
        {
            let shared = self.shared.get(platform);
            if let Some(shared) = shared
                && shared.iter().any(|prefix| key.starts_with(prefix))
                && !self.shared_active.contains(platform)
                && !is_policy_key(key)
            {
                return None;
            }
            return Some(platform.as_str());
        }
        None
    }
}

fn env_key_of_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let body = if let Some(rest) = trimmed.strip_prefix("export")
        && rest.starts_with(char::is_whitespace)
    {
        rest.trim_start()
    } else {
        trimmed
    };
    let (name, _) = body.split_once('=')?;
    let name = name.trim();
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some(name)
}

/// Drop every messaging-channel assignment from `env_path` in place; comments, blank lines and
/// every other key survive verbatim. Returns `{platform: [keys removed]}`.
pub fn strip_channel_env_file(
    env_path: &Path,
    index: &ChannelKeyIndex,
) -> Result<BTreeMap<String, Vec<String>>> {
    let metadata = match fs::symlink_metadata(env_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error).with_context(|| format!("inspect {}", env_path.display())),
    };
    ensure!(
        metadata.file_type().is_file(),
        "profile .env must be a regular file"
    );
    let bytes = fs::read(env_path).with_context(|| format!("read {}", env_path.display()))?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let text = String::from_utf8_lossy(bytes).into_owned();
    let mut removed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let key = env_key_of_line(line);
        let platform = key.and_then(|key| index.platform_for(key));
        match (key, platform) {
            (Some(key), Some(platform)) => removed
                .entry(platform.to_owned())
                .or_default()
                .push(key.to_owned()),
            _ => kept.push(line),
        }
    }
    if !removed.is_empty() {
        let mut updated = kept.join("\n");
        if text.ends_with('\n') || !kept.is_empty() {
            updated.push('\n');
        }
        fs::write(env_path, updated).with_context(|| format!("write {}", env_path.display()))?;
    }
    Ok(removed)
}

fn has_document_path(root: &saphyr::Yaml<'_>, path: &[&str]) -> bool {
    let mut node = root;
    for (depth, part) in path.iter().enumerate() {
        let Some(next) = crate::yaml::field(node, part) else {
            return false;
        };
        if depth + 1 == path.len() {
            return true;
        }
        if !next.is_mapping() {
            return false;
        }
        node = next;
    }
    false
}

/// Remove platform sections from a raw `config.yaml` in place, preserving comments and key order.
/// Returns the dotted paths removed.
pub fn strip_channel_config(config_path: &Path, index: &ChannelKeyIndex) -> Result<Vec<String>> {
    let metadata = match fs::symlink_metadata(config_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", config_path.display()));
        }
    };
    ensure!(
        metadata.file_type().is_file(),
        "profile config must be a regular file"
    );
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("read {}", config_path.display()))?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let root = crate::yaml::document_for(raw)
        .with_context(|| format!("parse {}", config_path.display()))?
        .context("profile config is not a YAML mapping")?;
    let mut paths: Vec<Vec<String>> = Vec::new();
    if has_document_path(&root, &["platforms"]) {
        paths.push(vec!["platforms".to_owned()]);
    }
    if has_document_path(&root, &["gateway", "platforms"]) {
        paths.push(vec!["gateway".to_owned(), "platforms".to_owned()]);
    }
    for key in GATEWAY_OWNER_KEYS {
        if has_document_path(&root, &[key]) {
            paths.push(vec![key.to_owned()]);
        }
        if has_document_path(&root, &["gateway", key]) {
            paths.push(vec!["gateway".to_owned(), key.to_owned()]);
        }
    }
    for pid in index.platforms() {
        if has_document_path(&root, &[pid]) {
            paths.push(vec![pid.clone()]);
        }
        if has_document_path(&root, &["gateway", pid]) {
            paths.push(vec!["gateway".to_owned(), pid.clone()]);
        }
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut updated = raw.to_owned();
    let mut removed = Vec::new();
    let mut text_edit_failed = false;
    for path in &paths {
        let dotted = path.join(".");
        match crate::document::unset_text(&updated, &dotted) {
            Ok(Some(next)) => {
                updated = next;
                removed.push(dotted);
            }
            Ok(None) => {}
            Err(_) => {
                // Flow-style mappings that the comment-preserving editor refuses: fall back to a
                // parsed-value rewrite below rather than publishing channel credentials.
                text_edit_failed = true;
                break;
            }
        }
    }
    if !text_edit_failed
        && let Ok(parsed) = crate::document::parse_document(&updated)
        && paths.iter().any(|path| {
            crate::document::get_path(&parsed, &path.join("."))
                .ok()
                .flatten()
                .is_some()
        })
    {
        text_edit_failed = true;
    }
    if text_edit_failed {
        let mut parsed = crate::document::parse_document(raw)
            .with_context(|| format!("parse {}", config_path.display()))?;
        for path in &paths {
            remove_value_path(&mut parsed, path);
        }
        if parsed.get("gateway").is_some_and(|gateway| {
            gateway.is_null() || gateway.as_object().is_some_and(serde_json::Map::is_empty)
        }) {
            remove_value_path(&mut parsed, &["gateway".to_owned()]);
        }
        let mut rendered = crate::document::render_value(&parsed, false);
        rendered.push('\n');
        updated = rendered;
        removed = paths.iter().map(|path| path.join(".")).collect();
    } else {
        // An emptied `gateway:` section goes too.
        if let Ok(parsed) = crate::document::parse_document(&updated)
            && parsed.get("gateway").is_some_and(|gateway| {
                gateway.is_null() || gateway.as_object().is_some_and(serde_json::Map::is_empty)
            })
            && let Some(next) = crate::document::unset_text(&updated, "gateway")?
        {
            updated = next;
        }
    }
    if updated != raw {
        write_atomic_preserving_mode(config_path, updated.as_bytes())?;
    }
    Ok(removed)
}

fn remove_value_path(value: &mut Value, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut node = value;
    for segment in parents {
        let Some(next) = node.get_mut(segment.as_str()) else {
            return;
        };
        node = next;
    }
    if let Some(object) = node.as_object_mut() {
        object.remove(last);
    }
}

fn write_atomic_preserving_mode(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("file has no parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o777)
            .unwrap_or(0o644);
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Root entries of a profile that hold per-bot runtime identity: pairing approvals, WhatsApp /
/// Matrix device stores, gateway ledgers, channel directories and `<platform>_*` files/dirs.
pub fn channel_state_entries(root: &Path, index: &ChannelKeyIndex) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    let fixed = [
        "platforms",
        "pairing",
        "whatsapp",
        "gateway",
        "channel_directory.json",
        "channel_aliases.json",
    ];
    let prefixes: Vec<String> = index
        .platforms()
        .iter()
        .map(|platform| format!("{platform}_"))
        .collect();
    let mut entries: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            fixed.contains(&name) || prefixes.iter().any(|prefix| name.starts_with(prefix))
        })
        .collect();
    entries.sort();
    entries
}

fn remove_state_entry(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        fs::remove_file(path).with_context(|| format!("remove state entry {}", path.display()))?;
    } else {
        fs::remove_dir_all(path).with_context(|| format!("remove state dir {}", path.display()))?;
    }
    Ok(())
}

/// Result of [`strip_channel_settings`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StrippedChannels {
    pub env: BTreeMap<String, Vec<String>>,
    pub config: Vec<String>,
    pub state: Vec<String>,
}

impl StrippedChannels {
    pub fn is_empty(&self) -> bool {
        self.env.is_empty() && self.config.is_empty() && self.state.is_empty()
    }

    /// Platform ids with settings removed, for the caller's log/notice.
    pub fn platforms_left_behind(&self) -> Vec<String> {
        let mut platforms: BTreeSet<String> = self
            .env
            .keys()
            .filter(|platform| platform.as_str() != GATEWAY_POLICY_ID)
            .cloned()
            .collect();
        for path in &self.config {
            let parts: Vec<&str> = path.split('.').collect();
            match parts.as_slice() {
                ["platforms"] | ["gateway", "platforms"] => {}
                ["gateway"] | ["gateway", "multiplex_profiles"] | ["gateway", "profile_routes"] => {
                }
                ["multiplex_profiles"] | ["profile_routes"] => {}
                ["platforms", pid] | ["gateway", "platforms", pid] | [pid] | ["gateway", pid]
                    if PLATFORM_IDS.contains(pid) =>
                {
                    platforms.insert((*pid).to_owned());
                }
                _ => {}
            }
        }
        platforms.into_iter().collect()
    }
}

/// Strip channel credentials/identity from a freshly cloned profile, judged in `source_dir`'s
/// scope. `include_state` also drops runtime state a `--clone-all` copied.
pub fn strip_channel_settings(
    profile_dir: &Path,
    include_state: bool,
    source_dir: Option<&Path>,
) -> Result<StrippedChannels> {
    let index = ChannelKeyIndex::for_source(source_dir);
    let env = strip_channel_env_file(&profile_dir.join(".env"), &index)?;
    let config = strip_channel_config(&profile_dir.join("config.yaml"), &index)?;
    let mut state = Vec::new();
    if include_state {
        for entry in channel_state_entries(profile_dir, &index) {
            let name = entry
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned();
            remove_state_entry(&entry)?;
            state.push(name);
        }
        state.sort();
    }
    Ok(StrippedChannels { env, config, state })
}

/// Platform ids with any channel setting in `profile_dir` (`.env` keys or `config.yaml` sections) —
/// what a channel-less clone leaves behind. Pure read.
pub fn channel_platforms_configured(profile_dir: &Path) -> Vec<String> {
    let index = ChannelKeyIndex::for_source(Some(profile_dir));
    let mut found: BTreeSet<String> = BTreeSet::new();
    if let Ok(bytes) = fs::read(profile_dir.join(".env")) {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let text = String::from_utf8_lossy(bytes);
        for line in text.lines() {
            let Some(key) = env_key_of_line(line) else {
                continue;
            };
            if let Some(platform) = index.platform_for(key)
                && platform != GATEWAY_POLICY_ID
            {
                found.insert(platform.to_owned());
            }
        }
    }
    if let Ok(raw) = fs::read_to_string(profile_dir.join("config.yaml"))
        && let Ok(config) = crate::document::parse_document(raw.trim_start_matches('\u{feff}'))
    {
        if let Some(platforms) = config.get("platforms").and_then(Value::as_object) {
            found.extend(platforms.keys().cloned());
        }
        if let Some(platforms) = config
            .get("gateway")
            .and_then(|gateway| gateway.get("platforms"))
            .and_then(Value::as_object)
        {
            found.extend(platforms.keys().cloned());
        }
        for platform in &index.platforms {
            if config.get(platform).is_some() {
                found.insert(platform.clone());
            }
            if config
                .get("gateway")
                .and_then(|gateway| gateway.get(platform))
                .is_some()
            {
                found.insert(platform.clone());
            }
        }
    }
    found.into_iter().collect()
}

/// `{platform: token}` from `platforms.<p>.token|api_key` (both nesting spellings).
fn config_platform_tokens(config_path: &Path) -> BTreeMap<String, String> {
    let mut tokens = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(config_path) else {
        return tokens;
    };
    let Ok(config) = crate::document::parse_document(raw.trim_start_matches('\u{feff}')) else {
        return tokens;
    };
    let gateway = config.get("gateway");
    for section in [
        config.get("platforms"),
        gateway.and_then(|gateway| gateway.get("platforms")),
    ] {
        let Some(section) = section.and_then(Value::as_object) else {
            continue;
        };
        for (pid, block) in section {
            let Some(block) = block.as_object() else {
                continue;
            };
            let token = block
                .get("token")
                .or_else(|| block.get("api_key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|token| !token.is_empty());
            if let Some(token) = token {
                tokens.insert(pid.clone(), token.to_owned());
            }
        }
    }
    tokens
}

fn credentials_env_map(profile_dir: &Path) -> BTreeMap<String, String> {
    let Ok(bytes) = fs::read(profile_dir.join(".env")) else {
        return BTreeMap::new();
    };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    parse_env_map(&String::from_utf8_lossy(bytes))
}

fn is_credential_key(key: &str) -> bool {
    [
        "_TOKEN",
        "_SECRET",
        "_KEY",
        "_PASSWORD",
        "_APP_ID",
        "_CLIENT_ID",
        "_BOT_ID",
        "_ACCOUNT_SID",
        "_SERVICE_ACCOUNT_JSON",
        "_PROJECT_ID",
    ]
    .iter()
    .any(|suffix| key.ends_with(suffix))
}

/// Platforms whose connecting credential in `profile_dir` is byte-identical to `source_dir`'s —
/// the bots that will collide. Pure file reads.
pub fn shared_channel_credentials(profile_dir: &Path, source_dir: &Path) -> Vec<String> {
    let index = ChannelKeyIndex::for_source(Some(source_dir));
    let mine = credentials_env_map(profile_dir);
    let theirs = credentials_env_map(source_dir);
    let mut shared: BTreeSet<String> = BTreeSet::new();
    for (key, value) in &mine {
        if !is_credential_key(key) || value.trim().is_empty() {
            continue;
        }
        if theirs.get(key).is_some_and(|other| other == value)
            && let Some(platform) = index.platform_for(key)
            && platform != GATEWAY_POLICY_ID
        {
            shared.insert(platform.to_owned());
        }
    }
    let mine_cfg = config_platform_tokens(&profile_dir.join("config.yaml"));
    let theirs_cfg = config_platform_tokens(&source_dir.join("config.yaml"));
    for (pid, token) in &mine_cfg {
        if theirs_cfg.get(pid) == Some(token) {
            shared.insert(pid.clone());
        }
    }
    shared.into_iter().collect()
}

/// Why `--clone-channels` must be refused for `source_dir` when the live default multiplexer
/// already serves the source. Bounded to the recorded `served_profiles` of the live default
/// gateway (`multiplexer_served`).
pub fn clone_channels_refusal(
    state_root: &Path,
    source_dir: &Path,
    source_label: &str,
) -> Option<String> {
    let served: Vec<String> = crate::multiplexer_served::recorded_served_profiles(state_root)?
        .into_iter()
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    if served.len() < 2 || !served.contains(&source_label.trim().to_ascii_lowercase()) {
        return None;
    }
    let platforms: Vec<String> = channel_platforms_configured(source_dir);
    if platforms.is_empty() {
        return None;
    }
    Some(format!(
        "--clone-channels would copy {} from '{source_label}', which the running multiplexed gateway already serves: the bot can only belong to one profile, so the copy would be parked as a duplicate credential. Clone without --clone-channels and give the new profile its own bot (hermes -p <name> setup), or route its chats with gateway.profile_routes instead.",
        platforms.join(", ")
    ))
}

/// Lines printed after a channel-less clone.
pub fn format_stripped_notice(
    profile: &str,
    platforms: &[String],
    clone_flag: &str,
) -> Vec<String> {
    if platforms.is_empty() {
        return Vec::new();
    }
    vec![
        format!(
            "Messaging channels were NOT cloned ({}): a copied bot token or allowlist would make two gateways fight over one bot.",
            platforms.join(", ")
        ),
        format!(
            "  Configure this profile's own bots:  hermes -p {profile} setup   (or the dashboard Messaging page)"
        ),
        format!(
            "  To copy the source's channels anyway:  hermes profile create {profile} {clone_flag} --clone-channels"
        ),
    ]
}

pub fn shared_credential_warning(profile: &str, platforms: &[String], source: &str) -> String {
    format!(
        "\u{26a0} Profile '{profile}' shares its {} credential with {source}: the bot can only belong to one profile. Give '{profile}' its own bot (hermes -p {profile} setup, or the dashboard Messaging page) or remove the token from '{profile}'; a multiplexed gateway parks the duplicate and `hermes gateway migrate --multiplex` refuses until it is gone.",
        platforms.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn env_stripping_keeps_comments_and_non_channel_keys() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join(".env"),
            "# header\nexport OPENAI_API_KEY=sk-model\n\nTELEGRAM_BOT_TOKEN=1:x\nTELEGRAM_ALLOWED_USERS=123\nMY_CUSTOM_THING=1\nDISCORD_BOT_TOKEN=abc\n",
        )
        .unwrap();
        let index = ChannelKeyIndex::for_source(Some(dir.path()));
        let removed = strip_channel_env_file(&dir.path().join(".env"), &index).unwrap();
        assert_eq!(removed.get("telegram").unwrap().len(), 2);
        assert_eq!(
            removed.get("discord").unwrap(),
            &vec!["DISCORD_BOT_TOKEN".to_owned()]
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(".env")).unwrap(),
            "# header\nexport OPENAI_API_KEY=sk-model\n\nMY_CUSTOM_THING=1\n"
        );
    }

    #[test]
    fn shared_tool_prefixes_survive_unless_the_source_runs_the_adapter() {
        let source = tempdir().unwrap();
        fs::write(
            source.path().join(".env"),
            "EMAIL_ADDRESS=me@example.test\nEMAIL_PASSWORD=secret\nEMAIL_ALLOWED_USERS=me\nTWILIO_PHONE_NUMBER=unused\n",
        )
        .unwrap();
        // No complete credential set and no explicit enable: EMAIL_ credentials are tool keys.
        let index = ChannelKeyIndex::for_source(Some(source.path()));
        assert_eq!(index.platform_for("EMAIL_ADDRESS"), None);
        assert_eq!(index.platform_for("EMAIL_ALLOWED_USERS"), Some("email"));
        assert_eq!(index.platform_for("TWILIO_PHONE_NUMBER"), None);

        // Explicit enable makes the shared prefix channel-owned, including its credentials.
        fs::write(
            source.path().join("config.yaml"),
            "platforms:\n  email:\n    enabled: true\n",
        )
        .unwrap();
        let index = ChannelKeyIndex::for_source(Some(source.path()));
        assert_eq!(index.platform_for("EMAIL_ADDRESS"), Some("email"));
        assert_eq!(index.platform_for("EMAIL_ALLOWED_USERS"), Some("email"));
    }

    #[test]
    fn gateway_policy_and_platform_sections_are_stripped_without_touching_other_gateway_keys() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(
            &config,
            "# keep\nmodel:\n  default: gpt-5\nplatforms:\n  telegram:\n    enabled: true\n  discord: {enabled: true}\ntelegram:\n  reactions: true\ngateway:\n  multiplex_profiles: true\n  profile_routes:\n    - profile: x\n  platform_connect_timeout: 45\n",
        )
        .unwrap();
        let index = ChannelKeyIndex::for_source(Some(dir.path()));
        let removed = strip_channel_config(&config, &index).unwrap();
        assert!(removed.contains(&"platforms".to_owned()), "{removed:?}");
        assert!(removed.contains(&"telegram".to_owned()));
        assert!(removed.contains(&"gateway.multiplex_profiles".to_owned()));
        assert!(removed.contains(&"gateway.profile_routes".to_owned()));
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.starts_with("# keep\n"), "{text}");
        let parsed = crate::document::parse_document(&text).unwrap();
        assert_eq!(parsed["model"]["default"], "gpt-5");
        assert!(parsed.get("platforms").is_none());
        assert!(parsed.get("telegram").is_none());
        assert!(parsed["gateway"].get("multiplex_profiles").is_none());
        assert_eq!(parsed["gateway"]["platform_connect_timeout"], 45);
    }

    #[test]
    fn flow_style_channel_sections_are_stripped_too() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        fs::write(
            &config,
            "model: keep\ngateway: {multiplex_profiles: true, platform_connect_timeout: 45}\nplatforms: {telegram: {enabled: true}}\n",
        )
        .unwrap();
        let index = ChannelKeyIndex::for_source(Some(dir.path()));
        let removed = strip_channel_config(&config, &index).unwrap();
        assert!(!removed.is_empty(), "{removed:?}");
        let parsed =
            crate::document::parse_document(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(parsed["model"], "keep");
        assert!(parsed.get("platforms").is_none());
        assert!(!parsed["gateway"].get("multiplex_profiles").is_some());
        assert_eq!(parsed["gateway"]["platform_connect_timeout"], 45);
    }

    #[test]
    fn clone_state_entries_drop_pairing_and_platform_files() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("platforms/pairing")).unwrap();
        fs::write(
            dir.path().join("platforms/pairing/telegram_approved.json"),
            "{}",
        )
        .unwrap();
        fs::write(dir.path().join("discord_threads.json"), "{}").unwrap();
        fs::write(dir.path().join("memories-keep.txt"), "keep").unwrap();
        let index = ChannelKeyIndex::for_source(Some(dir.path()));
        let names: Vec<String> = channel_state_entries(dir.path(), &index)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["discord_threads.json".to_owned(), "platforms".to_owned()]
        );
        let stripped = strip_channel_settings(dir.path(), true, Some(dir.path())).unwrap();
        assert_eq!(
            stripped.state,
            vec!["discord_threads.json".to_owned(), "platforms".to_owned()]
        );
        assert!(!dir.path().join("platforms").exists());
        assert!(dir.path().join("memories-keep.txt").is_file());
    }

    #[test]
    fn configured_platforms_and_shared_credentials_are_reported() {
        let root = tempdir().unwrap();
        let source = root.path().join("src");
        let clone = root.path().join("copy");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&clone).unwrap();
        fs::write(
            source.join(".env"),
            "TELEGRAM_BOT_TOKEN=1:abc\nOPENAI_API_KEY=sk-model\n",
        )
        .unwrap();
        fs::write(
            source.join("config.yaml"),
            "platforms:\n  discord:\n    enabled: true\n",
        )
        .unwrap();
        fs::write(
            clone.join(".env"),
            "TELEGRAM_BOT_TOKEN=1:abc\nOPENAI_API_KEY=sk-model\n",
        )
        .unwrap();
        assert_eq!(
            channel_platforms_configured(&source),
            vec!["discord".to_owned(), "telegram".to_owned()]
        );
        assert_eq!(
            shared_channel_credentials(&clone, &source),
            vec!["telegram".to_owned()]
        );
        assert!(
            format_stripped_notice("bot2", &["telegram".into()], "--clone")
                .iter()
                .any(|line| line.contains("--clone-channels"))
        );
    }

    #[test]
    fn clone_channels_refusal_reads_the_live_multiplexer_served_set() {
        let state = tempdir().unwrap();
        let root = state.path();
        let source = root.join("profiles/source");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("config.yaml"),
            "platforms:\n  telegram:\n    enabled: true\n",
        )
        .unwrap();
        fs::write(
            root.join("gateway_state.json"),
            r#"{"served_profiles": ["default", "source"]}"#,
        )
        .unwrap();
        // Without a live gateway pid the recorded served set is not authoritative.
        assert_eq!(clone_channels_refusal(root, &source, "source"), None);
        fs::write(
            crate::gateway_pid::path(root),
            format!(
                r#"{{"pid": {}, "kind": "{}"}}"#,
                std::process::id(),
                crate::gateway_pid::GATEWAY_KIND
            ),
        )
        .unwrap();
        let refusal = clone_channels_refusal(root, &source, "source").unwrap();
        assert!(refusal.contains("telegram"), "{refusal}");
        assert!(refusal.contains("--clone-channels"), "{refusal}");
        assert_eq!(clone_channels_refusal(root, &source, "other"), None);
    }
}
