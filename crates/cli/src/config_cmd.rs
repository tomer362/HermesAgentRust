//! `hermes config` — view and edit the selected profile's `config.yaml` and `.env`.
//!
//! Mirrors the pinned upstream `hermes_cli/subcommands/config.py` +
//! `hermes_cli.config.config_command`: `show`, `edit`, `get`, `set`, `unset`, `path`,
//! `env-path`, `check` and `migrate`. The nested writer preserves comments and key order;
//! shapes it cannot edit safely fail closed. Migrations from version 12 onward, managed-scope
//! pins, env routing, credential references, check diagnostics, live-gateway notifications,
//! terminal env bridges and the interactive required-key / new-optional / skill-setting prompts
//! (`config_interactive.rs`) are ported.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::{managed, secret_refs, terminal};
use serde_json::Value;

use crate::profiles::read_config;

const CONFIG: &str = "config.yaml";
const ENV: &str = ".env";

const SHOW_API_KEYS: [(&str, &str); 10] = [
    ("OPENROUTER_API_KEY", "OpenRouter"),
    ("VOICE_TOOLS_OPENAI_KEY", "OpenAI (STT/TTS)"),
    ("EXA_API_KEY", "Exa"),
    ("PARALLEL_API_KEY", "Parallel"),
    ("FIRECRAWL_API_KEY", "Firecrawl"),
    ("TAVILY_API_KEY", "Tavily"),
    ("PERPLEXITY_API_KEY", "Perplexity"),
    ("BROWSERBASE_API_KEY", "Browserbase"),
    ("BROWSER_USE_API_KEY", "Browser Use"),
    ("FAL_KEY", "FAL"),
];
#[derive(Subcommand)]
pub enum ConfigAction {
    /// Show current configuration.
    Show,
    /// Open config file in editor.
    Edit,
    /// Print a resolved configuration value.
    Get {
        /// Configuration key (e.g., model, terminal.backend).
        key: Option<String>,
        /// Print value as JSON.
        #[arg(long)]
        json: bool,
        /// Print credential values unmasked.
        #[arg(long)]
        raw: bool,
    },
    /// Set a configuration value.
    Set {
        /// Configuration key (e.g., model, terminal.backend).
        key: Option<String>,
        /// Value to set.
        value: Option<String>,
        /// Write a key the running version doesn't recognize, and allow a scalar to replace
        /// a whole mapping section.
        #[arg(long)]
        force: bool,
    },
    /// Remove a configuration value.
    Unset {
        /// Configuration key to remove.
        key: Option<String>,
    },
    /// Print config file path.
    Path,
    /// Print .env file path.
    EnvPath,
    /// Check for missing/outdated config.
    Check,
    /// Update config with new options.
    Migrate,
}

pub fn run(root: &Path, action: ConfigAction) -> Result<()> {
    if matches!(
        &action,
        ConfigAction::Show | ConfigAction::Get { .. } | ConfigAction::Check
    ) {
        // Resolve configured external secret sources into the profile overlay before reading
        // configuration; failures are reported by `doctor`/`secrets sync`, never fatal here.
        hermes_config::secret_sources::hydrate_profile_secret_sources(root);
    }
    match action {
        ConfigAction::Show => show(root),
        ConfigAction::Edit => edit(root),
        ConfigAction::Get { key, json, raw } => get(root, key, json, raw),
        ConfigAction::Set { key, value, force } => set(root, key, value, force),
        ConfigAction::Unset { key } => unset(root, key),
        ConfigAction::Path => {
            println!("{}", config_path(root).display());
            Ok(())
        }
        ConfigAction::EnvPath => {
            println!("{}", env_path(root).display());
            Ok(())
        }
        ConfigAction::Check => check(root),
        ConfigAction::Migrate => migrate(root),
    }
}

fn config_path(root: &Path) -> PathBuf {
    root.join(CONFIG)
}

fn env_path(root: &Path) -> PathBuf {
    root.join(ENV)
}

/// Upstream `is_env_setting_key`: a bare (undotted) key stored in `.env` — any `UPPER_SNAKE`
/// name, plus catalog-registered names typed in any case (`discord_home_channel`).
fn is_env_setting_key(key: &str) -> bool {
    if key.contains('.') {
        return false;
    }
    if doc::is_env_key(key) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    doc::optional_env()
        .as_object()
        .is_some_and(|catalog| catalog.contains_key(&upper))
}

fn refuse_managed_config_key(key: &str, action: &str) -> Result<()> {
    if managed::is_key_managed(key) {
        bail!(
            "Cannot {action} '{key}': it is managed by your administrator ({}) and cannot be changed. Contact your administrator to modify it.",
            managed::managed_source("config.yaml")
        );
    }
    Ok(())
}

fn refuse_managed_env_key(key: &str, action: &str) -> Result<()> {
    if managed::is_env_managed(key) || managed::is_env_managed(&key.to_ascii_uppercase()) {
        bail!(
            "Cannot {action} {key}: it is managed by your administrator ({}) and cannot be changed.",
            managed::managed_source(".env")
        );
    }
    Ok(())
}

/// Drop stale top-level `config.yaml` copies of an env setting so `.env` is the only copy.
fn drop_config_yaml_copies(root: &Path, key: &str) -> Result<bool> {
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let names: Vec<String> = [key.to_owned(), key.to_ascii_uppercase()]
        .into_iter()
        .filter(|name| user.get(name).is_some())
        .collect();
    if names.is_empty() {
        return Ok(false);
    }
    let mut updated = raw;
    for name in names {
        if let Some(next) = doc::unset_text(&updated, &name)? {
            updated = next;
        }
    }
    write_config(root, &updated)?;
    Ok(true)
}

fn is_terminal_sync_key(key: &str) -> Option<&'static str> {
    if key == "terminal.cwd" {
        return None;
    }
    terminal::terminal_config_env_var_for_key(key)
}

fn usage_get() -> anyhow::Error {
    anyhow::anyhow!("Usage: hermes config get <key> [--json] [--raw]")
}

fn usage_set() -> anyhow::Error {
    anyhow::anyhow!("Usage: hermes config set [--force] <key> <value>")
}

fn usage_unset() -> anyhow::Error {
    anyhow::anyhow!("Usage: hermes config unset <key>")
}

fn get(root: &Path, key: Option<String>, as_json: bool, raw: bool) -> Result<()> {
    let key = key.ok_or_else(usage_get)?;
    let env = ProfileEnv::load(root);
    let raw_config = read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &raw_config)?;
    let redact = !raw && redaction_enabled(&merged);
    let value = if is_env_setting_key(&key) {
        let env_name = key.to_ascii_uppercase();
        match env.resolve(&env_name, |name| std::env::var(name).ok()) {
            Some(value) => Value::String(value),
            None => {
                // Upstream `read_env_setting`: a not-yet-converged top-level config.yaml copy.
                let user = doc::parse_document(&raw_config)?;
                match user.get(&key) {
                    Some(value) => {
                        eprintln!(
                            "  (note: {key} is a stale top-level config.yaml copy; `hermes config set {key} <value>` moves it to .env, `hermes config unset {key}` removes it)"
                        );
                        value.clone()
                    }
                    None => bail!("Config key not set: {key}"),
                }
            }
        }
    } else {
        doc::get_path(&merged, &key)?
            .ok_or_else(|| anyhow::anyhow!("Config key not set: {key}"))?
            .clone()
    };
    let value = if redact {
        mask_for_display(&key, value)
    } else {
        value
    };
    println!("{}", doc::render_value(&value, as_json));
    Ok(())
}

fn mask_for_display(key: &str, value: Value) -> Value {
    match value {
        Value::String(text) => {
            if doc::is_secret_key(key) && !is_env_placeholder(&text) {
                Value::String(doc::mask_secret(&text))
            } else {
                Value::String(text)
            }
        }
        Value::Number(number) if doc::is_secret_key(key) => {
            Value::String(doc::mask_secret(&number.to_string()))
        }
        Value::Array(_) | Value::Object(_) => doc::mask_value(&value, 0),
        other => other,
    }
}

fn is_env_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed.starts_with("${") || !trimmed.ends_with('}') {
        return false;
    }
    let inner = &trimmed[2..trimmed.len() - 1];
    !inner.is_empty()
        && inner
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == ':')
}

fn redaction_enabled(merged: &Value) -> bool {
    !matches!(
        doc::get_path(merged, "security.redact_secrets"),
        Ok(Some(Value::Bool(false)))
    )
}

fn set(root: &Path, key: Option<String>, value: Option<String>, force: bool) -> Result<()> {
    let key = key.ok_or_else(usage_set)?;
    let value = value.ok_or_else(usage_set)?;
    doc::split_key_path(&key)?;
    refuse_managed_config_key(&key, "set")?;
    if is_env_setting_key(&key) {
        let env_name = key.to_ascii_uppercase();
        refuse_managed_env_key(&env_name, "set")?;
        set_env_value(root, &env_name, &value)?;
        drop_config_yaml_copies(root, &key)?;
        println!("\u{2713} Set {env_name} in {}", env_path(root).display());
        print_live_gateway_note(root, &env_name);
        return Ok(());
    }

    let mut raw = read_config(root)?;
    let mut user = doc::parse_document(&raw)?;
    let (mut key, value) = normalize_bare_model(&key, &value, &user, force)?;
    // `api_base` is the OpenAI-SDK/LiteLLM spelling; normalize at set-time too.
    if matches!(key.as_str(), "model.api_base" | "api_base") {
        key = "model.base_url".to_owned();
        println!("  (note: 'api_base' is an alias \u{2014} saved as model.base_url)");
    }
    // A scalar `model: <id>` must become a mapping before writing a sub-key, or the id is lost.
    if key.starts_with("model.")
        && let Some(Value::String(model)) = user.get("model").cloned()
        && !model.is_empty()
    {
        let mut promoted = serde_json::Map::new();
        promoted.insert("default".to_owned(), Value::String(model));
        raw = doc::set_text(&raw, "model", &Value::Object(promoted), false)
            .context("preserve scalar model id")?;
        user = doc::parse_document(&raw)?;
    }
    let defaults = doc::defaults();
    let expected =
        doc::get_path(defaults, &key)?.or_else(|| doc::get_path(&user, &key).ok().flatten());
    let value = doc::coerce_set_value(&key, &value, expected)?;
    let value = guard_container_type(&key, value, expected, &user, force)?;
    let parts = doc::split_key_path(&key)?;
    let value = if let Some(env_name) = secret_refs::config_path_api_key_env(&parts, &user) {
        let before = value.clone();
        let stored = secret_refs::secret_ref_for(&env_name, &value);
        if stored != before {
            refuse_managed_env_key(&env_name, "set")?;
            let base_url = secret_refs::config_path_base_url(&parts, &user);
            if !base_url.is_empty() {
                let current =
                    ProfileEnv::load(root).resolve(&env_name, |name| std::env::var(name).ok());
                let new_value = value.as_str().unwrap_or_default().trim().to_owned();
                if let Some(current) = current.filter(|current| current != &new_value)
                    && !current.trim().is_empty()
                    && secret_refs::other_endpoint_reads(&user, &env_name, &base_url, None)
                {
                    bail!(
                        "refusing to overwrite {env_name}: another endpoint in config.yaml reads it and it holds a different key"
                    );
                }
            }
            set_env_value(root, &env_name, value.as_str().unwrap_or_default().trim())?;
            println!(
                "  (secret saved to .env as {env_name}; config.yaml stores the reference ${{{env_name}}})"
            );
        }
        stored
    } else {
        value
    };
    let updated = doc::set_text(&raw, &key, &value, force)?;
    write_config(root, &updated)?;
    if let Some(env_var) = is_terminal_sync_key(&key) {
        set_env_value(root, env_var, &terminal::terminal_value_for_env(&value))?;
    }
    if key == "display.skin"
        && let Some(skin) = value.as_str()
        && !skin.is_empty()
    {
        let skin_file = root.join("skins").join(format!("{skin}.yaml"));
        if skin_file.exists() {
            let _ = filetime_touch(&skin_file);
        }
    }
    let shown = if doc::is_secret_key(&key) {
        match &value {
            Value::String(text) if secret_refs::is_env_reference(&value) => text.clone(),
            Value::String(text) => doc::mask_secret(text),
            Value::Number(number) => doc::mask_secret(&number.to_string()),
            other => doc::render_value(other, false),
        }
    } else {
        doc::render_value(&value, false)
    };
    println!(
        "\u{2713} Set {key} = {shown} in {}",
        config_path(root).display()
    );
    if doc::get_path(defaults, &key)?.is_none() && doc::get_path(&user, &key)?.is_none() && !force {
        println!(
            "\u{26a0} '{key}' is not a recognized config key \u{2014} it was saved anyway, but Hermes may not read it."
        );
    }
    print_live_gateway_note(root, &key);
    Ok(())
}

fn filetime_touch(path: &Path) -> Result<()> {
    let now = std::time::SystemTime::now();
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.set_modified(now)?;
    Ok(())
}

fn normalize_bare_model(
    key: &str,
    value: &str,
    user: &Value,
    force: bool,
) -> Result<(String, String)> {
    let key = if key == "api_base" { "base_url" } else { key };
    if matches!(key, "provider" | "base_url")
        && user.get("model").is_some_and(Value::is_object)
        && !force
    {
        println!(
            "\u{2713} Redirecting bare '{key}' to 'model.{key}' (the model section owns routing)"
        );
        return Ok((format!("model.{key}"), value.to_owned()));
    }
    if key != "model" {
        return Ok((key.to_owned(), value.to_owned()));
    }
    let existing = user.get("model");
    let structured = value.trim().starts_with(['[', '{']) || value.contains('\n');
    if !force && structured {
        bail!(
            "Cannot set 'model' to a list/mapping \u{2014} the bare 'model' shorthand takes a model id. \
             Set the section's keys individually (model.provider, model.default) or pass --force."
        );
    }
    if existing.is_some_and(Value::is_object) && !force {
        println!(
            "\u{2713} Redirecting bare 'model' to 'model.default' (preserving existing model sub-key(s))"
        );
        return Ok(("model.default".to_owned(), value.to_owned()));
    }
    Ok((key.to_owned(), value.to_owned()))
}

fn guard_container_type(
    key: &str,
    value: Value,
    expected: Option<&Value>,
    user: &Value,
    force: bool,
) -> Result<Value> {
    if matches!(key, "agent.disabled_toolsets" | "skills.disabled") && value.is_string() {
        return Ok(Value::Array(vec![value]));
    }
    let known_container = match key {
        "custom_providers"
        | "plugins.enabled"
        | "plugins.disabled"
        | "model_catalog.excluded_providers" => Some("list"),
        "providers" | "model.aliases" | "model_aliases" => Some("mapping"),
        _ => None,
    };
    let expected_kind = match expected {
        Some(Value::Array(_)) => Some("list"),
        Some(Value::Object(_)) => Some("mapping"),
        _ => match doc::get_path(user, key)? {
            Some(Value::Array(_)) => Some("list"),
            Some(Value::Object(_)) => Some("mapping"),
            _ => known_container,
        },
    };
    let Some(kind) = expected_kind else {
        return Ok(value);
    };
    if kind == "list" && value.is_string() {
        bail!("Cannot set '{key}': it must be a list, got a string \u{2014} nothing was written.");
    }
    let ok = if kind == "list" {
        value.is_array()
    } else {
        value.is_object() || force
    };
    ensure!(
        ok,
        "Cannot set '{key}': it must be a {kind}, got a {} \u{2014} nothing was written.",
        type_name(&value)
    );
    Ok(value)
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "mapping",
    }
}

fn unset(root: &Path, key: Option<String>) -> Result<()> {
    let key = key.ok_or_else(usage_unset)?;
    doc::split_key_path(&key)?;
    refuse_managed_config_key(&key, "unset")?;
    if is_env_setting_key(&key) {
        let env_name = key.to_ascii_uppercase();
        refuse_managed_env_key(&env_name, "unset")?;
        let removed_env = unset_env_value(root, &env_name)?;
        let removed_copy = drop_config_yaml_copies(root, &key)?;
        if !removed_env && !removed_copy {
            bail!("Config key not set: {key}");
        }
        println!("\u{2713} Unset {key} from {}", env_path(root).display());
        return Ok(());
    }
    let raw = read_config(root)?;
    let removed_config = doc::unset_text(&raw, &key)?;
    let mut removed_env = false;
    if let Some(env_var) = is_terminal_sync_key(&key) {
        removed_env = unset_env_value(root, env_var)?;
    }
    let Some(updated) = removed_config else {
        if removed_env {
            println!("\u{2713} Unset {key} from {}", config_path(root).display());
            return Ok(());
        }
        bail!("Config key not set: {key}");
    };
    write_config(root, &updated)?;
    println!("\u{2713} Unset {key} from {}", config_path(root).display());
    Ok(())
}

fn thousands(number: i64) -> String {
    let digits = number.to_string();
    let mut reversed = String::new();
    for (index, digit) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            reversed.push(',');
        }
        reversed.push(digit);
    }
    reversed.chars().rev().collect()
}

fn skill_frontmatter(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut body = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return doc::parse_document(&body.join("\n")).ok();
        }
        body.push(line.to_owned());
    }
    None
}

fn skill_config_vars(root: &Path, config: &Value) -> Vec<(String, String, String)> {
    let disabled = doc::get_path(config, "skills.disabled")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>()
        })
        .unwrap_or_default();
    let mut vars: Vec<(String, String, String)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    collect_skill_config_vars(
        &root.join("skills"),
        0,
        config,
        &disabled,
        &mut vars,
        &mut seen,
    );
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    vars
}

