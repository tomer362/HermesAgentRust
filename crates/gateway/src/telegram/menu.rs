//! Telegram bot command menu registration, ported from
//! `hermes_cli/commands_platforms.py` and the inline-keyboard adapter post-connect housekeeping.
//!
//! Command names are sanitized to Telegram's `[a-z0-9_]` alphabet and 32-char limit, descriptions
//! fold Unicode dashes and clamp to the Bot API 256-char cap, configured priority can lift dynamic
//! commands above the 60-slot default menu, and registration is applied to the default, private
//! and group scopes with lazy per-forum-chat registration.

use std::collections::{BTreeMap, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::TelegramPlatform;

static PROCESS_COMMAND_CATALOG: LazyLock<Mutex<Vec<(String, String)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Project the CLI command registry into the process-wide Telegram command catalog. `entry()`
/// snapshots this into each adapter so the menu and inline picker expose CLI commands at startup.
pub fn set_process_command_catalog(commands: impl IntoIterator<Item = (String, String)>) {
    let mut catalog: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    for (name, description) in commands {
        let name = name.trim().trim_start_matches('/').to_owned();
        if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        catalog.push((name, description.trim().to_owned()));
    }
    *PROCESS_COMMAND_CATALOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = catalog;
}

pub fn process_command_catalog() -> Vec<(String, String)> {
    PROCESS_COMMAND_CATALOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Merge the projected CLI registry (core) with configured `command_menu.commands`; configured
/// entries replace same-named catalog entries and keep their position elsewhere.
pub fn merge_menu_candidates(
    catalog: Vec<MenuCandidate>,
    configured: Vec<MenuCandidate>,
) -> Vec<MenuCandidate> {
    let mut merged = catalog;
    for candidate in configured {
        let key = sanitize_telegram_name(&candidate.name);
        if let Some(existing) = merged
            .iter_mut()
            .find(|entry| sanitize_telegram_name(&entry.name) == key)
        {
            *existing = candidate;
        } else {
            merged.push(candidate);
        }
    }
    merged
}

pub const DEFAULT_TELEGRAM_MENU_MAX_COMMANDS: usize = 60;
pub const TELEGRAM_BOT_API_MAX_COMMANDS: usize = 100;
pub const TELEGRAM_BOT_COMMAND_DESCRIPTION_LIMIT: usize = 256;
pub const TELEGRAM_CMD_NAME_LIMIT: usize = 32;
const DYNAMIC_DESC_LIMIT: usize = 40;

/// Built-ins that survive Telegram's small visible menu cap (order = rank).
pub const TELEGRAM_MENU_PRIORITY: &[&str] = &[
    "help",
    "new",
    "stop",
    "status",
    "resume",
    "model",
    "debug",
    "restart",
    "update",
    "verbose",
    "approve",
    "deny",
    "queue",
    "steer",
    "bg",
    "btw",
    "reasoning",
    "usage",
    "platforms",
    "profile",
    "whoami",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotCommand {
    pub command: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSource {
    Core,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuCandidate {
    pub name: String,
    pub description: String,
    pub source: MenuSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityMode {
    Prepend,
    Append,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandMenuConfig {
    pub max_commands: usize,
    pub priority_mode: PriorityMode,
    pub priority: Vec<String>,
}

impl Default for CommandMenuConfig {
    fn default() -> Self {
        Self {
            max_commands: DEFAULT_TELEGRAM_MENU_MAX_COMMANDS,
            priority_mode: PriorityMode::Prepend,
            priority: Vec::new(),
        }
    }
}

impl CommandMenuConfig {
    /// Parse `platforms.telegram.extra.command_menu` (`max_commands`, `priority_mode`,
    /// `priority`). Values are bounded to Telegram's 1..=100 cap with safe defaults.
    pub fn parse(extra: &BTreeMap<String, Value>) -> Self {
        let Some(node) = extra.get("command_menu").and_then(Value::as_object) else {
            return Self::default();
        };
        let max_commands = match node.get("max_commands") {
            Some(Value::Number(number)) => number.as_i64(),
            Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
            _ => None,
        }
        .map_or(DEFAULT_TELEGRAM_MENU_MAX_COMMANDS, |value| {
            value.clamp(1, TELEGRAM_BOT_API_MAX_COMMANDS as i64) as usize
        });
        let priority_mode = match node
            .get("priority_mode")
            .and_then(Value::as_str)
            .unwrap_or("prepend")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "append" => PriorityMode::Append,
            "replace" => PriorityMode::Replace,
            _ => PriorityMode::Prepend,
        };
        let priority = match node.get("priority") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(Value::String(text)) if !text.trim().is_empty() => vec![text.trim().to_owned()],
            _ => Vec::new(),
        };
        Self {
            max_commands,
            priority_mode,
            priority,
        }
    }
}

/// `(command_name, description)` candidates configured under `command_menu.commands`.
/// Accepts objects (`command`/`name`, `description`, optional `source`/"dynamic") and
/// two-element arrays/`"name: description"` strings.
pub fn configured_candidates(extra: &BTreeMap<String, Value>) -> Vec<MenuCandidate> {
    let Some(items) = extra
        .get("command_menu")
        .and_then(|menu| menu.get("commands"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for item in items {
        let parsed = match item {
            Value::Object(object) => {
                let name = object
                    .get("command")
                    .or_else(|| object.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let description = object
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let source = match object.get("source").and_then(Value::as_str) {
                    Some("dynamic") | Some("skill") | Some("plugin") => MenuSource::Dynamic,
                    _ if object.get("dynamic").and_then(Value::as_bool) == Some(true) => {
                        MenuSource::Dynamic
                    }
                    _ => MenuSource::Core,
                };
                Some((name.to_owned(), description, source))
            }
            Value::Array(pair) => pair.first().and_then(Value::as_str).map(|name| {
                (
                    name.trim().to_owned(),
                    pair.get(1).and_then(Value::as_str).unwrap_or("").to_owned(),
                    MenuSource::Core,
                )
            }),
            Value::String(text) => {
                let (name, desc) = text
                    .split_once(':')
                    .map_or((text.as_str(), ""), |(name, desc)| (name, desc));
                Some((
                    name.trim().to_owned(),
                    desc.trim().to_owned(),
                    MenuSource::Core,
                ))
            }
            _ => None,
        };
        if let Some((name, description, source)) = parsed
            && !name.is_empty()
        {
            candidates.push(MenuCandidate {
                name,
                description,
                source,
            });
        }
    }
    candidates
}

/// Telegram allows only `[a-z0-9_]`: lowercase, hyphens -> `_`, collapse/strip `_`. A name that
/// would lose alphanumeric letters (`中文helper`) is omitted (`""`) because the menu entry could
/// not resolve back to the registered `/中文helper`.
pub fn sanitize_telegram_name(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase().replace('-', "_");
    let mut invalid_alphanumeric = false;
    let mut filtered = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' {
            filtered.push(ch);
        } else if ch.is_alphanumeric() {
            invalid_alphanumeric = true;
        }
    }
    if invalid_alphanumeric {
        return String::new();
    }
    let mut collapsed = String::with_capacity(filtered.len());
    let mut previous_underscore = false;
    for ch in filtered.chars() {
        if ch == '_' {
            if previous_underscore {
                continue;
            }
            previous_underscore = true;
        } else {
            previous_underscore = false;
        }
        collapsed.push(ch);
    }
    collapsed.trim_matches('_').to_owned()
}

/// Fold Unicode dashes (em/en/figure/horizontal-bar/minus) to ASCII `-`; BotFather rejects
/// `setMyCommands` descriptions containing them.
pub fn normalize_telegram_desc(desc: &str) -> String {
    desc.chars()
        .map(|ch| {
            if matches!(
                ch,
                '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}'
            ) {
                '-'
            } else {
                ch
            }
        })
        .collect()
}

/// Clamp a description to `limit` chars with a `...` tail.
pub fn truncate_desc(desc: &str, limit: usize) -> String {
    let count = desc.chars().count();
    if count <= limit {
        return desc.to_owned();
    }
    if limit <= 3 {
        return desc.chars().take(limit).collect();
    }
    let mut out: String = desc.chars().take(limit - 3).collect();
    out.push_str("...");
    out
}

/// Enforce the 32-char name limit: over-long names truncate, collisions try a 31-char prefix +
/// digit `0`-`9`, then drop. Duplicates are dropped.
pub fn clamp_command_names(
    entries: &[(String, String)],
    reserved: &HashSet<String>,
) -> Vec<(String, String, String)> {
    let mut used = reserved.clone();
    let mut result = Vec::new();
    for (raw_name, description) in entries {
        let mut name = raw_name.clone();
        if name.is_empty() {
            continue;
        }
        if name.chars().count() > TELEGRAM_CMD_NAME_LIMIT {
            let prefix: String = name.chars().take(TELEGRAM_CMD_NAME_LIMIT).collect();
            if used.contains(&prefix) {
                let short: String = name.chars().take(TELEGRAM_CMD_NAME_LIMIT - 1).collect();
                let mut candidate = None;
                for digit in 0..10 {
                    let trial = format!("{short}{digit}");
                    if !used.contains(&trial) {
                        candidate = Some(trial);
                        break;
                    }
                }
                let Some(candidate) = candidate else {
                    continue;
                };
                name = candidate;
            } else {
                name = prefix;
            }
        }
        if !used.insert(name.clone()) {
            continue;
        }
        result.push((name, description.clone(), raw_name.clone()));
    }
    result
}

fn sanitized_rank(raw_names: &[String]) -> std::collections::HashMap<String, usize> {
    let mut rank = std::collections::HashMap::new();
    for raw in raw_names {
        let name = sanitize_telegram_name(raw);
        if !name.is_empty() && !rank.contains_key(&name) {
            let index = rank.len();
            rank.insert(name, index);
        }
    }
    rank
}

fn prioritize_candidates(
    candidates: Vec<(String, String, MenuSource, String)>,
    config: &CommandMenuConfig,
) -> Vec<(String, String, MenuSource, String)> {
    let configured_rank = sanitized_rank(&config.priority);
    let default_names: Vec<String> = TELEGRAM_MENU_PRIORITY
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let default_rank = sanitized_rank(&default_names);
    let tiers: &[&str] = match config.priority_mode {
        PriorityMode::Prepend => &["configured", "default"],
        PriorityMode::Append => &["default", "configured"],
        PriorityMode::Replace => &["configured"],
    };
    let mut indexed: Vec<(usize, (String, String, MenuSource, String))> =
        candidates.into_iter().enumerate().collect();
    indexed.sort_by_key(|(index, (final_name, _desc, source, raw_name))| {
        let configured = configured_rank
            .get(raw_name)
            .or_else(|| configured_rank.get(final_name))
            .copied();
        let default = (*source == MenuSource::Core)
            .then(|| default_rank.get(final_name).copied())
            .flatten();
        for (tier, table) in tiers.iter().enumerate() {
            let value = match *table {
                "configured" => configured,
                "default" => default,
                _ => None,
            };
            if let Some(value) = value {
                return (tier, value, *index);
            }
        }
        (tiers.len(), 0, *index)
    });
    indexed
        .into_iter()
        .map(|(_, candidate)| candidate)
        .collect()
}

/// Build the capped, sanitized, prioritized Telegram menu. Returns the commands and how many
/// candidates were hidden (dropped or over the cap).
pub fn build_menu_commands(
    candidates: &[MenuCandidate],
    config: &CommandMenuConfig,
) -> (Vec<BotCommand>, usize) {
    let core_entries: Vec<(String, String)> = candidates
        .iter()
        .filter(|candidate| candidate.source == MenuSource::Core)
        .map(|candidate| {
            (
                sanitize_telegram_name(&candidate.name),
                normalize_telegram_desc(&candidate.description),
            )
        })
        .filter(|(name, _)| !name.is_empty())
        .collect();
    let reserved: HashSet<String> = core_entries.iter().map(|(name, _)| name.clone()).collect();
    let clamped_core = clamp_command_names(&core_entries, &HashSet::new());
    let dynamic_entries: Vec<(String, String)> = candidates
        .iter()
        .filter(|candidate| candidate.source == MenuSource::Dynamic)
        .map(|candidate| {
            (
                sanitize_telegram_name(&candidate.name),
                normalize_telegram_desc(&truncate_desc(&candidate.description, DYNAMIC_DESC_LIMIT)),
            )
        })
        .filter(|(name, _)| !name.is_empty())
        .collect();
    let clamped_dynamic = clamp_command_names(&dynamic_entries, &reserved);

    let mut core_by_raw: std::collections::HashMap<String, (String, String)> = clamped_core
        .into_iter()
        .map(|(name, desc, raw)| (raw, (name, desc)))
        .collect();
    let mut dynamic_by_raw: std::collections::HashMap<String, (String, String)> = clamped_dynamic
        .into_iter()
        .map(|(name, desc, raw)| (raw, (name, desc)))
        .collect();
    let mut clamped = Vec::new();
    for candidate in candidates {
        let key = sanitize_telegram_name(&candidate.name);
        if key.is_empty() {
            continue;
        }
        let table = match candidate.source {
            MenuSource::Core => &mut core_by_raw,
            MenuSource::Dynamic => &mut dynamic_by_raw,
        };
        if let Some((name, desc)) = table.remove(&key) {
            clamped.push((name, desc, candidate.source, key));
        }
    }
    let dropped = candidates.len().saturating_sub(clamped.len());
    let prioritized = prioritize_candidates(clamped, config);
    let overflow = prioritized.len().saturating_sub(config.max_commands);
    let commands = prioritized
        .into_iter()
        .take(config.max_commands)
        .map(|(name, desc, _source, _raw)| BotCommand {
            command: name,
            description: truncate_desc(
                &normalize_telegram_desc(&desc),
                TELEGRAM_BOT_COMMAND_DESCRIPTION_LIMIT,
            ),
        })
        .collect();
    (commands, dropped + overflow)
}

/// Fingerprint of the language + menu payload, used to reset lazy forum registrations when the
/// menu changes.
pub fn menu_fingerprint(language: &str, commands: &[BotCommand]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(language.as_bytes());
    for command in commands {
        hasher.update([0]);
        hasher.update(command.command.as_bytes());
        hasher.update([1]);
        hasher.update(command.description.as_bytes());
    }
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TelegramMenuSummary {
    pub total: usize,
    pub registered: usize,
    pub failed: usize,
    pub hidden: usize,
    pub fingerprint: String,
}

fn command_payload(commands: &[BotCommand]) -> Value {
    Value::Array(
        commands
            .iter()
            .map(|command| {
                json!({
                    "command": command.command,
                    "description": command.description,
                })
            })
            .collect(),
    )
}

impl TelegramPlatform {
    pub(super) fn menu_language(&self) -> String {
        self.config
            .as_ref()
            .and_then(|config| config.extra.get("language"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                hermes_config::credentials::get("HERMES_LANGUAGE")
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| "en".to_owned())
    }

    pub(super) fn configured_menu_candidates(&self) -> Vec<MenuCandidate> {
        if let Some(candidates) = self
            .menu_commands_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && !candidates.is_empty()
        {
            return candidates;
        }
        let configured = self
            .config
            .as_ref()
            .map(|config| configured_candidates(&config.extra))
            .unwrap_or_default();
        let catalog = self
            .process_command_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        merge_menu_candidates(catalog, configured)
    }

    /// Commands built from the configured/registered catalog (used for lazy forum registration
    /// and the inline picker when no explicit inline catalog was injected).
    pub(super) fn built_menu_commands(&self) -> Vec<BotCommand> {
        let cached = self
            .command_menu_commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !cached.is_empty() {
            return cached;
        }
        let candidates = self.configured_menu_candidates();
        if candidates.is_empty() {
            return Vec::new();
        }
        let config = self.command_menu_config();
        build_menu_commands(&candidates, &config).0
    }

    fn command_menu_config(&self) -> CommandMenuConfig {
        let empty = BTreeMap::new();
        let extra = self.config.as_ref().map_or(&empty, |config| &config.extra);
        CommandMenuConfig::parse(extra)
    }

    /// Register the command menu in the default, all-private-chats and all-group-chats scopes.
    /// Scope failures are counted and non-fatal, matching upstream housekeeping.
    pub async fn set_command_menu(&self, commands: &[(String, String)]) -> TelegramMenuSummary {
        let candidates: Vec<MenuCandidate> = commands
            .iter()
            .map(|(name, description)| MenuCandidate {
                name: name.clone(),
                description: description.clone(),
                source: MenuSource::Core,
            })
            .collect();
        self.set_command_menu_candidates(&candidates).await
    }

    pub(super) async fn set_command_menu_candidates(
        &self,
        candidates: &[MenuCandidate],
    ) -> TelegramMenuSummary {
        let config = self.command_menu_config();
        let (commands, hidden) = build_menu_commands(candidates, &config);
        let fingerprint = menu_fingerprint(&self.menu_language(), &commands);
        {
            let previous = self
                .menu_fingerprint
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if previous != fingerprint {
                self.forum_commands_registered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                *self
                    .menu_fingerprint
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = fingerprint.clone();
            }
            *self
                .command_menu_commands
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = commands.clone();
        }
        let mut summary = TelegramMenuSummary {
            total: commands.len(),
            hidden,
            fingerprint,
            ..TelegramMenuSummary::default()
        };
        if commands.is_empty() {
            return summary;
        }
        let payload = command_payload(&commands);
        for scope in ["default", "all_private_chats", "all_group_chats"] {
            let body = json!({
                "commands": payload,
                "scope": {"type": scope},
            });
            match self
                .call("setMyCommands", &body, std::time::Duration::from_secs(15))
                .await
            {
                Ok(_) => summary.registered += 1,
                Err(error) => {
                    summary.failed += 1;
                    eprintln!(
                        "[telegram] setMyCommands failed for scope {scope}: {}",
                        super::redact(&error.to_string(), self.token())
                    );
                }
            }
        }
        summary
    }

    /// Lazy-register the menu for a forum supergroup chat (`BotCommandScopeChat`), once per
    /// fingerprint. Race-safe across concurrent inbound messages.
    pub async fn ensure_forum_commands(&self, chat_id: &str) -> bool {
        let Ok(numeric_chat) = chat_id.trim().parse::<i64>() else {
            return false;
        };
        let key = numeric_chat.to_string();
        if self
            .forum_commands_registered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
        {
            return false;
        }
        let _guard = self.forum_commands_lock.lock().await;
        if self
            .forum_commands_registered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
        {
            return false;
        }
        let commands = self.built_menu_commands();
        if commands.is_empty() {
            return false;
        }
        let body = json!({
            "commands": command_payload(&commands),
            "scope": {"type": "chat", "chat_id": numeric_chat},
        });
        match self
            .call("setMyCommands", &body, std::time::Duration::from_secs(15))
            .await
        {
            Ok(_) => {
                self.forum_commands_registered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key);
                true
            }
            Err(error) => {
                eprintln!(
                    "[telegram] forum setMyCommands failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
                false
            }
        }
    }
}

pub(super) fn menu_override(commands: Vec<(String, String)>) -> Vec<MenuCandidate> {
    commands
        .into_iter()
        .map(|(name, description)| MenuCandidate {
            name,
            description,
            source: MenuSource::Core,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(rows: &[(&str, &str, MenuSource)]) -> Vec<MenuCandidate> {
        rows.iter()
            .map(|(name, desc, source)| MenuCandidate {
                name: (*name).to_owned(),
                description: (*desc).to_owned(),
                source: *source,
            })
            .collect()
    }

    #[test]
    fn sanitizes_names_and_descriptions_like_upstream() {
        assert_eq!(sanitize_telegram_name("My-Command"), "my_command");
        assert_eq!(sanitize_telegram_name("a__b___c"), "a_b_c");
        assert_eq!(sanitize_telegram_name("_help_"), "help");
        assert_eq!(sanitize_telegram_name("中文helper"), "");
        assert_eq!(sanitize_telegram_name("a.b"), "ab");
        assert_eq!(
            normalize_telegram_desc("fast \u{2014} safer \u{2013} now"),
            "fast - safer - now"
        );
        assert_eq!(truncate_desc("abcdef", 5), "ab...");
        assert_eq!(truncate_desc("abc", 5), "abc");
    }

    #[test]
    fn clamps_long_names_and_collisions() {
        let long_a = "a".repeat(40);
        let entries = vec![
            (long_a.clone(), "one".to_owned()),
            (format!("{long_a}b"), "two".to_owned()),
            ("help".to_owned(), "Help".to_owned()),
            ("help".to_owned(), "Duplicate".to_owned()),
        ];
        let reserved = HashSet::new();
        let clamped = clamp_command_names(&entries, &reserved);
        assert_eq!(clamped.len(), 3);
        assert_eq!(clamped[0].0.chars().count(), 32);
        assert_eq!(clamped[1].0.chars().count(), 32);
        assert_ne!(clamped[0].0, clamped[1].0);
    }

    #[test]
    fn priority_modes_and_cap_apply_before_truncation() {
        let rows = candidates(&[
            ("help", "Show help", MenuSource::Core),
            ("new", "Start new session", MenuSource::Core),
            (
                "dynamic_skill",
                "A dynamic skill command",
                MenuSource::Dynamic,
            ),
            ("extra", "An extra command", MenuSource::Core),
        ]);
        let config = CommandMenuConfig {
            max_commands: 2,
            priority_mode: PriorityMode::Prepend,
            priority: vec!["dynamic_skill".to_owned()],
        };
        let (commands, hidden) = build_menu_commands(&rows, &config);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].command, "dynamic_skill");
        assert_eq!(commands[1].command, "help");
        assert_eq!(hidden, 2);

        let replace = CommandMenuConfig {
            max_commands: 10,
            priority_mode: PriorityMode::Replace,
            priority: vec!["extra".to_owned()],
        };
        let (commands, _) = build_menu_commands(&rows, &replace);
        assert_eq!(commands[0].command, "extra");
        assert!(!commands[0].command.is_empty());

        let append = CommandMenuConfig {
            max_commands: 10,
            priority_mode: PriorityMode::Append,
            priority: vec!["extra".to_owned()],
        };
        let (commands, _) = build_menu_commands(&rows, &append);
        assert_eq!(commands[0].command, "help");
        assert_eq!(commands[1].command, "new");
    }

    #[test]
    fn config_parses_and_bounds_command_menu() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "command_menu".to_owned(),
            json!({
                "max_commands": 500,
                "priority_mode": "append",
                "priority": ["help", "new"],
                "commands": [
                    {"command": "help", "description": "Show help"},
                    ["plan", "Plan work"],
                    "new: Start fresh"
                ]
            }),
        );
        let config = CommandMenuConfig::parse(&extra);
        assert_eq!(config.max_commands, 100);
        assert_eq!(config.priority_mode, PriorityMode::Append);
        assert_eq!(config.priority, vec!["help", "new"]);
        let rows = configured_candidates(&extra);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].name, "plan");
        assert_eq!(rows[2].description, "Start fresh");
    }
}
