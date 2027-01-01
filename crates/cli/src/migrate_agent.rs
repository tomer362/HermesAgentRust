//! Bounded agent-import migration: `hermes migrate [<agent>]` (`hermes_cli/migrate.py` +
//! `setup_agent_import.py` + the local, offline part of the `agent-importers` plugin).
//!
//! Detection mirrors upstream's six sources (OpenClaw, Claude Code, Codex CLI, Cursor, Grok Bot,
//! OpenBot). Named imports preview a deterministic plan first and only write with `--yes` (or an
//! interactive confirmation). The importer is deliberately bounded: instructions/memories, skills,
//! MCP servers (secret-looking env/headers stripped), permission allow/deny rules, a main model
//! pin, OpenClaw's allowlisted secrets behind `--migrate-secrets`, OpenClaw custom provider
//! catalogs, messaging allowlists/platform fields, workspace TTS assets, archived unmapped
//! docs/config slices, a pre-migration backup archive, and an `import-sync.json` registration
//! for Claude Code / Codex / Cursor, plus Grok Bot's scheduled/event routine import. OpenBot
//! imports its read-only `openbot.db` agents/memories/routines alongside the `Agents/`
//! workspaces; chats and provider accounts stay in OpenBot.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub struct ImportSource {
    pub name: &'static str,
    pub label: &'static str,
    pub dirs: &'static [&'static str],
    pub exports: &'static [&'static str],
}

/// Upstream `IMPORT_SOURCES` (`hermes_cli/setup_agent_import.py`).
pub const IMPORT_SOURCES: [ImportSource; 6] = [
    ImportSource {
        name: "openclaw",
        label: "OpenClaw",
        dirs: &[".openclaw", ".clawdbot", ".moltbot"],
        exports: &[],
    },
    ImportSource {
        name: "claude-code",
        label: "Claude Code",
        dirs: &[".claude"],
        exports: &[],
    },
    ImportSource {
        name: "codex",
        label: "Codex CLI",
        dirs: &[".codex"],
        exports: &[],
    },
    ImportSource {
        name: "cursor",
        label: "Cursor",
        dirs: &[".cursor"],
        exports: &[],
    },
    ImportSource {
        name: "grok-bot",
        label: "Grok Bot",
        dirs: &[
            "Library/Application Support/Grok Bot",
            "/Applications/Grok Bot.app",
            "Applications/Grok Bot.app",
            ".config/Grok Bot",
            "AppData/Roaming/Grok Bot",
            "AppData/Local/Programs/Grok Bot",
        ],
        exports: &["Downloads/grok-bot-export*"],
    },
    ImportSource {
        name: "openbot",
        label: "OpenBot",
        dirs: &[
            "Library/Application Support/OpenBot",
            ".config/OpenBot",
            "AppData/Roaming/OpenBot",
            "OpenBot/Agents",
        ],
        exports: &[],
    },
];

const OPENCLAW_ALLOWED_ENV: [&str; 12] = [
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY",
    "ZAI_API_KEY",
    "MINIMAX_API_KEY",
    "ELEVENLABS_API_KEY",
    "TELEGRAM_BOT_TOKEN",
    "VOICE_TOOLS_OPENAI_KEY",
    "BRAVE_API_KEY",
    "HERMES_GATEWAY_TOKEN",
];

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn export_matches(home: &Path, pattern: &str) -> Vec<PathBuf> {
    let path = Path::new(pattern);
    let Some(prefix) = path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let Some(stem) = prefix.strip_suffix('*') else {
        let candidate = home.join(pattern);
        return candidate
            .is_file()
            .then_some(candidate)
            .into_iter()
            .collect();
    };
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let dir = home.join(parent);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|entry| {
            entry.is_file()
                && entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(stem))
        })
        .collect();
    matches.sort();
    matches
}

/// `detect_import_sources`: sources present on this computer, each with the path found.
pub fn detect_import_sources() -> Vec<(&'static ImportSource, PathBuf)> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for source in &IMPORT_SOURCES {
        let dir = source
            .dirs
            .iter()
            .map(|dir| home.join(dir))
            .find(|path| path.is_dir());
        let path = dir.or_else(|| {
            source
                .exports
                .iter()
                .find_map(|pattern| export_matches(&home, pattern).into_iter().next())
        });
        if let Some(path) = path {
            found.push((source, path));
        }
    }
    found
}

pub(crate) fn is_noninteractive() -> bool {
    std::env::var("HERMES_NONINTERACTIVE")
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
        || !io::stdin().is_terminal()
}

pub(crate) fn display_home_path(path: &Path) -> String {
    let shown = path.display().to_string();
    if let Some(home) = home_dir() {
        let home = home.display().to_string();
        if !home.is_empty() && shown.starts_with(&home) {
            return format!("~{}", &shown[home.len()..]);
        }
    }
    shown
}

/// Bare `hermes migrate`: detect other agent setups and either run the interactive setup offer
/// (on a TTY) or report them with the named command to run (non-interactive).
pub fn run_bare(root: &Path) -> Result<i32> {
    let found = detect_import_sources();
    run_bare_with(root, &found, is_noninteractive())
}

pub(crate) fn run_bare_with(
    root: &Path,
    found: &[(&'static ImportSource, PathBuf)],
    non_interactive: bool,
) -> Result<i32> {
    if found.is_empty() {
        println!(
            "No other agent setup found on this computer. Import one with: {}",
            IMPORT_SOURCES
                .iter()
                .map(|source| format!("hermes migrate {}", source.name))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(0);
    }
    if !non_interactive {
        let mut console = crate::prompt::Console::stdio();
        crate::migrate_agent_setup::offer_agent_import(root, &mut console, false)?;
        return Ok(0);
    }
    let labels = found
        .iter()
        .map(|(source, path)| format!("{} ({})", source.label, display_home_path(path)))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "Found: {labels}. Import one with: {}",
        found
            .iter()
            .map(|(source, _)| format!("hermes migrate {}", source.name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(0)
}

pub struct AgentImportArgs {
    pub source: Option<String>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub yes: bool,
    pub migrate_secrets: bool,
    pub activate_routines: bool,
    pub bots: Vec<String>,
    pub no_backup: bool,
}

enum SkillSource {
    Dir(PathBuf),
    Files(BTreeMap<String, String>),
}

struct SkillImport {
    name: String,
    source: SkillSource,
}

struct ScheduledRoutine {
    name: String,
    schedule: String,
    prompt: String,
    timezone: Option<String>,
}

enum ArchivePayload {
    File(PathBuf),
    Text(String),
}

#[derive(Default)]
pub(crate) struct ImportPlan {
    label: &'static str,
    agent: &'static str,
    source: PathBuf,
    memory: Vec<String>,
    user: Vec<String>,
    soul: Option<String>,
    allowlist: Vec<String>,
    deny: Vec<String>,
    model: Option<(String, String)>,
    config_updates: Vec<(String, Value)>,
    custom_providers: Vec<Value>,
    mcp_servers: BTreeMap<String, Value>,
    env_values: BTreeMap<String, String>,
    skills: Vec<SkillImport>,
    tts_assets: Option<PathBuf>,
    archive_entries: BTreeMap<String, ArchivePayload>,
    archive_stamp: Option<String>,
    routines: Vec<ScheduledRoutine>,
    event_routine_notes: BTreeMap<String, String>,
    activate_routines: bool,
    warnings: Vec<String>,
    stripped_secrets: Vec<String>,
    digest_source: Option<String>,
    digest: Option<String>,
}

impl ImportPlan {
    fn new(agent: &'static str, label: &'static str, source: PathBuf) -> Self {
        Self {
            label,
            agent,
            source,
            ..Self::default()
        }
    }

    pub(crate) fn digest(&self) -> Option<&str> {
        self.digest.as_deref()
    }

    fn add_memory(&mut self, text: &str) {
        for entry in split_memory_entries(text) {
            if !self.memory.contains(&entry) {
                self.memory.push(entry);
            }
        }
    }

    fn add_user(&mut self, text: &str) {
        for entry in split_memory_entries(text) {
            if !self.user.contains(&entry) {
                self.user.push(entry);
            }
        }
    }
}

fn split_memory_entries(text: &str) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if text.contains('\u{00a7}') {
        return text
            .split('\u{00a7}')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect();
    }
    let paragraphs: Vec<String> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    if paragraphs.is_empty() {
        vec![text.to_owned()]
    } else {
        paragraphs
    }
}

fn is_secret_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "AUTHORIZATION",
        "COOKIE",
        "CREDENTIAL",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
        || upper.ends_with("_KEY")
}

fn sanitize_mcp_entry(server: &str, entry: &Value, stripped: &mut Vec<String>) -> Option<Value> {
    let object = entry.as_object()?;
    let mut cleaned = Map::new();
    for (key, value) in object {
        match key.as_str() {
            "env" => {
                if let Some(env) = value.as_object() {
                    let mut kept = Map::new();
                    for (name, value) in env {
                        if is_secret_name(name) {
                            stripped.push(format!("{server}.env.{name}"));
                        } else {
                            kept.insert(name.clone(), value.clone());
                        }
                    }
                    if !kept.is_empty() {
                        cleaned.insert(key.clone(), Value::Object(kept));
                    }
                }
            }
            "headers" => {
                if let Some(headers) = value.as_object() {
                    let mut kept = Map::new();
                    for (name, value) in headers {
                        if is_secret_name(name) {
                            stripped.push(format!("{server}.headers.{name}"));
                        } else {
                            kept.insert(name.clone(), value.clone());
                        }
                    }
                    if !kept.is_empty() {
                        cleaned.insert(key.clone(), Value::Object(kept));
                    }
                }
            }
            _ => {
                cleaned.insert(key.clone(), value.clone());
            }
        }
    }
    Some(Value::Object(cleaned))
}

fn add_mcp_map(plan: &mut ImportPlan, map: &Map<String, Value>) {
    for (server, entry) in map {
        let server = server.trim();
        if server.is_empty() {
            continue;
        }
        match sanitize_mcp_entry(server, entry, &mut plan.stripped_secrets) {
            Some(entry) => {
                plan.mcp_servers.insert(server.to_owned(), entry);
            }
            None => plan
                .warnings
                .push(format!("MCP server '{server}' is not a mapping; skipped")),
        }
    }
}

fn read_json_optional(path: &Path, plan: &mut ImportPlan) -> Option<Value> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            plan.warnings.push(format!(
                "could not read {}: {error}",
                display_home_path(path)
            ));
            return None;
        }
    };
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(value) => Some(value),
        Err(error) => {
            plan.warnings.push(format!(
                "{} is not valid JSON: {error}",
                display_home_path(path)
            ));
            None
        }
    }
}

fn find_skill_dirs(root: &Path, depth: usize, found: &mut Vec<(PathBuf, String)>) {
    if depth > 8 || !root.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".git" | ".hub" | "node_modules" | "__pycache__" | ".archive"
        ) {
            continue;
        }
        let path = entry.path();
        if path.join("SKILL.md").is_file() {
            found.push((path, name));
        } else {
            find_skill_dirs(&path, depth + 1, found);
        }
    }
}

fn collect_skills_from(plan: &mut ImportPlan, root: &Path, hasher: Option<&mut Sha256>) {
    let mut found = Vec::new();
    find_skill_dirs(root, 0, &mut found);
    let mut hasher = hasher;
    for (path, name) in found {
        if plan.skills.iter().any(|skill| skill.name == name) {
            plan.warnings.push(format!(
                "skill '{name}' appears in more than one source location; first one wins"
            ));
            continue;
        }
        if let Some(hasher) = hasher.as_deref_mut() {
            hash_tree(hasher, &path, &name);
        }
        plan.skills.push(SkillImport {
            name,
            source: SkillSource::Dir(path),
        });
    }
}

