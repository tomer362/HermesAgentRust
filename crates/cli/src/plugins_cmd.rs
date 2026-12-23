//! `hermes plugins` — list, inspect, enable and disable native plugins discovered under the
//! profile's `plugins/` directory.
//!
//! Mirrors the pinned upstream `hermes_cli/plugins_cmd.py` discovery (`_discover_all_plugins`,
//! `_scan_level`, `_plugin_status`) and `plugins_cmd_listing.py` presentation. Bundled plugins,
//! entry-point packages, install/update/remove, capability consent, admission/dependency
//! resolution, provenance pins and the settings editor remain recorded gaps.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, SecondsFormat};
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::read_config;

const MANIFESTS: [&str; 2] = ["plugin.yaml", "plugin.yml"];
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

fn manifest_file(dir: &Path) -> Option<PathBuf> {
    MANIFESTS
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .or_else(|| {
            let portable = dir.join("plugin.json");
            portable.is_file().then_some(portable)
        })
}

fn read_manifest(dir: &Path) -> Value {
    let Some(path) = manifest_file(dir) else {
        return Value::Object(Default::default());
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Value::Object(Default::default());
    };
    if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        serde_json::from_str(&text).unwrap_or_else(|_| Value::Object(Default::default()))
    } else {
        doc::parse_document(&text).unwrap_or_else(|_| Value::Object(Default::default()))
    }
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

fn scan_level(base: &Path, skip: &[&str], prefix: &str, depth: usize, seen: &mut Vec<PluginEntry>) {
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
        if depth == 0 && skip.contains(&dir_name) {
            continue;
        }
        let Some((name, version, description, key, manifest)) = manifest_info(&dir, prefix) else {
            if depth == 0 {
                scan_level(&dir, &[], dir_name, 1, seen);
            }
            continue;
        };
        let source = if dir.join(".git").exists() {
            "git"
        } else {
            "user"
        };
        seen.push(PluginEntry {
            name,
            version,
            description,
            source: source.to_owned(),
            dir: dir.clone(),
            key,
            manifest,
        });
    }
}

