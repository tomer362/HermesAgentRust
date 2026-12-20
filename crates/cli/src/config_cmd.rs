//! `hermes config` — view and edit the selected profile's `config.yaml` and `.env`.
//!
//! Mirrors the pinned upstream `hermes_cli/subcommands/config.py` +
//! `hermes_cli.config.config_command`: `show`, `edit`, `get`, `set`, `unset`, `path`,
//! `env-path`, `check` and `migrate`. The nested writer preserves comments and key order;
//! shapes it cannot edit safely fail closed. Migration, managed scope, env routing beyond
//! credential-shaped keys, secret references and the live-gateway notification remain
//! recorded gaps (see `PORT_SPEC/parity.md`).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::read_config;

const CONFIG: &str = "config.yaml";
const ENV: &str = ".env";
const LAUNCH_ONLY: [&str; 4] = [
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
];
/// Upstream `_ENV_VAR_NAME_DENY_PREFIXES`: families that steer execution or config injection.
const ENV_DENY_PREFIXES: [&str; 3] = ["LD_", "DYLD_", "GIT_CONFIG_"];
/// Upstream `_ENV_VAR_NAME_DENYLIST` (hermes_cli/config.py): names that influence how the next
/// subprocess executes, or Hermes runtime location and security policy. Enforced on write only.
/// `HOME`, `USER` and `LOGNAME` are kept from the port's earlier list.
const ENV_DENYLIST: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_FALLBACK_FRAMEWORK_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "PYTHONEXECUTABLE",
    "PYTHONNOUSERSITE",
    "PYTHONBREAKPOINT",
    "PYTHONCASEOK",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "CLASSPATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "GOFLAGS",
    "RUSTFLAGS",
    "PATH",
    "SHELL",
    "BROWSER",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_SHELL",
    "GIT_SSH",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "GIT_TEMPLATE_DIR",
    "GIT_DIR",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "VIMINIT",
    "EXINIT",
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_CONFIG_PATH",
    "HERMES_ENV_PATH",
    "HERMES_OPTIONAL_MCPS",
    "HERMES_YOLO_MODE",
    "HERMES_ACCEPT_HOOKS",
    "HERMES_REDACT_SECRETS",
    "HERMES_INTERACTIVE",
    "HERMES_EXEC_ASK",
    "HERMES_GATEWAY_SESSION",
    "HERMES_CRON_SESSION",
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_SESSION_KEY",
    "HERMES_SESSION_PLATFORM",
    "HOME",
    "USER",
    "LOGNAME",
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
    let merged = doc::merged_config(&read_config(root)?)?;
    let redact = !raw && redaction_enabled(&merged);
    let value = if doc::is_env_key(&key) {
        match env.resolve(&key, |name| std::env::var(name).ok()) {
            Some(value) => Value::String(value),
            None => bail!("Config key not set: {key}"),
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
    text.starts_with("${")
        && text.ends_with('}')
        && text[2..text.len() - 1]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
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
    if doc::is_env_key(&key) {
        set_env_value(root, &key, &value)?;
        println!(
            "\u{2713} Set {} in {}",
            key.to_ascii_uppercase(),
            env_path(root).display()
        );
        return Ok(());
    }

    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let (key, value) = normalize_bare_model(&key, &value, &user, force)?;
    let defaults = doc::defaults();
    let expected =
        doc::get_path(defaults, &key)?.or_else(|| doc::get_path(&user, &key).ok().flatten());
    let value = doc::coerce_set_value(&key, &value, expected)?;
    let value = guard_container_type(&key, value, expected, &user, force)?;
    let updated = doc::set_text(&raw, &key, &value, force)?;
    write_config(root, &updated)?;
    let shown = if doc::is_secret_key(&key) {
        match &value {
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
    Ok(())
}

fn normalize_bare_model(
    key: &str,
    value: &str,
    user: &Value,
    force: bool,
) -> Result<(String, String)> {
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
    let expected_kind = match expected {
        Some(Value::Array(_)) => Some("list"),
        Some(Value::Object(_)) => Some("mapping"),
        _ => match doc::get_path(user, key)? {
            Some(Value::Array(_)) => Some("list"),
            Some(Value::Object(_)) => Some("mapping"),
            _ => None,
        },
    };
    let Some(kind) = expected_kind else {
        return Ok(value);
    };
    if kind == "list" && value.is_string() {
        // The upstream scalar-as-one-item slots are not yet modeled; refuse rather than store
        // a string every list reader would ignore.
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
    if doc::is_env_key(&key) {
        if !unset_env_value(root, &key)? {
            bail!("Config key not set: {key}");
        }
        println!("\u{2713} Unset {key} from {}", env_path(root).display());
        return Ok(());
    }
    let raw = read_config(root)?;
    let updated =
        doc::unset_text(&raw, &key)?.ok_or_else(|| anyhow::anyhow!("Config key not set: {key}"))?;
    write_config(root, &updated)?;
    println!("\u{2713} Unset {key} from {}", config_path(root).display());
    Ok(())
}

fn show(root: &Path) -> Result<()> {
    let merged = doc::merged_config(&read_config(root)?)?;
    let value = |key: &str| doc::get_path(&merged, key).ok().flatten();
    let text = |key: &str| {
        value(key)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let number = |key: &str| value(key).and_then(Value::as_i64);
    let boolean = |key: &str| value(key).and_then(Value::as_bool);
    let on_off = |flag: Option<bool>| if flag.unwrap_or(false) { "on" } else { "off" };

    println!();
    println!("\u{25c6} Model");
    println!(
        "  Model:        {}",
        text("model.default").unwrap_or_else(|| "not set".to_owned())
    );
    println!("  Max turns:    {}", number("agent.max_turns").unwrap_or(0));

    println!();
    println!("\u{25c6} Display");
    println!(
        "  Reasoning:    {}",
        on_off(boolean("display.show_reasoning").or(Some(true)))
    );
    println!(
        "  Bell:         complete={}, prompt={}",
        on_off(boolean("display.bell_on_complete")),
        on_off(boolean("display.bell_on_prompt"))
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

    println!();
    println!("\u{25c6} Context Compression");
    let enabled = boolean("compression.enabled").unwrap_or(true);
    println!("  Enabled:      {}", if enabled { "yes" } else { "no" });
    if enabled {
        let threshold = value("compression.threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.50);
        println!("  Threshold:    {:.0}%", threshold * 100.0);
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
        println!(
            "  Provider:     {}",
            text("auxiliary.compression.provider").unwrap_or_else(|| "auto".to_owned())
        );
    }

    println!();
    println!("\u{25c6} Paths");
    println!("  Config:       {}", config_path(root).display());
    println!("  .env:         {}", env_path(root).display());
    Ok(())
}

fn check(root: &Path) -> Result<()> {
    println!();
    println!("\u{1f4cb} Configuration Status");
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let env = ProfileEnv::load(root);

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
                println!("    \u{25cb} {name}");
            } else {
                println!("    \u{25cb} {name} \u{2192} {tools}");
            }
        }
    }

    let missing = missing_config_paths(doc::defaults(), &user, Vec::new());
    if !missing.is_empty() {
        println!();
        println!("  {} new config option(s) available", missing.len());
        println!("    Run 'hermes config migrate' to add them");
    }
    println!();
    Ok(())
}

/// Upstream `hermes config migrate`: add missing schema keys with their defaults, stamp the
/// latest config version, and report missing environment variables. Retired-key removal,
/// per-version transformations and interactive required-key prompts remain gaps.
fn migrate(root: &Path) -> Result<()> {
    println!();
    println!("\u{1f504} Checking configuration for updates...");
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let latest = doc::get_path(doc::defaults(), "_config_version")?
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let current = doc::get_path(&user, "_config_version")?
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if current > latest {
        println!(
            "  config.yaml is at version {current}, written by a newer Hermes (this build knows up to {latest})."
        );
        println!("  No migration runs on it.");
        return Ok(());
    }

    let missing = missing_config_paths(doc::defaults(), &user, Vec::new());
    let mut updated = raw.clone();
    let mut added = 0;
    let mut warnings = Vec::new();
    for path in &missing {
        if path == "_config_version" {
            continue;
        }
        let Some(value) = doc::get_path(doc::defaults(), path)? else {
            continue;
        };
        match doc::set_text(&updated, path, value, false) {
            Ok(next) => {
                updated = next;
                added += 1;
            }
            Err(error) => warnings.push(format!("{path}: {error}")),
        }
    }
    let version = Value::Number(latest.into());
    updated = doc::set_text(&updated, "_config_version", &version, false)
        .context("stamp the config version")?;

    if added == 0 && current >= latest {
        println!("  \u{2713} Configuration is up to date!");
        println!();
        return Ok(());
    }
    if current < latest {
        println!("  Config version: {current} \u{2192} {latest}");
    }
    if added > 0 {
        println!("\n  {added} new config option(s) were added with defaults");
    }
    write_config(root, &updated)?;
    println!();
    println!("  \u{2713} Configuration updated!");
    for warning in &warnings {
        println!("  \u{26a0}\u{fe0f}  {warning}");
    }

    let env = ProfileEnv::load(root);
    let optional = doc::optional_env()
        .as_object()
        .context("generated optional env catalog must be a mapping")?;
    let missing_env: Vec<&String> = optional
        .keys()
        .filter(|name| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_none_or(|value| value.trim().is_empty())
        })
        .collect();
    if !missing_env.is_empty() {
        println!(
            "\n  \u{2139}\u{fe0f}  {} optional API key(s) not configured:",
            missing_env.len()
        );
        for name in missing_env.iter().take(12) {
            println!("     \u{2022} {name}");
        }
        if missing_env.len() > 12 {
            println!("     \u{2022} \u{2026} and {} more", missing_env.len() - 12);
        }
    }
    println!();
    Ok(())
}

fn missing_config_paths(schema: &Value, user: &Value, prefix: Vec<String>) -> Vec<String> {
    let Some(schema) = schema.as_object() else {
        return Vec::new();
    };
    let user = user.as_object();
    let mut missing = Vec::new();
    for (key, value) in schema {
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
        write_config(root, "")?;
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
    let key = key.to_ascii_uppercase();
    validate_env_key(&key)?;
    let mut lines: Vec<String> = fs::read_to_string(env_path(root))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let assignment = format_env_value(&key, value);
    let mut found = false;
    for line in &mut lines {
        let trimmed = line.trim_start();
        let (prefix, body) = if let Some(rest) = trimmed.strip_prefix("export ") {
            ("export ", rest)
        } else {
            ("", trimmed)
        };
        if body
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
        {
            *line = format!("{prefix}{assignment}");
            found = true;
            break;
        }
    }
    if !found {
        lines.push(assignment);
    }
    write_env(root, &lines.join("\n"))
}

pub(crate) fn unset_env_value(root: &Path, key: &str) -> Result<bool> {
    let key = key.to_ascii_uppercase();
    validate_env_key(&key)?;
    let path = env_path(root);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("read profile .env"),
    };
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let before = lines.len();
    lines.retain(|line| {
        let trimmed = line.trim_start();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        !body
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
    });
    if lines.len() == before {
        return Ok(false);
    }
    write_env(root, &lines.join("\n"))?;
    Ok(true)
}

fn validate_env_key(key: &str) -> Result<()> {
    ensure!(
        key.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
            && key
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_'),
        "invalid environment key {key:?}"
    );
    ensure!(
        !LAUNCH_ONLY.contains(&key)
            && !ENV_DENYLIST.contains(&key)
            && !ENV_DENY_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix)),
        "refusing to write {key}: it is launch-only or on the writer denylist (names that \
         influence subprocess execution or Hermes runtime location and security policy); \
         edit the profile .env directly if you really need it"
    );
    Ok(())
}

fn format_env_value(key: &str, value: &str) -> String {
    // An unquoted ` #` starts a dotenv comment, so values carrying `#` are quoted too.
    if value.contains(['\n', '\r', '"', '\'', '#']) || value.trim() != value {
        format!(
            "{key}={}",
            serde_json::to_string(value).expect("string serializes")
        )
    } else {
        format!("{key}={value}")
    }
}

fn write_env(root: &Path, content: &str) -> Result<()> {
    fs::create_dir_all(root)?;
    let path = env_path(root);
    let mut updated = content.to_owned();
    if !updated.is_empty() {
        updated.push('\n');
    }
    let mut staged = tempfile::NamedTempFile::new_in(root).context("stage profile .env")?;
    staged
        .write_all(updated.as_bytes())
        .context("write profile .env")?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .context("replace profile .env")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_quote_when_needed() {
        assert_eq!(format_env_value("KEY", "plain"), "KEY=plain");
        assert_eq!(format_env_value("KEY", "two words"), "KEY=two words");
        assert_eq!(format_env_value("KEY", " spaced "), "KEY=\" spaced \"");
        assert_eq!(format_env_value("KEY", "a\nb"), "KEY=\"a\\nb\"");
        assert_eq!(format_env_value("KEY", "abc #def"), "KEY=\"abc #def\"");
    }

    #[test]
    fn written_env_values_read_back_unchanged() {
        for value in [
            "plain",
            "abc #def",
            "a#b",
            " spaced ",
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
        assert!(validate_env_key("path").is_err());
        assert!(validate_env_key("PATH").is_err());
        assert!(validate_env_key("HERMES_HOME").is_err());
        assert!(validate_env_key("HERMES_YOLO_MODE").is_err());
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
