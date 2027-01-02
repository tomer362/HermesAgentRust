//! `hermes plugins` — list, inspect, enable/disable, install/update, catalog, doctor and pack
//! commands for plugins discovered under the profile's `plugins/` directory.
//!
//! Mirrors the pinned upstream `hermes_cli/plugins_cmd.py` discovery (`_discover_all_plugins`,
//! `_scan_level`, `_plugin_status`) and `plugins_cmd_listing.py` presentation. Package install
//! and update mechanics live in `plugin_install` / `plugin_store` / `plugin_git`, catalog loading
//! in `plugin_catalog`, update checks/provenance in `plugin_updates`, packs in `plugin_packs`,
//! validation in `plugin_validate` and doctor diagnostics in `plugin_doctor`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, SecondsFormat};
use hermes_config::document as doc;
use serde_json::Value;

use crate::plugin_store::{
    manifest_file, read_manifest_value as read_manifest, read_record, update_install_metadata,
};
use crate::profiles::read_config;

const SKIP_AT_ROOT: [&str; 5] = [
    "memory",
    "context_engine",
    "computer_use",
    "model-providers",
    "config_backends",
];

#[derive(Clone, Debug)]
struct PluginEntry {
    name: String,
    version: String,
    description: String,
    source: String,
    dir: PathBuf,
    key: String,
    manifest: Value,
}

fn manifest_info(dir: &Path, prefix: &str) -> Option<(String, String, String, String, Value)> {
    let manifest = read_manifest(dir);
    manifest_file(dir)?;
    let fallback = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&fallback)
        .to_owned();
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let description = manifest
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let key = if prefix.is_empty() {
        name.clone()
    } else {
        format!("{prefix}/{fallback}")
    };
    Some((name, version, description, key, manifest))
}

fn scan_level_source(
    base: &Path,
    skip: &[&str],
    prefix: &str,
    depth: usize,
    source_override: Option<&str>,
    seen: &mut Vec<PluginEntry>,
) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for dir in children {
        if !dir.is_dir() {
            continue;
        }
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if hermes_tools::plugins::is_skipped_plugin_dir(dir_name) {
            continue;
        }
        if depth == 0 && skip.contains(&dir_name) {
            continue;
        }
        let Some((name, version, description, key, manifest)) = manifest_info(&dir, prefix) else {
            if depth == 0 {
                scan_level_source(&dir, &[], dir_name, 1, source_override, seen);
            }
            continue;
        };
        let source = if let Some(override_source) = source_override {
            override_source.to_owned()
        } else if dir.join(".git").exists() {
            "git".to_owned()
        } else {
            "user".to_owned()
        };
        seen.push(PluginEntry {
            name,
            version,
            description,
            source,
            dir: dir.clone(),
            key,
            manifest,
        });
    }
}

fn scan_level(base: &Path, skip: &[&str], prefix: &str, depth: usize, seen: &mut Vec<PluginEntry>) {
    scan_level_source(base, skip, prefix, depth, None, seen);
}

fn discover(root: &Path) -> Vec<PluginEntry> {
    let mut seen = Vec::new();
    scan_level(&root.join("plugins"), &SKIP_AT_ROOT, "", 0, &mut seen);
    let options = hermes_tools::plugins::PluginDiscoveryOptions::from_env();
    if (options.include_project || options.project_dir.is_some())
        && let Some(project_dir) = options.project_dir.as_ref()
        && project_dir != &root.join("plugins")
    {
        let mut project = Vec::new();
        scan_level_source(project_dir, &[], "", 0, Some("project"), &mut project);
        if !project.is_empty() {
            // Later sources win on key collision: project > user.
            let project_keys: BTreeSet<String> = project
                .iter()
                .flat_map(|entry| {
                    let mut names = vec![entry.key.clone(), entry.name.clone()];
                    if let Some(leaf) = entry.key.rsplit('/').next() {
                        names.push(leaf.to_owned());
                    }
                    names
                })
                .collect();
            seen.retain(|entry| {
                !project_keys.contains(&entry.key) && !project_keys.contains(&entry.name)
            });
            seen.extend(project);
        }
    }
    let (entrypoints, _) =
        hermes_tools::plugins::discover_entrypoint_manifests(&options.entry_point_paths);
    for manifest in entrypoints {
        if seen
            .iter()
            .any(|entry| entry.key == manifest.key || entry.name == manifest.name)
        {
            continue;
        }
        let raw = serde_json::json!({
            "name": manifest.name,
            "version": manifest.version,
            "description": manifest.description,
            "source": "entrypoint",
            "kind": manifest.kind,
            "capabilities": manifest.capabilities,
            "provides_tools": manifest.provides_tools,
            "provides_hooks": manifest.provides_hooks,
            "requires_env": manifest.requires_env,
            "entrypoint": manifest.entrypoint,
            "distribution": manifest.distribution,
        });
        seen.push(PluginEntry {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            source: "entrypoint".to_owned(),
            dir: manifest.dir.clone(),
            key: manifest.key.clone(),
            manifest: raw,
        });
    }
    seen
}