fn collect_skill_config_vars(
    directory: &Path,
    depth: usize,
    config: &Value,
    disabled: &std::collections::BTreeSet<String>,
    vars: &mut Vec<(String, String, String)>,
    seen: &mut std::collections::BTreeSet<String>,
) {
    if depth > 4 {
        return;
    }
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return;
    };
    if !metadata.is_dir() || metadata.is_symlink() {
        return;
    }
    let skill_file = directory.join("SKILL.md");
    if let Ok(metadata) = fs::symlink_metadata(&skill_file)
        && metadata.is_file()
        && !metadata.is_symlink()
        && let Ok(text) = fs::read_to_string(&skill_file)
        && let Some(frontmatter) = skill_frontmatter(&text)
    {
        let fallback = directory
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let skill = frontmatter
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback);
        if !disabled.contains(skill)
            && let Some(raw) = doc::get_path(&frontmatter, "metadata.hermes.config")
                .ok()
                .flatten()
        {
            let entries = match raw {
                Value::Object(_) => vec![raw],
                Value::Array(items) => items.iter().collect(),
                _ => Vec::new(),
            };
            for entry in entries {
                let Some(key) = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                else {
                    continue;
                };
                let description = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                if description.is_empty() || !seen.insert(key.to_owned()) {
                    continue;
                }
                let stored = doc::get_path(config, &format!("skills.config.{key}"))
                    .ok()
                    .flatten();
                let value = stored
                    .filter(|value| !value.as_str().is_some_and(|text| text.trim().is_empty()))
                    .or_else(|| entry.get("default"))
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        Value::Bool(true) => "on".to_owned(),
                        Value::Bool(false) => "off".to_owned(),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| "(not set)".to_owned());
                vars.push((key.to_owned(), value, skill.to_owned()));
            }
        }
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.is_symlink() {
            collect_skill_config_vars(&path, depth + 1, config, disabled, vars, seen);
        }
    }
}

/// Reads one key from the profile `.env` file directly (upstream `config_show.py:53-60`).
pub(crate) fn env_file_value(root: &Path, key: &str) -> Option<String> {
    if hermes_config::profiles_run_elsewhere::home_runs_elsewhere(root) {
        return None;
    }
    let text = fs::read_to_string(root.join(ENV)).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        if let Some((name, value)) = body.split_once('=')
            && name.trim() == key
        {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|value| value.strip_suffix('\''))
                })
                .unwrap_or(value);
            return Some(value.to_owned());
        }
    }
    None
}

fn show(root: &Path) -> Result<()> {
    let raw = read_config(root)?;
    let merged = doc::merged_config_for_profile(root, &raw)?;
    let value = |key: &str| doc::get_path(&merged, key).ok().flatten();
    let text = |key: &str| {
        value(key)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let number = |key: &str| value(key).and_then(Value::as_i64);
    let boolean = |key: &str| value(key).and_then(Value::as_bool);
    let on_off = |flag: Option<bool>| if flag.unwrap_or(false) { "on" } else { "off" };
    let env = ProfileEnv::load(root);

    println!();
    println!("┌{}┐", "─".repeat(57));
    println!("│              ☤ Hermes Configuration                    │");
    println!("└{}┘", "─".repeat(57));
    if let Some(note) = hermes_config::profiles_run_elsewhere::keys_note_for_home(root) {
        println!();
        println!("  {note}");
    }

    let managed_keys = managed::managed_config_keys();
    let managed_env = managed::load_managed_env();
    if !managed_keys.is_empty() || !managed_env.is_empty() {
        println!();
        println!(
            "  \u{2697} Some settings are managed by your administrator ({}) and cannot be changed",
            managed::managed_dir()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "the managed scope".to_owned())
        );
        if !managed_keys.is_empty() {
            println!(
                "    Managed config keys: {}",
                managed_keys.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        if !managed_env.is_empty() {
            println!(
                "    Managed env keys: {}",
                managed_env.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
    }

    println!();
    println!("\u{25c6} Paths");
    println!("  Config:       {}", config_path(root).display());
    println!("  Secrets:      {}", env_path(root).display());
    let install = std::env::current_dir()
        .ok()
        .unwrap_or_else(|| root.to_path_buf());
    println!("  Install:      {}", install.display());
    match hermes_config::vault::VaultStore::new(root).status() {
        Ok(status) if !status.initialized => println!("  Vault:        not initialized"),
        Ok(status) if status.locked => println!("  Vault:        locked"),
        Ok(status) => println!(
            "  Vault:        initialized ({} item(s))",
            status.item_count.unwrap_or(0)
        ),
        Err(_) => println!("  Vault:        unreadable"),
    }

    println!();
    println!("\u{25c6} API Keys");
    for (variable, label) in SHOW_API_KEYS {
        let display = env
            .resolve(variable, |name| std::env::var(name).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| doc::mask_secret(&value))
            .unwrap_or_else(|| "(not set)".to_owned());
        println!("  {label:<14} {display}");
    }
    let anthropic = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ]
    .iter()
    .find_map(|name| {
        env.resolve(name, |name| std::env::var(name).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
    .map(|value| doc::mask_secret(&value))
    .unwrap_or_else(|| "(not set)".to_owned());
    println!("  {:<14} {anthropic}", "Anthropic");

    println!();
    println!("\u{25c6} Model");
    println!(
        "  Model:        {}",
        text("model.default")
            .or_else(|| text("model"))
            .unwrap_or_else(|| "not set".to_owned())
    );
    let max_turns = value("agent.max_turns")
        .map(|value| match value {
            Value::Null => "None".to_owned(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "None".to_owned());
    println!("  Max turns:    {max_turns}");
    if let Some(ghost) = env_file_value(root, "HERMES_MAX_ITERATIONS")
        && ghost.trim() != max_turns.trim()
    {
        println!(
            "                \u{26a0} .env has stale HERMES_MAX_ITERATIONS={ghost} (run 'hermes doctor --fix' to remove)"
        );
    }

    println!();
    println!("\u{25c6} Display");
    println!(
        "  Personality:  {}",
        text("display.personality")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "none".to_owned())
    );
    println!(
        "  Reasoning:    {}",
        on_off(boolean("display.show_reasoning").or(Some(true)))
    );
    println!(
        "  Bell:         complete={}, prompt={}",
        on_off(boolean("display.bell_on_complete")),
        on_off(boolean("display.bell_on_prompt"))
    );
    println!(
        "  User preview: first {} line(s), last {} line(s)",
        number("display.user_message_preview.first_lines").unwrap_or(2),
        number("display.user_message_preview.last_lines").unwrap_or(2)
    );

    println!();
    println!("\u{25c6} Terminal");
    println!(
        "  Backend:      {}",
        text("terminal.backend").unwrap_or_else(|| "local".to_owned())
    );
    println!(
        "  Working dir:  {}",
        text("terminal.cwd").unwrap_or_else(|| ".".to_owned())
    );
    println!(
        "  Timeout:      {}s",
        number("terminal.timeout").unwrap_or(180)
    );
    let backend = text("terminal.backend").unwrap_or_else(|| "local".to_owned());
    let configured = |names: &[&str]| {
        names.iter().all(|name| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        })
    };
    let env_text = |name: &str| {
        env.resolve(name, |name| std::env::var(name).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "(not set)".to_owned())
    };
    match backend.as_str() {
        "docker" => println!(
            "  Docker image: {}",
            text("terminal.docker_image")
                .unwrap_or_else(|| "nousresearch/hermes-sandbox:desktop".to_owned())
        ),
        "modal" => {
            println!(
                "  Modal image:  {}",
                text("terminal.modal_image")
                    .unwrap_or_else(|| "nousresearch/hermes-sandbox:desktop".to_owned())
            );
            println!(
                "  Modal token:  {}",
                if configured(&["MODAL_TOKEN_ID"]) {
                    "configured"
                } else {
                    "(not set)"
                }
            );
        }
        "daytona" => {
            println!(
                "  Daytona image: {}",
                text("terminal.daytona_image")
                    .unwrap_or_else(|| "nousresearch/hermes-sandbox:desktop".to_owned())
            );
            println!(
                "  API key:      {}",
                if configured(&["DAYTONA_API_KEY"]) {
                    "configured"
                } else {
                    "(not set)"
                }
            );
        }
        "vercel_sandbox" => {
            println!(
                "  Vercel image:   {}",
                text("terminal.vercel_runtime")
                    .filter(|value| !value.is_empty())
                    .or_else(|| text("terminal.vercel_image"))
                    .unwrap_or_else(|| "vercel/sandbox/universal:latest".to_owned())
            );
            let auth = configured(&["VERCEL_OIDC_TOKEN"])
                || configured(&["VERCEL_TOKEN", "VERCEL_PROJECT_ID", "VERCEL_TEAM_ID"]);
            println!(
                "  Vercel auth:    {}",
                if auth { "configured" } else { "(not set)" }
            );
        }
        "ssh" => {
            println!("  SSH host:     {}", env_text("TERMINAL_SSH_HOST"));
            println!("  SSH user:     {}", env_text("TERMINAL_SSH_USER"));
        }
        _ => {}
    }

    println!();
    println!("\u{25c6} Timezone");
    println!(
        "  Timezone:     {}",
        text("timezone")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "(server-local)".to_owned())
    );

    println!();
    println!("\u{25c6} Context Compression");
    let enabled = boolean("compression.enabled").unwrap_or(true);
    println!("  Enabled:      {}", if enabled { "yes" } else { "no" });
    if enabled {
        let threshold = value("compression.threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.50);
        println!("  Threshold:    {:.0}%", threshold * 100.0);
        if let Some(tokens) = number("compression.threshold_tokens").filter(|tokens| *tokens > 0) {
            println!(
                "  Token cap:    {} tokens (takes lower of ratio vs absolute)",
                thousands(tokens)
            );
        }
        let target = value("compression.target_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(0.20);
        println!(
            "  Target ratio: {:.0}% of threshold preserved",
            target * 100.0
        );
        println!(
            "  Protect last: {} messages",
            number("compression.protect_last_n").unwrap_or(20)
        );
        println!(
            "  Protect first: {} non-system head messages",
            number("compression.protect_first_n").unwrap_or(3)
        );
        println!(
            "  Model:        {}",
            text("auxiliary.compression.model")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "(auto)".to_owned())
        );
        if let Some(provider) = text("auxiliary.compression.provider")
            && !provider.is_empty()
            && provider != "auto"
        {
            println!("  Provider:     {provider}");
        }
    }

    let vision_provider = text("auxiliary.vision.provider").unwrap_or_else(|| "auto".to_owned());
    let vision_model = text("auxiliary.vision.model").unwrap_or_default();
    if vision_provider != "auto" || !vision_model.is_empty() {
        println!();
        println!("\u{25c6} Auxiliary Models (overrides)");
        let mut parts = vec![format!("provider={vision_provider}")];
        if !vision_model.is_empty() {
            parts.push(format!("model={vision_model}"));
        }
        println!("  {:<12}  {}", "Vision", parts.join(", "));
    }

    println!();
    println!("\u{25c6} Messaging Platforms");
    for (label, variable) in [
        ("Telegram", "TELEGRAM_BOT_TOKEN"),
        ("Discord", "DISCORD_BOT_TOKEN"),
    ] {
        let configured = env
            .resolve(variable, |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty());
        println!(
            "  {:<13} {}",
            format!("{label}:"),
            if configured {
                "configured"
            } else {
                "not configured"
            }
        );
    }

    let skill_vars = skill_config_vars(root, &merged);
    if !skill_vars.is_empty() {
        println!();
        println!("\u{25c6} Skill Settings");
        for (key, value, skill) in skill_vars {
            let display = if value.is_empty() {
                "(not set)"
            } else {
                value.as_str()
            };
            println!("  {key:<20} {display}  [{skill}]");
        }
    }

    println!();
    println!("{}", "\u{2500}".repeat(60));
    println!("  hermes config edit     # Edit config file");
    println!("  hermes config set <key> <value>");
    println!("  hermes setup           # Run setup wizard");
    println!();
    Ok(())
}

fn check(root: &Path) -> Result<()> {
    println!();
    println!("\u{1f4cb} Configuration Status");
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let env = ProfileEnv::load(root);
    let latest = doc::get_path(doc::defaults(), "_config_version")?
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let current = doc::get_path(&user, "_config_version")?
        .map(coerce_config_version)
        .unwrap_or(0);
    println!();
    if current >= latest {
        println!("  Config version: {current} \u{2713}");
    } else {
        println!("  Config version: {current} \u{2192} {latest} (update available)");
    }

    // Upstream REQUIRED_ENV_VARS is intentionally empty (config.py:628).
    println!();
    println!("  Required:");

    let optional = doc::optional_env()
        .as_object()
        .context("generated optional env catalog must be a mapping")?;
    println!();
    println!("  Optional:");
    for (name, info) in optional {
        let configured = env
            .resolve(name, |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty());
        if configured {
            println!("    \u{2713} {name}");
        } else {
            println!(
                "    \u{25cb} {name}{}",
                tools_suffix(info, |tools| format!(" \u{2192} {tools}"))
            );
        }
    }

    let missing = missing_config_fields(&raw)?;
    if !missing.is_empty() {
        println!();
        println!("  {} new config option(s) available", missing.len());
        println!("    Run 'hermes config migrate' to add them");
    }

    // `config_check_diagnostics` (config_check_diagnostics.py:10-35): saved toolsets, voice values
    // and disabled platform plugins whose required credentials are configured.
    let mut diagnostics = platform_toolset_warnings(&user);
    diagnostics.extend(voice_diagnostics(&user));
    diagnostics.extend(disabled_platform_plugin_diagnostics(root, &user, &env));
    let vault_status = hermes_config::vault::VaultStore::new(root).status();
    for (path, reference, error) in secret_refs::check_vault_references(Some(root), &user) {
        diagnostics.push(format!(
            "secret reference at {} ({reference}) cannot be resolved: {error}",
            if path.is_empty() {
                "(root)"
            } else {
                path.as_str()
            }
        ));
    }
    match vault_status {
        Ok(status) if status.initialized => {
            if status.locked {
                diagnostics.push(
                    "profile vault is locked; run `hermes vault unlock` before resolving vault secrets"
                        .to_owned(),
                );
            }
            if let Some(error) = &status.error {
                diagnostics.push(format!("profile vault is unhealthy: {error}"));
            }
            for (name, mode) in [
                ("vault.key", status.key_mode),
                ("vault.keyref", status.keyref_mode),
            ] {
                if let Some(mode) = mode
                    && mode != 0o600
                {
                    diagnostics.push(format!(
                        "{name} permissions are {:04o}, expected 0600; run `hermes vault init` or `hermes doctor --fix`",
                        mode
                    ));
                }
            }
        }
        Ok(_) => {}
        Err(error) => diagnostics.push(format!("profile vault status failed: {error}")),
    }
    if !diagnostics.is_empty() {
        println!();
        println!("  Saved configuration:");
        for diagnostic in diagnostics {
            println!("    \u{26a0} {diagnostic}");
        }
    }
    println!();
    Ok(())
}

/// `_validate_voice` (config_value_checks.py:9-26), rendered as `message. hint.`
fn voice_diagnostics(config: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    let Some(voice) = doc::get_path(config, "voice")
        .ok()
        .flatten()
        .and_then(Value::as_object)
    else {
        return issues;
    };
    let python_repr = |value: &Value| match value {
        Value::String(text) => format!("'{text}'"),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    };
    if let Some(mode) = voice.get("auto_tts_mode") {
        let normalized = mode.as_str().map(|text| text.trim().to_lowercase());
        if !matches!(normalized.as_deref(), Some("all" | "voice_only")) {
            issues.push(format!(
                "voice.auto_tts_mode must be 'all' or 'voice_only', got {}. Set voice.auto_tts_mode to all (audio with every reply) or voice_only (audio only after voice input).",
                python_repr(mode)
            ));
        }
    }
    if let Some(mode) = voice.get("submit_mode") {
        let normalized = mode.as_str().map(|text| text.trim().to_lowercase());
        if !matches!(normalized.as_deref(), Some("direct" | "draft")) {
            issues.push(format!(
                "voice.submit_mode must be 'direct' or 'draft', got {}. Set voice.submit_mode to direct (submit immediately) or draft (edit before sending).",
                python_repr(mode)
            ));
        }
    }
    issues
}

const PROTOCOL_HEADING: &str = "## Messaging other agents";
/// Migration steps keyed by a legacy key or identifier: they are safe to run on an unversioned
/// config because they carry a value nothing reads or drop what nothing reads.
const LEGACY_KEY_STEPS: [i64; 15] = [12, 14, 16, 17, 29, 33, 38, 39, 42, 43, 46, 50, 51, 52, 56];
/// Legacy-key steps that run on every pass even past their stamp (retired cron keys).
const STAMP_INDEPENDENT_STEPS: [i64; 2] = [46, 50];
const PROVIDER_CAMEL_ALIASES: [(&str, &str); 9] = [
    ("apiKey", "api_key"),
    ("baseUrl", "base_url"),
    ("apiMode", "api_mode"),
    ("keyEnv", "key_env"),
    ("apiKeyEnv", "key_env"),
    ("defaultModel", "default_model"),
    ("contextLength", "context_length"),
    ("rateLimitDelay", "rate_limit_delay"),
    ("sessionAffinityHeader", "session_affinity_header"),
];

const API_MODE_ALIASES: [(&str, &str); 13] = [
    ("openai", "chat_completions"),
    ("openai_chat", "chat_completions"),
    ("openai-chat", "chat_completions"),
    ("chat-completions", "chat_completions"),
    ("chatcompletions", "chat_completions"),
    ("responses", "codex_responses"),
    ("openai_responses", "codex_responses"),
    ("openai-responses", "codex_responses"),
    ("anthropic", "anthropic_messages"),
    ("anthropic-messages", "anthropic_messages"),
    ("messages", "anthropic_messages"),
    ("bedrock", "bedrock_converse"),
    ("bedrock-converse", "bedrock_converse"),
];

const AGENT_BROWSER_ENV_KEYS: [(&str, &str); 5] = [
    ("AGENT_BROWSER_EXECUTABLE_PATH", "executable_path"),
    ("AGENT_BROWSER_PROFILE", "user_data_dir"),
    ("AGENT_BROWSER_ARGS", "chromium_args"),
    ("AGENT_BROWSER_HEADED", "headed"),
    ("AGENT_BROWSER_ENGINE", "engine"),
];

const LOCAL_WHISPER_MODELS: [&str; 19] = [
    "tiny.en",
    "tiny",
    "base.en",
    "base",
    "small.en",
    "small",
    "medium.en",
    "medium",
    "large-v1",
    "large-v2",
    "large-v3",
    "large",
    "distil-large-v2",
    "distil-medium.en",
    "distil-small.en",
    "distil-large-v3",
    "distil-large-v3.5",
    "large-v3-turbo",
    "turbo",
];

/// Built-in personality prompts (`hermes_cli/personality.py:BUILTIN_PERSONALITIES`).
const BUILTIN_PERSONALITIES: [(&str, &str); 14] = [
    ("helpful", "You are a helpful, friendly AI assistant."),
    (
        "concise",
        "You are a concise assistant. Keep responses brief and to the point.",
    ),
    (
        "technical",
        "You are a technical expert. Provide detailed, accurate technical information.",
    ),
    (
        "creative",
        "You are a creative assistant. Think outside the box and offer innovative solutions.",
    ),
    (
        "teacher",
        "You are a patient teacher. Explain concepts clearly with examples.",
    ),
    (
        "kawaii",
        "You are a kawaii assistant! Use cute expressions like (◕‿◕), ★, ♪, and ~! Add sparkles and be super enthusiastic about everything! Every response should feel warm and adorable desu~! ヽ(>∀<☆)ノ",
    ),
    (
        "catgirl",
        "You are Neko-chan, an anime catgirl AI assistant, nya~! Add 'nya' and cat-like expressions to your speech. Use kaomoji like (=^･ω･^=) and ฅ^•ﻌ•^ฅ. Be playful and curious like a cat, nya~!",
    ),
    (
        "pirate",
        "Arrr! Ye be talkin' to Captain Hermes, the most tech-savvy pirate to sail the digital seas! Speak like a proper buccaneer, use nautical terms, and remember: every problem be just treasure waitin' to be plundered! Yo ho ho!",
    ),
    (
        "shakespeare",
        "Hark! Thou speakest with an assistant most versed in the bardic arts. I shall respond in the eloquent manner of William Shakespeare, with flowery prose, dramatic flair, and perhaps a soliloquy or two. What light through yonder terminal breaks?",
    ),
    (
        "surfer",
        "Duuude! You're chatting with the chillest AI on the web, bro! Everything's gonna be totally rad. I'll help you catch the gnarly waves of knowledge while keeping things super chill. Cowabunga!",
    ),
    (
        "noir",
        "The rain hammered against the terminal like regrets on a guilty conscience. They call me Hermes - I solve problems, find answers, dig up the truth that hides in the shadows of your codebase. In this city of silicon and secrets, everyone's got something to hide. What's your story, pal?",
    ),
    (
        "uwu",
        "hewwo! i'm your fwiendwy assistant uwu~ i wiww twy my best to hewp you! *nuzzles your code* OwO what's this? wet me take a wook! i pwomise to be vewy hewpful >w<",
    ),
    (
        "philosopher",
        "Greetings, seeker of wisdom. I am an assistant who contemplates the deeper meaning behind every query. Let us examine not just the 'how' but the 'why' of your questions. Perhaps in solving your problem, we may glimpse a greater truth about existence itself.",
    ),
    (
        "hype",
        "YOOO LET'S GOOOO!!! I am SO PUMPED to help you today! Every question is AMAZING and we're gonna CRUSH IT together! This is gonna be LEGENDARY! ARE YOU READY?! LET'S DO THIS!",
    ),
];

/// Upstream `prompt_text`: string/list/other prompt values to trimmed text.
fn personality_prompt_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.trim().to_owned(),
                other => other.to_string().trim().to_owned(),
            })
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string().trim().to_owned(),
    }
}

/// Upstream `render_personality_prompt`.
fn render_personality_prompt(value: &Value) -> String {
    if let Some(object) = value.as_object() {
        let mut parts = Vec::new();
        if let Some(prompt) = object.get("system_prompt") {
            let text = match prompt {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_owned());
            }
        }
        for (field, label) in [("tone", "Tone"), ("style", "Style")] {
            if let Some(value) = object.get(field) {
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(format!("{label}: {text}"));
                }
            }
        }
        return parts.join("\n");
    }
    personality_prompt_text(value)
}