fn hash_tree(hasher: &mut Sha256, root: &Path, prefix: &str) {
    let mut files = Vec::new();
    collect_files(root, root, &mut files);
    files.sort();
    for (relative, path) in files {
        let relative = relative.to_string_lossy().replace('\\', "/");
        hasher.update(format!("{prefix}/{relative}\0").as_bytes());
        if let Ok(bytes) = fs::read(&path) {
            hasher.update(bytes);
            hasher.update(b"\0");
        }
    }
}

fn collect_files(root: &Path, directory: &Path, files: &mut Vec<(PathBuf, PathBuf)>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "node_modules" | "__pycache__") {
                continue;
            }
            collect_files(root, &path, files);
        } else if kind.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            files.push((relative.to_path_buf(), path));
        }
    }
}

fn permission_pattern(rule: &str) -> Option<String> {
    let rule = rule.trim();
    let rest = rule.strip_prefix("Bash(")?.strip_suffix(')')?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let converted = rest
        .strip_suffix(":*")
        .map_or_else(|| rest.to_owned(), |prefix| format!("{prefix}*"));
    Some(converted)
}

fn apply_permissions(plan: &mut ImportPlan, permissions: &Value, hasher: &mut Sha256) {
    for (key, target) in [("allow", true), ("deny", false)] {
        let Some(rules) = permissions.get(key).and_then(Value::as_array) else {
            continue;
        };
        for rule in rules.iter().filter_map(Value::as_str) {
            hasher.update(format!("permission:{key}:{rule}\0").as_bytes());
            match permission_pattern(rule) {
                Some(pattern) if target => {
                    if !plan.allowlist.contains(&pattern) {
                        plan.allowlist.push(pattern);
                    }
                }
                Some(pattern) => {
                    if !plan.deny.contains(&pattern) {
                        plan.deny.push(pattern);
                    }
                }
                None => plan
                    .warnings
                    .push(format!("unmapped permission rule: {rule}")),
            }
        }
    }
}

fn build_claude_code(plan: &mut ImportPlan, args: &AgentImportArgs) -> Result<()> {
    let _ = args;
    let source = plan.source.clone();
    let mut hasher = Sha256::new();
    let instruction = source.join("CLAUDE.md");
    if let Ok(text) = fs::read_to_string(&instruction) {
        hasher.update(b"CLAUDE.md\0");
        hasher.update(text.as_bytes());
        plan.add_memory(&text);
    }
    let mut configs = Vec::new();
    let settings = source.join("settings.json");
    if let Some(value) = read_json_optional(&settings, plan) {
        if let Ok(bytes) = fs::read(&settings) {
            hasher.update(b"settings.json\0");
            hasher.update(bytes);
        }
        if let Some(permissions) = value.get("permissions") {
            apply_permissions(plan, permissions, &mut hasher);
        }
        configs.push(value);
    }
    let sibling = if source.file_name().and_then(|name| name.to_str()) == Some(".claude") {
        source.parent().map(|parent| parent.join(".claude.json"))
    } else {
        Some(source.join(".claude.json"))
    };
    if let Some(sibling) = sibling
        && let Some(value) = read_json_optional(&sibling, plan)
    {
        if let Ok(bytes) = fs::read(&sibling) {
            hasher.update(b".claude.json\0");
            hasher.update(bytes);
        }
        configs.push(value);
    }
    for config in &configs {
        if let Some(map) = config.get("mcpServers").and_then(Value::as_object) {
            add_mcp_map(plan, map);
        }
    }
    collect_skills_from(plan, &source.join("skills"), Some(&mut hasher));
    let commands = source.join("commands");
    if commands.is_dir() {
        plan.warnings.push(
            "Claude slash commands (commands/*.md) are skipped — convert them into skills"
                .to_owned(),
        );
    }
    plan.digest = Some(hex_string(&hasher.finalize()));
    plan.digest_source = Some(source.display().to_string());
    Ok(())
}

fn toml_to_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(text) => Value::String(text.clone()),
        toml::Value::Integer(number) => Value::from(*number),
        toml::Value::Float(number) => {
            serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number)
        }
        toml::Value::Boolean(flag) => Value::Bool(*flag),
        toml::Value::Datetime(datetime) => Value::String(datetime.to_string()),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.clone(), toml_to_json(value)))
                .collect(),
        ),
    }
}

fn build_codex(plan: &mut ImportPlan) -> Result<()> {
    let source = plan.source.clone();
    let mut hasher = Sha256::new();
    let instructions = source.join("AGENTS.md");
    if let Ok(text) = fs::read_to_string(&instructions) {
        hasher.update(b"AGENTS.md\0");
        hasher.update(text.as_bytes());
        plan.add_memory(&text);
    }
    let memories = source.join("memories");
    if let Ok(entries) = fs::read_dir(&memories) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = fs::read_to_string(&path) {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    hasher.update(format!("memories/{name}\0").as_bytes());
                }
                hasher.update(text.as_bytes());
                plan.add_memory(&text);
            }
        }
    }
    let config = source.join("config.toml");
    if config.is_file() {
        match fs::read_to_string(&config)
            .map_err(anyhow::Error::from)
            .and_then(|text| text.parse::<toml::Table>().map_err(anyhow::Error::from))
        {
            Ok(table) => {
                if let Ok(bytes) = fs::read(&config) {
                    hasher.update(b"config.toml\0");
                    hasher.update(bytes);
                }
                if let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) {
                    for (server, entry) in servers {
                        let entry = toml_to_json(entry);
                        if let Some(cleaned) =
                            sanitize_mcp_entry(server, &entry, &mut plan.stripped_secrets)
                        {
                            plan.mcp_servers.insert(server.clone(), cleaned);
                        }
                    }
                }
            }
            Err(error) => plan
                .warnings
                .push(format!("config.toml is malformed: {error}")),
        }
    }
    collect_skills_from(plan, &source.join("skills"), Some(&mut hasher));
    plan.digest = Some(hex_string(&hasher.finalize()));
    plan.digest_source = Some(source.display().to_string());
    Ok(())
}

fn strip_mdc_frontmatter(text: &str) -> String {
    let trimmed = text.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        return rest[end + 4..].trim_start_matches(['\r', '\n']).to_owned();
    }
    trimmed.to_owned()
}

fn build_cursor(plan: &mut ImportPlan) -> Result<()> {
    let source = plan.source.clone();
    let mut hasher = Sha256::new();
    let agents = source.join("AGENTS.md");
    if let Ok(text) = fs::read_to_string(&agents) {
        hasher.update(b"AGENTS.md\0");
        hasher.update(text.as_bytes());
        plan.add_memory(&text);
    }
    let rules = source.join("rules");
    if let Ok(entries) = fs::read_dir(&rules) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext, "md" | "mdc"))
            })
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = fs::read_to_string(&path) {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    hasher.update(format!("rules/{name}\0").as_bytes());
                }
                let body = if path.extension().is_some_and(|ext| ext == "mdc") {
                    strip_mdc_frontmatter(&text)
                } else {
                    text
                };
                hasher.update(body.as_bytes());
                plan.add_memory(&body);
            }
        }
    }
    let mcp = source.join("mcp.json");
    if let Some(value) = read_json_optional(&mcp, plan) {
        if let Ok(bytes) = fs::read(&mcp) {
            hasher.update(b"mcp.json\0");
            hasher.update(bytes);
        }
        if let Some(map) = value.get("mcpServers").and_then(Value::as_object) {
            add_mcp_map(plan, map);
        }
    }
    collect_skills_from(plan, &source.join("skills"), Some(&mut hasher));
    plan.digest = Some(hex_string(&hasher.finalize()));
    plan.digest_source = Some(source.display().to_string());
    Ok(())
}

fn json_text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn provider_env_name(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "gemini" | "google" => Some("GEMINI_API_KEY"),
        "zai" => Some("ZAI_API_KEY"),
        "minimax" => Some("MINIMAX_API_KEY"),
        "elevenlabs" => Some("ELEVENLABS_API_KEY"),
        _ => None,
    }
}

const OPENCLAW_WELL_KNOWN_PROVIDERS: [&str; 10] = [
    "openrouter",
    "openai",
    "anthropic",
    "deepseek",
    "google",
    "gemini",
    "groq",
    "zai",
    "minimax",
    "elevenlabs",
];

/// Env target for a `models.providers.*` API key, matching by name, base URL or API type the
/// way upstream `migrate_provider_keys` does.
fn openclaw_provider_env_for(provider: &str, block: &Value) -> Option<&'static str> {
    if let Some(env_name) = provider_env_name(provider) {
        return Some(env_name);
    }
    let api_type = json_text(block, &["api", "apiType", "type"]).unwrap_or_default();
    if api_type.eq_ignore_ascii_case("anthropic-messages") {
        return Some("ANTHROPIC_API_KEY");
    }
    let base_url = json_text(block, &["baseUrl", "base_url", "url"])
        .unwrap_or_default()
        .to_ascii_lowercase();
    if base_url.contains("openrouter") {
        return Some("OPENROUTER_API_KEY");
    }
    if base_url.contains("openai.com") {
        return Some("OPENAI_API_KEY");
    }
    if base_url.contains("anthropic") {
        return Some("ANTHROPIC_API_KEY");
    }
    let lower = provider.trim().to_ascii_lowercase();
    if lower.contains("openai") {
        return Some("OPENAI_API_KEY");
    }
    None
}

/// OpenClaw provider API type -> Hermes `api_mode` (`migrate_full_providers`).
fn openclaw_api_mode(api_type: &str) -> &'static str {
    match api_type.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "anthropic-messages" => "anthropic_messages",
        _ => "chat_completions",
    }
}

/// Non-well-known `models.providers.*` entry with a base URL becomes a legacy
/// `custom_providers` list item; well-known providers only contribute their API key.
fn openclaw_custom_provider(provider: &str, block: &Value) -> Option<Value> {
    let lower = provider.trim().to_ascii_lowercase();
    if OPENCLAW_WELL_KNOWN_PROVIDERS.contains(&lower.as_str()) {
        return None;
    }
    let base_url = json_text(block, &["baseUrl", "base_url", "url"])?;
    let api_type = json_text(block, &["apiType", "api", "type"]).unwrap_or("openai");
    Some(json!({
        "name": provider,
        "base_url": base_url,
        "api_key": "",
        "api_mode": openclaw_api_mode(api_type),
    }))
}

/// Look up a channel field at `channels.<channel>.<field>` or
/// `channels.<channel>.accounts.default.<field>`.
fn openclaw_channel_field<'a>(
    config: &'a Value,
    channel: &str,
    fields: &[&str],
) -> Option<&'a Value> {
    let block = config.get("channels")?.get(channel)?;
    for field in fields {
        for candidate in [
            block.get(*field),
            block
                .get("accounts")
                .and_then(|accounts| accounts.get("default"))
                .and_then(|default| default.get(*field)),
        ]
        .into_iter()
        .flatten()
        {
            if !candidate.is_null() {
                return Some(candidate);
            }
        }
    }
    None
}

fn openclaw_scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// List-valued channel fields (`allowFrom`, `channels`, `relays`) become a comma-joined value;
/// scalars are accepted directly and object items use their id/value/user fields.
fn openclaw_list_items(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().flat_map(openclaw_list_items).collect(),
        Value::Object(map) => ["id", "value", "user", "userId", "chatId", "name"]
            .iter()
            .find_map(|key| map.get(*key).and_then(openclaw_scalar_text))
            .into_iter()
            .collect(),
        Value::String(text) => text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
        other => openclaw_scalar_text(other).into_iter().collect(),
    }
}

fn openclaw_channel_text(config: &Value, channel: &str, fields: &[&str]) -> Option<String> {
    let items = openclaw_list_items(openclaw_channel_field(config, channel, fields)?);
    (!items.is_empty()).then(|| items.join(","))
}

fn non_empty_json(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    }
}