fn config_string_set(value: Option<&Value>) -> BTreeSet<String> {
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
        _ => BTreeSet::new(),
    }
}

fn enabled_set(config: &Value) -> BTreeSet<String> {
    config_string_set(doc::get_path(config, "plugins.enabled").ok().flatten())
}

fn disabled_set(config: &Value) -> BTreeSet<String> {
    config_string_set(doc::get_path(config, "plugins.disabled").ok().flatten())
}

fn identity(entry: &PluginEntry) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert(entry.key.clone());
    names.insert(entry.name.clone());
    if let Some(leaf) = entry.key.rsplit('/').next()
        && !leaf.is_empty()
    {
        names.insert(leaf.to_owned());
    }
    names
}

fn status(
    entry: &PluginEntry,
    enabled: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
) -> &'static str {
    let names = identity(entry);
    if names.iter().any(|name| disabled.contains(name)) {
        "disabled"
    } else if names.iter().any(|name| enabled.contains(name)) {
        "enabled"
    } else {
        "not enabled"
    }
}

fn resolve<'a>(entries: &'a [PluginEntry], name: &str) -> Option<&'a PluginEntry> {
    entries
        .iter()
        .find(|entry| entry.key == name || entry.name == name)
        .or_else(|| {
            let leaf_matches = entries
                .iter()
                .filter(|entry| entry.key.rsplit('/').next() == Some(name))
                .collect::<Vec<_>>();
            (leaf_matches.len() == 1).then(|| leaf_matches[0])
        })
}

fn read_config_value(root: &Path) -> Result<Value> {
    let text = read_config(root)?;
    if text.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    doc::parse_document(&text)
}

fn save_selection(
    root: &Path,
    enabled: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
) -> Result<()> {
    let text = read_config(root)?;
    let mut text = if text.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        text
    };
    if text.trim() == "{}" {
        text = String::new();
    }
    let enabled = Value::Array(
        enabled
            .iter()
            .map(|name| Value::String(name.clone()))
            .collect(),
    );
    let disabled = Value::Array(
        disabled
            .iter()
            .map(|name| Value::String(name.clone()))
            .collect(),
    );
    text = doc::set_text(&text, "plugins.enabled", &enabled, false)
        .context("write plugins.enabled")?;
    text = doc::set_text(&text, "plugins.disabled", &disabled, false)
        .context("write plugins.disabled")?;
    fs::write(root.join("config.yaml"), text).context("write config.yaml")?;
    Ok(())
}

pub(crate) fn list(
    root: &Path,
    enabled_only: bool,
    user_only: bool,
    plain: bool,
    json: bool,
) -> Result<()> {
    let entries = discover(root);
    if entries.is_empty() {
        println!("No plugins installed.");
        println!("Install with: hermes plugins install owner/repo");
        return Ok(());
    }
    let config = read_config_value(root)?;
    let enabled = enabled_set(&config);
    let disabled = disabled_set(&config);
    let mut entries = entries;
    if user_only {
        entries.retain(|entry| entry.source != "bundled");
    }
    if enabled_only {
        entries.retain(|entry| status(entry, &enabled, &disabled) == "enabled");
    }
    if entries.is_empty() {
        println!("No plugins matched the selected filters.");
        return Ok(());
    }
    if json {
        let rows = entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "status": status(entry, &enabled, &disabled),
                    "version": entry.version,
                    "description": entry.description,
                    "source": entry.source,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if plain {
        for entry in &entries {
            println!(
                "{:12} {:8} {:8} {}",
                status(entry, &enabled, &disabled),
                entry.source,
                entry.version,
                entry.name
            );
        }
        return Ok(());
    }
    println!();
    println!("Plugins:");
    for entry in &entries {
        let state = status(entry, &enabled, &disabled);
        let glyph = match state {
            "enabled" => "\u{2713}",
            "disabled" => "\u{2717}",
            _ => "\u{25cb}",
        };
        let version = if entry.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", entry.version)
        };
        let label = if state == "enabled" {
            String::new()
        } else {
            format!(" [{state}]")
        };
        println!(
            "  {glyph} {}{version}{label} \u{2014} {} ({})",
            entry.name, entry.description, entry.source
        );
    }
    println!();
    println!("Enable/disable: hermes plugins enable/disable <name>");
    println!("Plugins are opt-in by default — only 'enabled' plugins load.");
    Ok(())
}