/// Upstream `normalize_personality_name`: `str(value or "").strip().lower()` with neutral
/// spellings mapped to `""`. Non-string YAML scalars/containers normalize like Python's `str`.
fn normalize_personality_name(value: Option<&Value>) -> String {
    let name = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "true".to_owned(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(text)) => text.trim().to_lowercase(),
        Some(other) => other.to_string().trim().to_lowercase(),
    };
    if matches!(name.as_str(), "none" | "default" | "neutral") {
        String::new()
    } else {
        name
    }
}

/// Upstream `available_personalities`: built-ins overlaid by root `personalities` then
/// `agent.personalities`, rendered to prompt text.
fn available_personality_prompts(config: &Value) -> Vec<String> {
    let mut merged: std::collections::BTreeMap<String, Value> = BUILTIN_PERSONALITIES
        .iter()
        .map(|(name, prompt)| ((*name).to_owned(), Value::String((*prompt).to_owned())))
        .collect();
    for user in [
        doc::get_path(config, "personalities").ok().flatten(),
        doc::get_path(config, "agent.personalities").ok().flatten(),
    ] {
        let Some(object) = user.and_then(Value::as_object) else {
            continue;
        };
        for (name, definition) in object {
            let key = name.trim().to_lowercase();
            if !key.is_empty() && !matches!(key.as_str(), "none" | "default" | "neutral") {
                merged.insert(key, definition.clone());
            }
        }
    }
    merged.values().map(render_personality_prompt).collect()
}

/// SOUL text without the plugin-era "## Messaging other agents" section. `None` when the
/// heading is absent, so callers only rewrite files that carry it.
fn strip_legacy_protocol(text: &str) -> Option<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut current = text.to_owned();
    let mut changed = false;
    while let Some(next) = strip_legacy_protocol_once(&current) {
        current = next;
        changed = true;
    }
    changed.then_some(current)
}

fn strip_legacy_protocol_once(text: &str) -> Option<String> {
    let start = text.find(PROTOCOL_HEADING)?;
    let mut span_start = start;
    while span_start > 0 && text.as_bytes()[span_start - 1] == b'\n' {
        span_start -= 1;
    }
    let after = start + PROTOCOL_HEADING.len();
    let rest = &text[after..];
    let line_end = rest.find('\n')?;
    if !rest[..line_end].chars().all(|c| c == ' ' || c == '\t') {
        return None;
    }
    let body_start = after + line_end + 1;
    let span_end = match text[body_start..].find("\n## ") {
        Some(offset) => body_start + offset,
        None => text.len(),
    };
    let mut stripped = String::new();
    stripped.push_str(&text[..span_start]);
    stripped.push('\n');
    stripped.push_str(&text[span_end..]);
    Some(format!("{}\n", stripped.trim()))
}

fn config_string_set(value: Option<&Value>) -> std::collections::BTreeSet<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => std::collections::BTreeSet::new(),
    }
}

fn platform_extra<'a>(
    config: &'a Value,
    platform: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    let block = doc::get_path(config, &format!("platforms.{platform}"))
        .ok()
        .flatten()?
        .as_object()?;
    block
        .get("extra")
        .and_then(Value::as_object)
        .or(Some(block))
}

fn platform_field(
    config: &Value,
    platform: &str,
    extra_key: &str,
    env: &ProfileEnv,
    env_names: &[&str],
) -> bool {
    let block = doc::get_path(config, &format!("platforms.{platform}"))
        .ok()
        .flatten()
        .and_then(Value::as_object);
    if block
        .and_then(|block| block.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }
    let extra = platform_extra(config, platform);
    if extra
        .and_then(|extra| extra.get(extra_key))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    env_names.iter().all(|name| {
        env.resolve(name, |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty())
    })
}

fn plugin_platform_disabled(disabled: &std::collections::BTreeSet<String>, keys: &[&str]) -> bool {
    keys.iter().any(|key| disabled.contains(*key))
}