fn discover(root: &Path) -> Vec<PluginEntry> {
    let mut seen = Vec::new();
    scan_level(&root.join("plugins"), &SKIP_AT_ROOT, "", 0, &mut seen);
    let options = hermes_tools::plugins::PluginDiscoveryOptions::from_env();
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

/// `hermes plugins check-updates|check` — read-only update probe.
///
/// The curated catalog, git `ls-remote` provenance feeds and PyPI entry-point probes are not
/// ported yet, so this fails explicitly instead of reporting a misleading "up to date".
pub(crate) fn check_updates(root: &Path, json: bool) -> Result<()> {
    let _ = (root, json);
    bail!(
        "hermes plugins check-updates is not ported yet: it needs the plugin catalog and remote update feeds; use `hermes plugins list` to inspect installed plugins."
    )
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
    let config = read_config_value(root)?;
    let check_hours = doc::get_path(&config, "plugins.auto_update_check_hours")
        .ok()
        .flatten()
        .and_then(Value::as_f64)
        .unwrap_or(24.0)
        .max(0.0);
    let auto_apply = match state {
        Some(state) => {
            let enabled = state == "on";
            let text = read_config(root)?;
            let mut text = if text.trim().is_empty() {
                "{}\n".to_owned()
            } else {
                text
            };
            if text.trim() == "{}" {
                text = String::new();
            }
            text = doc::set_text(&text, "plugins.auto_apply", &Value::Bool(enabled), false)
                .context("write plugins.auto_apply")?;
            write_config(root, &text)?;
            if enabled {
                let marker = root.join("plugin-update-checks").join("last-run");
                if marker.is_file() {
                    fs::remove_file(&marker).context("clear the plugin update marker")?;
                }
            }
            enabled
        }
        None => doc::get_path(&config, "plugins.auto_apply")
            .ok()
            .flatten()
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    println!(
        "Plugin auto-update: {} (gateway check every {}h; updates load in new sessions)",
        if auto_apply { "on" } else { "off" },
        format_hours(check_hours)
    );
    Ok(())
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

fn capability_legacy_path(capability: &str) -> Option<&'static [&'static str]> {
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

fn upper_snake(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn version_spec_valid(spec: &str) -> bool {
    for clause in spec.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let target = clause.trim_start_matches(['<', '>', '=', '!']);
        if target.is_empty()
            || !target
                .split('.')
                .all(|segment| !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

fn validate_manifest(
    manifest: &Value,
    dir: &Path,
    checks: &mut Vec<(String, bool, String)>,
    warnings: &mut Vec<String>,
) {
    let missing = ["name", "version", "description"]
        .iter()
        .filter(|field| match manifest.get(*field) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        })
        .map(|field| (*field).to_owned())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        checks.push((
            "manifest fields".to_owned(),
            true,
            "name, version, description present".to_owned(),
        ));
    } else {
        checks.push((
            "manifest fields".to_owned(),
            false,
            format!("missing required field(s): {}", missing.join(", ")),
        ));
    }
    let requires = manifest
        .get("requires_hermes")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if requires.is_empty() {
        checks.push((
            "requires_hermes".to_owned(),
            true,
            "not declared".to_owned(),
        ));
    } else if version_spec_valid(requires) {
        checks.push((
            "requires_hermes".to_owned(),
            true,
            format!("spec '{requires}' parses"),
        ));
    } else {
        checks.push((
            "requires_hermes".to_owned(),
            false,
            format!("requires_hermes spec '{requires}' does not parse"),
        ));
    }
    match manifest.get("config_schema") {
        None | Some(Value::Null) => {
            checks.push(("config schema".to_owned(), true, "not declared".to_owned()))
        }
        Some(Value::Object(schema)) if schema.is_empty() => {
            checks.push(("config schema".to_owned(), true, "not declared".to_owned()))
        }
        Some(Value::Object(schema)) => {
            let mut problems = Vec::new();
            for (key, spec) in schema {
                let Some(spec) = spec.as_object() else {
                    problems.push(format!("config_schema.{key}: must be a mapping"));
                    continue;
                };
                if let Some(kind) = spec.get("type").and_then(Value::as_str)
                    && !matches!(
                        kind.to_lowercase().as_str(),
                        "str"
                            | "string"
                            | "int"
                            | "integer"
                            | "float"
                            | "number"
                            | "bool"
                            | "boolean"
                            | "list"
                            | "array"
                            | "dict"
                            | "object"
                            | "secret"
                    )
                {
                    problems.push(format!("config_schema.{key}: unknown type '{kind}'"));
                }
                if spec
                    .get("required")
                    .is_some_and(|value| !value.is_boolean())
                {
                    problems.push(format!("config_schema.{key}: required must be a boolean"));
                }
            }
            if problems.is_empty() {
                checks.push(("config schema".to_owned(), true, "shape valid".to_owned()));
            } else {
                checks.push(("config schema".to_owned(), false, problems.join("; ")));
            }
        }
        Some(_) => checks.push((
            "config schema".to_owned(),
            false,
            "config_schema: must be a mapping of key -> spec".to_owned(),
        )),
    }
    let mut env_problems = Vec::new();
    match manifest.get("requires_env") {
        None | Some(Value::Null) => {}
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let name = match entry {
                    Value::String(name) => name.trim(),
                    Value::Object(spec) => spec
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim(),
                    _ => {
                        env_problems.push(format!(
                            "requires_env[{index}]: must be a string or mapping"
                        ));
                        continue;
                    }
                };
                if !upper_snake(name) {
                    env_problems.push(format!(
                        "requires_env[{index}]: '{name}' is not UPPER_SNAKE_CASE"
                    ));
                }
            }
        }
        Some(_) => env_problems.push("requires_env: must be a list".to_owned()),
    }
    if env_problems.is_empty() {
        checks.push((
            "requires_env".to_owned(),
            true,
            "all entries UPPER_SNAKE".to_owned(),
        ));
    } else {
        checks.push(("requires_env".to_owned(), false, env_problems.join("; ")));
    }
    let mut capability_problems = Vec::new();
    match manifest.get("capabilities") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(capability) = item.as_str().map(str::trim) else {
                    capability_problems.push("capabilities: entries must be strings".to_owned());
                    continue;
                };
                if capability_legacy_path(capability).is_none() {
                    capability_problems
                        .push(format!("capabilities: unknown capability '{capability}'"));
                }
            }
        }
        Some(_) => capability_problems.push("capabilities: must be a list".to_owned()),
    }
    if capability_problems.is_empty() {
        checks.push((
            "capabilities".to_owned(),
            true,
            "declarations valid".to_owned(),
        ));
    } else {
        checks.push((
            "capabilities".to_owned(),
            false,
            capability_problems.join("; "),
        ));
    }
    let mut loadable = Vec::new();
    for entry in ["__init__.py", "desktop/plugin.js", "plugin.json"] {
        if dir.join(entry).is_file() {
            loadable.push(entry);
        }
    }
    if manifest.get("provides_locales").and_then(Value::as_bool) == Some(true)
        && dir.join("locales").is_dir()
    {
        loadable.push("locales/ (language pack)");
    }
    if loadable.is_empty() {
        checks.push((
            "loadable".to_owned(),
            false,
            "nothing to load: no __init__.py, desktop/plugin.js, plugin.json or provides_locales + locales/ beside plugin.yaml".to_owned(),
        ));
    } else {
        checks.push((
            "loadable".to_owned(),
            true,
            format!("entry: {}", loadable.join(", ")),
        ));
    }
    if !dir.join("__init__.py").is_file() {
        warnings
            .push("no __init__.py — capability probe skipped (manifest-only plugin)".to_owned());
    }
}