/// Print `message` and exit 1, as upstream's `_fail` (rich markup is plain without a terminal).
fn fail(message: &str) -> ! {
    println!("{message}");
    std::process::exit(1);
}

/// `No plugin named ...` with the exact-name rule and the commands that resolve it.
fn unknown_plugin_message(name: &str, downloaded_only: bool) -> String {
    let scope = if downloaded_only {
        " This command only works on downloaded plugins; bundled ones can only be enabled or disabled."
    } else {
        " Bundled plugins can only be enabled or disabled."
    };
    format!(
        "No plugin named '{name}'. Run `hermes plugins list` to see the exact names (nested plugins use their full key, e.g. web/firecrawl).{scope} To add one: `hermes plugins install <owner/repo>`."
    )
}

fn not_found(name: &str) -> ! {
    fail(&format!(
        "Plugin '{name}' not found.\nList installed plugins: hermes plugins list"
    ))
}

pub(crate) fn show(root: &Path, name: &str) -> Result<()> {
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        if crate::plugin_catalog::find_catalog_entry(root, name).is_some() {
            return crate::plugin_catalog::info(root, name);
        }
        not_found(name);
    };
    let config = read_config_value(root)?;
    let enabled = enabled_set(&config);
    let disabled = disabled_set(&config);
    println!();
    println!("{}", entry.name);
    if !entry.description.is_empty() {
        println!("{}", entry.description);
    }
    println!("Status: {}", status(entry, &enabled, &disabled));
    println!("Source: {}", entry.source);
    println!("Key: {}", entry.key);
    if entry.source != "entrypoint" && entry.dir.is_dir() {
        let isolation_host = doc::get_path(&config, "plugins.isolation")
            .ok()
            .flatten()
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("host"));
        let audit = hermes_tools::plugins::audit_plugin_dir(&entry.dir, Some(&entry.manifest));
        let runs_in = if isolation_host && audit.host_ready {
            "plugin host"
        } else if isolation_host {
            "refused (plugins.isolation: host)"
        } else {
            "Hermes process"
        };
        println!("Runs in: {runs_in} \u{2014} {}", audit.summary());
    }
    let emits = entry
        .manifest
        .get("emits")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "(none)".to_owned());
    let listens = entry
        .manifest
        .get("listens")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "(none)".to_owned());
    println!("Emits: {emits}");
    println!("Listens: {listens}");
    if let Some(schema) = entry
        .manifest
        .get("config_schema")
        .and_then(Value::as_object)
        .filter(|schema| !schema.is_empty())
    {
        println!(
            "Settings: {} \u{2014} edit with `hermes plugins config {}`",
            schema.len(),
            entry.name
        );
    }
    println!();
    Ok(())
}

fn upper_env_name(plugin_key: &str, setting: &str) -> String {
    let raw = format!("{plugin_key}_{setting}").to_uppercase();
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_owned()
}