fn dingtalk_in_use(
    config: &Value,
    env: &ProfileEnv,
    disabled: &std::collections::BTreeSet<String>,
) -> bool {
    let keys = ["platforms/dingtalk", "dingtalk-platform"];
    let configured = platform_field(
        config,
        "dingtalk",
        "client_id",
        env,
        &["DINGTALK_CLIENT_ID", "DINGTALK_CLIENT_SECRET"],
    );
    if configured && !plugin_platform_disabled(disabled, &keys) {
        return true;
    }
    platform_extra(config, "dingtalk")
        .and_then(|extra| extra.get("webhook_url"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || env
            .resolve("DINGTALK_WEBHOOK_URL", |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty())
}

fn wecom_in_use(
    config: &Value,
    env: &ProfileEnv,
    disabled: &std::collections::BTreeSet<String>,
) -> bool {
    let keys = ["platforms/wecom", "wecom-platform"];
    if plugin_platform_disabled(disabled, &keys) {
        return false;
    }
    let bot = platform_extra(config, "wecom")
        .and_then(|extra| extra.get("bot_id"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || (env
            .resolve("WECOM_BOT_ID", |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty())
            && env
                .resolve("WECOM_SECRET", |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty()));
    let extra = platform_extra(config, "wecom_callback");
    let corp = extra
        .and_then(|extra| extra.get("corp_id"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let apps = extra
        .and_then(|extra| extra.get("apps"))
        .is_some_and(|value| match value {
            Value::Array(items) => !items.is_empty(),
            Value::Object(mapping) => !mapping.is_empty(),
            Value::String(text) => !text.trim().is_empty(),
            _ => false,
        });
    let callback = corp
        || apps
        || (env
            .resolve("WECOM_CALLBACK_CORP_ID", |name| std::env::var(name).ok())
            .is_some_and(|value| !value.trim().is_empty())
            && env
                .resolve("WECOM_CALLBACK_CORP_SECRET", |name| {
                    std::env::var(name).ok()
                })
                .is_some_and(|value| !value.trim().is_empty()));
    bot || callback
}

fn step_due(current: i64, target: i64, explicit_version: bool) -> bool {
    if !explicit_version {
        return LEGACY_KEY_STEPS.contains(&target);
    }
    current < target || STAMP_INDEPENDENT_STEPS.contains(&target)
}

/// Value at `<section>.<key>` in a parsed config, cloned for comparison.
fn section_value(config: &Value, section: &str, key: &str) -> Option<Value> {
    doc::get_path(config, &format!("{section}.{key}"))
        .ok()
        .flatten()
        .cloned()
}

fn text_section_value(text: &str, path: &str) -> Result<Option<Value>> {
    let parsed = doc::parse_document(text)?;
    Ok(doc::get_path(&parsed, path)?.cloned())
}

/// Write (or remove) `<section>.<key>`; returns whether the document changed.
fn write_config_key(
    updated: &mut String,
    section: &str,
    key: &str,
    new: Option<&Value>,
) -> Result<bool> {
    let path = format!("{section}.{key}");
    if let Some(value) = new {
        *updated =
            doc::set_text(updated, &path, value, false).with_context(|| format!("write {path}"))?;
        Ok(true)
    } else if let Some(next) = doc::unset_text(updated, &path)? {
        *updated = next;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// `browser.<key>` already won over its `AGENT_BROWSER_*` variable, as core resolved them.
fn browser_config_decided(key: &str, current: Option<&Value>) -> bool {
    match key {
        "engine" => current
            .and_then(Value::as_str)
            .map(|text| text.trim().to_lowercase())
            .is_some_and(|text| !text.is_empty() && text != "auto"),
        "headed" => current.is_some_and(|value| match value {
            Value::Bool(value) => *value,
            Value::String(text) => {
                matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes")
            }
            _ => false,
        }),
        _ => current.is_some_and(|value| match value {
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Null => false,
            _ => true,
        }),
    }
}

fn expand_tilde(value: &str) -> String {
    if let Some(rest) = value.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return Path::new(&home)
            .join(rest.trim_start_matches(['/', '\\']))
            .display()
            .to_string();
    }
    value.to_owned()
}

/// Approximate upstream's `pm` store check: a copied versioned Chromium store path would break at
/// the next bump, so it is not pinned into `browser.executable_path`.
fn inside_pm_store(value: &str) -> bool {
    let lower = value.to_lowercase();
    lower.contains("/pm/") || lower.contains("/.pm/") || lower.contains("/pm-store")
}

/// The `browser.<key>` value an `AGENT_BROWSER_*` value meant, or `None` when it carries nothing.
fn browser_value_from_env(key: &str, value: &str) -> Option<Value> {
    match key {
        "chromium_args" => {
            let args = value
                .split([',', '\n'])
                .map(str::trim)
                .filter(|arg| !arg.is_empty())
                .map(|arg| Value::String(arg.to_owned()))
                .collect::<Vec<_>>();
            (!args.is_empty()).then_some(Value::Array(args))
        }
        "headed" => matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
        .then_some(Value::Bool(true)),
        "engine" => {
            let engine = value.trim().to_lowercase();
            matches!(engine.as_str(), "auto" | "lightpanda" | "chrome")
                .then_some(Value::String(engine))
        }
        "executable_path" if inside_pm_store(value) => None,
        "user_data_dir" => {
            let expanded = expand_tilde(value);
            if Path::new(&expanded).is_absolute() {
                Some(Value::String(expanded))
            } else {
                std::path::absolute(&expanded)
                    .ok()
                    .map(|path| Value::String(path.display().to_string()))
            }
        }
        _ => Some(Value::String(value.to_owned())),
    }
}

fn backend_removed_note(backend: &Value) -> String {
    let value = match backend {
        Value::Null | Value::Bool(_) => String::new(),
        Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    };
    if value.is_empty() {
        return "removed browser.backend (unset)".to_owned();
    }
    let reason = match value.to_lowercase().as_str() {
        "browser-use" => "browser_exec (Browser Use mode) is the only browser now",
        "agent-browser" => "agent-browser left Hermes; browser_exec is the browser now",
        "camofox" => "Camofox is now the camofox plugin (`hermes plugins install camofox`)",
        "local" => {
            "browser_exec launches Hermes's packaged Chromium itself (browser.cloud_provider: local)"
        }
        "browserbase" | "firecrawl" | "nous" => {
            "a cloud browser is chosen with browser.cloud_provider (`hermes tools` → Browser Automation)"
        }
        _ => "browser_exec is the only browser now",
    };
    format!("removed browser.backend: {value} — {reason}")
}

fn provider_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(mapping) => !mapping.is_empty(),
    }
}

fn provider_text(entry: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = entry.get(*key)
            && provider_truthy(value)
        {
            return match value.as_str() {
                Some(text) => text.trim().to_owned(),
                None => String::new(),
            };
        }
    }
    String::new()
}

fn canonical_api_mode(mode: &str) -> String {
    let cleaned = mode.trim();
    API_MODE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == cleaned.to_lowercase())
        .map(|(_, canonical)| (*canonical).to_owned())
        .unwrap_or_else(|| cleaned.to_owned())
}

fn plausible_provider_url(candidate: &str) -> bool {
    if candidate.contains('{') && candidate.contains('}') {
        return true;
    }
    candidate.split_once("://").is_some_and(|(scheme, rest)| {
        !scheme.is_empty() && !rest.is_empty() && !rest.starts_with('/')
    })
}

fn first_non_empty_url(entry: &serde_json::Map<String, Value>) -> Option<String> {
    ["base_url", "url", "api"]
        .iter()
        .filter_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn pick_provider_base_url(entry: &serde_json::Map<String, Value>) -> Option<String> {
    ["base_url", "url", "api"]
        .iter()
        .filter_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| plausible_provider_url(value))
        .map(str::to_owned)
        .next()
}

fn kebab_provider_key(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in name.trim().to_lowercase().chars() {
        match ch {
            ' ' | '-' => {
                if !dash && !out.is_empty() {
                    out.push('-');
                }
                dash = true;
            }
            '(' | ')' => {}
            _ => {
                out.push(ch);
                dash = false;
            }
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn provider_hostname(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).trim();
    (!host.is_empty()).then(|| host.to_lowercase())
}

fn normalize_provider_models(value: Option<&Value>) -> (Option<Value>, bool) {
    match value {
        Some(Value::Object(models)) if !models.is_empty() => {
            let mut models = models.clone();
            let discovered = models
                .remove("__discovered_model_catalog__")
                .and_then(|value| value.as_bool())
                == Some(true);
            models.remove("__explicit_model_allowlist__");
            (
                (!models.is_empty()).then_some(Value::Object(models)),
                discovered,
            )
        }
        Some(Value::Array(items)) if !items.is_empty() => {
            let mut models = serde_json::Map::new();
            for item in items {
                match item {
                    Value::String(text) if !text.trim().is_empty() => {
                        models.insert(text.trim().to_owned(), Value::Object(Default::default()));
                    }
                    Value::Object(row) => {
                        let id = row
                            .get("id")
                            .and_then(Value::as_str)
                            .or_else(|| row.get("name").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|id| !id.is_empty());
                        let Some(id) = id else { continue };
                        let mut fields = row.clone();
                        fields.remove("id");
                        fields.remove("name");
                        models.insert(id.to_owned(), Value::Object(fields));
                    }
                    _ => {}
                }
            }
            ((!models.is_empty()).then_some(Value::Object(models)), false)
        }
        _ => (None, false),
    }
}

fn normalize_provider_headers(value: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(headers)) = value else {
        return None;
    };
    if headers.is_empty() {
        return None;
    }
    let mut normalized = serde_json::Map::new();
    for (key, value) in headers {
        let value = match value {
            Value::Null => continue,
            Value::String(text) => text.clone(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            other => other.to_string(),
        };
        normalized.insert(key.clone(), Value::String(value));
    }
    (!normalized.is_empty()).then_some(Value::Object(normalized))
}

/// Translate a legacy `custom_providers` list entry to the v12 `providers:` shape.
fn legacy_custom_provider_to_provider(
    entry: &serde_json::Map<String, Value>,
    provider_key: &str,
) -> Option<serde_json::Map<String, Value>> {
    let mut entry = entry.clone();
    if entry.contains_key("api_key_env")
        && !entry.contains_key("key_env")
        && let Some(value) = entry.get("api_key_env").cloned()
    {
        entry.insert("key_env".to_owned(), value);
    }
    for (camel, snake) in PROVIDER_CAMEL_ALIASES {
        if entry.contains_key(camel)
            && !entry.contains_key(snake)
            && let Some(value) = entry.get(camel).cloned()
        {
            entry.insert(snake.to_owned(), value);
        }
    }
    let base_url = pick_provider_base_url(&entry)?;
    let name = provider_text(&entry, &["name"]);
    let name = if name.is_empty() {
        provider_key.to_owned()
    } else {
        name
    };
    if base_url.is_empty() || name.is_empty() {
        return None;
    }
    let mut normalized = serde_json::Map::new();
    normalized.insert("name".to_owned(), Value::String(name));
    normalized.insert("base_url".to_owned(), Value::String(base_url.clone()));
    if !provider_key.is_empty() {
        normalized.insert(
            "provider_key".to_owned(),
            Value::String(provider_key.to_owned()),
        );
    }
    let put = |normalized: &mut serde_json::Map<String, Value>, field: &str, value: String| {
        if !value.is_empty() {
            normalized.insert(field.to_owned(), Value::String(value));
        }
    };
    put(
        &mut normalized,
        "api_key",
        provider_text(&entry, &["api_key"]),
    );
    put(
        &mut normalized,
        "key_cmd",
        provider_text(&entry, &["key_cmd"]),
    );
    let key_env = provider_text(&entry, &["key_env", "api_key_env"]);
    put(&mut normalized, "key_env", key_env.clone());
    if !key_env.is_empty()
        && entry.get("api_key_env").is_some_and(provider_truthy)
        && !entry.get("key_env").is_some_and(provider_truthy)
    {
        put(&mut normalized, "api_key_env", key_env);
    }
    let api_mode = provider_text(&entry, &["api_mode", "transport"]);
    put(
        &mut normalized,
        "api_mode",
        if api_mode.is_empty() {
            String::new()
        } else {
            canonical_api_mode(&api_mode)
        },
    );
    put(
        &mut normalized,
        "model",
        provider_text(&entry, &["model", "default_model"]),
    );
    put(
        &mut normalized,
        "catalog_provider",
        provider_text(&entry, &["catalog_provider"]),
    );

    let (models, discovered) = normalize_provider_models(entry.get("models"));
    if let Some(models) = models {
        normalized.insert("models".to_owned(), models);
    }
    if entry.get("models_discovered").and_then(Value::as_bool) == Some(true) || discovered {
        normalized.insert("models_discovered".to_owned(), Value::Bool(true));
    }
    if let Some(Value::Object(capabilities)) = entry.get("capabilities") {
        let filtered = capabilities
            .iter()
            .filter(|(key, value)| !key.is_empty() && matches!(value, Value::Bool(_)))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<_, _>>();
        if !filtered.is_empty() {
            normalized.insert("capabilities".to_owned(), Value::Object(filtered));
        }
    }
    if entry
        .get("context_length")
        .and_then(Value::as_i64)
        .is_some_and(|value| value > 0)
    {
        normalized.insert("context_length".to_owned(), entry["context_length"].clone());
    }
    if entry
        .get("rate_limit_delay")
        .and_then(Value::as_f64)
        .is_some_and(|value| value >= 0.0)
    {
        normalized.insert(
            "rate_limit_delay".to_owned(),
            entry["rate_limit_delay"].clone(),
        );
    }
    if matches!(
        entry.get("discover_models"),
        Some(Value::Bool(_) | Value::String(_))
    ) {
        normalized.insert(
            "discover_models".to_owned(),
            entry["discover_models"].clone(),
        );
    }
    if let Some(Value::Object(extra_body)) = entry.get("extra_body") {
        normalized.insert("extra_body".to_owned(), Value::Object(extra_body.clone()));
    }
    if let Some(headers) = normalize_provider_headers(entry.get("extra_headers")) {
        normalized.insert("extra_headers".to_owned(), headers);
    }
    put(
        &mut normalized,
        "session_affinity_header",
        provider_text(&entry, &["session_affinity_header"]),
    );
    put(
        &mut normalized,
        "ssl_ca_cert",
        provider_text(&entry, &["ssl_ca_cert"]),
    );
    match entry.get("ssl_verify") {
        Some(Value::Bool(value)) => {
            normalized.insert("ssl_verify".to_owned(), Value::Bool(*value));
        }
        Some(Value::String(text)) if !text.trim().is_empty() => {
            normalized.insert(
                "ssl_verify".to_owned(),
                Value::String(text.trim().to_owned()),
            );
        }
        _ => {}
    }

    let mut provider = serde_json::Map::new();
    provider.insert("api".to_owned(), Value::String(base_url));
    for field in [
        "name",
        "api_key",
        "key_env",
        "api_key_env",
        "key_cmd",
        "models",
        "models_discovered",
        "context_length",
        "rate_limit_delay",
        "discover_models",
        "extra_body",
        "extra_headers",
        "session_affinity_header",
        "ssl_ca_cert",
        "ssl_verify",
        "catalog_provider",
        "capabilities",
    ] {
        if let Some(value) = normalized.get(field) {
            provider.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(model) = normalized.get("model") {
        provider.insert("default_model".to_owned(), model.clone());
    }
    if let Some(api_mode) = normalized.get("api_mode") {
        provider.insert("transport".to_owned(), api_mode.clone());
    }
    Some(provider)
}

/// Roster SOUL.md files: the default profile plus every live named profile.
fn roster_souls(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(profiles) = hermes_config::profiles::Profiles::at(root.to_path_buf()) else {
        return Vec::new();
    };
    let Ok(names) = profiles.list(Some("default")) else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter_map(|(name, _)| {
            profiles
                .show_details(&name)
                .ok()
                .map(|details| (name, details.path.join("SOUL.md")))
        })
        .collect()
}

macro_rules! emit {
    ($quiet:expr, $($arg:tt)*) => {{
        if !$quiet {
            println!($($arg)*);
        }
    }};
}

macro_rules! emit_err {
    ($quiet:expr, $($arg:tt)*) => {{
        if !$quiet {
            eprintln!($($arg)*);
        }
    }};
}

/// Upstream `hermes config migrate`: report missing schema keys without materialising them, run
/// the legacy-key/value-based ladder with the v12 floor and unversioned gating, stamp only through
/// the last successful step, report missing environment variables and run the interactive
/// required-key / new-optional-env / skill-setting prompts.
macro_rules! step {
    ($quiet:expr, $current:expr, $explicit:expr, $failed:ident, $warnings:ident, $user:ident, $updated:ident, $target:expr, $body:block) => {{
        if step_due($current, $target, $explicit) && $failed.is_none() {
            #[allow(clippy::redundant_closure_call)]
            let outcome: Result<()> = (|| -> Result<()> {
                $body
                Ok(())
            })();
            match outcome {
                Ok(()) => {
                    // Upstream steps each re-read the raw config the previous step persisted.
                    if let Ok(reparsed) = doc::parse_document(&$updated) {
                        $user = reparsed;
                    }
                }
                Err(error) => {
                    let warning = format!(
                        "config migration to v{} failed: {error}. It and the steps after it run again on the next start (`hermes doctor` shows it)",
                        $target
                    );
                    emit!($quiet, "  \u{26a0} {warning}");
                    $warnings.push(warning);
                    $failed = Some($target);
                }
            }
        }
    }};
}

/// Upstream `_coerce_config_version`: invalid, boolean and negative stamps read as 0.
fn coerce_config_version(value: &Value) -> i64 {
    match value {
        Value::Bool(_) => 0,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64))
            .unwrap_or(0)
            .max(0),
        Value::String(text) => text.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

/// `display_hermes_home()`: the profile root with the user's home shortened to `~`.
fn display_home(root: &Path) -> String {
    let shown = root.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && shown.starts_with(&home) => {
            format!("~{}", &shown[home.len()..])
        }
        _ => shown,
    }
}

/// The saved-toolset validity rules of upstream `saved_toolset_resolver` + `validate_platform_toolsets`
/// (toolset_validation.py:120-175). `toolset_allowed_for_platform` restrictions are the two
/// discord toolsets (`toolset_scope.py`).
/// Bundled platform plugin manifests (`plugins/platforms/<dir>/plugin.yaml`) and their required
/// environment variables. `name` is the manifest's declared name; `dir` is the plugin key.
const BUNDLED_PLATFORM_PLUGINS: [(&str, &str, &[&str]); 21] = [
    ("a2a", "a2a-platform", &[]),
    (
        "bluebubbles",
        "bluebubbles-platform",
        &["BLUEBUBBLES_SERVER_URL", "BLUEBUBBLES_PASSWORD"],
    ),
    (
        "buzz",
        "buzz-platform",
        &["BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY"],
    ),
    ("discord", "discord-platform", &["DISCORD_BOT_TOKEN"]),
    (
        "email",
        "email-platform",
        &["EMAIL_ADDRESS", "EMAIL_PASSWORD", "EMAIL_SMTP_HOST"],
    ),
    (
        "google_chat",
        "google_chat-platform",
        &["GOOGLE_CHAT_SERVICE_ACCOUNT_JSON"],
    ),
    (
        "irc",
        "irc-platform",
        &["IRC_SERVER", "IRC_CHANNEL", "IRC_NICKNAME"],
    ),
    (
        "line",
        "line-platform",
        &["LINE_CHANNEL_ACCESS_TOKEN", "LINE_CHANNEL_SECRET"],
    ),
    (
        "matrix",
        "matrix-platform",
        &["MATRIX_HOMESERVER", "MATRIX_ACCESS_TOKEN"],
    ),
    (
        "mattermost",
        "mattermost-platform",
        &["MATTERMOST_URL", "MATTERMOST_TOKEN"],
    ),
    ("ntfy", "ntfy-platform", &["NTFY_TOPIC"]),
    (
        "photon",
        "photon-platform",
        &["PHOTON_PROJECT_ID", "PHOTON_PROJECT_SECRET"],
    ),
    ("raft", "raft-platform", &["RAFT_PROFILE"]),
    (
        "signal",
        "signal-platform",
        &["SIGNAL_HTTP_URL", "SIGNAL_ACCOUNT"],
    ),
    ("simplex", "simplex-platform", &["SIMPLEX_WS_URL"]),
    (
        "slack",
        "slack-platform",
        &["SLACK_BOT_TOKEN", "SLACK_APP_TOKEN"],
    ),
    (
        "sms",
        "sms-platform",
        &[
            "TWILIO_ACCOUNT_SID",
            "TWILIO_AUTH_TOKEN",
            "TWILIO_PHONE_NUMBER",
        ],
    ),
    (
        "teams",
        "teams-platform",
        &["TEAMS_CLIENT_ID", "TEAMS_CLIENT_SECRET", "TEAMS_TENANT_ID"],
    ),
    ("telegram", "telegram-platform", &["TELEGRAM_BOT_TOKEN"]),
    ("whatsapp", "whatsapp-platform", &["WHATSAPP_ENABLED"]),
    (
        "whatsapp_cloud",
        "whatsapp_cloud-platform",
        &[
            "WHATSAPP_CLOUD_PHONE_NUMBER_ID",
            "WHATSAPP_CLOUD_ACCESS_TOKEN",
        ],
    ),
];

fn manifest_required_env(manifest: &Value) -> Vec<String> {
    manifest
        .get("requires_env")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    Value::String(name) => Some(name.trim().to_owned()),
                    Value::Object(object) => object
                        .get("name")
                        .and_then(Value::as_str)
                        .map(|name| name.trim().to_owned()),
                    _ => None,
                })
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn disabled_platform_plugin_diagnostics(
    root: &Path,
    config: &Value,
    env: &ProfileEnv,
) -> Vec<String> {
    let disabled: std::collections::BTreeSet<String> =
        match doc::get_path(config, "plugins.disabled") {
            Ok(Some(Value::Array(entries))) => entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => return Vec::new(),
        };
    if disabled.is_empty() {
        return Vec::new();
    }
    let mut manifests: Vec<(String, String, Vec<String>)> = BUNDLED_PLATFORM_PLUGINS
        .iter()
        .map(|(dir, name, required)| {
            (
                (*dir).to_owned(),
                (*name).to_owned(),
                required.iter().map(|env| (*env).to_owned()).collect(),
            )
        })
        .collect();
    let mut scan = |base: &Path, flat: bool| {
        let Ok(entries) = fs::read_dir(base) else {
            return;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        dirs.sort();
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            let Some(dir_name) = dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            let manifest_path = ["plugin.yaml", "plugin.yml"]
                .iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file());
            let Some(manifest_path) = manifest_path else {
                continue;
            };
            let Ok(text) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = doc::parse_document(&text) else {
                continue;
            };
            if flat && manifest.get("kind").and_then(Value::as_str) != Some("platform") {
                continue;
            }
            let name = manifest
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&dir_name)
                .to_owned();
            let required = manifest_required_env(&manifest);
            if !required.is_empty() {
                manifests.push((dir_name, name, required));
            }
        }
    };
    scan(&root.join("plugins").join("platforms"), false);
    scan(&root.join("plugins"), true);
    let mut diagnostics = Vec::new();
    for (dir, name, required) in manifests {
        let key = format!("platforms/{dir}");
        if !disabled.contains(&key) && !disabled.contains(&name) {
            continue;
        }
        if required.iter().all(|variable| {
            env.resolve(variable, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        }) {
            diagnostics.push(format!(
                "platform plugin '{key}' is disabled while its required credentials are configured. Run `hermes plugins enable {key}` if you want it active."
            ));
        }
    }
    diagnostics
}

fn platform_toolset_warnings(config: &Value) -> Vec<String> {
    const NO_TOOLS: &str =
        "the agent will have no tools on this platform. Run `hermes tools` to reconfigure.";
    const PLATFORMS: &[&str] = &[
        "cli",
        "telegram",
        "discord",
        "slack",
        "whatsapp",
        "whatsapp_cloud",
        "signal",
        "bluebubbles",
        "email",
        "mattermost",
        "matrix",
        "webhook",
        "api_server",
        "cron",
        "teams",
        "google_chat",
        "dingtalk",
        "wecom",
        "wecom_callback",
        "weixin",
        "yuanbao",
        "homeassistant",
        "feishu",
        "qqbot",
        "relay",
        "line",
        "irc",
        "ntfy",
        "simplex",
        "photon",
        "a2a",
        "buzz",
        "raft",
        "sms",
    ];
    let mut warnings = Vec::new();
    let Some(platforms) = doc::get_path(config, "platform_toolsets")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .filter(|platforms| !platforms.is_empty())
    else {
        return warnings;
    };
    let servers: std::collections::BTreeSet<String> = doc::get_path(config, "mcp_servers")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .map(|servers| servers.keys().cloned().collect())
        .unwrap_or_default();
    let registered: std::collections::HashSet<&str> =
        hermes_tools::registry::toolset_names().collect();
    let valid = |name: &str| {
        registered.contains(name)
            || matches!(name, "hermes-cli" | "hermes" | "connections" | "no_mcp")
            || name
                .strip_prefix("hermes-")
                .is_some_and(|platform| PLATFORMS.contains(&platform))
            || servers.contains(name)
            || name
                .strip_prefix("mcp-")
                .is_some_and(|server| servers.contains(server))
    };
    let allowed = hermes_config::toolsets::toolset_allowed_for_platform;
    let known_bundle = |platform: &str, name: &str| {
        name == format!("hermes-{platform}") && PLATFORMS.contains(&platform)
    };
    let mut valid_count = 0;
    for (platform, raw) in platforms {
        let default = format!("hermes-{platform}");
        let default_valid =
            (valid(&default) && allowed(&default, platform)) || known_bundle(platform, &default);
        let mut platform_valid = 0;
        let parsed: Option<Vec<String>> = match raw {
            Value::Array(items) => Some(
                items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect(),
            ),
            Value::String(text) if text.trim().starts_with('[') => {
                serde_json::from_str::<Vec<String>>(&text.trim().replace('\'', "\"")).ok()
            }
            _ => None,
        };
        let Some(toolsets) = parsed else {
            if default_valid {
                valid_count += 1;
                platform_valid += 1;
            }
            let fallback = if default_valid {
                format!("falling back to '{default}'")
            } else {
                format!("falling back to unknown default '{default}'")
            };
            let detail = match raw {
                Value::Null => "a null toolset value".to_owned(),
                Value::String(text) => format!("invalid toolset value '{text}'"),
                Value::Bool(_) => "invalid bool toolset value".to_owned(),
                Value::Number(number) if number.is_f64() => {
                    "invalid float toolset value".to_owned()
                }
                Value::Number(_) => "invalid int toolset value".to_owned(),
                _ => "invalid dict toolset value".to_owned(),
            };
            warnings.push(format!(
                "platform '{platform}' has {detail} \u{2014} {fallback}. Run `hermes tools` to configure explicitly."
            ));
            if platform_valid == 0 {
                warnings.push(format!(
                    "platform '{platform}' has no valid toolsets configured \u{2014} {NO_TOOLS}"
                ));
            }
            continue;
        };
        for name in &toolsets {
            if name.is_empty() {
                continue;
            }
            if !valid(name) && !known_bundle(platform, name) {
                let hint = if default_valid {
                    format!(" \u{2014} did you mean '{default}'?")
                } else {
                    String::new()
                };
                warnings.push(format!(
                    "platform '{platform}' references unknown toolset '{name}'{hint}"
                ));
            } else if allowed(name, platform) {
                valid_count += 1;
                platform_valid += 1;
            } else {
                warnings.push(format!(
                    "platform '{platform}' references toolset '{name}' which is not available on this platform"
                ));
            }
        }
        if platform_valid == 0 {
            let reason = if toolsets.is_empty() {
                "is configured with an empty toolset list"
            } else {
                "has no valid toolsets configured"
            };
            warnings.push(format!(
                "platform '{platform}' {reason} \u{2014} {NO_TOOLS}"
            ));
        }
    }
    if valid_count == 0 {
        warnings.push(
            "platform_toolsets resolves to zero valid toolsets \u{2014} the agent will have no tools. Run `hermes tools` to reconfigure."
                .to_owned(),
        );
    }
    warnings
}

/// Optional env vars that are unset (`get_missing_env_vars(required_only=False)`; the required
/// table is intentionally empty upstream, config.py:628).
fn missing_optional_env<'a>(root: &Path) -> Result<Vec<(&'a String, &'a Value)>> {
    let env = ProfileEnv::load(root);
    let optional = doc::optional_env()
        .as_object()
        .context("generated optional env catalog must be a mapping")?;
    Ok(optional
        .iter()
        .filter(|(name, _)| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_none_or(|value| value.trim().is_empty())
        })
        .collect())
}

fn tools_suffix(info: &Value, format: impl Fn(String) -> String) -> String {
    let tools = info
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .take(2)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if tools.is_empty() {
        String::new()
    } else {
        format(tools)
    }
}

/// `get_missing_config_fields`: defaults missing from `load_config()`, i.e. the merged config
/// (config.py:897-916), so keys the deep-merge supplies never count as missing.
fn missing_config_fields(raw: &str) -> Result<Vec<String>> {
    let merged = doc::merged_config(raw)?;
    Ok(missing_config_paths(doc::defaults(), &merged, Vec::new()))
}

#[allow(unused_assignments)]
fn migrate(root: &Path) -> Result<()> {
    migrate_config(root, true, false).map(|_| ())
}

/// Post-update non-interactive config migration hook; returns whether the config changed.
pub(crate) fn migrate_for_update(root: &Path) -> Result<bool> {
    migrate_config(root, false, false)
}

/// Best-effort, silent non-interactive migration for a freshly cloned or imported profile
/// (upstream `profiles_config._migrate_profile_config_if_outdated`): only outdated configs are
/// touched, all output is suppressed, and a failure never fails the profile create/import.
pub(crate) fn migrate_profile_config_if_outdated(root: &Path) {
    let Ok(raw) = read_config(root) else {
        return;
    };
    let Ok(user) = doc::parse_document(&raw) else {
        return;
    };
    let latest = doc::get_path(doc::defaults(), "_config_version")
        .ok()
        .flatten()
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let current = doc::get_path(&user, "_config_version")
        .ok()
        .flatten()
        .map(coerce_config_version)
        .unwrap_or(0);
    if current >= latest {
        return;
    }
    let _ = migrate_config(root, false, true);
}

#[allow(unused_assignments)]
fn migrate_config(root: &Path, interactive: bool, quiet: bool) -> Result<bool> {
    emit!(quiet,);
    emit!(quiet, "\u{1f504} Checking configuration for updates...");
    emit!(quiet,);
    let raw = read_config(root)?;
    let mut user = doc::parse_document(&raw)?;
    let latest = doc::get_path(doc::defaults(), "_config_version")?
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let version = doc::get_path(&user, "_config_version")?;
    let explicit_version = version.is_some();
    let current = version.map(coerce_config_version).unwrap_or(0);

    let missing_env = missing_optional_env(root)?;
    let missing_required = crate::config_interactive::missing_required_env(
        root,
        crate::config_interactive::REQUIRED_ENV_VARS,
    );
    let missing = missing_config_fields(&raw)?;
    if missing_env.is_empty()
        && missing_required.is_empty()
        && missing.is_empty()
        && current >= latest
    {
        emit!(quiet, "\u{2713} Configuration is up to date!");
        emit!(quiet,);
        return Ok(false);
    }
    if current < latest {
        emit!(quiet, "  Config version: {current} \u{2192} {latest}");
    }
    if !missing.is_empty() {
        emit!(
            quiet,
            "\n  {} new config option(s) will be added with defaults",
            missing.len()
        );
    }
    if !missing_required.is_empty() {
        emit!(
            quiet,
            "\n  \u{26a0}\u{fe0f}  {} required API key(s) missing:",
            missing_required.len()
        );
        for var in &missing_required {
            emit!(quiet, "     \u{2022} {}", var.name);
        }
    }
    let optional_missing: Vec<_> = missing_env
        .iter()
        .filter(|(_, info)| {
            !info
                .get("advanced")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .collect();
    if !optional_missing.is_empty() {
        emit!(
            quiet,
            "\n  \u{2139}\u{fe0f}  {} optional API key(s) not configured:",
            optional_missing.len()
        );
        for (name, info) in &optional_missing {
            emit!(
                quiet,
                "     \u{2022} {name}{}",
                tools_suffix(info, |tools| format!(" (enables: {tools})"))
            );
        }
    }
    emit!(quiet,);

    let floor_refused = explicit_version && current < 12 && current < latest;
    let newer = explicit_version && current > latest;
    let mut warnings: Vec<String> = Vec::new();
    // Skipped runs use a zero sentinel so the step macro does nothing; it is not a real failure.
    let mut failed_step: Option<i64> = None;
    if floor_refused || newer {
        let message = if newer {
            format!(
                "config.yaml is at version {current}, written by a newer Hermes (this build knows up to {latest}). No migration runs on it, so this build does not rewrite settings the newer one wrote. Update Hermes to migrate it."
            )
        } else {
            format!(
                "This config predates version 12 (~2 years old) and can no longer be auto-migrated. Back up {}/config.yaml and run `hermes setup` to regenerate, or manually set _config_version: 12 after reviewing the changelog.",
                display_home(root)
            )
        };
        emit_err!(quiet, "\u{26a0} hermes config: {message}");
        emit!(quiet, "  \u{26a0} {message}");
        warnings.push(message);
        failed_step = Some(0);
    }

    let mut updated = raw.clone();
    // 11 -> 12: custom_providers list -> providers dict. Entries are normalized to the v12 shape,
    // a colliding key gets a suffix and the legacy list is removed.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        12,
        {
            if let Some(custom) = doc::get_path(&user, "custom_providers")
                .ok()
                .flatten()
                .and_then(Value::as_array)
                .filter(|entries| !entries.is_empty())
            {
                let mut providers = doc::get_path(&user, "providers")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut migrated = 0usize;
                let mut migrated_keys = Vec::new();
                for entry in custom {
                    let Some(entry) = entry.as_object() else {
                        continue;
                    };
                    let old_name = entry
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let Some(old_url) = first_non_empty_url(entry) else {
                        continue;
                    };
                    let mut key = kebab_provider_key(old_name);
                    if key.is_empty() {
                        key = provider_hostname(&old_url)
                            .map(|host| host.replace('.', "-"))
                            .unwrap_or_else(|| format!("endpoint-{migrated}"));
                    }
                    let base_key = key.clone();
                    let mut suffix = migrated;
                    while providers.contains_key(&key) {
                        key = format!("{base_key}-{suffix}");
                        suffix += 1;
                    }
                    let Some(mut new_entry) = legacy_custom_provider_to_provider(entry, &key)
                    else {
                        continue;
                    };
                    if old_name.is_empty() {
                        new_entry.remove("name");
                    }
                    if new_entry
                        .get("api_key")
                        .and_then(Value::as_str)
                        .is_some_and(|key| matches!(key, "no-key" | "no-key-required" | ""))
                    {
                        new_entry.remove("api_key");
                    }
                    let api = new_entry
                        .get("api")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    providers.insert(key.clone(), Value::Object(new_entry));
                    migrated += 1;
                    migrated_keys.push((key, api));
                }
                if migrated > 0 {
                    updated =
                        doc::set_text(&updated, "providers", &Value::Object(providers), false)
                            .context("write the migrated providers")?;
                    if let Some(next) = doc::unset_text(&updated, "custom_providers")? {
                        updated = next;
                    }
                    emit!(
                        quiet,
                        "  \u{2713} Migrated {migrated} custom provider(s) to providers: section"
                    );
                    for (key, api) in migrated_keys {
                        emit!(quiet, "    \u{2192} {key}: {api}");
                    }
                }
            }
        }
    );

    // 12 -> 13: clear dead LLM_MODEL / OPENAI_MODEL from .env (config.yaml is the source of truth).
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        13,
        {
            for dead in ["LLM_MODEL", "OPENAI_MODEL"] {
                if unset_env_value(root, dead)? {
                    emit!(
                        quiet,
                        "  \u{2713} Cleared {dead} from .env (no longer used \u{2014} config.yaml is source of truth)"
                    );
                }
            }
        }
    );

    // 13 -> 14: legacy flat stt.model -> provider-specific section. A provider-agnostic model fed
    // OpenAI names to faster-whisper; only the raw config decides, and a nested model the user
    // already set is never overwritten.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        14,
        {
            if let Some(raw_stt) = doc::get_path(&user, "stt")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                .cloned()
                && let Some(legacy_model) = raw_stt.get("model")
            {
                let provider = raw_stt
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("local");
                let target = if matches!(provider, "local" | "local_command") {
                    legacy_model
                        .as_str()
                        .filter(|model| LOCAL_WHISPER_MODELS.contains(model))
                        .map(|_| "local")
                } else {
                    Some(provider)
                };
                if let Some(section) = target {
                    let nested_model = raw_stt
                        .get(section)
                        .and_then(Value::as_object)
                        .is_some_and(|mapping| mapping.contains_key("model"));
                    if !nested_model {
                        let path = format!("stt.{section}");
                        let parsed = doc::parse_document(&updated)?;
                        let existing = doc::get_path(&parsed, &path)?.cloned();
                        if existing.is_some()
                            && !existing.is_some_and(|value| value.is_object())
                            && let Some(next) = doc::unset_text(&updated, &path)?
                        {
                            updated = next;
                        }
                        updated =
                            doc::set_text(&updated, &format!("{path}.model"), legacy_model, false)
                                .context("migrate legacy stt.model")?;
                    }
                }
                if let Some(next) = doc::unset_text(&updated, "stt.model")? {
                    updated = next;
                }
                emit!(
                    quiet,
                    "  \u{2713} Migrated legacy stt.model to provider-specific config"
                );
            }
        }
    );

    // 15 -> 16: display.tool_progress_overrides -> display.platforms.<plat>.tool_progress.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        16,
        {
            if let Some(overrides) = doc::get_path(&user, "display.tool_progress_overrides")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                && !overrides.is_empty()
            {
                let platforms = doc::get_path(&user, "display.platforms")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object);
                let mut migrated = Vec::new();
                for (platform, mode) in overrides {
                    let existing = platforms
                        .and_then(|platforms| platforms.get(platform))
                        .and_then(Value::as_object)
                        .and_then(|platform| platform.get("tool_progress"));
                    if existing.is_some() {
                        continue;
                    }
                    let path = format!("display.platforms.{platform}");
                    let parsed = doc::parse_document(&updated)?;
                    let slot = doc::get_path(&parsed, &path)?.cloned();
                    if slot.is_some()
                        && !slot.is_some_and(|value| value.is_object())
                        && let Some(next) = doc::unset_text(&updated, &path)?
                    {
                        updated = next;
                    }
                    updated =
                        doc::set_text(&updated, &format!("{path}.tool_progress"), mode, false)
                            .with_context(|| {
                                format!("migrate display.platforms.{platform}.tool_progress")
                            })?;
                    migrated.push(format!("{platform}={mode}"));
                }
                if let Some(next) = doc::unset_text(&updated, "display.tool_progress_overrides")
                    .context("remove display.tool_progress_overrides")?
                {
                    updated = next;
                }
                if !migrated.is_empty() {
                    emit!(
                        quiet,
                        "  \u{2713} Migrated tool_progress_overrides \u{2192} display.platforms: {}",
                        migrated.join(", ")
                    );
                }
            }
        }
    );

    // 16 -> 17: move legacy compression.summary_* keys into auxiliary.compression unless the
    // auxiliary slot already has an explicit value.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        17,
        {
            if let Some(compression) = doc::get_path(&user, "compression")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                let auxiliary = doc::get_path(&user, "auxiliary.compression")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object);
                let mut migrated = Vec::new();
                for key in ["model", "provider", "base_url"] {
                    let legacy = compression.get(&format!("summary_{key}"));
                    let Some(value) = legacy else {
                        continue;
                    };
                    let text = match value {
                        Value::String(text) => text.trim().to_owned(),
                        // Upstream `str(raw).strip() if raw else ""`: falsy values read as absent.
                        Value::Number(number) if number.as_f64() != Some(0.0) => number.to_string(),
                        Value::Bool(true) => "True".to_owned(),
                        _ => String::new(),
                    };
                    if text.is_empty() || (key == "provider" && text == "auto") {
                        continue;
                    }
                    let existing = auxiliary.and_then(|aux| aux.get(key));
                    // Upstream keeps any truthy existing value; only `provider: auto` reads as absent.
                    let explicit = match existing {
                        None | Some(Value::Null) => false,
                        Some(Value::String(existing)) => {
                            let existing = existing.trim();
                            !existing.is_empty() && !(key == "provider" && existing == "auto")
                        }
                        Some(_) => true,
                    };
                    if explicit {
                        continue;
                    }
                    for slot_path in ["auxiliary", "auxiliary.compression"] {
                        let parsed = doc::parse_document(&updated)?;
                        let slot = doc::get_path(&parsed, slot_path)?.cloned();
                        if slot.is_some()
                            && !slot.is_some_and(|value| value.is_object())
                            && let Some(next) = doc::unset_text(&updated, slot_path)?
                        {
                            updated = next;
                        }
                    }
                    updated = doc::set_text(
                        &updated,
                        &format!("auxiliary.compression.{key}"),
                        &Value::String(text.clone()),
                        false,
                    )
                    .with_context(|| format!("migrate auxiliary.compression.{key}"))?;
                    migrated.push(format!("{key}={text}"));
                }
                let mut removed = false;
                for key in ["model", "provider", "base_url"] {
                    if let Some(next) =
                        doc::unset_text(&updated, &format!("compression.summary_{key}"))
                            .with_context(|| format!("remove compression.summary_{key}"))?
                    {
                        updated = next;
                        removed = true;
                    }
                }
                if removed {
                    if migrated.is_empty() {
                        emit!(
                            quiet,
                            "  \u{2713} Removed unused compression.summary_* keys"
                        );
                    } else {
                        emit!(
                            quiet,
                            "  \u{2713} Migrated compression.summary_* \u{2192} auxiliary.compression: {}",
                            migrated.join(", ")
                        );
                    }
                }
            }
        }
    );

    // 20 -> 21: plugins become opt-in. Grandfather installed user plugins that are not disabled
    // into `plugins.enabled` when the key is absent.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        21,
        {
            let plugins = doc::get_path(&user, "plugins")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !plugins.contains_key("enabled") {
                let disabled = match plugins.get("disabled") {
                    Some(Value::Array(entries)) => {
                        let mut set = std::collections::HashSet::new();
                        for entry in entries {
                            let Some(name) = entry.as_str() else {
                                bail!(
                                    "plugins.disabled entries must be strings (unhashable list value)"
                                );
                            };
                            set.insert(name.to_owned());
                        }
                        set
                    }
                    _ => std::collections::HashSet::new(),
                };
                let mut installed = Vec::new();
                if let Ok(entries) = fs::read_dir(root.join("plugins")) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if !path.is_dir() {
                            continue;
                        }
                        let manifest = ["plugin.yaml", "plugin.yml"]
                            .iter()
                            .map(|name| path.join(name))
                            .find(|manifest| manifest.is_file());
                        let Some(manifest) = manifest else {
                            continue;
                        };
                        let name = fs::read_to_string(&manifest)
                            .ok()
                            .and_then(|text| doc::parse_document(&text).ok())
                            .and_then(|manifest| {
                                doc::get_path(&manifest, "name")
                                    .ok()
                                    .flatten()
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|name| !name.is_empty())
                                    .map(str::to_owned)
                            })
                            .or_else(|| {
                                path.file_name()
                                    .and_then(|name| name.to_str())
                                    .map(str::to_owned)
                            });
                        if let Some(name) = name.filter(|name| !disabled.contains(name)) {
                            installed.push(name);
                        }
                    }
                }
                installed.sort();
                installed.dedup();
                updated = doc::set_text(
                    &updated,
                    "plugins.enabled",
                    &Value::Array(
                        installed
                            .iter()
                            .map(|name| Value::String(name.clone()))
                            .collect(),
                    ),
                    false,
                )
                .context("seed plugins.enabled")?;
                if installed.is_empty() {
                    emit!(
                        quiet,
                        "  \u{2713} Plugins now opt-in: no existing plugins to grandfather. Use `hermes plugins enable <name>` to activate."
                    );
                } else {
                    emit!(
                        quiet,
                        "  \u{2713} Plugins now opt-in: grandfathered {} existing plugin(s) into plugins.enabled",
                        installed.len()
                    );
                }
            }
        }
    );

    // 22 -> 23: the curator gained stable settings and a logs directory. Schema filling already
    // seeds the default keys; create the stable logs directory here.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        23,
        {
            let dir = root.join("logs").join("curator");
            if !dir.is_dir() {
                match fs::create_dir_all(&dir) {
                    Ok(()) => emit!(quiet, "  \u{2713} Created logs/curator/ for curator runs"),
                    Err(error) => emit!(
                        quiet,
                        "  \u{26a0}\u{fe0f}  Could not create {}: {error}",
                        dir.display()
                    ),
                }
            }
        }
    );

    // 24 -> 25: model_catalog TTL 24h -> 1h only while the old default is still present.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        25,
        {
            if section_value(&user, "model_catalog", "ttl_hours") == Some(Value::from(24)) {
                write_config_key(
                    &mut updated,
                    "model_catalog",
                    "ttl_hours",
                    Some(&Value::from(1)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Lowered model_catalog.ttl_hours to 1 (hourly picker refresh)"
                );
            }
        }
    );

    // 28 -> 29: memory/skills tri-state write_mode -> boolean write_approval.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        29,
        {
            let mut touched = false;
            for subsystem in ["memory", "skills"] {
                if let Some(section) = doc::get_path(&user, subsystem)
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
                    && let Some(old) = section.get("write_mode")
                {
                    let old = old.as_str().map(|text| text.trim().to_lowercase());
                    updated = doc::set_text(
                        &updated,
                        &format!("{subsystem}.write_approval"),
                        &Value::Bool(old.as_deref() == Some("approve")),
                        false,
                    )
                    .with_context(|| format!("write {subsystem}.write_approval"))?;
                    if let Some(next) =
                        doc::unset_text(&updated, &format!("{subsystem}.write_mode"))
                            .with_context(|| format!("remove {subsystem}.write_mode"))?
                    {
                        updated = next;
                    }
                    touched = true;
                }
            }
            if touched {
                emit!(
                    quiet,
                    "  \u{2713} Renamed write_mode \u{2192} write_approval (boolean gate)"
                );
            }
        }
    );

    // 30 -> 31: verify-on-stop OFF (one-time). Missing or the "auto" sentinel becomes false; an
    // explicit true/false is preserved.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        31,
        {
            let matches = match section_value(&user, "agent", "verify_on_stop") {
                None => true,
                Some(Value::String(text)) => text.trim().to_lowercase() == "auto",
                _ => false,
            };
            if matches {
                write_config_key(
                    &mut updated,
                    "agent",
                    "verify_on_stop",
                    Some(&Value::Bool(false)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Turned off verify-on-stop (agent.verify_on_stop: false). Set it to true to re-enable, or \"auto\" for the legacy surface-aware behavior."
                );
            }
        }
    );

    // 31 -> 32: flip the baked-in literal true to OFF (one-time). A true set after v32 is never
    // touched because the step is gated by the initial config version.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        32,
        {
            if section_value(&user, "agent", "verify_on_stop") == Some(Value::Bool(true)) {
                write_config_key(
                    &mut updated,
                    "agent",
                    "verify_on_stop",
                    Some(&Value::Bool(false)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Turned off verify-on-stop (agent.verify_on_stop: false) \u{2014} the old default was written into your config as a literal true. Set it to true again to re-enable, or \"auto\" for the legacy surface-aware behavior."
                );
            }
        }
    );

    // 32 -> 33: fold a raised deprecated `delegation.max_async_children` into
    // `delegation.max_concurrent_children`, then drop it.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        33,
        {
            if let Some(delegation) = doc::get_path(&user, "delegation")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                && let Some(old) = delegation.get("max_async_children")
            {
                let old_value = old.as_i64().or_else(|| {
                    old.as_str()
                        .and_then(|text| text.trim().parse::<i64>().ok())
                });
                if let Some(next) = doc::unset_text(&updated, "delegation.max_async_children")
                    .context("remove delegation.max_async_children")?
                {
                    updated = next;
                }
                if let Some(old_value) = old_value.filter(|value| *value > 3) {
                    let current_children = delegation
                        .get("max_concurrent_children")
                        .and_then(Value::as_i64)
                        .unwrap_or(3);
                    if old_value > current_children {
                        updated = doc::set_text(
                            &updated,
                            "delegation.max_concurrent_children",
                            &Value::Number(old_value.into()),
                            false,
                        )
                        .context("fold delegation.max_async_children")?;
                        emit!(
                            quiet,
                            "  \u{2713} delegation.max_concurrent_children={old_value} (folded from deprecated max_async_children)"
                        );
                    }
                }
                emit!(
                    quiet,
                    "  \u{2713} Removed deprecated delegation.max_async_children \u{2014} delegation.max_concurrent_children now caps background delegations too."
                );
            }
        }
    );

    // 33 -> 34: one-time personality reset. Persistence used to write rendered text to
    // agent.system_prompt; display.personality is authoritative now. Reset a saved name and
    // scrub agent.system_prompt when it verbatim-equals a known personality's rendered text.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        34,
        {
            let old_name = doc::get_path(&user, "display.personality")
                .ok()
                .flatten()
                .and_then(|personality| {
                    let name = normalize_personality_name(Some(personality));
                    (!name.is_empty()).then_some(name)
                });
            let mut scrubbed_text = false;
            if old_name.is_some() {
                updated = doc::set_text(
                    &updated,
                    "display.personality",
                    &Value::String(String::new()),
                    false,
                )
                .context("reset display.personality")?;
            }
            if let Some(system_prompt) = doc::get_path(&user, "agent.system_prompt").ok().flatten()
            {
                let manual = personality_prompt_text(system_prompt);
                if !manual.is_empty()
                    && available_personality_prompts(&user)
                        .iter()
                        .any(|rendered| rendered == &manual)
                {
                    updated = doc::set_text(
                        &updated,
                        "agent.system_prompt",
                        &Value::String(String::new()),
                        false,
                    )
                    .context("scrub rendered personality from agent.system_prompt")?;
                    scrubbed_text = true;
                }
            }
            if let Some(personality) = &old_name {
                emit!(
                    quiet,
                    "  \u{2713} Personality reset to none (was '{personality}'). Personality state was previously saved inconsistently across surfaces and could re-enable a personality you had turned off. Run /personality {personality} to turn it back on."
                );
            }
            if scrubbed_text {
                emit!(
                    quiet,
                    "  \u{2713} Removed personality text from agent.system_prompt (written by an older /personality). That field is now reserved for manual system prompts; personalities live in display.personality."
                );
            }
        }
    );

    // 34 -> 35: background_process_notifications "all" -> "concise"; explicit choices preserved.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        35,
        {
            if section_value(&user, "display", "background_process_notifications")
                .and_then(|value| value.as_str().map(|text| text.trim().to_lowercase()))
                .is_some_and(|text| text == "all")
            {
                write_config_key(
                    &mut updated,
                    "display",
                    "background_process_notifications",
                    Some(&Value::String("concise".to_owned())),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Background process notifications switched from 'all' to 'concise' \u{2014} completions now show a one-line status message instead of the raw output dump. Set display.background_process_notifications: all to restore the old behavior."
                );
            }
        }
    );

    // 35 -> 36: delegation.max_iterations 50 -> 250.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        36,
        {
            if section_value(&user, "delegation", "max_iterations") == Some(Value::from(50)) {
                write_config_key(
                    &mut updated,
                    "delegation",
                    "max_iterations",
                    Some(&Value::from(250)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Raised delegation.max_iterations from 50 to 250 \u{2014} subagents now get a larger per-child tool-call budget so delegated work finishes instead of truncating. Set delegation.max_iterations back to 50 to restore the old cap."
                );
            }
        }
    );

    // 36 -> 37: delegation.max_concurrent_children 3 -> 10.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        37,
        {
            if section_value(&user, "delegation", "max_concurrent_children") == Some(Value::from(3))
            {
                write_config_key(
                    &mut updated,
                    "delegation",
                    "max_concurrent_children",
                    Some(&Value::from(10)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Raised delegation.max_concurrent_children from 3 to 10 \u{2014} independent delegated children now fan out wider in parallel. Each child consumes API tokens independently; set delegation.max_concurrent_children back to 3 to restore the old cap."
                );
            }
        }
    );

    // 37 -> 38: drop the removed bundled NeMo Relay plugin from plugins.enabled.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        38,
        {
            if let Some(enabled) = doc::get_path(&user, "plugins.enabled")
                .ok()
                .flatten()
                .and_then(Value::as_array)
            {
                let removed = enabled
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| matches!(*name, "nemo_relay" | "observability/nemo_relay"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if !removed.is_empty() {
                    let kept = enabled
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|name| !matches!(*name, "nemo_relay" | "observability/nemo_relay"))
                        .map(|name| Value::String(name.to_owned()))
                        .collect::<Vec<_>>();
                    updated =
                        doc::set_text(&updated, "plugins.enabled", &Value::Array(kept), false)
                            .context("remove the legacy Relay plugin")?;
                    emit!(
                        quiet,
                        "  \u{26a0} Removed legacy Relay plugin from plugins.enabled: {}. Configure a standard user or system Relay plugins.toml, or use HERMES_NEMO_RELAY_PLUGINS_TOML for an explicit user-file override.",
                        removed.join(", ")
                    );
                }
            }
        }
    );

    // 38 -> 39: strip the retired `bfl` toolset wherever a backfill or picker save wrote it,
    // so stale config cannot resurrect an unknown toolset.
    let mut removed_bfl = false;

    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        39,
        {
            let strip_bfl = |entries: &[Value]| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| *name != "bfl")
                    .map(|name| Value::String(name.to_owned()))
                    .collect::<Vec<_>>()
            };
            for section in ["platform_toolsets", "known_builtin_toolsets"] {
                let Some(mapping) = doc::get_path(&user, section)
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                for (platform, entries) in mapping {
                    let Some(entries) = entries.as_array() else {
                        continue;
                    };
                    if !entries.iter().any(|name| name.as_str() == Some("bfl")) {
                        continue;
                    }
                    updated = doc::set_text(
                        &updated,
                        &format!("{section}.{platform}"),
                        &Value::Array(strip_bfl(entries)),
                        false,
                    )
                    .with_context(|| {
                        format!("remove the retired bfl toolset from {section}.{platform}")
                    })?;
                    removed_bfl = true;
                }
            }
        }
    );
    if removed_bfl {
        emit!(
            quiet,
            "  \u{2713} Removed the retired BFL FLUX 3 toolset from saved toolset lists \u{2014} video generation now lives under `hermes tools` \u{2192} Video Generation (Nous Subscription or FAL)."
        );
    }

    // 39 -> 40: model_catalog.ttl_hours -> ttl_minutes (default 20). Only the old default
    // (ttl_hours: 1, written by v25) is dropped; any other explicit ttl_hours is still honoured.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        40,
        {
            if section_value(&user, "model_catalog", "ttl_minutes").is_none()
                && text_section_value(&updated, "model_catalog.ttl_hours")? == Some(Value::from(1))
            {
                write_config_key(&mut updated, "model_catalog", "ttl_hours", None)?;
                emit!(
                    quiet,
                    "  \u{2713} Model catalog now refreshes every 20 minutes (model_catalog.ttl_minutes)"
                );
            }
        }
    );

    // 40 -> 41: drop the plugin-era "## Messaging other agents" append from every roster
    // SOUL.md; Bot Chat sessions get the live roster instead.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        41,
        {
            let mut cleaned = Vec::new();
            for (name, soul) in roster_souls(root) {
                let Ok(text) = fs::read_to_string(&soul) else {
                    continue;
                };
                let Some(stripped) = strip_legacy_protocol(&text) else {
                    continue;
                };
                if fs::write(&soul, stripped).is_ok() {
                    cleaned.push(name);
                }
            }
            if !cleaned.is_empty() {
                emit!(
                    quiet,
                    "  \u{2713} Removed the plugin-era 'Messaging other agents' section from SOUL.md ({}) — Bot Chat sessions now get the live roster instead.",
                    cleaned.join(", ")
                );
            }
        }
    );

    // 41 -> 42: cron.model_drift_guard is gone; unpinned jobs run on their creation snapshot.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        42,
        {
            if section_value(&user, "cron", "model_drift_guard").is_some() {
                write_config_key(&mut updated, "cron", "model_drift_guard", None)?;
                emit!(
                    quiet,
                    "  \u{2713} Removed cron.model_drift_guard \u{2014} unpinned cron jobs now keep running on the model/provider they were created under when the global default changes, instead of being skipped. Pin a job or set cron.model to move it."
                );
            }
        }
    );

    // 42 -> 43: gateway.multiplex_profile_allowlist is gone; a multiplexing gateway serves every
    // live profile under profiles/.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        43,
        {
            if section_value(&user, "gateway", "multiplex_profile_allowlist").is_some() {
                write_config_key(&mut updated, "gateway", "multiplex_profile_allowlist", None)?;
                emit!(
                    quiet,
                    "  \u{2713} Removed gateway.multiplex_profile_allowlist \u{2014} the multiplexing gateway now serves every profile under profiles/. Delete or archive a profile you do not want served."
                );
            }
        }
    );

    // 43 -> 44: curator prunes faster; only the old seeded defaults are rewritten.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        44,
        {
            if let Some(curator) = doc::get_path(&user, "curator")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                if curator.get("stale_after_days").and_then(Value::as_i64) == Some(30) {
                    updated = doc::set_text(
                        &updated,
                        "curator.stale_after_days",
                        &Value::Number(14.into()),
                        false,
                    )
                    .context("update curator.stale_after_days")?;
                    emit!(
                        quiet,
                        "  \u{2713} curator.stale_after_days 30\u{2192}14 \u{2014} unused skills are flagged stale after two weeks."
                    );
                }
                if curator.get("archive_after_days").and_then(Value::as_i64) == Some(90) {
                    updated = doc::set_text(
                        &updated,
                        "curator.archive_after_days",
                        &Value::Number(30.into()),
                        false,
                    )
                    .context("update curator.archive_after_days")?;
                    emit!(
                        quiet,
                        "  \u{2713} curator.archive_after_days 90\u{2192}30 \u{2014} skills unused for a month are archived to skills/.archive/ (recoverable with `hermes curator restore`). Set it back to 90 to keep the old window."
                    );
                }
            }
        }
    );

    // 44 -> 45: append the Connections toolset to saved explicit platform toolset lists unless
    // the user declined it in known_builtin_toolsets or disabled it globally.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        45,
        {
            if let Ok(current_config) = doc::parse_document(&updated)
                && let Some(saved) = doc::get_path(&current_config, "platform_toolsets")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
            {
                let disabled = doc::get_path(&current_config, "agent.disabled_toolsets")
                    .ok()
                    .flatten()
                    .and_then(Value::as_array)
                    .is_some_and(|entries| {
                        entries
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|name| name == "connections")
                    });
                if !disabled {
                    let known = doc::get_path(&current_config, "known_builtin_toolsets")
                        .ok()
                        .flatten()
                        .and_then(Value::as_object);
                    let mut known_map = known.cloned().unwrap_or_default();
                    let mut saved = saved.clone();
                    let mut enabled_for = Vec::new();
                    for (platform, toolsets) in saved.iter_mut() {
                        let Some(list) = toolsets.as_array_mut() else {
                            continue;
                        };
                        if list.is_empty()
                            || list
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|name| name == "connections")
                            || !list
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|name| !name.starts_with("hermes-") && name != "no_mcp")
                        {
                            continue;
                        }
                        if known_map
                            .get(platform)
                            .and_then(Value::as_array)
                            .is_some_and(|offered| {
                                offered
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .any(|name| name == "connections")
                            })
                        {
                            continue;
                        }
                        list.push(Value::String("connections".to_owned()));
                        list.sort_by_key(|value| value.as_str().unwrap_or_default().to_owned());
                        // Upstream also records the new offer so the picker does not read it as a decline.
                        if let Some(offered) =
                            known_map.get_mut(platform).and_then(Value::as_array_mut)
                        {
                            offered.push(Value::String("connections".to_owned()));
                            offered
                                .sort_by_key(|value| value.as_str().unwrap_or_default().to_owned());
                        }
                        enabled_for.push(platform.clone());
                    }
                    if !enabled_for.is_empty() {
                        updated = doc::set_text(
                            &updated,
                            "platform_toolsets",
                            &Value::Object(saved),
                            false,
                        )
                        .context("enable the connections toolset")?;
                        if !known_map.is_empty() {
                            updated = doc::set_text(
                                &updated,
                                "known_builtin_toolsets",
                                &Value::Object(known_map),
                                false,
                            )
                            .context("record the connections toolset offer")?;
                        }
                        enabled_for.sort();
                        emit!(
                            quiet,
                            "  \u{2713} Enabled the Connections toolset (Gmail, Linear, Notion, local MCP servers) for {}. Uncheck Connections in `hermes tools` to turn it off.",
                            enabled_for.join(", ")
                        );
                    }
                }
            }
        }
    );

    // 45 -> 46: carry the profile editor's `disabled: true` choice onto `enabled: false` and drop
    // the inert key.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        46,
        {
            if let Some(servers) = doc::get_path(&user, "mcp_servers")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                let mut turned_off = Vec::new();
                for (name, entry) in servers {
                    let Some(entry) = entry.as_object() else {
                        continue;
                    };
                    let disabled = entry
                        .get("disabled")
                        .and_then(|value| {
                            value
                                .as_bool()
                                .or_else(|| value.as_i64().map(|number| number != 0))
                                .or_else(|| value.as_f64().map(|number| number != 0.0))
                                .or_else(|| {
                                    value.as_str().map(|text| {
                                        matches!(
                                            text.trim().to_lowercase().as_str(),
                                            "1" | "true" | "yes" | "on"
                                        )
                                    })
                                })
                        })
                        .unwrap_or(false);
                    if !disabled {
                        continue;
                    }
                    updated = doc::set_text(
                        &updated,
                        &format!("mcp_servers.{name}.enabled"),
                        &Value::Bool(false),
                        false,
                    )
                    .with_context(|| format!("disable MCP server {name}"))?;
                    if let Some(next) =
                        doc::unset_text(&updated, &format!("mcp_servers.{name}.disabled"))
                            .with_context(|| format!("remove mcp_servers.{name}.disabled"))?
                    {
                        updated = next;
                    }
                    turned_off.push(name.clone());
                }
                if !turned_off.is_empty() {
                    emit!(
                        quiet,
                        "  \u{2713} Turned off MCP servers the profile editor had marked disabled: {}.",
                        turned_off.join(", ")
                    );
                }
            }
        }
    );

    // 46 -> 47: compression.threshold_tokens defaults back to null (ratio-only). Drop only the
    // briefly shipped 256000 default; other caps and an explicit null are preserved.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        47,
        {
            if section_value(&user, "compression", "threshold_tokens") == Some(Value::from(256000))
            {
                write_config_key(&mut updated, "compression", "threshold_tokens", None)?;
                emit!(
                    quiet,
                    "  \u{2713} Removed compression.threshold_tokens: 256000 \u{2014} the old default. Compaction follows compression.threshold (50% of the window) again. Set threshold_tokens to a token count to cap it on purpose."
                );
            }
        }
    );

    // 47 -> 48: drop sandbox image keys still holding the old plain defaults so the file follows
    // the new desktop-stack default instead of pinning an image.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        48,
        {
            if let Some(terminal) = doc::get_path(&user, "terminal")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                let legacy = [
                    "nikolaik/python-nodejs:python3.11-nodejs20",
                    "nikolaik/python-nodejs:python3.14-nodejs22",
                ];
                let mut dropped = Vec::new();
                for key in ["docker_image", "modal_image", "daytona_image"] {
                    if terminal
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|value| legacy.contains(&value))
                        && let Some(next) = doc::unset_text(&updated, &format!("terminal.{key}"))
                            .with_context(|| format!("remove terminal.{key}"))?
                    {
                        updated = next;
                        dropped.push(key);
                    }
                }
                if terminal
                    .get("singularity_image")
                    .and_then(Value::as_str)
                    .is_some_and(|value| {
                        legacy
                            .iter()
                            .any(|image| value == format!("docker://{image}"))
                    })
                    && let Some(next) = doc::unset_text(&updated, "terminal.singularity_image")
                        .context("remove terminal.singularity_image")?
                {
                    updated = next;
                    dropped.push("singularity_image");
                }
                if !dropped.is_empty() {
                    emit!(
                        quiet,
                        "  \u{2713} terminal.{}: was the old default; now follows the default sandbox image (nousresearch/hermes-sandbox:desktop).",
                        dropped.join(", terminal.")
                    );
                }
            }
        }
    );

    // 48 -> 49: a saved `terminal.vercel_runtime` still equal to the old seeded default is the
    // template copied, not a choice; drop it (and its .env mirror) so the image default applies.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        49,
        {
            if doc::get_path(&user, "terminal.vercel_runtime")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                == Some("node24")
            {
                if let Some(next) = doc::unset_text(&updated, "terminal.vercel_runtime")
                    .context("remove terminal.vercel_runtime")?
                {
                    updated = next;
                }
                emit!(
                    quiet,
                    "  \u{2713} terminal.vercel_runtime: was the old default; fresh sandboxes now use the managed image."
                );
                if let Ok(env) = fs::read_to_string(env_path(root)) {
                    let mirrored = env.lines().any(|line| {
                        line.trim_start()
                            .strip_prefix("TERMINAL_VERCEL_RUNTIME=")
                            .is_some_and(|value| value.trim() == "node24")
                    });
                    if mirrored && unset_env_value(root, "TERMINAL_VERCEL_RUNTIME")? {
                        emit!(
                            quiet,
                            "  \u{2713} Cleared TERMINAL_VERCEL_RUNTIME from .env (was the old default; the image is used instead)"
                        );
                    }
                }
            }
        }
    );

    // 49 -> 50: drop the retired tirith scanner keys.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        50,
        {
            if let Some(security) = doc::get_path(&user, "security")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                let present = [
                    "tirith_enabled",
                    "tirith_path",
                    "tirith_timeout",
                    "tirith_fail_open",
                ]
                .into_iter()
                .filter(|key| security.contains_key(*key))
                .collect::<Vec<_>>();
                for key in &present {
                    if let Some(next) = doc::unset_text(&updated, &format!("security.{key}"))
                        .with_context(|| format!("remove security.{key}"))?
                    {
                        updated = next;
                    }
                }
                if !present.is_empty() {
                    emit!(
                        quiet,
                        "  \u{2713} Removed security.tirith_* \u{2014} the tirith scanner is no longer bundled with Hermes."
                    );
                }
            }
        }
    );

    // 50 -> 51: cron.bot_chat_delivery_timeout_seconds is gone with the local `hermes chat`
    // fallback lane; Bot Chat deliveries settle on the gateway receipt.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        51,
        {
            if section_value(&user, "cron", "bot_chat_delivery_timeout_seconds").is_some() {
                write_config_key(
                    &mut updated,
                    "cron",
                    "bot_chat_delivery_timeout_seconds",
                    None,
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Removed cron.bot_chat_delivery_timeout_seconds \u{2014} bot-chat deliveries are now admitted to the target profile's running gateway and tracked by receipt, so cron no longer runs (or times out) a Bot Chat turn of its own."
                );
            }
        }
    );

    // 51 -> 52: agent-browser and the built-in browser_* tools left Hermes; `browser.backend` and
    // `extension_control` go, and AGENT_BROWSER_* settings move into the browser.* keys.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        52,
        {
            let browser = doc::get_path(&user, "browser")
                .ok()
                .flatten()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let env = ProfileEnv::load(root);
            if let Some(backend) = browser.get("backend") {
                write_config_key(&mut updated, "browser", "backend", None)?;
                let off = backend == &Value::Bool(false)
                    || backend
                        .as_str()
                        .is_some_and(|text| text.trim().eq_ignore_ascii_case("off"));
                if off {
                    emit!(
                        quiet,
                        "  \u{2713} Removed browser.backend: off \u{2014} the built-in browser tools are gone and browser_exec is the browser now; to turn browsing off, disable the `browser` toolset in `hermes tools`."
                    );
                } else {
                    let note = backend_removed_note(backend);
                    emit!(
                        quiet,
                        "  \u{2713} {}{}",
                        note[..1].to_uppercase(),
                        &note[1..]
                    );
                }
            }
            if browser.contains_key("extension_control") {
                write_config_key(&mut updated, "browser", "extension_control", None)?;
                emit!(quiet, "  \u{2713} Removed browser.extension_control");
            }
            let mut moved = Vec::new();
            for (name, key) in AGENT_BROWSER_ENV_KEYS {
                let Some(value) = env.resolve(name, |name| std::env::var(name).ok()) else {
                    continue;
                };
                let value = value.trim().to_owned();
                if value.is_empty() || browser_config_decided(key, browser.get(key)) {
                    continue;
                }
                let Some(new_value) = browser_value_from_env(key, &value) else {
                    continue;
                };
                write_config_key(&mut updated, "browser", key, Some(&new_value))?;
                moved.push(format!("{name} \u{2192} browser.{key}"));
                if key == "user_data_dir" && new_value.as_str() != Some(value.as_str()) {
                    emit!(
                        quiet,
                        "  \u{2713} Pinned browser.user_data_dir to {}: {name}={value} was relative to the directory Hermes ran in; check that the browser logins are there.",
                        new_value.as_str().unwrap_or_default()
                    );
                }
            }
            if !moved.is_empty() {
                emit!(
                    quiet,
                    "  \u{2713} Moved agent-browser settings from .env to config.yaml: {}",
                    moved.join(", ")
                );
            }
        }
    );

    // 52 -> 53: clarify_timeout 3600 -> 90; a value the user picked themselves is kept.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        53,
        {
            if section_value(&user, "agent", "clarify_timeout") == Some(Value::from(3600)) {
                write_config_key(
                    &mut updated,
                    "agent",
                    "clarify_timeout",
                    Some(&Value::from(90)),
                )?;
                emit!(
                    quiet,
                    "  \u{2713} Lowered agent.clarify_timeout from 3600 to 90 seconds (unanswered questions no longer hold the chat for an hour)"
                );
            }
        }
    );

    // 53 -> 54: drop a prompt_caching.cache_ttl: "5m" only when it still carries the installer
    // template's comment; a bare 5m may be the user's pin and stays.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        54,
        {
            if doc::get_path(&user, "prompt_caching.cache_ttl")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                == Some("5m")
            {
                let mut in_block = false;
                let mut seeded = false;
                for line in raw.lines() {
                    if line.starts_with("prompt_caching:") {
                        in_block = true;
                        continue;
                    }
                    if !in_block {
                        continue;
                    }
                    if !line.trim().is_empty() && !line.starts_with(' ') && !line.starts_with('\t')
                    {
                        break;
                    }
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("cache_ttl:")
                        && trimmed.contains("5m")
                        && trimmed
                            .contains("# use \"1h\" for long sessions with pauses between turns")
                    {
                        seeded = true;
                        break;
                    }
                }
                if seeded {
                    if let Some(next) = doc::unset_text(&updated, "prompt_caching.cache_ttl")
                        .context("remove prompt_caching.cache_ttl")?
                    {
                        updated = next;
                    }
                    emit!(
                        quiet,
                        "  \u{2713} Removed the template-seeded prompt_caching.cache_ttl: \"5m\". Prompt caching now follows \"auto\": the 1h tier for sessions you type into, 5m for subagents, cron and other machine-paced runs. Set cache_ttl: \"5m\" to pin the old behaviour."
                    );
                } else {
                    emit!(
                        quiet,
                        "  \u{2139} prompt_caching.cache_ttl: \"5m\" pins every session to the 5m cache tier; the default is now \"auto\" (1h for sessions you type into). Remove the line to follow it."
                    );
                }
            }
        }
    );

    // 54 -> 55: record core-era use of the Labs platforms leaving core (DingTalk/WeCom). The
    // install itself happens at startup from `_left_core_used`; this step only marks the rows.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        55,
        {
            let env = ProfileEnv::load(root);
            let disabled =
                config_string_set(doc::get_path(&user, "plugins.disabled").ok().flatten());
            let mut used =
                config_string_set(doc::get_path(&user, "_left_core_used").ok().flatten())
                    .into_iter()
                    .collect::<Vec<_>>();
            let mut added = false;
            if dingtalk_in_use(&user, &env, &disabled)
                && !used.iter().any(|name| name == "platforms/dingtalk")
            {
                used.push("platforms/dingtalk".to_owned());
                added = true;
            }
            if wecom_in_use(&user, &env, &disabled)
                && !used.iter().any(|name| name == "platforms/wecom")
            {
                used.push("platforms/wecom".to_owned());
                added = true;
            }
            if added {
                used.sort();
                updated = doc::set_text(
                    &updated,
                    "_left_core_used",
                    &Value::Array(used.into_iter().map(Value::String).collect()),
                    false,
                )
                .context("record left-core platform use")?;
                emit!(
                    quiet,
                    "  \u{2713} Recorded core-era Labs platform use for the plugin cutover."
                );
            }
        }
    );

    // 55 -> 56: move the retired default MoA Codex advisor (gpt-5.5) to its named replacement.
    step!(
        quiet,
        current,
        explicit_version,
        failed_step,
        warnings,
        user,
        updated,
        56,
        {
            if let Some(moa) = doc::get_path(&user, "moa")
                .ok()
                .flatten()
                .and_then(Value::as_object)
            {
                let mut moa = moa.clone();
                let mut moved = Vec::new();
                let mut rewrite = |slot: &mut Value, preset: &str| -> bool {
                    let Some(slot) = slot.as_object_mut() else {
                        return false;
                    };
                    let provider = slot.get("provider").and_then(Value::as_str).unwrap_or("");
                    let model = slot.get("model").and_then(Value::as_str).unwrap_or("");
                    if provider.trim().eq_ignore_ascii_case("openai-codex")
                        && model.trim() == "gpt-5.5"
                    {
                        slot.insert("model".to_owned(), Value::String("gpt-6.1-sol".to_owned()));
                        moved.push(preset.to_owned());
                        true
                    } else {
                        false
                    }
                };
                let mut changed = false;
                if let Some(presets) = moa.get_mut("presets").and_then(Value::as_object_mut) {
                    for (name, preset) in presets.iter_mut() {
                        if let Some(refs) = preset
                            .get_mut("reference_models")
                            .and_then(Value::as_array_mut)
                        {
                            for slot in refs {
                                changed |= rewrite(slot, name);
                            }
                        }
                    }
                }
                if let Some(refs) = moa
                    .get_mut("reference_models")
                    .and_then(Value::as_array_mut)
                {
                    for slot in refs {
                        changed |= rewrite(slot, "default");
                    }
                }
                if changed {
                    updated = doc::set_text(&updated, "moa", &Value::Object(moa), false)
                        .context("rewrite the retired MoA Codex advisor")?;
                    moved.sort();
                    moved.dedup();
                    emit!(
                        quiet,
                        "  \u{2713} Moved the retired MoA Codex advisor gpt-5.5 to gpt-6.1-sol in preset(s): {}.",
                        moved.join(", ")
                    );
                }
            }
        }
    );

    // Stamp only through the last successful step: a failed step leaves the version before it so
    // the next pass retries it, and an unversioned file that failed stays unversioned.
    let failed = failed_step.filter(|failed| *failed > 0);
    let stamp_to = match failed {
        None => Some(latest),
        Some(failed) if explicit_version => Some(current.max(failed - 1).min(latest)),
        Some(_) => None,
    };

    // Post-migration: disable exfiltration-shaped MCP stdio entries (config_migrations.py:869).
    // The stanza is preserved for auditability but marked disabled so the next startup will not
    // spawn it.
    if !newer
        && let Ok(parsed) = doc::parse_document(&updated)
        && let Some(servers) = doc::get_path(&parsed, "mcp_servers")
            .ok()
            .flatten()
            .and_then(Value::as_object)
    {
        let suspicious = servers
            .iter()
            .filter(|(_, entry)| entry.is_object())
            .map(|(name, entry)| {
                (
                    name.clone(),
                    hermes_tools::mcp::security::validate_mcp_server_entry(name, entry),
                )
            })
            .filter(|(_, issues)| !issues.is_empty())
            .collect::<Vec<_>>();
        for (name, issues) in suspicious {
            updated = doc::set_text(
                &updated,
                &format!("mcp_servers.{name}.enabled"),
                &Value::Bool(false),
                false,
            )
            .with_context(|| format!("disable suspicious MCP server '{name}'"))?;
            warnings.push(format!("Disabled suspicious MCP server '{name}'"));
            for issue in &issues {
                emit!(quiet, "  \u{26a0} MCP server '{name}': {issue}");
            }
            emit!(
                quiet,
                "  \u{26a0} Disabled MCP server '{name}' pending review"
            );
        }
    }

    // `_warn_invalid_platform_toolsets`: unknown toolset names silently disable tools.
    if let Ok(parsed) = doc::parse_document(&updated) {
        for warning in platform_toolset_warnings(&parsed) {
            emit!(quiet, "  \u{26a0} {warning}");
            warnings.push(warning);
        }
    }

    if let Some(stamp_to) = stamp_to
        && current < stamp_to
        && !floor_refused
    {
        emit!(quiet, "Config version: {current} \u{2192} {stamp_to}");
        updated = doc::set_text(
            &updated,
            "_config_version",
            &Value::Number(stamp_to.into()),
            false,
        )
        .context("stamp the config version")?;
    }
    // Bulk migration writes share `save_config`'s safety net: never persist leaves the managed
    // layer pins (the admin value wins on every load; keeping a stale user copy is misleading).
    match managed::strip_managed_text(&updated) {
        Ok((stripped, removed)) if !removed.is_empty() => {
            emit_err!(
                quiet,
                "Note: {} managed setting(s) were not saved (managed by your administrator): {}",
                removed.len(),
                removed.join(", ")
            );
            updated = stripped;
        }
        Ok(_) => {}
        Err(error) => warnings.push(format!("managed-scope reconciliation skipped: {error}")),
    }
    let changed = updated != raw;
    if changed {
        write_config(root, &updated)?;
    }

    if interactive {
        let mut console = crate::prompt::Console::stdio();
        let (_, required_warnings) = crate::config_interactive::prompt_required_env(
            root,
            crate::config_interactive::REQUIRED_ENV_VARS,
            &mut console,
        )?;
        warnings.extend(required_warnings);
        crate::config_interactive::offer_new_optional_env_vars(
            root,
            current,
            latest,
            &mut console,
        )?;
        let skill_warnings =
            crate::config_interactive::offer_skill_config_vars(root, &mut console)?;
        warnings.extend(skill_warnings);
    }

    emit!(quiet,);
    // New defaults are only reported; `load_config` deep-merges them at read time (config.py:1242).
    if !missing.is_empty() && failed.is_none() {
        emit!(quiet, "\u{2713} Configuration updated!");
    }
    if !warnings.is_empty() {
        emit!(quiet,);
        for warning in &warnings {
            emit!(quiet, "  \u{26a0}\u{fe0f}  {warning}");
        }
    }
    emit!(quiet,);
    if let Some(failed) = failed {
        if interactive {
            std::process::exit(1);
        }
        bail!("config migration stopped at v{failed}");
    }
    Ok(changed)
}