fn archive_json(plan: &mut ImportPlan, name: &str, value: &Value) {
    if !non_empty_json(value) {
        return;
    }
    let Ok(text) = serde_json::to_string_pretty(value) else {
        return;
    };
    plan.archive_entries
        .insert(name.to_owned(), ArchivePayload::Text(format!("{text}\n")));
}

/// Env lookup map for OpenClaw template/SecretRef resolution: `~/.openclaw/.env` then the
/// config's `env` / `env.vars` sub-objects (config values fill gaps).
fn openclaw_env_map(config: &Value, source: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Ok(text) = fs::read_to_string(source.join(".env")) {
        for (key, value) in hermes_config::credentials::parse_env_map(&text) {
            if !value.trim().is_empty() {
                map.insert(key, value.trim().to_owned());
            }
        }
    }
    if let Some(env) = config.get("env") {
        for object in [env.as_object(), env.get("vars").and_then(Value::as_object)]
            .into_iter()
            .flatten()
        {
            for (key, value) in object {
                if let Some(value) = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    map.insert(key.clone(), value.to_owned());
                }
            }
        }
    }
    map
}

fn expand_openclaw_env(text: &str, env_map: &BTreeMap<String, String>) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}')?;
        let name = after[..end].trim();
        let value = env_map
            .get(name)
            .cloned()
            .or_else(|| std::env::var(name).ok())
            .filter(|value| !value.trim().is_empty())?;
        out.push_str(value.trim());
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn resolve_openclaw_secret(
    value: &Value,
    env_map: &BTreeMap<String, String>,
    plan: &mut ImportPlan,
    label: &str,
) -> Option<String> {
    let value = match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.contains("${") {
                match expand_openclaw_env(trimmed, env_map) {
                    Some(expanded) if !expanded.trim().is_empty() => expanded,
                    _ => {
                        plan.warnings.push(format!(
                            "{label}: environment template could not be resolved"
                        ));
                        return None;
                    }
                }
            } else {
                trimmed.to_owned()
            }
        }
        Value::Object(map) => {
            let source = map
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if source != "env" {
                plan.warnings.push(format!(
                    "{label}: SecretRef source '{source}' cannot be resolved automatically"
                ));
                return None;
            }
            let id = map
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())?;
            match env_map
                .get(id)
                .cloned()
                .or_else(|| std::env::var(id).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            {
                Some(value) => value,
                None => {
                    plan.warnings
                        .push(format!("{label}: SecretRef env '{id}' is not set"));
                    return None;
                }
            }
        }
        _ => return None,
    };
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn collect_auth_profile_secrets(value: &Value, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let upper = key.to_ascii_uppercase();
                if OPENCLAW_ALLOWED_ENV.contains(&upper.as_str())
                    && let Some(text) = child
                        .as_str()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    out.push((upper, text.to_owned()));
                    continue;
                }
                if let Some(env_name) = provider_env_name(key) {
                    let credential = match child {
                        Value::String(text) if !text.trim().is_empty() => {
                            Some(text.trim().to_owned())
                        }
                        Value::Object(block) => {
                            ["key", "apiKey", "api_key", "token", "access_token"]
                                .iter()
                                .find_map(|field| {
                                    block
                                        .get(*field)
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|text| !text.is_empty())
                                        .map(str::to_owned)
                                })
                        }
                        _ => None,
                    };
                    if let Some(credential) = credential {
                        out.push((env_name.to_owned(), credential));
                        continue;
                    }
                }
                collect_auth_profile_secrets(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_auth_profile_secrets(item, out);
            }
        }
        _ => {}
    }
}

fn collect_exec_patterns(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) if !text.trim().is_empty() => out.push(text.trim().to_owned()),
        Value::Array(items) => {
            for item in items {
                collect_exec_patterns(item, out);
            }
        }
        Value::Object(map) => {
            for field in ["pattern", "prefix", "command"] {
                if let Some(text) = map
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    out.push(text.to_owned());
                }
            }
            for field in [
                "allowlist",
                "allow",
                "approved",
                "commands",
                "entries",
                "approvals",
                "exec",
                "rules",
                "policy",
                "permissions",
            ] {
                if let Some(child) = map.get(field)
                    && !child.is_null()
                {
                    collect_exec_patterns(child, out);
                }
            }
        }
        _ => {}
    }
}

fn mapping_get_ci<'a>(map: &'a Value, key: &str) -> Option<&'a Value> {
    map.as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

fn openclaw_tts_provider_block<'a>(config: &'a Value, provider: &str) -> Option<&'a Value> {
    let candidates = [
        config.pointer("/messages/tts/providers"),
        config.pointer("/talk/providers"),
        config.pointer("/messages/tts"),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(|map| mapping_get_ci(map, provider))
        .filter(|block| block.is_object())
}

fn openclaw_tts_updates(config: &Value, updates: &mut Vec<(String, Value)>) {
    let mut providers: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(map) = config
        .pointer("/messages/tts/providers")
        .or_else(|| config.pointer("/talk/providers"))
        .and_then(Value::as_object)
    {
        for (provider, block) in map {
            providers.insert(provider.to_ascii_lowercase(), block.clone());
        }
    }
    let flat = config.pointer("/messages/tts").and_then(Value::as_object);
    if let Some(flat) = flat {
        for provider in ["elevenlabs", "openai", "edge", "microsoft"] {
            if let Some(value) = flat.get(provider)
                && value.is_object()
            {
                providers
                    .entry(provider.to_owned())
                    .or_insert_with(|| value.clone());
            }
        }
        if let Some(provider) = flat
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
        {
            updates.push((
                "tts.provider".to_owned(),
                json!(provider.to_ascii_lowercase()),
            ));
        }
    }
    let value_of = |block: &Value, keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|key| {
            block
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
    };
    if let Some(block) = providers.get("elevenlabs") {
        if let Some(voice) = value_of(block, &["voiceId", "voice_id", "voice"]) {
            updates.push(("tts.elevenlabs.voice_id".to_owned(), json!(voice)));
        }
        if let Some(model) = value_of(block, &["modelId", "model_id", "model"]) {
            updates.push(("tts.elevenlabs.model_id".to_owned(), json!(model)));
        }
        if !updates.iter().any(|(key, _)| key == "tts.provider") {
            updates.push(("tts.provider".to_owned(), json!("elevenlabs")));
        }
    }
    if let Some(block) = providers.get("openai") {
        if let Some(model) = value_of(block, &["model", "modelId", "model_id"]) {
            updates.push(("tts.openai.model".to_owned(), json!(model)));
        }
        if let Some(voice) = value_of(block, &["voice", "voiceId", "voice_id"]) {
            updates.push(("tts.openai.voice".to_owned(), json!(voice)));
        }
        if !updates.iter().any(|(key, _)| key == "tts.provider") {
            updates.push(("tts.provider".to_owned(), json!("openai")));
        }
    }
    if let Some(block) = providers.get("edge").or_else(|| providers.get("microsoft"))
        && let Some(voice) = value_of(block, &["voice", "voiceId", "voice_id"])
    {
        updates.push(("tts.edge.voice".to_owned(), json!(voice)));
        if !updates.iter().any(|(key, _)| key == "tts.provider") {
            updates.push(("tts.provider".to_owned(), json!("edge")));
        }
    }
}