fn env_is_secret(name: &str, spec: Option<&Value>) -> bool {
    if spec
        .and_then(|spec| spec.get("password"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let upper = name.to_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD"]
        .iter()
        .any(|marker| upper.contains(marker))
}

fn display_setting(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "not set".to_owned(),
        Some(Value::String(text)) if text.is_empty() => "not set".to_owned(),
        Some(Value::Bool(true)) => "on".to_owned(),
        Some(Value::Bool(false)) => "off".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn config(root: &Path, name: &str) -> Result<()> {
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        not_found(name);
    };
    let config = read_config_value(root)?;
    let schema = entry
        .manifest
        .get("config_schema")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings = doc::get_path(&config, &format!("plugins.entries.{}.settings", entry.key))
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let env = hermes_config::credentials::ProfileEnv::load(root);
    let mut fields = Vec::new();
    for (key, spec) in &schema {
        let kind = spec
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("str")
            .to_lowercase();
        let secret = spec.get("secret").and_then(Value::as_bool) == Some(true) || kind == "secret";
        let label = spec
            .get("label")
            .and_then(Value::as_str)
            .or_else(|| spec.get("title").and_then(Value::as_str))
            .unwrap_or(key)
            .to_owned();
        let description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let required = spec.get("required").and_then(Value::as_bool) == Some(true);
        if secret {
            let env_name = spec
                .get("env")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|env| !env.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| upper_env_name(&entry.key, key));
            let has_value = env
                .resolve(&env_name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty());
            fields.push((
                label,
                if has_value { "set" } else { "not set" }.to_owned(),
                required,
                format!(".env {env_name}"),
                description,
            ));
        } else {
            let value = settings.get(key).or_else(|| spec.get("default")).cloned();
            fields.push((
                label,
                display_setting(value.as_ref()),
                required,
                format!("plugins.entries.{}.settings.{key}", entry.key),
                description,
            ));
        }
    }
    let declared_env = fields
        .iter()
        .filter_map(|(_, _, _, where_, _)| where_.strip_prefix(".env ").map(str::to_owned))
        .collect::<BTreeSet<_>>();
    if let Some(requires) = entry.manifest.get("requires_env").and_then(Value::as_array) {
        for item in requires {
            let (env_name, spec) = match item {
                Value::String(name) => (name.trim().to_owned(), None),
                Value::Object(spec) => (
                    spec.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    Some(item),
                ),
                _ => continue,
            };
            if env_name.is_empty() || declared_env.contains(&env_name) {
                continue;
            }
            let has_value = env
                .resolve(&env_name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty());
            let masked = env_is_secret(&env_name, spec);
            let description = spec
                .and_then(|spec| spec.get("description"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let display = if masked {
                if has_value { "set" } else { "not set" }.to_owned()
            } else if has_value {
                env.resolve(&env_name, |name| std::env::var(name).ok())
                    .unwrap_or_default()
            } else {
                "not set".to_owned()
            };
            fields.push((
                env_name.clone(),
                display,
                false,
                format!(".env {env_name}"),
                description,
            ));
        }
    }
    if fields.is_empty() {
        println!("{name} has no settings to configure. Its README describes any setup it needs.");
        return Ok(());
    }
    println!("{} settings:", entry.name);
    for (label, value, required, where_, description) in fields {
        let flag = if required { "  (required)" } else { "" };
        println!("  {label}: {value}{flag}");
        println!(
            "    {where_}{}",
            if description.is_empty() {
                String::new()
            } else {
                format!(" \u{2014} {description}")
            }
        );
    }
    println!("Run `hermes plugins config {name}` in a terminal to change them.");
    Ok(())
}

fn format_hours(hours: f64) -> String {
    if hours.fract() == 0.0 {
        format!("{}", hours as i64)
    } else {
        let mut text = format!("{hours}");
        while text.contains('.') && text.ends_with('0') {
            text.pop();
        }
        text
    }
}

fn write_config(root: &Path, text: &str) -> Result<()> {
    fs::write(root.join("config.yaml"), text).context("write config.yaml")?;
    Ok(())
}

pub(crate) fn auto_update(root: &Path, state: Option<&str>) -> Result<()> {
    let state = match state {
        Some(state) => crate::plugin_cadence::set_auto_update(root, state == "on")?,
        None => crate::plugin_cadence::auto_update_state(root),
    };
    println!(
        "Plugin auto-update: {} (gateway check every {}h; updates load in new sessions)",
        if state.auto_apply { "on" } else { "off" },
        format_hours(state.check_hours)
    );
    Ok(())
}

/// Plain-text lines for the interactive `/plugins` quick glance.
pub(crate) fn slash_lines(root: &Path) -> Vec<String> {
    let entries = discover(root);
    if entries.is_empty() {
        return vec![
            "No plugins installed.".to_owned(),
            "  Install one: hermes plugins install <owner/repo>".to_owned(),
        ];
    }
    let config = read_config_value(root).unwrap_or_else(|_| Value::Object(Default::default()));
    let enabled = enabled_set(&config);
    let disabled = disabled_set(&config);
    let mut sorted = entries;
    sorted.sort_by(|left, right| left.key.cmp(&right.key));
    let mut lines = vec![format!("User plugins ({}):", sorted.len())];
    for entry in &sorted {
        let state = status(entry, &enabled, &disabled);
        let glyph = match state {
            "enabled" => "\u{2713}",
            "disabled" => "\u{2717}",
            _ => "\u{25cb}",
        };
        let version = if entry.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", entry.version)
        };
        lines.push(format!(
            "  {glyph} {} ({state}){version} \u{2014} {}",
            entry.name, entry.source
        ));
    }
    lines.push("  Full list: hermes plugins list".to_owned());
    lines
}

const CAPABILITIES: [(&str, &[&str]); 10] = [
    ("tools.override", &["allow_tool_override"]),
    ("llm.provider_override", &["llm", "allow_provider_override"]),
    ("llm.model_override", &["llm", "allow_model_override"]),
    ("llm.agent_id_override", &["llm", "allow_agent_id_override"]),
    ("llm.profile_override", &["llm", "allow_profile_override"]),
    ("llm.task_override", &["llm", "allow_task_override"]),
    ("llm.side_question", &[]),
    ("llm.session_fork", &[]),
    ("conversation.cards", &[]),
    ("gateway.platform_actions", &["allow_platform_actions"]),
];

pub(crate) fn capability_legacy_path(capability: &str) -> Option<&'static [&'static str]> {
    CAPABILITIES
        .iter()
        .find(|(id, _)| *id == capability)
        .map(|(_, path)| *path)
}

fn declared_capabilities(manifest: &Value) -> Vec<String> {
    let mut declared = manifest
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty() && capability_legacy_path(item).is_some())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    declared.sort();
    declared.dedup();
    declared
}