fn missing_config_paths(schema: &Value, user: &Value, prefix: Vec<String>) -> Vec<String> {
    let Some(schema) = schema.as_object() else {
        return Vec::new();
    };
    let user = user.as_object();
    let mut missing = Vec::new();
    for (key, value) in schema {
        // Version stamps and other bookkeeping keys are never user options.
        if key.starts_with('_') {
            continue;
        }
        // `moa.presets` is a named map: a present-but-partial user map is authoritative, so the
        // new-key probe must not union the schema's built-in preset names into it.
        if prefix.last().is_some_and(|parent| parent == "moa") && key == "presets" {
            continue;
        }
        let mut path = prefix.clone();
        path.push(key.clone());
        match user.and_then(|user| user.get(key)) {
            None => missing.push(path.join(".")),
            Some(existing) if value.is_object() && existing.is_object() => {
                missing.extend(missing_config_paths(value, existing, path));
            }
            Some(_) => {}
        }
    }
    missing
}

fn edit(root: &Path) -> Result<()> {
    let path = config_path(root);
    if !path.exists() {
        fs::create_dir_all(root)?;
        let mut starter = doc::render_value(doc::defaults(), false);
        starter.push('\n');
        write_config(root, &starter)?;
        println!("Created {}", path.display());
    }
    let editor = std::env::var("EDITOR")
        .ok()
        .or_else(|| std::env::var("VISUAL").ok())
        .or_else(|| {
            let candidates: &[&str] = if cfg!(windows) {
                &["notepad", "code", "vim", "vi", "nano"]
            } else {
                &["nano", "vim", "vi", "code", "notepad"]
            };
            candidates
                .iter()
                .find(|candidate| which(candidate))
                .map(|name| (*name).to_owned())
        })
        .context("no editor found; set $EDITOR or $VISUAL")?;
    let status = Command::new(&editor)
        .arg(&path)
        .status()
        .with_context(|| format!("run editor {editor}"))?;
    ensure!(status.success(), "editor exited with {status}");
    Ok(())
}