pub(crate) fn validate(path: &str, json: bool) -> Result<bool> {
    let dir = Path::new(path);
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let mut warnings = Vec::new();
    if !dir.is_dir() {
        checks.push((
            "plugin directory".to_owned(),
            false,
            format!("{path} is not a directory"),
        ));
    } else {
        match manifest_file(dir) {
            None => checks.push((
                "manifest".to_owned(),
                false,
                "no plugin.yaml (or portable plugin.json) in the plugin directory".to_owned(),
            )),
            Some(file) => {
                let parsed = fs::read_to_string(&file).ok().and_then(|text| {
                    if file
                        .extension()
                        .is_some_and(|extension| extension == "json")
                    {
                        serde_json::from_str::<Value>(&text).ok()
                    } else {
                        doc::parse_document(&text).ok()
                    }
                });
                match parsed {
                    None => checks.push((
                        "manifest".to_owned(),
                        false,
                        format!(
                            "{} failed to parse",
                            file.file_name().unwrap_or_default().to_string_lossy()
                        ),
                    )),
                    Some(manifest) if manifest.is_object() => {
                        checks.push((
                            "manifest".to_owned(),
                            true,
                            format!(
                                "{} parses",
                                file.file_name().unwrap_or_default().to_string_lossy()
                            ),
                        ));
                        validate_manifest(&manifest, dir, &mut checks, &mut warnings);
                    }
                    Some(_) => checks.push((
                        "manifest".to_owned(),
                        false,
                        format!(
                            "{} must be a mapping",
                            file.file_name().unwrap_or_default().to_string_lossy()
                        ),
                    )),
                }
            }
        }
    }
    let ok = checks.iter().all(|(_, ok, _)| *ok);
    if json {
        let rows = checks
            .iter()
            .map(|(name, ok, detail)| serde_json::json!({"name": name, "ok": ok, "detail": detail}))
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "checks": rows,
                "warnings": warnings,
                "isolation": null,
            }))?
        );
    } else {
        println!();
        for (name, ok, detail) in &checks {
            println!(
                "{} {name}{}",
                if *ok { "\u{2713}" } else { "\u{2717}" },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" \u{2014} {detail}")
                }
            );
        }
        for warning in &warnings {
            println!("\u{26a0} {warning}");
        }
        println!();
        println!(
            "{}",
            if ok {
                "Validation passed."
            } else {
                "Validation failed."
            }
        );
    }
    Ok(ok)
}

const PACK_MAX_BYTES: u64 = 1024 * 1024;

fn pack_secret_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "private_key",
        "credential",
        "auth",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn pack_forbidden_key(key: &str) -> Option<&'static str> {
    if matches!(key, "granted_capabilities" | "capabilities_consent") || key.starts_with("allow_") {
        Some("reserved")
    } else if pack_secret_key(key) {
        Some("secret")
    } else {
        None
    }
}

fn pack_config_seed(plugin_id: &str, seed: &Value) -> Result<serde_json::Map<String, Value>> {
    let Some(seed) = seed.as_object() else {
        bail!(
            "Pack config for plugin '{plugin_id}' must be a mapping of plugins.entries.{plugin_id} keys."
        );
    };
    for key in seed.keys() {
        if key.trim().is_empty() {
            bail!("Pack config for plugin '{plugin_id}' has an invalid key: {key:?}.");
        }
        match pack_forbidden_key(key) {
            Some("reserved") => bail!(
                "Pack config for plugin '{plugin_id}' sets reserved key '{key}': packs cannot pre-grant capabilities or trust gates. Capability consent happens interactively at install time."
            ),
            Some("secret") => bail!(
                "Pack config for plugin '{plugin_id}' sets secret-shaped key '{key}': secrets never travel in packs. Declare the secret in the plugin's requires_env instead — it is prompted at install."
            ),
            _ => {}
        }
    }
    Ok(seed.clone())
}