fn granted_capabilities(config: &Value, key: &str) -> Vec<String> {
    let mut granted = config_string_set(
        doc::get_path(
            config,
            &format!("plugins.entries.{key}.granted_capabilities"),
        )
        .ok()
        .flatten(),
    )
    .into_iter()
    .filter(|capability| capability_legacy_path(capability).is_some())
    .collect::<Vec<_>>();
    granted.sort();
    granted
}

fn legacy_capability_granted(config: &Value, key: &str, path: &[&str]) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut value = doc::get_path(config, &format!("plugins.entries.{key}"))
        .ok()
        .flatten()
        .cloned();
    for part in path {
        value = value
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|mapping| mapping.get(*part))
            .cloned();
    }
    value.is_some_and(|value| match value {
        Value::Bool(value) => value,
        Value::String(text) => !text.trim().is_empty(),
        _ => false,
    })
}

pub(crate) fn capabilities(root: &Path, name: Option<&str>) -> Result<()> {
    let entries = discover(root);
    let config = read_config_value(root)?;
    let target = match name {
        Some(name) => {
            let Some(entry) = resolve(&entries, name) else {
                bail!("Plugin '{name}' not found");
            };
            Some(entry)
        }
        None => None,
    };
    let mut rows = Vec::new();
    for entry in &entries {
        if target.is_some_and(|target| target.key != entry.key) {
            continue;
        }
        let declared = declared_capabilities(&entry.manifest);
        let granted = granted_capabilities(&config, &entry.key);
        let effective = CAPABILITIES
            .iter()
            .filter(|(capability, path)| {
                granted.iter().any(|granted| granted == *capability)
                    || legacy_capability_granted(&config, &entry.key, path)
            })
            .map(|(capability, _)| (*capability).to_owned())
            .collect::<Vec<_>>();
        if declared.is_empty() && effective.is_empty() && target.is_none() {
            continue;
        }
        rows.push((entry, declared, granted, effective));
    }
    if rows.is_empty() {
        if target.is_some() {
            bail!("Plugin '{}' not found", name.unwrap_or_default());
        }
        println!("No plugins declare or hold capabilities.");
        return Ok(());
    }
    rows.sort_by(|a, b| a.0.key.cmp(&b.0.key));
    for (entry, declared, granted, effective) in rows {
        println!("{} ({})", entry.key, entry.source);
        if declared.is_empty() {
            println!("  declared: (none)");
        }
        for capability in &declared {
            let mark = if !effective.contains(capability) {
                "not granted"
            } else if granted.contains(capability) {
                "granted"
            } else {
                "granted (via legacy allow_* key \u{2014} deprecated)"
            };
            println!("  {capability}: {mark}");
        }
        for capability in &effective {
            if !declared.contains(capability) {
                println!("  {capability}: granted (not declared in manifest)");
            }
        }
    }
    Ok(())
}