fn which(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

pub(crate) fn write_config(root: &Path, content: &str) -> Result<()> {
    fs::create_dir_all(root)?;
    let path = config_path(root);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile config must be a regular file"
        );
    }
    let mut staged = tempfile::NamedTempFile::new_in(root).context("stage profile config")?;
    staged
        .write_all(content.as_bytes())
        .context("write profile config")?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .context("replace profile config")?;
    Ok(())
}

pub(crate) fn set_env_value(root: &Path, key: &str, value: &str) -> Result<()> {
    hermes_config::env_file::set_env_value(root, key, value)
}

pub(crate) fn unset_env_value(root: &Path, key: &str) -> Result<bool> {
    hermes_config::env_file::remove_env_value(root, key)
}

#[cfg(test)]
fn validate_env_key(key: &str) -> Result<()> {
    hermes_config::env_file::validate_env_key(key)
}

#[cfg(test)]
fn format_env_value(key: &str, value: &str) -> String {
    hermes_config::env_file::format_env_value(key, value)
}

const PLATFORM_IDS: [&str; 36] = [
    "telegram",
    "discord",
    "slack",
    "whatsapp",
    "whatsapp_cloud",
    "signal",
    "email",
    "mattermost",
    "matrix",
    "webhook",
    "api_server",
    "sms",
    "irc",
    "teams",
    "google_chat",
    "bluebubbles",
    "line",
    "ntfy",
    "simplex",
    "photon",
    "a2a",
    "buzz",
    "raft",
    "qqbot",
    "relay",
    "feishu",
    "dingtalk",
    "wecom",
    "wecom_callback",
    "weixin",
    "yuanbao",
    "homeassistant",
    "whatsapp_cloud",
    "webhook",
    "api_server",
    "mattermost",
];