fn build_openclaw(plan: &mut ImportPlan, args: &AgentImportArgs) -> Result<()> {
    let source = plan.source.clone();
    let config_path = ["openclaw.json", "clawdbot.json", "moltbot.json"]
        .iter()
        .map(|name| source.join(name))
        .find(|path| path.is_file());
    let config = config_path
        .as_deref()
        .and_then(|path| read_json_optional(path, plan))
        .unwrap_or(Value::Null);
    if config_path.is_none() {
        plan.warnings
            .push("no openclaw.json found in the source directory".to_owned());
    }
    let workspace = ["workspace", "workspace-main", "workspace.default"]
        .iter()
        .map(|name| source.join(name))
        .find(|path| path.is_dir())
        .or_else(|| {
            fs::read_dir(&source).ok().and_then(|entries| {
                let mut candidates: Vec<PathBuf> = entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.is_dir()
                            && path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.starts_with("workspace-"))
                    })
                    .collect();
                candidates.sort();
                candidates.into_iter().next()
            })
        });
    if let Some(workspace) = &workspace {
        if let Ok(soul) = fs::read_to_string(workspace.join("SOUL.md"))
            && !soul.trim().is_empty()
        {
            plan.soul = Some(soul);
        }
        if let Ok(text) = fs::read_to_string(workspace.join("MEMORY.md")) {
            plan.add_memory(&text);
        }
        if let Ok(text) = fs::read_to_string(workspace.join("USER.md")) {
            plan.add_user(&text);
        }
        let daily = workspace.join("memory");
        if let Ok(entries) = fs::read_dir(&daily) {
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
                .collect();
            paths.sort();
            for path in paths {
                if let Ok(text) = fs::read_to_string(&path) {
                    plan.add_memory(&text);
                }
            }
        }
        collect_skills_from(plan, &workspace.join("skills"), None);
        collect_skills_from(plan, &workspace.join(".agents/skills"), None);
        // Unmapped workspace docs are archived for manual review.
        for name in ["IDENTITY.md", "TOOLS.md", "HEARTBEAT.md", "BOOTSTRAP.md"] {
            let doc = workspace.join(name);
            if doc.is_file() {
                plan.archive_entries
                    .insert(format!("workspace/{name}"), ArchivePayload::File(doc));
            }
        }
        let tts_assets = workspace.join("tts");
        if tts_assets.is_dir() {
            plan.tts_assets = Some(tts_assets);
        }
    }
    collect_skills_from(plan, &source.join("skills"), None);
    if let Some(home) = home_dir() {
        collect_skills_from(plan, &home.join(".agents/skills"), None);
    }
    let env_map = openclaw_env_map(&config, &source);
    // Exec approvals allowlist (`exec-approvals.json`).
    if let Some(approvals) = read_json_optional(&source.join("exec-approvals.json"), plan) {
        let mut patterns = Vec::new();
        collect_exec_patterns(&approvals, &mut patterns);
        for pattern in patterns {
            if !plan.allowlist.contains(&pattern) {
                plan.allowlist.push(pattern);
            }
        }
    }
    // TTS settings (canonical providers map, talk fallback, legacy flat keys).
    openclaw_tts_updates(&config, &mut plan.config_updates);
    // Messaging allowlists, platform-specific fields and Discord behavior mappings. Tokens and
    // other secrets stay behind --migrate-secrets below; allowlists are not credentials.
    let mut messaging_env: BTreeMap<String, String> = BTreeMap::new();
    for (channel, env_key) in [
        ("telegram", "TELEGRAM_ALLOWED_USERS"),
        ("discord", "DISCORD_ALLOWED_USERS"),
        ("slack", "SLACK_ALLOWED_USERS"),
        ("whatsapp", "WHATSAPP_ALLOWED_USERS"),
        ("signal", "SIGNAL_ALLOWED_USERS"),
        ("matrix", "MATRIX_ALLOWED_USERS"),
        ("mattermost", "MATTERMOST_ALLOWED_USERS"),
        ("msteams", "MSTEAMS_ALLOWED_USERS"),
    ] {
        let mut users = Vec::new();
        if let Some(value) = openclaw_channel_field(&config, channel, &["allowFrom"]) {
            for user in openclaw_list_items(value) {
                if !users.contains(&user) {
                    users.push(user);
                }
            }
        }
        if channel == "telegram"
            && let Some(value) = read_json_optional(
                &source.join("credentials/telegram-default-allowFrom.json"),
                plan,
            )
            && let Some(allow_from) = value.get("allowFrom")
        {
            for user in openclaw_list_items(allow_from) {
                if !users.contains(&user) {
                    users.push(user);
                }
            }
        }
        if !users.is_empty() {
            messaging_env.insert(env_key.to_owned(), users.join(","));
        }
    }
    for (channel, fields, env_key) in [
        ("signal", &["account"][..], "SIGNAL_ACCOUNT"),
        ("signal", &["httpUrl"][..], "SIGNAL_HTTP_URL"),
        ("matrix", &["homeserverUrl"][..], "MATRIX_HOMESERVER_URL"),
        ("matrix", &["userId"][..], "MATRIX_USER_ID"),
        ("mattermost", &["url"][..], "MATTERMOST_URL"),
        ("mattermost", &["teamId"][..], "MATTERMOST_TEAM_ID"),
        ("irc", &["server"][..], "IRC_SERVER"),
        ("irc", &["nick"][..], "IRC_NICK"),
        ("irc", &["channels"][..], "IRC_CHANNELS"),
        (
            "googlechat",
            &["serviceAccountKeyPath"][..],
            "GOOGLE_CHAT_SA_KEY_PATH",
        ),
        ("bluebubbles", &["server"][..], "BLUEBUBBLES_SERVER"),
        ("nostr", &["relays"][..], "NOSTR_RELAYS"),
        ("twitch", &["channels"][..], "TWITCH_CHANNELS"),
    ] {
        if let Some(value) = openclaw_channel_text(&config, channel, fields) {
            messaging_env.insert(env_key.to_owned(), value);
        }
    }
    if let Some(flag) = config
        .pointer("/channels/discord/requireMention")
        .and_then(Value::as_bool)
    {
        plan.config_updates
            .push(("discord.require_mention".to_owned(), json!(flag)));
    }
    if let Some(flag) = config
        .pointer("/channels/discord/autoThread")
        .and_then(Value::as_bool)
    {
        plan.config_updates
            .push(("discord.auto_thread".to_owned(), json!(flag)));
    }
    // Unmapped config slices archived under migration/openclaw/<timestamp>/archive/.
    for (pointer, name) in [
        ("/plugins", "plugins-config.json"),
        ("/cron", "cron-config.json"),
        ("/hooks", "hooks-config.json"),
        ("/memory", "memory-backend-config.json"),
        ("/ui", "ui-identity-config.json"),
        ("/agents/list", "agents-list.json"),
        ("/bindings", "bindings.json"),
        ("/agents/defaults/models", "model-aliases.json"),
    ] {
        if let Some(value) = config.pointer(pointer) {
            archive_json(plan, name, value);
        }
    }
    if let Some(skills) = config.pointer("/skills")
        && (skills.get("entries").is_some_and(non_empty_json) || non_empty_json(skills))
    {
        archive_json(plan, "skills-registry-config.json", skills);
    }
    let logging = config.pointer("/logging");
    let diagnostics = config.pointer("/diagnostics");
    if logging.is_some_and(non_empty_json) || diagnostics.is_some_and(non_empty_json) {
        let mut combined = Map::new();
        if let Some(logging) = logging.filter(|value| non_empty_json(value)) {
            combined.insert("logging".to_owned(), logging.clone());
        }
        if let Some(diagnostics) = diagnostics.filter(|value| non_empty_json(value)) {
            combined.insert("diagnostics".to_owned(), diagnostics.clone());
        }
        archive_json(
            plan,
            "logging-diagnostics-config.json",
            &Value::Object(combined),
        );
    }
    if let Some(session) = config.pointer("/session").and_then(Value::as_object) {
        let advanced: Map<String, Value> = session
            .iter()
            .filter(|(key, value)| {
                matches!(
                    key.as_str(),
                    "identityLinks" | "threadBindings" | "maintenance" | "scope" | "sendPolicy"
                ) && non_empty_json(value)
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !advanced.is_empty() {
            archive_json(plan, "session-config.json", &Value::Object(advanced));
        }
    }
    if let Some(channels) = config.get("channels").and_then(Value::as_object) {
        let mut complex = Map::new();
        for (channel, block) in channels {
            let Some(block) = block.as_object() else {
                continue;
            };
            let extras: Map<String, Value> = block
                .iter()
                .filter(|(key, value)| {
                    !matches!(
                        key.as_str(),
                        "botToken"
                            | "appToken"
                            | "token"
                            | "accessToken"
                            | "nsec"
                            | "allowFrom"
                            | "enabled"
                            | "requireMention"
                            | "autoThread"
                    ) && !is_secret_name(key)
                        && non_empty_json(value)
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !extras.is_empty() {
                complex.insert(channel.clone(), Value::Object(extras));
            }
        }
        if !complex.is_empty() {
            archive_json(plan, "channels-deep-config.json", &Value::Object(complex));
        }
    }
    // Model mapping (`agents.defaults.model` string or `{primary}` object).
    let model_raw = config
        .pointer("/agents/defaults/model")
        .and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("primary").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|model| !model.is_empty());
    if let Some(model_raw) = model_raw {
        let (provider, model) = match model_raw.split_once('/') {
            Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
                (provider.to_owned(), model.to_owned())
            }
            _ => ("auto".to_owned(), model_raw.to_owned()),
        };
        plan.model = Some((provider, model));
    }
    // Agent behavior mappings from the migration guide.
    let defaults = config.pointer("/agents/defaults");
    if let Some(defaults) = defaults {
        if let Some(timeout) = defaults.get("timeoutSeconds").and_then(Value::as_u64) {
            let max_turns = (timeout / 10).clamp(1, 200);
            plan.config_updates
                .push(("agent.max_turns".to_owned(), json!(max_turns)));
        }
        if let Some(verbose) = json_text(defaults, &["verboseDefault"]) {
            let verbose = match verbose.to_ascii_lowercase().as_str() {
                "off" => "off",
                "full" => "full",
                _ => "on",
            };
            plan.config_updates
                .push(("agent.verbose".to_owned(), json!(verbose)));
        }
        if let Some(thinking) = json_text(defaults, &["thinkingDefault"]) {
            let effort = match thinking.to_ascii_lowercase().as_str() {
                "always" | "high" | "xhigh" => "high",
                "auto" | "medium" | "adaptive" => "medium",
                "off" | "low" | "none" | "minimal" => "low",
                _ => "",
            };
            if !effort.is_empty() {
                plan.config_updates
                    .push(("agent.reasoning_effort".to_owned(), json!(effort)));
            }
        }
        if let Some(compaction) = defaults.get("compaction") {
            if let Some(mode) = json_text(compaction, &["mode"]) {
                plan.config_updates.push((
                    "compression.enabled".to_owned(),
                    json!(!mode.eq_ignore_ascii_case("off")),
                ));
            }
            if let Some(model) = json_text(compaction, &["model"]) {
                plan.config_updates
                    .push(("compression.summary_model".to_owned(), json!(model)));
            }
        }
        if let Some(delay) = defaults.get("humanDelay") {
            if let Some(mode) = json_text(delay, &["mode"]) {
                plan.config_updates
                    .push(("human_delay.mode".to_owned(), json!(mode)));
            }
            for (source_key, target) in [
                ("minMs", "human_delay.min_ms"),
                ("maxMs", "human_delay.max_ms"),
            ] {
                if let Some(value) = delay.get(source_key).and_then(Value::as_u64) {
                    plan.config_updates.push((target.to_owned(), json!(value)));
                }
            }
        }
        if let Some(zone) = json_text(defaults, &["userTimezone"]) {
            plan.config_updates
                .push(("timezone".to_owned(), json!(zone)));
        }
        if config
            .pointer("/agents/defaults/sandbox/backend")
            .and_then(Value::as_str)
            .is_some_and(|backend| backend.eq_ignore_ascii_case("docker"))
        {
            plan.config_updates
                .push(("terminal.backend".to_owned(), json!("docker")));
            if let Some(image) = config
                .pointer("/agents/defaults/sandbox/docker/image")
                .and_then(Value::as_str)
                .filter(|image| !image.trim().is_empty())
            {
                plan.config_updates
                    .push(("terminal.docker_image".to_owned(), json!(image)));
            }
        }
        if let Some(cwd) = json_text(defaults, &["workspace"]) {
            plan.config_updates
                .push(("terminal.cwd".to_owned(), json!(cwd)));
        }
    }
    if let Some(timeout) = config
        .pointer("/tools/exec/timeoutSec")
        .and_then(Value::as_u64)
    {
        plan.config_updates
            .push(("terminal.timeout".to_owned(), json!(timeout)));
    }
    if let Some(mode) = config
        .pointer("/approvals/exec/mode")
        .and_then(Value::as_str)
    {
        let mapped = match mode.trim().to_ascii_lowercase().as_str() {
            "auto" => Some("off"),
            "always" => Some("manual"),
            "smart" => Some("smart"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            plan.config_updates
                .push(("approvals.mode".to_owned(), json!(mapped)));
        }
    }
    if let Some(cdp) = config.pointer("/browser/cdpUrl").and_then(Value::as_str)
        && !cdp.trim().is_empty()
    {
        plan.config_updates
            .push(("browser.cdp_url".to_owned(), json!(cdp.trim())));
    }
    if let Some(headless) = config.pointer("/browser/headless").and_then(Value::as_bool) {
        plan.config_updates
            .push(("browser.headless".to_owned(), json!(headless)));
    }
    // MCP servers.
    for pointer in ["/mcp/servers", "/mcpServers", "/mcp_servers"] {
        if let Some(map) = config.pointer(pointer).and_then(Value::as_object) {
            add_mcp_map(plan, map);
        }
    }
    // Allowlisted secrets behind --migrate-secrets.
    let mut secret_candidates: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in &env_map {
        if OPENCLAW_ALLOWED_ENV.contains(&key.as_str()) {
            secret_candidates.insert(key.clone(), value.clone());
        }
    }
    if let Some(providers) = config
        .pointer("/models/providers")
        .and_then(Value::as_object)
    {
        for (provider, block) in providers {
            if let Some(key_name) = openclaw_provider_env_for(provider, block)
                && let Some(raw) = block.get("apiKey")
                && let Some(api_key) = resolve_openclaw_secret(
                    raw,
                    &env_map,
                    plan,
                    &format!("models.providers.{provider}.apiKey"),
                )
            {
                secret_candidates.insert(key_name.to_owned(), api_key);
            }
            if let Some(entry) = openclaw_custom_provider(provider, block) {
                plan.custom_providers.push(entry);
            }
        }
    }
    for (key_name, channel, fields) in [
        ("TELEGRAM_BOT_TOKEN", "telegram", &["botToken"][..]),
        ("DISCORD_BOT_TOKEN", "discord", &["token"][..]),
        ("SLACK_BOT_TOKEN", "slack", &["botToken"][..]),
        ("SLACK_APP_TOKEN", "slack", &["appToken"][..]),
        ("MATRIX_ACCESS_TOKEN", "matrix", &["accessToken"][..]),
        ("MATTERMOST_BOT_TOKEN", "mattermost", &["botToken"][..]),
        ("MSTEAMS_BOT_TOKEN", "msteams", &["botToken"][..]),
        ("TWITCH_BOT_TOKEN", "twitch", &["token"][..]),
        ("NOSTR_NSEC", "nostr", &["nsec"][..]),
        ("BLUEBUBBLES_PASSWORD", "bluebubbles", &["password"][..]),
    ] {
        if let Some(raw) = openclaw_channel_field(&config, channel, fields)
            && let Some(token) = resolve_openclaw_secret(
                raw,
                &env_map,
                plan,
                &format!("channels.{channel}.{}", fields[0]),
            )
        {
            secret_candidates.insert(key_name.to_owned(), token);
        }
    }
    for (provider, key_name) in [
        ("elevenlabs", "ELEVENLABS_API_KEY"),
        ("openai", "VOICE_TOOLS_OPENAI_KEY"),
    ] {
        if let Some(raw) = openclaw_tts_provider_block(&config, provider)
            .and_then(|block| block.get("apiKey").or_else(|| block.get("api_key")))
            && let Some(api_key) = resolve_openclaw_secret(
                raw,
                &env_map,
                plan,
                &format!("messages.tts.providers.{provider}.apiKey"),
            )
        {
            secret_candidates.insert(key_name.to_owned(), api_key);
        }
    }
    for (key_name, pointer) in [
        ("BRAVE_API_KEY", "/tools/web/search/brave/apiKey"),
        ("HERMES_GATEWAY_TOKEN", "/gateway/auth/token"),
    ] {
        if let Some(raw) = config.pointer(pointer)
            && let Some(token) = resolve_openclaw_secret(raw, &env_map, plan, pointer)
        {
            secret_candidates.insert(key_name.to_owned(), token);
        }
    }
    if let Ok(text) = fs::read_to_string(source.join("agents/main/agent/auth-profiles.json"))
        && let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
    {
        let mut found = Vec::new();
        collect_auth_profile_secrets(&value, &mut found);
        for (key_name, credential) in found {
            secret_candidates.entry(key_name).or_insert(credential);
        }
    }
    plan.env_values = messaging_env;
    if args.migrate_secrets {
        plan.env_values.extend(secret_candidates);
    } else if !secret_candidates.is_empty() {
        plan.warnings.push(format!(
            "{} API key/token candidate(s) were not imported (pass --migrate-secrets to copy allowlisted ones)",
            secret_candidates.len()
        ));
    }
    Ok(())
}

fn credential_key_in(value: &Value, mcp_depth: u8) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if !(mcp_depth >= 2 && matches!(key.as_str(), "env" | "headers")) {
                    let is_metadata = mcp_depth == 1;
                    let next_depth = if matches!(key.as_str(), "mcp_servers" | "mcpServers") {
                        mcp_depth.max(1)
                    } else if mcp_depth == 1 {
                        2
                    } else {
                        mcp_depth
                    };
                    if !is_metadata && is_secret_name(key) && !value.is_null() {
                        return Some(key.clone());
                    }
                    if let Some(found) = credential_key_in(value, next_depth) {
                        return Some(found);
                    }
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| credential_key_in(item, mcp_depth)),
        _ => None,
    }
}