fn forget_plugin_config(root: &Path, entry: &PluginEntry) -> Result<bool> {
    let text = read_config(root)?;
    if text.trim().is_empty() {
        return Ok(false);
    }
    let mut text = text;
    let mut changed = false;
    if let Some(next) = doc::unset_text(&text, &format!("plugins.entries.{}", entry.key))? {
        text = next;
        changed = true;
    }
    let config = doc::parse_document(&text)?;
    let mut enabled = enabled_set(&config);
    let mut disabled = disabled_set(&config);
    let names = identity(entry);
    let before_enabled = enabled.clone();
    let before_disabled = disabled.clone();
    for name in &names {
        enabled.remove(name);
        disabled.remove(name);
    }
    if enabled != before_enabled {
        text = doc::set_text(
            &text,
            "plugins.enabled",
            &Value::Array(
                enabled
                    .iter()
                    .map(|name| Value::String(name.clone()))
                    .collect(),
            ),
            false,
        )
        .context("write plugins.enabled")?;
        changed = true;
    }
    if disabled != before_disabled {
        text = doc::set_text(
            &text,
            "plugins.disabled",
            &Value::Array(
                disabled
                    .iter()
                    .map(|name| Value::String(name.clone()))
                    .collect(),
            ),
            false,
        )
        .context("write plugins.disabled")?;
        changed = true;
    }
    if changed {
        write_config(root, &text)?;
    }
    Ok(changed)
}

pub(crate) fn remove(root: &Path, name: &str) -> Result<()> {
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        fail(&unknown_plugin_message(name, true));
    };
    if entry.source == "entrypoint" {
        bail!(
            "Plugin '{}' is a pip entry-point plugin; update or uninstall its Python distribution with pip.",
            entry.name
        );
    }
    let plugins_dir = root.join("plugins");
    let link = plugins_dir.join(name.trim_matches('/'));
    if link.parent() == Some(plugins_dir.as_path()) && link.is_symlink() {
        fs::remove_file(&link).context("remove the plugin link")?;
    } else {
        fs::remove_dir_all(&entry.dir)
            .with_context(|| format!("remove {}", entry.dir.display()))?;
    }
    if let Err(error) = crate::plugin_pm::cleanup_removed_plugin(root, &entry.name) {
        eprintln!(
            "warning: could not remove PM packages for '{}': {error:#}",
            entry.name
        );
    }
    let record_key = entry
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&entry.key)
        .to_owned();
    if let Err(error) = update_install_metadata(root, &record_key, None) {
        eprintln!("warning: could not update plugin install metadata: {error:#}");
    }
    forget_plugin_config(root, entry)?;
    println!();
    println!(
        "\u{2717} Plugin {} removed from {}",
        name,
        plugins_dir.display()
    );
    println!();
    Ok(())
}

fn idle_state_files(root: &Path, plugin: Option<&str>) -> Vec<(PathBuf, Value)> {
    let mut rows = Vec::new();
    let Ok(entries) = fs::read_dir(root.join("plugin-data")) else {
        return rows;
    };
    let mut plugin_dirs = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    plugin_dirs.sort();
    for plugin_dir in plugin_dirs {
        let tasks_dir = plugin_dir.join("idle-tasks");
        let Ok(tasks) = fs::read_dir(&tasks_dir) else {
            continue;
        };
        let mut files = tasks
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        files.sort();
        let plugin_name = plugin_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        for file in files {
            let mut state = fs::read_to_string(&file)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            state
                .entry("plugin".to_owned())
                .or_insert_with(|| Value::String(plugin_name.clone()));
            state.entry("task".to_owned()).or_insert_with(|| {
                Value::String(
                    file.file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_owned(),
                )
            });
            state
                .entry("paused".to_owned())
                .or_insert(Value::Bool(false));
            state
                .entry("run_count".to_owned())
                .or_insert(Value::from(0));
            state.entry("last_run_at".to_owned()).or_insert(Value::Null);
            state.entry("last_status".to_owned()).or_insert(Value::Null);
            state
                .entry("last_summary".to_owned())
                .or_insert(Value::Null);
            state.entry("last_error".to_owned()).or_insert(Value::Null);
            state
                .entry("interval_hours".to_owned())
                .or_insert(Value::Null);
            let state = Value::Object(state);
            if plugin
                .is_none_or(|plugin| state.get("plugin").and_then(Value::as_str) == Some(plugin))
            {
                rows.push((file, state));
            }
        }
    }
    rows
}

fn next_idle_due(state: &Value) -> Option<String> {
    let last = state.get("last_run_at").and_then(Value::as_str)?;
    let interval = state.get("interval_hours").and_then(Value::as_f64)?;
    if !interval.is_finite() {
        return None;
    }
    let seconds = interval * 3600.0;
    if let Ok(last) = DateTime::parse_from_rfc3339(last) {
        return Some(
            (last + chrono::Duration::milliseconds((seconds * 1000.0) as i64))
                .to_rfc3339_opts(SecondsFormat::Secs, false),
        );
    }
    NaiveDateTime::parse_from_str(last, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|last| {
            (last + chrono::Duration::milliseconds((seconds * 1000.0) as i64))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string()
        })
}