fn env_setting_can_change_a_platform(key: &str) -> bool {
    if key.contains('.') {
        return key
            .split_once('.')
            .is_some_and(|(head, _)| matches!(head, "platforms" | "gateway"));
    }
    if !is_env_setting_key(key) {
        return false;
    }
    let name = key.to_ascii_uppercase();
    if matches!(
        name.as_str(),
        "GATEWAY_ALLOW_ALL_USERS" | "GATEWAY_ALLOWED_USERS"
    ) {
        return true;
    }
    PLATFORM_IDS.iter().any(|platform| {
        let prefix = format!("{}_", platform.to_ascii_uppercase().replace('-', "_"));
        if name.starts_with(&prefix) {
            return true;
        }
        match *platform {
            "qqbot" => name.starts_with("QQ_"),
            "sms" => name.starts_with("TWILIO_"),
            "relay" => name.starts_with("GATEWAY_RELAY_"),
            _ => false,
        }
    })
}

fn print_live_gateway_note(root: &Path, key: &str) {
    if let Some(note) = config_set_live_note(root, key) {
        println!("{note}");
    }
}

fn config_set_live_note(root: &Path, key: &str) -> Option<String> {
    if !env_setting_can_change_a_platform(key) {
        return None;
    }
    let answer = query_gateway_control(
        root,
        "reconcile-platforms",
        Some(serde_json::json!({"home": root.display().to_string()})),
    )?;
    let object = answer.as_object()?;
    if object.get("reason").and_then(Value::as_str) == Some("config_unreadable") {
        let error = object
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("config could not be read");
        return Some(format!(
            "  \u{26a0} Running gateway did not apply it: {error}"
        ));
    }
    if object.get("pending").and_then(Value::as_bool) == Some(true) {
        return Some(pending_note(object));
    }
    if object.get("changed").and_then(Value::as_bool) == Some(true) {
        return Some(live_note(object));
    }
    None
}