fn has_credential_looking_keys(value: &Value) -> Option<String> {
    credential_key_in(value, 0)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => vec![text.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
                Value::Object(map) => map
                    .get("content")
                    .or_else(|| map.get("text"))
                    .or_else(|| map.get("memory"))
                    .or_else(|| map.get("value"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn routine_schedule_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Object(map) => {
            for key in ["cron", "expr", "expression", "cron_expression"] {
                if let Some(text) = map
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    return Some(text.to_owned());
                }
            }
            if let Some(text) = map
                .get("interval")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                return Some(if text.to_ascii_lowercase().starts_with("every ") {
                    text.to_owned()
                } else {
                    format!("every {text}")
                });
            }
            if let Some(minutes) = map.get("interval_minutes").and_then(Value::as_i64)
                && minutes > 0
            {
                return Some(format!("every {minutes}m"));
            }
            if let Some(text) = map
                .get("every")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                return Some(format!("every {text}"));
            }
            map.get("schedule").and_then(routine_schedule_value)
        }
        _ => None,
    }
}

fn routine_schedule(routine: &Value) -> Option<String> {
    routine
        .get("schedule")
        .and_then(routine_schedule_value)
        .or_else(|| {
            routine
                .get("when")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
}

fn routine_name(routine: &Value, index: usize) -> String {
    json_text(routine, &["name", "title", "id"])
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Grok Bot routine {}", index + 1))
}

fn routine_prompt(routine: &Value, name: &str) -> String {
    json_text(
        routine,
        &[
            "prompt",
            "instruction",
            "instructions",
            "task",
            "message",
            "description",
            "content",
        ],
    )
    .map(str::to_owned)
    .unwrap_or_else(|| name.to_owned())
}

fn routine_timezone(routine: &Value) -> Option<String> {
    json_text(routine, &["timezone", "time_zone", "tz"]).map(str::to_owned)
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for ch in text.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !out.is_empty() {
                out.push('-');
            }
            out.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    if out.is_empty() {
        "grok-bot".to_owned()
    } else {
        out
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn build_grok_bot(plan: &mut ImportPlan, args: &AgentImportArgs) -> Result<()> {
    if !plan.source.is_file() {
        bail!(
            "Grok Bot export not found at {}. Ask a Bot to export itself (it writes grok-bot-export.json), then run `hermes migrate grok-bot --source <file>`.",
            plan.source.display()
        );
    }
    let text = fs::read_to_string(&plan.source)
        .with_context(|| format!("read {}", plan.source.display()))?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("Grok Bot export is not valid JSON")?;
    if let Some(key) = has_credential_looking_keys(&value) {
        bail!(
            "Grok Bot export carries credential-looking key '{key}'; refusing to import it. Remove credentials from the export first."
        );
    }
    let data = if args.bots.is_empty() {
        &value
    } else {
        let wanted = &args.bots[0];
        value
            .get("bots")
            .and_then(Value::as_array)
            .and_then(|bots| {
                bots.iter().find(|bot| {
                    bot.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
                })
            })
            .ok_or_else(|| anyhow::anyhow!("Grok Bot export has no bot named '{wanted}'"))?
    };
    if let Some(instructions) = json_text(data, &["instructions", "soul", "role", "system_prompt"])
        .or_else(|| data.pointer("/bot/instructions").and_then(Value::as_str))
    {
        plan.soul = Some(instructions.to_owned());
    }
    for key in ["memories", "memory"] {
        for entry in string_list(data.get(key)) {
            if !plan.memory.contains(&entry) {
                plan.memory.push(entry);
            }
        }
    }
    for key in ["user_facts", "facts", "user", "user_profile"] {
        for entry in string_list(data.get(key)) {
            if !plan.user.contains(&entry) {
                plan.user.push(entry);
            }
        }
    }
    for key in ["mcp_servers", "mcpServers"] {
        if let Some(map) = data.get(key).and_then(Value::as_object) {
            add_mcp_map(plan, map);
        }
    }
    plan.activate_routines = args.activate_routines;
    let bot_name = json_text(data, &["name", "bot_name", "title"])
        .or_else(|| {
            data.get("bot")
                .and_then(|bot| json_text(bot, &["name", "title"]))
        })
        .or_else(|| args.bots.first().map(String::as_str))
        .unwrap_or("grok-bot")
        .to_owned();
    let routine_source = data
        .get("routines")
        .or_else(|| data.get("scheduled_routines"))
        .or_else(|| data.get("event_routines"))
        .or_else(|| {
            data.get("bot").and_then(|bot| {
                bot.get("routines")
                    .or_else(|| bot.get("scheduled_routines"))
            })
        });
    if let Some(routines) = routine_source.and_then(Value::as_array) {
        let event_path = format!("grok-bot-import/{}-event-routines.md", slug(&bot_name));
        for (index, routine) in routines.iter().enumerate() {
            let name = routine_name(routine, index);
            let prompt = routine_prompt(routine, &name);
            if let Some(schedule) = routine_schedule(routine) {
                plan.routines.push(ScheduledRoutine {
                    name,
                    schedule,
                    prompt,
                    timezone: routine_timezone(routine),
                });
            } else {
                let trigger = routine
                    .get("trigger")
                    .or_else(|| routine.get("event"))
                    .or_else(|| routine.get("event_type"))
                    .or_else(|| routine.get("events"))
                    .or_else(|| routine.get("on"))
                    .or_else(|| routine.get("webhook"));
                let section = format!(
                    "## {name}\n\nTrigger: {}\n\nInstruction: {}\n\n",
                    trigger
                        .map(compact_json)
                        .unwrap_or_else(|| "unspecified".to_owned()),
                    prompt.trim()
                );
                plan.event_routine_notes
                    .entry(event_path.clone())
                    .and_modify(|existing| existing.push_str(&section))
                    .or_insert_with(|| format!("# {bot_name} event routines\n\n{section}"));
            }
        }
    }
    if let Some(skills) = data.get("skills").and_then(Value::as_array) {
        for skill in skills {
            let Some(item) = skill.as_object() else {
                continue;
            };
            let Some(name) = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            if let Some(files) = item.get("files").and_then(Value::as_object) {
                let mut entries = BTreeMap::new();
                for (path, content) in files {
                    if let Some(content) = content.as_str() {
                        if safe_relative_path(path).is_some() {
                            entries.insert(path.clone(), content.to_owned());
                        } else {
                            plan.warnings
                                .push(format!("skipped unsafe skill file path '{path}'"));
                        }
                    }
                }
                if !entries.is_empty() {
                    plan.skills.push(SkillImport {
                        name: name.to_owned(),
                        source: SkillSource::Files(entries),
                    });
                }
            } else if let Some(path) = item.get("path").and_then(Value::as_str) {
                let dir = Path::new(path);
                let dir = if dir.is_absolute() {
                    dir.to_path_buf()
                } else {
                    plan.source
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(dir)
                };
                if dir.is_dir() {
                    plan.skills.push(SkillImport {
                        name: name.to_owned(),
                        source: SkillSource::Dir(dir),
                    });
                }
            } else {
                plan.warnings.push(format!(
                    "Grok Bot skill '{name}' carries no files or path; skipped"
                ));
            }
        }
    }
    plan.digest_source = Some(plan.source.display().to_string());
    Ok(())
}

fn build_openbot(plan: &mut ImportPlan, args: &AgentImportArgs) -> Result<()> {
    build_openbot_with_store(plan, args, &crate::migrate_openbot_db::SqliteOpenBotStore)
}

fn openbot_bot_matches(bots: &[String], name: Option<&str>, id: Option<&str>) -> bool {
    bots.is_empty()
        || bots.iter().any(|wanted| {
            name.is_some_and(|name| wanted.eq_ignore_ascii_case(name))
                || id.is_some_and(|id| wanted.eq_ignore_ascii_case(id))
        })
}

/// OpenBot import with an injectable database store seam (`openbot.db` reads SQLite by default).
pub(crate) fn build_openbot_with_store(
    plan: &mut ImportPlan,
    args: &AgentImportArgs,
    store: &dyn crate::migrate_openbot_db::OpenBotStore,
) -> Result<()> {
    let source = plan.source.clone();
    let mut agents_root: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    if source.is_file() {
        let is_db = source
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("openbot.db"))
            || source
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("db"));
        if !is_db {
            bail!(
                "OpenBot source {} is not a directory or openbot.db",
                source.display()
            );
        }
        db_path = Some(source.clone());
        if let Some(parent) = source.parent() {
            let sibling = parent.join("Agents");
            if sibling.is_dir() {
                agents_root = Some(sibling);
            }
        }
    } else {
        let agents_child = source.join("Agents");
        let db_child = source.join("openbot.db");
        if agents_child.is_dir() {
            agents_root = Some(agents_child);
        }
        if db_child.is_file() {
            db_path = Some(db_child);
        }
        if agents_root.is_none() && db_path.is_none() {
            // An explicit `Agents/` directory (or a bare workspace collection) is its own root.
            agents_root = Some(source.clone());
        }
    }
    let db_state = if let Some(path) = &db_path {
        match store.load(path) {
            Ok(state) => Some(state),
            Err(error) => {
                let has_workspace = agents_root.as_ref().is_some_and(|root| {
                    root.read_dir()
                        .ok()
                        .is_some_and(|mut entries| entries.next().is_some())
                });
                if has_workspace {
                    plan.warnings
                        .push(format!("OpenBot database could not be read: {error}"));
                    None
                } else {
                    return Err(error);
                }
            }
        }
    } else {
        None
    };
    let mut workspace_agents = 0usize;
    if let Some(root) = &agents_root {
        let entries = fs::read_dir(root).with_context(|| format!("read {}", root.display()))?;
        let mut agents: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        agents.sort();
        for agent in agents {
            let Some(name) = agent.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !args.bots.is_empty()
                && !args
                    .bots
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(name))
            {
                continue;
            }
            workspace_agents += 1;
            if let Ok(text) = fs::read_to_string(agent.join("AGENTS.md"))
                .or_else(|_| fs::read_to_string(agent.join("SOUL.md")))
            {
                if plan.soul.is_none() {
                    plan.soul = Some(text);
                } else {
                    plan.add_memory(&text);
                }
            }
            for relative in ["MEMORY.md", "memories/MEMORY.md"] {
                if let Ok(text) = fs::read_to_string(agent.join(relative)) {
                    plan.add_memory(&text);
                }
            }
            if let Ok(text) = fs::read_to_string(agent.join("USER.md")) {
                plan.add_user(&text);
            }
            collect_skills_from(plan, &agent.join("skills"), None);
            if let Some(config) = read_json_optional(&agent.join("config.json"), plan)
                && let Some(map) = config.get("mcpServers").and_then(Value::as_object)
            {
                add_mcp_map(plan, map);
            }
        }
    }
    plan.activate_routines = args.activate_routines;
    if let Some(state) = db_state {
        let mut selected_identities: Vec<String> = Vec::new();
        for agent in &state.agents {
            let name = agent.name.as_deref();
            let id = agent.id.as_deref();
            if !openbot_bot_matches(&args.bots, name, id) {
                continue;
            }
            for value in [name, id].into_iter().flatten() {
                if !selected_identities
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(value))
                {
                    selected_identities.push(value.to_owned());
                }
            }
            if let Some(instructions) = &agent.instructions {
                if plan.soul.is_none() {
                    plan.soul = Some(instructions.clone());
                } else {
                    plan.add_memory(instructions);
                }
            }
            if let Some(description) = &agent.description {
                if plan.soul.is_none() {
                    plan.soul = Some(description.clone());
                } else {
                    plan.add_memory(description);
                }
            }
            for memory in &agent.memories {
                plan.add_memory(memory);
            }
            for fact in &agent.user_facts {
                plan.add_user(fact);
            }
            if !agent.mcp_servers.is_empty() {
                add_mcp_map(plan, &agent.mcp_servers);
            }
        }
        for routine in &state.routines {
            if !args.bots.is_empty() {
                let has_agent = routine.agent_id.is_some() || routine.agent_name.is_some();
                if has_agent {
                    let matched = [routine.agent_id.as_deref(), routine.agent_name.as_deref()]
                        .into_iter()
                        .flatten()
                        .any(|value| {
                            selected_identities
                                .iter()
                                .any(|known| known.eq_ignore_ascii_case(value))
                                || args
                                    .bots
                                    .iter()
                                    .any(|wanted| wanted.eq_ignore_ascii_case(value))
                        });
                    if !matched {
                        continue;
                    }
                }
            }
            let Some(schedule) = routine
                .schedule_value
                .as_ref()
                .and_then(routine_schedule_value)
            else {
                plan.warnings.push(format!(
                    "OpenBot routine '{}' has no schedule; skipped",
                    routine.name
                ));
                continue;
            };
            plan.routines.push(ScheduledRoutine {
                name: routine.name.clone(),
                schedule,
                prompt: routine.prompt.clone(),
                timezone: routine.timezone.clone(),
            });
        }
        if state.chat_count > 0 || state.message_count > 0 {
            plan.warnings.push(format!(
                "OpenBot chats and provider accounts stay in OpenBot; {} chat(s) and {} message(s) were not imported",
                state.chat_count, state.message_count
            ));
        }
        if state.agents.is_empty() && state.routines.is_empty() && workspace_agents == 0 {
            plan.warnings
                .push("OpenBot database contains no agents or scheduled routines".to_owned());
        }
    }
    if workspace_agents == 0 && db_path.is_none() {
        bail!(
            "No OpenBot agent workspaces found under {}",
            agents_root
                .as_ref()
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| source.display().to_string())
        );
    }
    Ok(())
}