pub(crate) fn idle_tasks(
    root: &Path,
    plugin: Option<&str>,
    pause: Option<&str>,
    resume: Option<&str>,
) -> Result<()> {
    if let Some(target) = pause.or(resume) {
        let Some(plugin) = plugin else {
            bail!("hermes plugins idle-tasks: name the plugin to pause or resume a task");
        };
        let Some((path, state)) = idle_state_files(root, Some(plugin))
            .into_iter()
            .find(|(_, state)| state.get("task").and_then(Value::as_str) == Some(target))
        else {
            bail!(
                "No idle task '{target}' of plugin '{plugin}' has run or been seeded in this profile"
            );
        };
        let mut state = state;
        let paused = pause.is_some();
        if let Some(mapping) = state.as_object_mut() {
            mapping.insert("paused".to_owned(), Value::Bool(paused));
        }
        fs::write(&path, serde_json::to_string_pretty(&state)?)
            .with_context(|| format!("write {}", path.display()))?;
        println!(
            "{plugin}:{target} {}",
            if paused { "paused" } else { "resumed" }
        );
        return Ok(());
    }
    let rows = idle_state_files(root, plugin);
    if rows.is_empty() {
        println!("No plugin idle tasks have been seeded in this profile.");
        return Ok(());
    }
    for (_, state) in rows {
        let plugin = state
            .get("plugin")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let task = state
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let paused = state
            .get("paused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let status = if paused {
            "paused".to_owned()
        } else {
            state
                .get("last_status")
                .and_then(Value::as_str)
                .filter(|status| !status.is_empty())
                .unwrap_or("seeded")
                .to_owned()
        };
        let runs = state.get("run_count").and_then(Value::as_i64).unwrap_or(0);
        let last = state
            .get("last_run_at")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let next = next_idle_due(&state).unwrap_or_else(|| "-".to_owned());
        println!("{plugin}:{task}  {status}  runs={runs}  last={last}  next={next}");
        if let Some(detail) = state
            .get("last_error")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                state
                    .get("last_summary")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            })
        {
            println!("    {detail}");
        }
    }
    Ok(())
}

pub(crate) fn validate(path: &str, json: bool) -> Result<bool> {
    crate::plugin_validate::validate(path, json)
}

pub(crate) fn pack_show(root: &Path, source: &str) -> Result<()> {
    crate::plugin_packs::pack_show(root, source)
}

pub(crate) fn pack_export(root: &Path, enabled_only: bool, name: &str) -> Result<()> {
    crate::plugin_packs::pack_export(root, enabled_only, name)
}