pub(crate) fn pack_show(source: &str) -> Result<()> {
    let path = Path::new(source);
    anyhow::ensure!(path.is_file(), "Pack file not found: {}", path.display());
    anyhow::ensure!(
        fs::metadata(path)?.len() <= PACK_MAX_BYTES,
        "Pack file exceeds the 1 MiB size limit."
    );
    let text = fs::read_to_string(path).context("read pack file")?;
    let raw =
        doc::parse_document(&text).with_context(|| format!("Pack {source} is not valid YAML"))?;
    anyhow::ensure!(raw.is_object(), "Pack {source} must be a YAML mapping.");
    let meta = raw
        .get("pack")
        .filter(|pack| pack.is_object())
        .unwrap_or(&raw);
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .with_context(|| format!("Pack {source} is missing a 'name'."))?;
    let plugins = raw
        .get("plugins")
        .and_then(Value::as_array)
        .filter(|plugins| !plugins.is_empty())
        .with_context(|| format!("Pack {source} must declare a non-empty 'plugins' list."))?;
    let mut entries = Vec::new();
    for (index, item) in plugins.iter().enumerate() {
        let Some(item) = item.as_object() else {
            bail!("Pack plugin entry #{} must be a mapping.", index + 1);
        };
        let label = item
            .get("name")
            .or_else(|| item.get("repo"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(|label| format!("'{label}'"))
            .unwrap_or_else(|| format!("#{}", index + 1));
        let entry_name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let entry_repo = item
            .get("repo")
            .or_else(|| item.get("source"))
            .and_then(Value::as_str)
            .map(|repo| repo.trim().trim_start_matches("github:").trim())
            .filter(|repo| !repo.is_empty())
            .map(str::to_owned);
        anyhow::ensure!(
            entry_name.is_some() || entry_repo.is_some(),
            "Pack plugin entry {label} needs either 'name' (community index) or 'repo' (owner/repo or git URL)."
        );
        let reference = item
            .get("ref")
            .or_else(|| item.get("version"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        anyhow::ensure!(
            reference.len() == 40 && reference.chars().all(|ch| ch.is_ascii_hexdigit()),
            "Pack plugin entry {label} has ref {reference:?}: refs must be exact 40-character commit SHAs (tags and branch names are rejected — pin the commit for reproducible installs)."
        );
        let subdir = item
            .get("subdir")
            .and_then(Value::as_str)
            .map(|subdir| subdir.trim_matches('/').to_owned())
            .filter(|subdir| !subdir.is_empty());
        let display = match (&entry_repo, &subdir) {
            (Some(repo), Some(subdir)) => format!("{repo}/{subdir}"),
            (Some(repo), None) => repo.clone(),
            (None, _) => entry_name.clone().unwrap_or_default(),
        };
        let identifier = entry_repo.as_ref().map(|repo| match &subdir {
            Some(subdir) => format!("{repo}/{subdir}"),
            None => repo.clone(),
        });
        entries.push((display, identifier, reference.to_lowercase()));
    }
    let mut config_seeds = Vec::new();
    if let Some(config) = raw.get("config") {
        let Some(config) = config.as_object() else {
            bail!("Pack {source} 'config' must be a mapping of plugin id → settings.");
        };
        for (plugin_id, seed) in config {
            let seed = pack_config_seed(plugin_id, seed)?;
            for (key, value) in seed {
                config_seeds.push((plugin_id.clone(), key, value));
            }
        }
    }
    let mut skills = Vec::new();
    if let Some(raw_skills) = raw.get("skills") {
        let Some(raw_skills) = raw_skills.as_array() else {
            bail!("Pack {source} 'skills' must be a list of skill ids.");
        };
        skills = raw_skills
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|skill| !skill.is_empty())
            .map(str::to_owned)
            .collect();
    }
    let version = meta.get("version").and_then(Value::as_str).unwrap_or("");
    let author = meta.get("author").and_then(Value::as_str).unwrap_or("");
    let description = meta
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    println!();
    println!(
        "{}{}{}",
        name,
        if version.is_empty() {
            String::new()
        } else {
            format!(" v{version}")
        },
        if author.is_empty() {
            String::new()
        } else {
            format!(" — by {author}")
        }
    );
    if !description.is_empty() {
        println!("{description}");
    }
    println!();
    println!(
        "{:<32} {:<40} {:<12} CAPABILITIES",
        "PLUGIN", "SOURCE", "PINNED REF"
    );
    for (display, identifier, reference) in &entries {
        println!(
            "{display:<32} {:<40} {:<12} (shown at install)",
            identifier
                .as_deref()
                .unwrap_or("unresolved: not found in the plugin catalog"),
            &reference[..12]
        );
    }
    if !config_seeds.is_empty() {
        println!();
        println!("Config seeds (plugins.entries.<id>, non-secret):");
        for (plugin_id, key, value) in config_seeds {
            println!("  {plugin_id}.{key} = {value}");
        }
    }
    if !skills.is_empty() {
        println!();
        println!(
            "Pack lists skills (NOT auto-installed yet): {}",
            skills.join(", ")
        );
        println!("Install them manually, e.g. `hermes skills install <id>`.");
    }
    println!();
    println!(
        "Installing a pack runs third-party code × {} plugins. Each plugin's declared capabilities still require individual consent after install — a pack never bulk-grants.",
        entries.len()
    );
    Ok(())
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn repo_from_url(url: &str) -> Option<String> {
    let cleaned = url.trim().trim_end_matches(".git");
    let path = if let Some((_, rest)) = cleaned.split_once("://") {
        rest.split_once('/').map(|(_, path)| path).unwrap_or("")
    } else if let Some((_, path)) = cleaned.split_once(':') {
        path
    } else {
        cleaned
    };
    let segments = path
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    (segments.len() >= 2).then(|| {
        format!(
            "{}/{}",
            segments[segments.len() - 2],
            segments[segments.len() - 1]
        )
    })
}

fn top_level_plugins(root: &Path) -> Vec<PluginEntry> {
    discover(root)
        .into_iter()
        .filter(|entry| !entry.key.contains('/'))
        .collect()
}

pub(crate) fn pack_export(root: &Path, enabled_only: bool, name: &str) -> Result<()> {
    let config = read_config_value(root)?;
    let enabled = enabled_set(&config);
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for entry in top_level_plugins(root) {
        if enabled_only && !identity(&entry).iter().any(|alias| enabled.contains(alias)) {
            continue;
        }
        if !entry.dir.join(".git").is_dir() {
            warnings.push(format!(
                "{}: no Git provenance (local-only or pre-metadata install) — listed as a comment, not installable from this pack.",
                entry.key
            ));
            continue;
        }
        let Some(remote) = git_output(&entry.dir, &["remote", "get-url", "origin"]) else {
            warnings.push(format!(
                "{}: no Git origin remote — listed as a comment, not installable from this pack.",
                entry.key
            ));
            continue;
        };
        let Some(revision) = git_output(&entry.dir, &["rev-parse", "HEAD"]) else {
            warnings.push(format!(
                "{}: cannot read HEAD commit — listed as a comment.",
                entry.key
            ));
            continue;
        };
        let Some(repo) = repo_from_url(&remote) else {
            warnings.push(format!(
                "{}: origin remote '{remote}' is not a repo URL.",
                entry.key
            ));
            continue;
        };
        entries.push(serde_json::json!({
            "repo": repo,
            "ref": revision.to_lowercase(),
        }));
    }
    let doc = serde_json::json!({
        "name": name,
        "description": "Exported by `hermes plugins pack export`.",
        "version": "1.0.0",
        "plugins": entries,
    });
    let mut text = String::new();
    for warning in &warnings {
        text.push_str(&format!("# WARNING (not exported): {warning}\n"));
    }
    text.push_str(&doc::render_value(&doc, false));
    text.push('\n');
    print!("{text}");
    Ok(())
}

const INSTALL_METADATA_FILE: &str = ".install-metadata.json";
const MAX_PLUGIN_FILES: usize = 10_000;
const MAX_PLUGIN_BYTES: u64 = 128 * 1024 * 1024;

fn install_metadata_path(root: &Path) -> PathBuf {
    root.join("plugins").join(INSTALL_METADATA_FILE)
}

fn read_install_metadata(root: &Path) -> Result<serde_json::Map<String, Value>> {
    let path = install_metadata_path(root);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(serde_json::Map::new());
    };
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("read plugin install metadata '{}'", path.display()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => bail!("Plugin install metadata must be a JSON object."),
    }
}

fn write_install_metadata(root: &Path, metadata: &serde_json::Map<String, Value>) -> Result<()> {
    let path = install_metadata_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("create plugins directory")?;
    }
    let temp = path.with_file_name(format!(
        "{INSTALL_METADATA_FILE}.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let text = serde_json::to_string_pretty(&Value::Object(metadata.clone()))? + "\n";
    fs::write(&temp, text).context("write plugin install metadata")?;
    if path.exists() {
        fs::remove_file(&path).context("replace plugin install metadata")?;
    }
    fs::rename(&temp, &path).context("publish plugin install metadata")?;
    Ok(())
}

fn update_install_metadata(root: &Path, name: &str, record: Option<Value>) -> Result<()> {
    let mut metadata = read_install_metadata(root)?;
    let changed = match record {
        Some(record) => {
            metadata.insert(name.to_owned(), record);
            true
        }
        None => metadata.remove(name).is_some(),
    };
    if changed {
        write_install_metadata(root, &metadata)?;
    }
    Ok(())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            out.push(((high << 4) | low) as u8);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn local_identifier_path(identifier: &str) -> Option<PathBuf> {
    if let Some(rest) = identifier.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        let path = if cfg!(windows) {
            let trimmed = decoded.trim_start_matches('/');
            if trimmed.as_bytes().get(1) == Some(&b':') {
                PathBuf::from(trimmed)
            } else {
                PathBuf::from(decoded)
            }
        } else {
            PathBuf::from(decoded)
        };
        return Some(path);
    }
    let path = PathBuf::from(identifier);
    path.exists().then_some(path)
}

fn looks_remote_identifier(identifier: &str) -> bool {
    if identifier.starts_with("https://")
        || identifier.starts_with("http://")
        || identifier.starts_with("ssh://")
        || identifier.starts_with("git://")
        || identifier.starts_with("git@")
    {
        return true;
    }
    if identifier.starts_with('/')
        || identifier.starts_with("./")
        || identifier.starts_with("../")
        || (identifier.as_bytes().get(1) == Some(&b':'))
    {
        return false;
    }
    let parts = identifier
        .split('/')
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>();
    parts.len() == 2 && parts.iter().all(|part| !part.contains(' '))
}

fn valid_plugin_dir_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

fn copy_plugin_tree(
    source: &Path,
    destination: &Path,
    files: &mut usize,
    bytes: &mut u64,
) -> Result<()> {
    let entries = fs::read_dir(source)
        .with_context(|| format!("read plugin source '{}'", source.display()))?;
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let metadata = fs::symlink_metadata(&child)
            .with_context(|| format!("inspect plugin source '{}'", child.display()))?;
        if metadata.file_type().is_symlink() {
            bail!(
                "plugin source contains a symbolic link '{}'; symlinks are not supported by the local installer",
                child.display()
            );
        }
        let name = child
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("plugin source entry has no name"))?;
        let target = destination.join(name);
        if metadata.is_dir() {
            fs::create_dir_all(&target)
                .with_context(|| format!("create plugin directory '{}'", target.display()))?;
            copy_plugin_tree(&child, &target, files, bytes)?;
        } else if metadata.is_file() {
            *files += 1;
            *bytes += metadata.len();
            if *files > MAX_PLUGIN_FILES || *bytes > MAX_PLUGIN_BYTES {
                bail!(
                    "plugin source exceeds the local install size limit (10000 files / 128 MiB)."
                );
            }
            fs::copy(&child, &target)
                .with_context(|| format!("copy plugin file '{}'", child.display()))?;
        }
    }
    Ok(())
}

fn copy_example_files(target: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(target) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("example") {
            continue;
        }
        let Some(real_name) = path.file_stem() else {
            continue;
        };
        let real = target.join(real_name);
        if !real.exists() {
            let _ = fs::copy(&path, &real);
        }
    }
    Ok(())
}

fn stage_local_plugin(root: &Path, source: &Path) -> Result<(String, Value, PathBuf, PathBuf)> {
    if !source.is_dir() {
        bail!("Plugin source '{}' is not a directory.", source.display());
    }
    let Some(manifest_path) = manifest_file(source) else {
        bail!(
            "Plugin source '{}' has no plugin.yaml (or plugin.yml / plugin.json).",
            source.display()
        );
    };
    let manifest = read_manifest(source);
    if !manifest.is_object() {
        bail!(
            "Plugin manifest '{}' must be a mapping.",
            manifest_path.display()
        );
    }
    let fallback = source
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
    if !valid_plugin_dir_name(&name) {
        bail!("Plugin manifest name {name:?} is not a safe top-level plugin directory name.");
    }
    let plugins_dir = root.join("plugins");
    fs::create_dir_all(&plugins_dir).context("create plugins directory")?;
    let stage = plugins_dir.join(format!(".install-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&stage).context("create plugin staging directory")?;
    let copy_result = copy_plugin_tree(source, &stage, &mut 0, &mut 0);
    if let Err(error) = copy_result {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    Ok((name, manifest, source.to_path_buf(), stage))
}

fn publish_staged_plugin(root: &Path, name: &str, stage: &Path, force: bool) -> Result<PathBuf> {
    let plugins_dir = root.join("plugins");
    let target = plugins_dir.join(name);
    if target.exists() {
        if !force {
            let _ = fs::remove_dir_all(stage);
            bail!(
                "Plugin '{name}' already exists. Use --force to reinstall over it, or run `hermes plugins update {name}`."
            );
        }
        let backup = plugins_dir.join(format!(".backup-{}", uuid::Uuid::new_v4().simple()));
        if let Err(error) = fs::rename(&target, &backup) {
            let _ = fs::remove_dir_all(stage);
            return Err(error)
                .with_context(|| format!("stage existing plugin '{}'", target.display()));
        }
        if let Err(error) = fs::rename(stage, &target) {
            let _ = fs::rename(&backup, &target);
            let _ = fs::remove_dir_all(stage);
            return Err(error).context("publish installed plugin");
        }
        let _ = fs::remove_dir_all(&backup);
        return Ok(target);
    }
    if let Err(error) = fs::rename(stage, &target) {
        let _ = fs::remove_dir_all(stage);
        return Err(error).context("publish installed plugin");
    }
    Ok(target)
}

fn check_removed_plugin(root: &Path, candidates: &[&str], allow_removed: bool) -> Result<()> {
    if allow_removed {
        return Ok(());
    }
    for candidate in candidates {
        if let Some(removed) = crate::plugin_catalog::find_removed(root, candidate) {
            let detail = if removed.reason.is_empty() {
                "no reason recorded".to_owned()
            } else {
                removed.reason.clone()
            };
            bail!(
                "Plugin '{}' was removed from the Hermes plugin catalog and is blocked from installation: {}",
                removed.name,
                detail
            );
        }
    }
    Ok(())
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
) -> Result<()> {
    let identifier = identifier.trim();
    if identifier.is_empty() {
        bail!("hermes plugins install needs a local plugin directory, catalog name, or Git URL.");
    }
    if reference.is_some() {
        bail!(
            "hermes plugins install --ref is only supported for pinned Git installs, which are not ported yet (needs clone, security scan and provenance). Install a local plugin directory instead."
        );
    }
    if yes_deps {
        bail!(
            "hermes plugins install --yes-deps is not ported yet: plugin Python dependency installation is not supported by this port. Use --no-deps to install the plugin disabled, or install a dependency-free plugin."
        );
    }
    let local = local_identifier_path(identifier);
    let source = match local {
        Some(path) => path,
        None => {
            if looks_remote_identifier(identifier) {
                bail!(
                    "hermes plugins install '{identifier}' is a remote Git install, which is not ported yet (needs Git clone, security scan and provenance). Install a local plugin directory instead."
                );
            }
            if crate::plugin_catalog::find_catalog_entry(root, identifier).is_some() {
                bail!(
                    "hermes plugins install '{identifier}' matched a catalog entry, but remote catalog installs are not ported yet (needs pinned Git clone, security scan and provenance). Install a local plugin directory instead."
                );
            }
            if crate::plugin_catalog::catalog_dir(root).is_some() {
                bail!(
                    "'{identifier}' is not in the local Hermes plugin catalog and is not a local path; remote catalog lookup is not ported yet."
                );
            }
            bail!(
                "Plugin source '{identifier}' was not found as a local directory, and the live plugin catalog is not ported yet. Pass a local plugin directory or file:// URL."
            );
        }
    };
    let source = fs::canonicalize(&source)
        .with_context(|| format!("resolve plugin source '{}'", source.display()))?;
    check_removed_plugin(root, &[&source.to_string_lossy()], allow_removed)?;
    let (name, _manifest, source, stage) = stage_local_plugin(root, &source)?;
    check_removed_plugin(root, &[&name], allow_removed)?;
    let target = publish_staged_plugin(root, &name, &stage, force)?;
    let record = serde_json::json!({
        "pinned": false,
        "revision": "local",
        "source": format!("local:{}", source.display()),
    });
    if let Err(error) = update_install_metadata(root, &name, Some(record)) {
        eprintln!("warning: could not record plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let enable_now = enable == Some(true);
    println!("\u{2713} Plugin {name} installed to {}", target.display());
    if no_deps && enable_now {
        bail!(
            "Plugin '{name}' was installed but --no-deps cannot enable it; run `hermes plugins enable {name}` after resolving dependencies."
        );
    }
    if enable_now {
        toggle(root, &name, true)?;
    } else {
        println!(
            "Plugin installed but not enabled. Run `hermes plugins enable {name}` to activate."
        );
    }
    Ok(())
}

pub(crate) fn update(root: &Path, name: Option<&str>, yes: bool, force: bool) -> Result<()> {
    let Some(name) = name else {
        bail!(
            "hermes plugins update without a name (update-all) is not ported yet: it needs catalog provenance, remote Git feeds and the security scan. Pass a plugin name."
        );
    };
    if yes {
        bail!("--yes only applies to `hermes plugins update` with no name.");
    }
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        not_found(name);
    };
    if entry.source == "entrypoint" {
        bail!(
            "hermes plugins update for pip entry-point plugin '{}' is not ported yet; update the Python distribution with pip.",
            entry.name
        );
    }
    let dir_name = entry
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&entry.key)
        .to_owned();
    let metadata = read_install_metadata(root)?;
    let record = metadata.get(&dir_name).and_then(Value::as_object);
    if record
        .and_then(|record| record.get("pinned"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let revision = record
            .and_then(|record| record.get("revision"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!(
            "Plugin '{name}' is pinned to {revision}. Moving a pin requires `hermes plugins install <source> --force --ref <commit>`, which is a remote flow not ported yet."
        );
    }
    let recorded_source = record
        .and_then(|record| record.get("source"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(source) = recorded_source
        && let Some(local) = source.strip_prefix("local:")
    {
        let source_path = PathBuf::from(local);
        if !source_path.is_dir() {
            bail!(
                "Plugin '{name}' was installed from '{}', which no longer exists; reinstall it with `hermes plugins install <path>`.",
                source_path.display()
            );
        }
        let (staged_name, _manifest, canonical_source, stage) =
            stage_local_plugin(root, &source_path)?;
        if staged_name != dir_name {
            let _ = fs::remove_dir_all(&stage);
            bail!(
                "Local source '{}' now declares plugin name '{staged_name}', not '{dir_name}'.",
                source_path.display()
            );
        }
        let _force = force;
        let target = publish_staged_plugin(root, &dir_name, &stage, true)?;
        let record = serde_json::json!({
            "pinned": false,
            "revision": "local",
            "source": format!("local:{}", canonical_source.display()),
        });
        if let Err(error) = update_install_metadata(root, &dir_name, Some(record)) {
            eprintln!("warning: could not update plugin install metadata: {error:#}");
        }
        let _ = copy_example_files(&target);
        println!(
            "\u{2713} Plugin {name} updated from {}.",
            source_path.display()
        );
        return Ok(());
    }
    if entry.dir.join(".git").is_dir() {
        bail!(
            "hermes plugins update for Git-installed plugin '{name}' is not ported yet (needs Git pull, security scan and provenance). Reinstall from a local path or update the checkout manually."
        );
    }
    bail!(
        "Plugin '{name}' has no recorded local install source; remote/catalog updates are not ported yet."
    );
}

pub(crate) fn search(root: &Path, term: &str, json: bool) -> Result<()> {
    crate::plugin_catalog::search(root, term, json)
}

pub(crate) fn browse(root: &Path) -> Result<()> {
    crate::plugin_catalog::search(root, "", false)
}

fn toggle(root: &Path, name: &str, enable: bool) -> Result<()> {
    let entries = discover(root);
    let Some(entry) = resolve(&entries, name) else {
        fail(&unknown_plugin_message(name, false));
    };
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