fn hex_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn safe_relative_path(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        return None;
    }
    let mut out = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        out.push(part);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

pub(crate) fn plan_for(
    root: &Path,
    agent: &'static str,
    args: &AgentImportArgs,
) -> Result<ImportPlan> {
    let source = IMPORT_SOURCES
        .iter()
        .find(|source| source.name == agent)
        .ok_or_else(|| anyhow::anyhow!("unknown agent '{agent}'"))?;
    let explicit_source = args
        .source
        .as_deref()
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(expand_tilde);
    let detected = if let Some(path) = explicit_source {
        path
    } else {
        let home = home_dir().context("HOME is not set")?;
        source
            .dirs
            .iter()
            .map(|dir| home.join(dir))
            .find(|path| path.is_dir())
            .or_else(|| {
                source
                    .exports
                    .iter()
                    .find_map(|pattern| export_matches(&home, pattern).into_iter().next())
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No {} setup found on this computer. Use --source <path> to point at one.",
                    source.label
                )
            })?
    };
    if !detected.exists() {
        bail!(
            "Source for {} does not exist at {}",
            source.label,
            detected.display()
        );
    }
    let _ = root;
    let mut plan = ImportPlan::new(source.name, source.label, detected);
    match source.name {
        "claude-code" => build_claude_code(&mut plan, args)?,
        "codex" => build_codex(&mut plan)?,
        "cursor" => build_cursor(&mut plan)?,
        "openclaw" => build_openclaw(&mut plan, args)?,
        "grok-bot" => build_grok_bot(&mut plan, args)?,
        "openbot" => build_openbot(&mut plan, args)?,
        _ => bail!("unknown agent '{}'", source.name),
    }
    Ok(plan)
}