pub(crate) fn pack_install(root: &Path, source: &str, force: bool, yes: bool) -> Result<bool> {
    crate::plugin_packs::pack_install(root, source, force, yes)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn install(
    root: &Path,
    identifier: &str,
    force: bool,
    reference: Option<&str>,
    allow_removed: bool,
    enable: Option<bool>,
    no_deps: bool,
    yes_deps: bool,
    yes_node: bool,
) -> Result<()> {
    let options = crate::plugin_install::InstallOptions {
        force,
        reference,
        allow_removed,
        enable,
        no_deps,
        yes_deps,
        yes_node,
        quiet: false,
        catalog_hint: None,
    };
    crate::plugin_install::install(root, identifier, options)?;
    Ok(())
}

pub(crate) fn update(
    root: &Path,
    name: Option<&str>,
    yes: bool,
    force: bool,
    yes_deps: bool,
    yes_node: bool,
) -> Result<bool> {
    if let Some(name) = name {
        if yes {
            bail!("--yes only applies to `hermes plugins update` with no name.");
        }
        let entries = discover(root);
        if let Some(entry) = resolve(&entries, name)
            && entry.source == "entrypoint"
        {
            bail!(
                "hermes plugins update for pip entry-point plugin '{}' is not ported yet; update the Python distribution with pip.",
                entry.name
            );
        }
        crate::plugin_install::update_named_with_deps(
            root,
            name,
            force,
            crate::plugin_install::is_tty(),
            yes_deps,
            yes_node,
        )
    } else {
        if force {
            bail!("--force applies to one named plugin: `hermes plugins update <name> --force`.");
        }
        crate::plugin_updates::update_all(root, yes, yes_deps, yes_node)
    }
}

pub(crate) fn check_updates(root: &Path, json: bool) -> Result<()> {
    crate::plugin_updates::check_updates(root, json)
}

pub(crate) fn adopt(root: &Path, name: &str) -> Result<()> {
    crate::plugin_updates::adopt(root, name)
}

pub(crate) fn trust_update_url(root: &Path, name: &str) -> Result<()> {
    crate::plugin_updates::trust_update_url(root, name)
}

#[allow(dead_code)]
pub(crate) fn doctor(root: &Path, target: &str, ci: bool) -> Result<bool> {
    crate::plugin_doctor::doctor(root, target, ci)
}

pub(crate) fn doctor_with_options(
    root: &Path,
    target: &str,
    ci: bool,
    install_deps: bool,
    yes_deps: bool,
) -> Result<bool> {
    crate::plugin_doctor::doctor_with_options(root, target, ci, install_deps, yes_deps)
}

pub(crate) fn search(root: &Path, term: &str, json: bool) -> Result<()> {
    crate::plugin_catalog::search(root, term, json)
}

pub(crate) fn browse(root: &Path) -> Result<()> {
    crate::plugin_catalog::search(root, "", false)
}

/// Resolve an installed plugin by key, manifest name, unique leaf, directory name or catalog
/// install name for the non-list commands (update/adopt/trust/doctor).
pub(crate) fn installed_plugin_for_command(
    root: &Path,
    name: &str,
) -> Option<(String, PathBuf, Value)> {
    let entries = discover(root);
    if let Some(entry) = resolve(&entries, name) {
        if entry.source == "entrypoint" {
            return None;
        }
        let dir_name = entry
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&entry.key)
            .to_owned();
        return Some((dir_name, entry.dir.clone(), entry.manifest.clone()));
    }
    let plugins_dir = root.join("plugins");
    let metadata = crate::plugin_store::read_install_metadata(root).ok()?;
    let mut keys = metadata.keys().cloned().collect::<Vec<_>>();
    keys.sort();
    for key in keys {
        let Some(record) = metadata.get(&key).and_then(Value::as_object) else {
            continue;
        };
        let catalog_name = record
            .get("catalog")
            .and_then(Value::as_object)
            .and_then(|block| block.get("name"))
            .and_then(Value::as_str);
        if key == name || catalog_name == Some(name) {
            let dir = plugins_dir.join(&key);
            if dir.is_dir() {
                return Some((key, dir.clone(), read_manifest(&dir)));
            }
        }
    }
    let direct = plugins_dir.join(name.trim_matches('/'));
    if direct.is_dir() && manifest_file(&direct).is_some() {
        let dir_name = direct
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(name)
            .to_owned();
        return Some((dir_name, direct.clone(), read_manifest(&direct)));
    }
    None
}

pub(crate) fn plugin_not_found(name: &str) -> ! {
    not_found(name)
}

pub(crate) fn toggle_plugin(root: &Path, name: &str, enable: bool) -> Result<()> {
    toggle(root, name, enable)
}

fn toggle(root: &Path, name: &str, enable: bool) -> Result<()> {
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        fail(&unknown_plugin_message(name, false));
    };
    if enable && entry.source != "entrypoint" {
        let dir_name = entry
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&entry.key)
            .to_owned();
        if let Some(record) = read_record(root, &dir_name) {
            crate::plugin_install::check_installed_removed(root, name, &entry.dir, &record)?;
        }
    }
    let config = read_config_value(root)?;
    let mut enabled = enabled_set(&config);
    let mut disabled = disabled_set(&config);
    let key = entry.key.clone();
    let names = identity(entry);
    if enable {
        if enabled.contains(&key) {
            println!("Plugin '{key}' is already enabled.");
            return Ok(());
        }
        for name in &names {
            disabled.remove(name);
        }
        enabled.insert(key.clone());
    } else {
        if disabled.contains(&key) {
            println!("Plugin '{key}' is already disabled.");
            return Ok(());
        }
        for name in &names {
            enabled.remove(name);
        }
        disabled.insert(key.clone());
    }
    save_selection(root, &enabled, &disabled)?;
    if enable {
        println!("\u{2713} Plugin {key} enabled.");
    } else {
        println!("\u{2298} Plugin {key} disabled.");
        println!(
            "No running gateway answered. If one is running, restart it for this to take effect:"
        );
        println!("  hermes gateway restart");
    }
    Ok(())
}

pub(crate) fn enable(root: &Path, name: &str) -> Result<()> {
    toggle(root, name, true)
}

pub(crate) fn disable(root: &Path, name: &str) -> Result<()> {
    toggle(root, name, false)
}