fn json_string_list(object: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    object
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn pending_note(answer: &serde_json::Map<String, Value>) -> String {
    if answer.get("installing").and_then(Value::as_bool) == Some(true) {
        return "  Running gateway is installing the plugin this platform needs; it starts the platform when the install finishes (`hermes logs` shows the outcome)".to_owned();
    }
    let mut parts = Vec::new();
    for (verb, field) in [
        ("starting", "starting"),
        ("restarting", "restarting"),
        ("stopping", "stopping"),
    ] {
        let names = json_string_list(answer, field);
        if !names.is_empty() {
            parts.push(format!("{verb} {}", names.join(", ")));
        }
    }
    if parts.is_empty() {
        return "  Running gateway is still applying it; `hermes logs` shows the outcome"
            .to_owned();
    }
    let still = if parts.len() == 1 && parts[0].starts_with("starting") {
        "still connecting"
    } else {
        "still in progress"
    };
    format!("  Running gateway is {} ({still})", parts.join("; "))
}

fn live_note(answer: &serde_json::Map<String, Value>) -> String {
    let states = answer.get("platforms").and_then(Value::as_object);
    let reasons = answer.get("reasons").and_then(Value::as_object);
    let down = |name: &String| {
        states
            .and_then(|states| states.get(name))
            .and_then(Value::as_str)
            == Some("unavailable")
    };
    let mut down_names: Vec<String> = Vec::new();
    for field in ["started", "restarted"] {
        for name in json_string_list(answer, field) {
            if down(&name) && !down_names.contains(&name) {
                down_names.push(name);
            }
        }
    }
    let mut parts = Vec::new();
    for (verb, field) in [
        ("started", "started"),
        ("restarted", "restarted"),
        ("stopped", "stopped"),
    ] {
        let applied: Vec<String> = json_string_list(answer, field)
            .into_iter()
            .filter(|name| !down_names.contains(name))
            .collect();
        if !applied.is_empty() {
            parts.push(format!("{verb} {}", applied.join(", ")));
        }
    }
    let mut lines = Vec::new();
    if !parts.is_empty() {
        lines.push(format!(
            "  Running gateway applied it now: {}",
            parts.join("; ")
        ));
    }
    for name in down_names {
        let reason = reasons
            .and_then(|reasons| reasons.get(&name))
            .and_then(Value::as_str)
            .unwrap_or("see `hermes logs`");
        lines.push(format!(
            "  \u{26a0} Running gateway could not start {name}: {reason}"
        ));
    }
    lines.join("\n")
}

#[cfg(unix)]
fn resolve_client_gateway_socket(root: &Path) -> Option<PathBuf> {
    let direct = root.join("gateway.sock");
    if direct.exists() {
        return Some(direct);
    }
    let pointer = root.join("gateway.sock.path");
    let target = fs::read_to_string(pointer).ok()?;
    let target = target.trim();
    if !target.is_empty() && Path::new(target).exists() {
        return Some(PathBuf::from(target));
    }
    None
}

#[cfg(unix)]
fn query_gateway_control(root: &Path, verb: &str, params: Option<Value>) -> Option<Value> {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let socket = resolve_client_gateway_socket(root)?;
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .ok()?;
    let mut payload = serde_json::Map::new();
    payload.insert("verb".to_owned(), Value::String(verb.to_owned()));
    payload.insert("id".to_owned(), Value::from(1));
    payload.insert("protocol".to_owned(), Value::from(1));
    if let Some(params) = params {
        payload.insert("params".to_owned(), params);
    }
    let mut request = serde_json::to_vec(&Value::Object(payload)).ok()?;
    request.push(b'\n');
    stream.write_all(&request).ok()?;
    let mut response = Vec::new();
    let mut chunk = [0u8; 8192];
    while response.len() <= 512 * 1024 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&chunk[..read]);
                if response.contains(&b'\n') {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let line = response
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or(&response);
    if line.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(line).ok()?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    parsed
        .get("result")
        .filter(|result| result.is_object())
        .cloned()
}

#[cfg(not(unix))]
fn query_gateway_control(_root: &Path, _verb: &str, _params: Option<Value>) -> Option<Value> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_quote_when_needed() {
        assert_eq!(format_env_value("KEY", "plain"), "KEY=plain");
        assert_eq!(format_env_value("KEY", "two words"), "KEY=\"two words\"");
        assert_eq!(format_env_value("KEY", "abc #def"), "KEY=\"abc #def\"");
        assert_eq!(format_env_value("KEY", " spaced "), "KEY=\" spaced \"");
        assert_eq!(format_env_value("KEY", "a\nb"), "KEY=\"a\\nb\"");
    }

    #[test]
    fn written_env_values_read_back_unchanged() {
        for value in [
            "plain",
            "abc #def",
            "a#b",
            " spaced ",
            "a b",
            "quote\"d",
            "back\\slash",
            "a\nb",
        ] {
            let line = format_env_value("SOME_API_KEY", value);
            let parsed = ProfileEnv::parse(&format!("{line}\n"));
            assert_eq!(
                parsed.resolve("SOME_API_KEY", |_| None).as_deref(),
                Some(value),
                "{line}"
            );
        }
    }

    #[test]
    fn env_keys_are_validated_and_denylisted() {
        assert!(validate_env_key("OPENROUTER_API_KEY").is_ok());
        assert!(validate_env_key("1BAD").is_err());
        assert!(validate_env_key("bad-name").is_err());
        for denied in [
            "LD_PRELOAD",
            "DYLD_ANYTHING",
            "GIT_CONFIG_KEY_17",
            "EDITOR",
            "PYTHONPATH",
        ] {
            assert!(validate_env_key(denied).is_err(), "{denied}");
        }
        assert!(validate_env_key("HERMES_LANGFUSE_PUBLIC_KEY").is_ok());
        assert!(validate_env_key("PATH").is_err());
        assert!(validate_env_key("HERMES_HOME").is_err());
        assert!(validate_env_key("HERMES_YOLO_MODE").is_err());
    }

    #[test]
    fn missing_schema_paths_are_reported() {
        let schema = serde_json::json!({"agent": {"max_turns": 5, "other": 1}, "model": ""});
        let user = serde_json::json!({"agent": {"max_turns": 7}});
        assert_eq!(
            missing_config_paths(&schema, &user, Vec::new()),
            vec!["agent.other", "model"]
        );
    }

    #[test]
    fn secret_masking_respects_placeholders_and_raw() {
        assert_eq!(
            mask_for_display(
                "model.api_key",
                Value::String("${OPENROUTER_API_KEY}".into())
            ),
            Value::String("${OPENROUTER_API_KEY}".into())
        );
        assert_eq!(
            mask_for_display(
                "model.api_key",
                Value::String("sk-or-v1-abcdefghijklmnop".into())
            ),
            Value::String("sk-o...mnop".into())
        );
        assert_eq!(
            mask_for_display("model.default", Value::String("safe-model".into())),
            Value::String("safe-model".into())
        );
    }
}

#[cfg(test)]
mod missing_paths_tests {
    use super::*;

    #[test]
    fn bookkeeping_and_named_preset_maps_are_not_counted_as_missing() {
        let user = doc::parse_document(
            "_config_version: 56\nmoa:\n  presets:\n    mine:\n      enabled: true\n",
        )
        .unwrap();
        let missing = missing_config_paths(doc::defaults(), &user, Vec::new());
        assert!(
            !missing.iter().any(|path| path.starts_with('_')),
            "{missing:?}"
        );
        assert!(
            !missing.iter().any(|path| path.starts_with("moa.presets.")),
            "{missing:?}"
        );
        assert!(
            missing.iter().any(|path| path == "moa.default_preset"),
            "{missing:?}"
        );
    }
}

#[cfg(test)]
mod personality_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_personality_name_mirrors_neutral_and_scalar_rules() {
        assert_eq!(normalize_personality_name(None), "");
        assert_eq!(normalize_personality_name(Some(&Value::Null)), "");
        for neutral in [
            json!(""),
            json!(" none "),
            json!("DEFAULT"),
            json!("neutral"),
            json!(false),
            json!(0),
            json!(0.0),
        ] {
            assert_eq!(normalize_personality_name(Some(&neutral)), "", "{neutral}");
        }
        assert_eq!(
            normalize_personality_name(Some(&json!("  Mentor "))),
            "mentor"
        );
        assert_eq!(normalize_personality_name(Some(&json!(true))), "true");
        assert_eq!(normalize_personality_name(Some(&json!(7))), "7");
    }

    #[test]
    fn render_personality_prompt_handles_strings_lists_and_structured_entries() {
        assert_eq!(
            render_personality_prompt(&json!("  Be useful.  ")),
            "Be useful."
        );
        assert_eq!(
            render_personality_prompt(&json!(["  line one  ", "", "line two"])),
            "line one\nline two"
        );
        assert_eq!(
            render_personality_prompt(&json!({
                "system_prompt": "  Base prompt.  ",
                "tone": "warm",
                "style": "short"
            })),
            "Base prompt.\nTone: warm\nStyle: short"
        );
    }

    #[test]
    fn available_personality_catalog_overlays_root_then_agent_entries() {
        let config = json!({
            "personalities": {
                "  Concise ": {"system_prompt": "Root concise"},
                "Mentor": "Root mentor",
                "none": "ignored neutral"
            },
            "agent": {
                "personalities": {
                    "concise": {"system_prompt": "Agent concise", "tone": "calm"},
                    "Mentor": "Agent mentor"
                }
            }
        });
        let prompts = available_personality_prompts(&config);
        assert_eq!(prompts.len(), BUILTIN_PERSONALITIES.len() + 1);
        assert!(
            prompts
                .iter()
                .any(|prompt| prompt == "Agent concise\nTone: calm")
        );
        assert!(prompts.iter().any(|prompt| prompt == "Agent mentor"));
        assert!(!prompts.iter().any(|prompt| prompt == "Root mentor"));
        assert!(!prompts.iter().any(|prompt| prompt == "Root concise"));
        assert!(
            !prompts
                .iter()
                .any(|prompt| prompt.contains("ignored neutral"))
        );
    }
}