pub(crate) fn print_preview(plan: &ImportPlan) {
    println!("\n\u{25c6} Import preview ({})", plan.label);
    println!("  Source: {}", display_home_path(&plan.source));
    if !plan.memory.is_empty() {
        println!("  \u{2713} memory: {} entry(ies)", plan.memory.len());
    }
    if !plan.user.is_empty() {
        println!("  \u{2713} user profile: {} entry(ies)", plan.user.len());
    }
    if plan.soul.is_some() {
        println!("  \u{2713} SOUL.md persona");
    }
    if !plan.allowlist.is_empty() {
        println!(
            "  \u{2713} command_allowlist: {}",
            plan.allowlist.join(", ")
        );
    }
    if !plan.deny.is_empty() {
        println!("  \u{2713} approvals.deny: {}", plan.deny.join(", "));
    }
    if let Some((provider, model)) = &plan.model {
        println!("  \u{2713} model: {provider}/{model}");
    }
    for provider in &plan.custom_providers {
        let name = provider
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let base_url = provider
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let api_mode = provider
            .get("api_mode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        println!("  \u{2713} custom provider: {name} ({base_url}, {api_mode})");
    }
    for (key, value) in &plan.config_updates {
        if !matches!(value, Value::String(text) if text.is_empty()) {
            println!("  \u{2713} config: {key} = {}", compact_value(value));
        }
    }
    for server in plan.mcp_servers.keys() {
        println!("  \u{2713} MCP server: {server}");
    }
    for skill in &plan.skills {
        println!("  \u{2713} skill: {}", skill.name);
    }
    if let Some(source) = &plan.tts_assets {
        let count = tts_asset_files(source).len();
        if count > 0 {
            println!("  \u{2713} TTS assets: {count} file(s)");
        }
    }
    for relative in plan.archive_entries.keys() {
        println!("  \u{25c6} archive: {relative}");
    }
    for routine in &plan.routines {
        println!(
            "  \u{2713} routine: {} ({}){}",
            routine.name,
            routine.schedule,
            if plan.activate_routines {
                ""
            } else {
                " [paused]"
            }
        );
    }
    for path in plan.event_routine_notes.keys() {
        println!("  \u{2713} event routines note: {path}");
    }
    if !plan.env_values.is_empty() {
        println!(
            "  \u{2713} .env keys: {}",
            plan.env_values
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for stripped in &plan.stripped_secrets {
        println!("  \u{26a0} stripped secret-like MCP value: {stripped}");
    }
    for warning in &plan.warnings {
        println!("  \u{26a0} {warning}");
    }
}

fn compact_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn confirm_apply(args: &AgentImportArgs) -> bool {
    if args.yes {
        return true;
    }
    if is_noninteractive() {
        println!("Re-run with --yes to apply.");
        return false;
    }
    print!("Proceed with import? [y/N] ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn merge_memory_file(path: &Path, new_entries: &[String]) -> Result<usize> {
    if new_entries.is_empty() {
        return Ok(0);
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    let mut entries: Vec<String> = existing
        .split("\n\u{00a7}\n")
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    let mut added = 0usize;
    for entry in new_entries {
        if !entries.contains(entry) {
            entries.push(entry.clone());
            added += 1;
        }
    }
    if added > 0 {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
        temp.write_all(entries.join("\n\u{00a7}\n").as_bytes())?;
        temp.persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(added)
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        let to = destination.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn write_inline_skill(destination: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    fs::create_dir_all(destination)?;
    for (relative, content) in files {
        let Some(relative) = safe_relative_path(relative) else {
            continue;
        };
        let target = destination.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, content)?;
    }
    Ok(())
}

fn digest_skill_tree(root: &Path) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    let mut hasher = Sha256::new();
    hash_tree(&mut hasher, root, "skill");
    Some(hex_string(&hasher.finalize()))
}

fn digest_skill_source(source: &SkillSource) -> Option<String> {
    match source {
        SkillSource::Dir(dir) => digest_skill_tree(dir),
        SkillSource::Files(files) => {
            let mut hasher = Sha256::new();
            for (relative, content) in files {
                let Some(relative) = safe_relative_path(relative) else {
                    continue;
                };
                let relative = relative.to_string_lossy().replace('\\', "/");
                hasher.update(format!("skill/{relative}\0").as_bytes());
                hasher.update(content.as_bytes());
                hasher.update(b"\0");
            }
            Some(hex_string(&hasher.finalize()))
        }
    }
}

/// Merge OpenClaw's custom provider catalog into `custom_providers:` (legacy list shape),
/// replacing same-name entries only with `--overwrite`.
fn merge_custom_providers(
    updated: &str,
    providers: &[Value],
    overwrite: bool,
    warnings: &mut Vec<String>,
) -> Result<String> {
    if providers.is_empty() {
        return Ok(updated.to_owned());
    }
    let parsed = hermes_config::document::parse_document(updated).unwrap_or(Value::Null);
    let mut list: Vec<Value> = match parsed.get("custom_providers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            warnings.push(
                "existing custom_providers is not a list; custom provider catalog not imported"
                    .to_owned(),
            );
            return Ok(updated.to_owned());
        }
    };
    let mut changed = false;
    for incoming in providers {
        let Some(name) = incoming.get("name").and_then(Value::as_str) else {
            continue;
        };
        let position = list.iter().position(|entry| {
            entry
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|existing| existing.eq_ignore_ascii_case(name))
        });
        match position {
            Some(index) if overwrite => {
                list[index] = incoming.clone();
                changed = true;
            }
            Some(_) => warnings.push(format!(
                "custom provider '{name}' already exists; kept (use --overwrite to replace)"
            )),
            None => {
                list.push(incoming.clone());
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(updated.to_owned());
    }
    hermes_config::document::set_text(updated, "custom_providers", &Value::Array(list), false)
}

const TTS_ASSET_IGNORE_DIRS: [&str; 3] = [".venv", "generated", "__pycache__"];

fn collect_asset_files(root: &Path, directory: &Path, files: &mut Vec<(PathBuf, PathBuf)>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if TTS_ASSET_IGNORE_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect_asset_files(root, &path, files);
        } else if kind.is_file()
            && let Ok(relative) = path.strip_prefix(root)
        {
            files.push((relative.to_path_buf(), path));
        }
    }
}

fn tts_asset_files(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut files = Vec::new();
    collect_asset_files(root, root, &mut files);
    files.sort();
    files
}

/// Copy workspace TTS assets into `<root>/tts/`, skipping ignored build dirs and preserving
/// conflicting files unless `--overwrite`.
fn apply_tts_assets(
    root: &Path,
    source: &Path,
    overwrite: bool,
    warnings: &mut Vec<String>,
) -> Result<usize> {
    let mut copied = 0usize;
    for (relative, path) in tts_asset_files(source) {
        let destination = root.join("tts").join(&relative);
        if let Ok(metadata) = fs::symlink_metadata(&destination) {
            if metadata.file_type().is_symlink() && !overwrite {
                warnings.push(format!(
                    "TTS asset '{}' already exists; kept (use --overwrite to replace)",
                    relative.to_string_lossy().replace('\\', "/")
                ));
                continue;
            }
            if metadata.is_file() && fs::read(&destination).ok() == fs::read(&path).ok() {
                continue;
            }
            if !overwrite {
                warnings.push(format!(
                    "TTS asset '{}' already exists; kept (use --overwrite to replace)",
                    relative.to_string_lossy().replace('\\', "/")
                ));
                continue;
            }
            if metadata.is_dir() {
                hermes_config::profile_remove::remove_tree(&destination)?;
            }
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&path, &destination)
            .with_context(|| format!("copy TTS asset {}", path.display()))?;
        copied += 1;
    }
    Ok(copied)
}

fn write_openclaw_archives(
    root: &Path,
    plan: &ImportPlan,
    warnings: &mut Vec<String>,
) -> Result<usize> {
    if plan.archive_entries.is_empty() {
        return Ok(0);
    }
    let stamp = plan
        .archive_stamp
        .clone()
        .unwrap_or_else(|| chrono::Local::now().format("%Y%m%dT%H%M%S").to_string());
    let base = root
        .join("migration")
        .join("openclaw")
        .join(stamp)
        .join("archive");
    let mut written = 0usize;
    for (relative, payload) in &plan.archive_entries {
        let Some(relative_path) = safe_relative_path(relative) else {
            warnings.push(format!("skipped unsafe archive path '{relative}'"));
            continue;
        };
        let target = base.join(relative_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        match payload {
            ArchivePayload::Text(text) => {
                fs::write(&target, text)
                    .with_context(|| format!("write archive {}", target.display()))?;
            }
            ArchivePayload::File(source) => {
                if let Err(error) = fs::copy(source, &target) {
                    warnings.push(format!(
                        "could not archive '{}': {error}",
                        display_home_path(source)
                    ));
                    continue;
                }
            }
        }
        written += 1;
    }
    Ok(written)
}

fn apply_plan_with_sync(
    root: &Path,
    plan: &ImportPlan,
    overwrite: bool,
    sync_skill_digests: Option<&BTreeMap<String, Option<String>>>,
) -> Result<()> {
    fs::create_dir_all(root)?;
    let mut warnings = Vec::new();
    let added_memory = merge_memory_file(&root.join("memories/MEMORY.md"), &plan.memory)?;
    let added_user = merge_memory_file(&root.join("memories/USER.md"), &plan.user)?;
    if let Some(soul) = &plan.soul {
        let target = root.join("SOUL.md");
        let existing = fs::read_to_string(&target).unwrap_or_default();
        if existing.trim().is_empty()
            || existing == hermes_config::profile_config::DEFAULT_SOUL_MD
            || overwrite
        {
            hermes_config::profile_config::write_soul(root, soul)?;
        } else {
            warnings
                .push("SOUL.md already customized; kept (use --overwrite to replace)".to_owned());
            merge_memory_file(&root.join("memories/MEMORY.md"), &[soul.trim().to_owned()])?;
        }
    }
    // Skills. A sync refreshes a previously imported skill in place only while its destination
    // still matches the digest recorded at import time (user-modified/new skills keep normal
    // conflict semantics).
    let mut imported_skills = Vec::new();
    let mut imported_skill_digests: BTreeMap<String, String> = BTreeMap::new();
    for skill in &plan.skills {
        let destination = root
            .join("skills")
            .join(format!("{}-imports", plan.agent))
            .join(&skill.name);
        let refresh_imported = sync_skill_digests.is_some_and(|recorded| {
            recorded.get(&skill.name).is_some_and(|old| match old {
                Some(old_digest) => {
                    digest_skill_tree(&destination).is_some_and(|current| current == *old_digest)
                }
                // A pre-digest manifest trusted skills listed in `imported_skills`.
                None => true,
            })
        });
        if destination.exists() && !overwrite && !refresh_imported {
            warnings.push(format!(
                "skill '{}' already exists; kept (use --overwrite to replace)",
                skill.name
            ));
            continue;
        }
        if destination.exists() {
            hermes_config::profile_remove::remove_tree(&destination)?;
        }
        match &skill.source {
            SkillSource::Dir(source) => copy_tree(source, &destination)?,
            SkillSource::Files(files) => write_inline_skill(&destination, files)?,
        }
        let digest = digest_skill_source(&skill.source)
            .or_else(|| digest_skill_tree(&destination))
            .unwrap_or_default();
        if !digest.is_empty() {
            imported_skill_digests.insert(skill.name.clone(), digest);
        }
        imported_skills.push(skill.name.clone());
    }
    // Config updates (one atomic config write).
    let mut config_text = hermes_config::profile_config::read_config(root)?;
    if config_text.trim().is_empty() {
        config_text = "model:\n  provider: auto\n  default: \"\"\n".to_owned();
    }
    let mut updated = config_text.trim_start_matches('\u{feff}').to_owned();
    if let Some((provider, model)) = &plan.model {
        updated = hermes_config::document::set_text(
            &updated,
            "model.provider",
            &Value::String(provider.clone()),
            false,
        )?;
        updated = hermes_config::document::set_text(
            &updated,
            "model.default",
            &Value::String(model.clone()),
            false,
        )?;
    }
    for (path, value) in &plan.config_updates {
        updated = hermes_config::document::set_text(&updated, path, value, false)?;
    }
    for (path, incoming) in [
        ("command_allowlist", &plan.allowlist),
        ("approvals.deny", &plan.deny),
    ] {
        if incoming.is_empty() {
            continue;
        }
        let parsed = hermes_config::document::parse_document(&updated).unwrap_or(Value::Null);
        let mut merged: Vec<String> = hermes_config::document::get_path(&parsed, path)
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        for item in incoming {
            if !merged.contains(item) {
                merged.push(item.clone());
            }
        }
        updated = hermes_config::document::set_text(
            &updated,
            path,
            &Value::Array(merged.into_iter().map(Value::String).collect()),
            false,
        )?;
    }
    if !plan.custom_providers.is_empty() {
        updated =
            merge_custom_providers(&updated, &plan.custom_providers, overwrite, &mut warnings)?;
    }
    if !plan.mcp_servers.is_empty() {
        let parsed = hermes_config::document::parse_document(&updated).unwrap_or(Value::Null);
        let mut mcp = parsed
            .get("mcp_servers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut wrote = false;
        for (server, entry) in &plan.mcp_servers {
            if mcp.contains_key(server) && !overwrite {
                warnings.push(format!(
                    "MCP server '{server}' already exists; kept (use --overwrite to replace)"
                ));
                continue;
            }
            mcp.insert(server.clone(), entry.clone());
            wrote = true;
        }
        if wrote {
            updated = hermes_config::document::set_text(
                &updated,
                "mcp_servers",
                &Value::Object(mcp),
                false,
            )?;
        }
    }
    if updated != config_text {
        hermes_config::profile_config::write_config_text(root, &updated)?;
    }
    for (key, value) in &plan.env_values {
        if let Err(error) = hermes_config::env_file::set_env_value(root, key, value) {
            warnings.push(format!("could not set {key}: {error}"));
        }
    }
    // Register the external source for sync (Claude Code / Codex / Cursor).
    if let Some(digest) = &plan.digest
        && let Some(source) = &plan.digest_source
    {
        let manifest_path = root.join("import-sync.json");
        let mut manifest = fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        manifest
            .entry("version".to_owned())
            .or_insert_with(|| json!(1));
        let agents = manifest
            .entry("agents".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !agents.is_object() {
            *agents = Value::Object(Map::new());
        }
        let last_import = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        if let Some(agents) = agents.as_object_mut() {
            let previous = agents.get(plan.agent).and_then(Value::as_object);
            let same_source = previous
                .and_then(|record| record.get("source"))
                .and_then(Value::as_str)
                == Some(source.as_str());
            if same_source && let Some(previous) = previous {
                let previous_skills = previous.get("imported_skills");
                let previous_names: Vec<&str> = previous_skills
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .chain(
                        previous_skills
                            .and_then(Value::as_object)
                            .into_iter()
                            .flat_map(|map| map.keys())
                            .map(String::as_str),
                    )
                    .collect();
                for name in previous_names {
                    if !imported_skills.iter().any(|existing| existing == name) {
                        imported_skills.push(name.to_owned());
                    }
                }
                let previous_digests = previous
                    .get("skill_digests")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flat_map(|map| map.iter())
                    .chain(
                        previous_skills
                            .and_then(Value::as_object)
                            .into_iter()
                            .flat_map(|map| map.iter()),
                    );
                for (name, value) in previous_digests {
                    if let Some(digest) = value.as_str()
                        && !imported_skill_digests.contains_key(name)
                    {
                        imported_skill_digests.insert(name.clone(), digest.to_owned());
                    }
                }
            }
            let skill_digests: Map<String, Value> = imported_skill_digests
                .iter()
                .map(|(name, digest)| (name.clone(), Value::String(digest.clone())))
                .collect();
            agents.insert(
                plan.agent.to_owned(),
                json!({
                    "source": source,
                    "digest": digest,
                    "overwrite": overwrite,
                    "last_import": last_import,
                    "imported_skills": imported_skills,
                    "skill_digests": skill_digests,
                }),
            );
        }
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        temp.write_all(
            (serde_json::to_string_pretty(&Value::Object(manifest))? + "\n").as_bytes(),
        )?;
        temp.persist(&manifest_path).map_err(|error| error.error)?;
    }
    for (relative, content) in &plan.event_routine_notes {
        let Some(relative_path) = safe_relative_path(relative) else {
            warnings.push(format!(
                "skipped unsafe event routine note path '{relative}'"
            ));
            continue;
        };
        let target = root.join(relative_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(target.parent().unwrap_or_else(|| Path::new(".")))?;
        temp.write_all(content.as_bytes())?;
        temp.persist(&target).map_err(|error| error.error)?;
    }
    for routine in &plan.routines {
        let request = crate::cron_edit::CreateRequest {
            schedule: routine.schedule.clone(),
            prompt: Some(routine.prompt.clone()),
            name: Some(routine.name.clone()),
            deliver: Some("local".to_owned()),
            repeat: None,
            paused: !plan.activate_routines,
            paused_reason: (!plan.activate_routines)
                .then(|| format!("Imported from {}; review before enabling.", plan.label)),
            timezone: routine.timezone.clone(),
            grace_minutes: None,
            catch_up: None,
            wrap_response: None,
            model: None,
            provider: None,
            pinned: false,
            skills: Vec::new(),
            script: None,
            no_agent: false,
            monitor_script: None,
            monitor_url: None,
            workdir: None,
            interpreter: None,
            continuity: false,
            failure_deliver: None,
            reasoning_effort: None,
        };
        if let Err(error) = crate::cron_edit::create(root, request) {
            warnings.push(format!(
                "routine '{}' could not be created: {error}",
                routine.name
            ));
        }
    }
    let tts_copied = match &plan.tts_assets {
        Some(source) => apply_tts_assets(root, source, overwrite, &mut warnings)?,
        None => 0,
    };
    let archived = write_openclaw_archives(root, plan, &mut warnings)?;
    println!(
        "\u{2713} Imported {} setup into {} ({} memory, {} user, {} MCP server(s), {} skill(s))",
        plan.label,
        display_home_path(root),
        added_memory,
        added_user,
        plan.mcp_servers.len(),
        imported_skills.len()
    );
    if tts_copied > 0 {
        println!("  \u{2713} Copied {tts_copied} TTS asset(s)");
    }
    if archived > 0 {
        println!("  \u{25c6} Archived {archived} OpenClaw item(s) for manual review");
    }
    for warning in warnings {
        println!("  \u{26a0} {warning}");
    }
    println!();
    Ok(())
}

pub(crate) fn apply_plan(root: &Path, plan: &ImportPlan, overwrite: bool) -> Result<()> {
    apply_plan_with_sync(root, plan, overwrite, None)
}

/// Apply an import during `--sync`, refreshing skills that were previously imported and remain
/// unmodified at the destination.
pub(crate) fn apply_plan_sync(
    root: &Path,
    plan: &ImportPlan,
    overwrite: bool,
    previous_skill_digests: &BTreeMap<String, Option<String>>,
) -> Result<()> {
    apply_plan_with_sync(root, plan, overwrite, Some(previous_skill_digests))
}

fn multiple_sources_message(found: &[(&'static ImportSource, PathBuf)]) -> String {
    format!(
        "Found: {}. Choose one: hermes import-agent <agent>",
        found
            .iter()
            .map(|(source, _)| format!("{} ({})", source.label, source.name))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn detected_source_rows(found: &[(&'static ImportSource, PathBuf)]) -> Vec<String> {
    found
        .iter()
        .map(|(source, path)| {
            format!(
                "{} ({} \u{2014} {})",
                source.label,
                source.name,
                display_home_path(path)
            )
        })
        .collect()
}

/// Interactive picker used by bare `hermes import-agent` when several sources were detected.
/// Takes the injectable console seam so tests exercise the prompt without a TTY.
pub(crate) fn choose_detected_source(
    found: &[(&'static ImportSource, PathBuf)],
    console: &mut crate::prompt::Console<'_>,
) -> Option<&'static ImportSource> {
    if found.is_empty() {
        return None;
    }
    let rows = detected_source_rows(found);
    let index = console.choose("Which agent should Hermes import from?", &rows, 0)?;
    found.get(index).map(|(source, _)| *source)
}

/// Interactive auto-detect flow with an injected source list and console (`Console::from_parts`
/// in tests); non-interactive sessions report the candidates instead of prompting.
pub(crate) fn run_import_agent_with_console(
    root: &Path,
    agent: Option<&str>,
    args: AgentImportArgs,
    found: &[(&'static ImportSource, PathBuf)],
    console: &mut crate::prompt::Console<'_>,
    interactive: bool,
) -> Result<i32> {
    if let Some(agent) = agent {
        return run_named(root, agent, args);
    }
    if found.is_empty() {
        println!(
            "{}",
            crate::migrate_agent_setup::detected_or_empty_message_for(&[])
        );
        return Ok(1);
    }
    if found.len() > 1 {
        if interactive && let Some(source) = choose_detected_source(found, console) {
            return run_named(root, source.name, args);
        }
        println!("{}", multiple_sources_message(found));
        return Ok(1);
    }
    run_named(root, found[0].0.name, args)
}

/// `hermes import-agent [<agent>]`: the plugin command spelled directly. Without an explicit
/// agent, one detected source is selected; several sources prompt on a TTY (or report the
/// candidates non-interactively); zero sources report the candidates.
pub fn run_import_agent(root: &Path, agent: Option<&str>, args: AgentImportArgs) -> Result<i32> {
    if let Some(agent) = agent {
        return run_named(root, agent, args);
    }
    let found = detect_import_sources();
    if found.is_empty() {
        println!(
            "{}",
            crate::migrate_agent_setup::detected_or_empty_message()
        );
        return Ok(1);
    }
    if found.len() > 1 && !is_noninteractive() {
        let mut console = crate::prompt::Console::stdio();
        return run_import_agent_with_console(root, None, args, &found, &mut console, true);
    }
    if found.len() > 1 {
        println!("{}", multiple_sources_message(&found));
        return Ok(1);
    }
    run_named(root, found[0].0.name, args)
}

/// `hermes migrate <agent>`: preview, confirm (unless `--yes`) and apply a bounded local import.
pub fn run_named(root: &Path, agent: &str, args: AgentImportArgs) -> Result<i32> {
    let Some(source) = IMPORT_SOURCES.iter().find(|source| source.name == agent) else {
        bail!("unknown agent '{agent}'");
    };
    let plan = plan_for(root, source.name, &args)?;
    print_preview(&plan);
    if args.dry_run {
        println!("Dry run \u{2014} no changes written.");
        return Ok(0);
    }
    if !confirm_apply(&args) {
        println!("Import cancelled.");
        return Ok(0);
    }
    if plan.agent == "openclaw" && !args.no_backup && root.is_dir() {
        match crate::backup_cmd::create_pre_migration_backup(root)? {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                println!("Pre-migration backup: {}", path.display());
                println!("Restore with: hermes import {name}");
            }
            None => println!("Pre-migration backup was not created (nothing to back up)."),
        }
    }
    apply_plan(root, &plan, args.overwrite)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_patterns_convert_bash_prefix_rules() {
        assert_eq!(
            permission_pattern("Bash(npm run test:*)").as_deref(),
            Some("npm run test*")
        );
        assert_eq!(
            permission_pattern("Bash(git status)").as_deref(),
            Some("git status")
        );
        assert_eq!(permission_pattern("Read(./secret)"), None);
    }

    #[test]
    fn mcp_sanitizer_strips_secret_like_env_and_headers() {
        let mut stripped = Vec::new();
        let entry = sanitize_mcp_entry(
            "demo",
            &json!({
                "command": "npx",
                "env": {"API_KEY": "secret", "MODE": "safe", "GITHUB_TOKEN": "t"},
                "headers": {"Authorization": "Bearer x", "X-Trace": "1"},
            }),
            &mut stripped,
        )
        .unwrap();
        assert_eq!(entry["env"], json!({"MODE": "safe"}));
        assert_eq!(entry["headers"], json!({"X-Trace": "1"}));
        assert!(stripped.contains(&"demo.env.API_KEY".to_owned()));
        assert!(stripped.contains(&"demo.env.GITHUB_TOKEN".to_owned()));
        assert!(stripped.contains(&"demo.headers.Authorization".to_owned()));
        assert!(!entry.to_string().contains("secret"));
    }

    #[test]
    fn memory_entries_split_delimiter_and_paragraphs() {
        assert_eq!(split_memory_entries("a\n\u{00a7}\nb"), vec!["a", "b"]);
        assert_eq!(split_memory_entries("one\n\ntwo"), vec!["one", "two"]);
        assert!(split_memory_entries("  ").is_empty());
    }

    struct FakeOpenBotStore {
        seen: std::cell::RefCell<Option<PathBuf>>,
        state: crate::migrate_openbot_db::OpenBotDbState,
    }

    impl crate::migrate_openbot_db::OpenBotStore for FakeOpenBotStore {
        fn load(&self, path: &Path) -> Result<crate::migrate_openbot_db::OpenBotDbState> {
            *self.seen.borrow_mut() = Some(path.to_path_buf());
            Ok(self.state.clone())
        }
    }

    #[test]
    fn multiple_detected_sources_prompt_uses_injectable_console() {
        let found = vec![
            (&IMPORT_SOURCES[1], PathBuf::from("/home/user/.claude")),
            (&IMPORT_SOURCES[3], PathBuf::from("/home/user/.cursor")),
        ];
        let mut output = Vec::new();
        {
            let mut console = crate::prompt::Console::from_parts(
                Box::new(std::io::Cursor::new(b"9\n2\n".as_slice())),
                Box::new(&mut output),
            );
            let picked = choose_detected_source(&found, &mut console).unwrap();
            assert_eq!(picked.name, "cursor");
        }
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("Which agent should Hermes import from?"),
            "{text}"
        );
        assert!(text.contains("1. Claude Code (claude-code"), "{text}");
        assert!(text.contains("2. Cursor (cursor"), "{text}");
        assert!(text.contains("Please enter 1-2"), "{text}");

        let mut output = Vec::new();
        {
            let mut console = crate::prompt::Console::from_parts(
                Box::new(std::io::Cursor::new(b"".as_slice())),
                Box::new(&mut output),
            );
            assert!(choose_detected_source(&found, &mut console).is_none());
        }
    }

    #[test]
    fn custom_provider_entries_normalize_api_modes() {
        assert_eq!(openclaw_api_mode("openai-responses"), "chat_completions");
        assert_eq!(
            openclaw_api_mode("anthropic-messages"),
            "anthropic_messages"
        );
        let entry = openclaw_custom_provider(
            "acme",
            &json!({"baseUrl": "https://acme.test/v1", "apiType": "anthropic"}),
        )
        .unwrap();
        assert_eq!(
            entry,
            json!({
                "name": "acme",
                "base_url": "https://acme.test/v1",
                "api_key": "",
                "api_mode": "anthropic_messages",
            })
        );
        assert!(
            openclaw_custom_provider(
                "openrouter",
                &json!({"baseUrl": "https://openrouter.ai/api/v1"})
            )
            .is_none()
        );
    }

    #[test]
    fn openbot_injected_store_maps_agents_routines_and_chat_notice() {
        use crate::migrate_openbot_db::{OpenBotAgent, OpenBotDbState, OpenBotRoutine};

        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("openbot.db"), b"placeholder").unwrap();
        let store = FakeOpenBotStore {
            seen: std::cell::RefCell::new(None),
            state: OpenBotDbState {
                agents: vec![OpenBotAgent {
                    id: Some("a1".to_owned()),
                    name: Some("Scout".to_owned()),
                    description: Some("Scout persona".to_owned()),
                    instructions: None,
                    memories: vec!["agent memory".to_owned()],
                    user_facts: vec!["likes rust".to_owned()],
                    mcp_servers: serde_json::from_value(json!({
                        "demo": {"command": "npx"}
                    }))
                    .unwrap(),
                }],
                routines: vec![OpenBotRoutine {
                    name: "Daily digest".to_owned(),
                    prompt: "Summarize inbox".to_owned(),
                    schedule_value: Some(json!({"cron": "0 9 * * *"})),
                    timezone: Some("UTC".to_owned()),
                    agent_id: Some("a1".to_owned()),
                    agent_name: Some("Scout".to_owned()),
                }],
                chat_count: 1,
                message_count: 2,
            },
        };
        let args = AgentImportArgs {
            source: None,
            dry_run: false,
            overwrite: false,
            yes: true,
            migrate_secrets: false,
            activate_routines: true,
            bots: Vec::new(),
            no_backup: true,
        };
        let mut plan = ImportPlan::new("openbot", "OpenBot", temp.path().to_path_buf());
        build_openbot_with_store(&mut plan, &args, &store).unwrap();
        assert_eq!(
            store.seen.borrow().as_deref(),
            Some(temp.path().join("openbot.db").as_path())
        );
        assert_eq!(plan.soul.as_deref(), Some("Scout persona"));
        assert_eq!(plan.memory, vec!["agent memory"]);
        assert_eq!(plan.user, vec!["likes rust"]);
        assert_eq!(plan.mcp_servers.len(), 1);
        assert!(plan.activate_routines);
        assert_eq!(plan.routines.len(), 1);
        assert_eq!(plan.routines[0].schedule, "0 9 * * *");
        assert_eq!(plan.routines[0].timezone.as_deref(), Some("UTC"));
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning
                    .contains("OpenBot chats and provider accounts stay in OpenBot")),
            "{:?}",
            plan.warnings
        );
    }
}
