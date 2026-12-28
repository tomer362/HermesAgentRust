//! Declarative plugin packs (`hermes-pack.yaml`): parse/validate, review, catalog resolution,
//! pinned install fan-out with per-plugin config seeding, and export.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use serde_json::{Map, Value};

use crate::plugin_catalog;
use crate::plugin_download::{MAX_PACK_BYTES, fetch_text};
use crate::plugin_git;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PackPluginEntry {
    pub reference: String,
    pub name: Option<String>,
    pub repo: Option<String>,
    pub subdir: Option<String>,
}

impl PackPluginEntry {
    pub(crate) fn display(&self) -> String {
        let base = self.name.as_deref().or(self.repo.as_deref()).unwrap_or("?");
        match (&self.repo, &self.subdir) {
            (Some(_), Some(subdir)) => format!("{base}/{subdir}"),
            _ => base.to_owned(),
        }
    }

    pub(crate) fn install_identifier(&self) -> Option<String> {
        let repo = self.repo.as_deref()?;
        Some(match &self.subdir {
            Some(subdir) if !subdir.is_empty() => format!("{repo}/{subdir}"),
            _ => repo.to_owned(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluginPack {
    pub name: String,
    pub description: String,
    pub author: String,
    pub version: String,
    pub plugins: Vec<PackPluginEntry>,
    pub config: BTreeMap<String, Map<String, Value>>,
    pub skills: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedPackPlugin {
    pub entry: PackPluginEntry,
    pub identifier: Option<String>,
    pub index_capabilities: Vec<String>,
    pub resolve_error: Option<String>,
}

fn entry_label(item: &Value, index: usize) -> String {
    if let Some(map) = item.as_object()
        && let Some(label) = map
            .get("name")
            .or_else(|| map.get("repo"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
    {
        return format!("'{label}'");
    }
    format!("#{}", index + 1)
}

fn forbidden_key_reason(key: &str) -> Option<&'static str> {
    if matches!(key, "granted_capabilities" | "capabilities_consent") || key.starts_with("allow_") {
        return Some("reserved");
    }
    let lower = key.to_lowercase();
    let markers = [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "api-key",
        "apikey",
        "private_key",
        "private-key",
        "credential",
        "auth",
    ];
    if markers.iter().any(|marker| lower.contains(marker)) {
        return Some("secret");
    }
    None
}

fn first_forbidden_key(value: &Value, path: &str) -> Option<(String, &'static str)> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if let Some(reason) = forbidden_key_reason(key) {
                    return Some((format!("{path}{key}"), reason));
                }
                if let Some(found) = first_forbidden_key(child, &format!("{path}{key}.")) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = first_forbidden_key(child, path) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn strip_forbidden_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| forbidden_key_reason(key).is_none())
                .filter(|(_, child)| {
                    matches!(
                        child,
                        Value::Null
                            | Value::String(_)
                            | Value::Number(_)
                            | Value::Bool(_)
                            | Value::Array(_)
                            | Value::Object(_)
                    )
                })
                .map(|(key, child)| (key.clone(), strip_forbidden_keys(child)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(strip_forbidden_keys).collect()),
        other => other.clone(),
    }
}

fn validate_config_seed(plugin_id: &str, seed: &Value) -> Result<Map<String, Value>> {
    let Some(map) = seed.as_object() else {
        bail!(
            "Pack config for plugin '{plugin_id}' must be a mapping of plugins.entries.{plugin_id} keys."
        );
    };
    for key in map.keys() {
        if key.trim().is_empty() {
            bail!("Pack config for plugin '{plugin_id}' has an invalid key: {key:?}.");
        }
    }
    if let Some((key, reason)) = first_forbidden_key(seed, "") {
        if reason == "reserved" {
            bail!(
                "Pack config for plugin '{plugin_id}' sets reserved key '{key}': packs cannot pre-grant capabilities or trust gates. Capability consent happens interactively at install time."
            );
        }
        bail!(
            "Pack config for plugin '{plugin_id}' sets secret-shaped key '{key}': secrets never travel in packs. Declare the secret in the plugin's requires_env instead — it is prompted at install."
        );
    }
    Ok(map.clone())
}

fn parse_pack_entry(item: &Value, label: &str) -> Result<PackPluginEntry> {
    let Some(map) = item.as_object() else {
        bail!("Pack plugin entry {label} must be a mapping.");
    };
    let entry_name = match map.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.trim().to_owned()),
        Some(_) => bail!("Pack plugin entry {label} has an invalid 'name'."),
    };
    let entry_repo = map
        .get("repo")
        .or_else(|| map.get("source"))
        .and_then(Value::as_str)
        .map(|repo| repo.trim().trim_start_matches("github:").trim())
        .filter(|repo| !repo.is_empty())
        .map(str::to_owned);
    if entry_name.is_none() && entry_repo.is_none() {
        bail!(
            "Pack plugin entry {label} needs either 'name' (community index) or 'repo' (owner/repo or git URL)."
        );
    }
    let reference = map
        .get("ref")
        .or_else(|| map.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !matches!(reference.len(), 40 | 64) || !reference.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!(
            "Pack plugin entry {label} has ref {reference:?}: refs must be exact 40-character commit SHAs (tags and branch names are rejected — pin the commit for reproducible installs)."
        );
    }
    let subdir = match map.get("subdir") {
        None | Some(Value::Null) => None,
        Some(Value::String(subdir)) if !subdir.trim_matches('/').is_empty() => {
            let trimmed = subdir.trim_matches('/');
            if trimmed.contains('\\')
                || trimmed.starts_with('/')
                || trimmed.split('/').any(|part| part == ".." || part == ".")
            {
                bail!("Pack plugin entry {label} has an invalid 'subdir'.");
            }
            Some(trimmed.to_owned())
        }
        Some(_) => bail!("Pack plugin entry {label} has an invalid 'subdir'."),
    };
    Ok(PackPluginEntry {
        reference: reference.to_ascii_lowercase(),
        name: entry_name,
        repo: entry_repo,
        subdir,
    })
}

pub(crate) fn parse_pack_text(text: &str, source: &str) -> Result<PluginPack> {
    let raw = doc::parse_document(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("Pack {source} is not valid YAML"))?;
    let Some(map) = raw.as_object() else {
        bail!("Pack {source} must be a YAML mapping.");
    };
    let meta = map.get("pack").and_then(Value::as_object).unwrap_or(map);
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .with_context(|| format!("Pack {source} is missing a 'name'."))?
        .to_owned();
    let plugins = map
        .get("plugins")
        .and_then(Value::as_array)
        .filter(|plugins| !plugins.is_empty())
        .with_context(|| format!("Pack {source} must declare a non-empty 'plugins' list."))?;
    let mut entries = Vec::new();
    for (index, item) in plugins.iter().enumerate() {
        let label = entry_label(item, index);
        entries.push(parse_pack_entry(item, &label)?);
    }
    let mut config = BTreeMap::new();
    if let Some(raw_config) = map.get("config").filter(|value| !value.is_null()) {
        let Some(raw_config) = raw_config.as_object() else {
            bail!("Pack {source} 'config' must be a mapping of plugin id → settings.");
        };
        for (plugin_id, seed) in raw_config {
            config.insert(plugin_id.clone(), validate_config_seed(plugin_id, seed)?);
        }
    }
    let mut skills = Vec::new();
    if let Some(raw_skills) = map.get("skills").filter(|value| !value.is_null()) {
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
    let text_field = |key: &str| -> String {
        meta.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let version = meta
        .get("version")
        .map(|value| match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    Ok(PluginPack {
        name,
        description: text_field("description"),
        author: text_field("author"),
        version,
        plugins: entries,
        config,
        skills,
    })
}

pub(crate) fn load_pack(source: &str) -> Result<PluginPack> {
    let source = source.trim();
    if source.starts_with("https://") {
        let text = fetch_text(source, "plugin pack", MAX_PACK_BYTES)?;
        return parse_pack_text(&text, source);
    }
    if source.starts_with("http://")
        || source.starts_with("file://")
        || source.starts_with("ftp://")
    {
        bail!("Pack URLs must use https:// (or pass a local file path).");
    }
    let path = Path::new(source);
    if !path.is_file() {
        bail!("Pack file not found: {}", path.display());
    }
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_PACK_BYTES as u64 {
        bail!("Pack file exceeds the 1 MiB size limit.");
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("read pack file '{}'", path.display()))?;
    parse_pack_text(text.trim_start_matches('\u{feff}'), source)
}

pub(crate) fn resolve_pack_plugins(root: &Path, pack: &PluginPack) -> Vec<ResolvedPackPlugin> {
    let mut resolved = Vec::new();
    let mut catalog_entries: Option<Vec<plugin_catalog::CatalogEntry>> = None;
    for entry in &pack.plugins {
        if let Some(identifier) = entry.install_identifier() {
            resolved.push(ResolvedPackPlugin {
                entry: entry.clone(),
                identifier: Some(identifier),
                index_capabilities: Vec::new(),
                resolve_error: None,
            });
            continue;
        }
        let entries =
            catalog_entries.get_or_insert_with(|| plugin_catalog::load_catalog_live(root).0);
        let wanted = entry.name.as_deref().unwrap_or_default();
        let Some(matched) = entries.iter().find(|catalog| catalog.name == wanted) else {
            resolved.push(ResolvedPackPlugin {
                entry: entry.clone(),
                identifier: None,
                index_capabilities: Vec::new(),
                resolve_error: Some("not found in the plugin catalog".to_owned()),
            });
            continue;
        };
        let caps = &matched.capabilities;
        let mut capabilities = Vec::new();
        capabilities.extend(caps.provides_tools.iter().cloned());
        capabilities.extend(caps.provides_hooks.iter().cloned());
        capabilities.extend(caps.provides_middleware.iter().cloned());
        resolved.push(ResolvedPackPlugin {
            entry: entry.clone(),
            identifier: Some(matched.install_identifier()),
            index_capabilities: capabilities,
            resolve_error: None,
        });
    }
    resolved
}

fn render_pack_review(pack: &PluginPack, resolved: &[ResolvedPackPlugin]) {
    println!();
    println!(
        "{}{}{}",
        pack.name,
        if pack.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", pack.version)
        },
        if pack.author.is_empty() {
            String::new()
        } else {
            format!(" — by {}", pack.author)
        }
    );
    if !pack.description.is_empty() {
        println!("{}", pack.description);
    }
    println!();
    println!(
        "{:<32} {:<40} {:<12} CAPABILITIES",
        "PLUGIN", "SOURCE", "PINNED REF"
    );
    for resolved_entry in resolved {
        let display = resolved_entry.entry.display();
        let source = resolved_entry.identifier.clone().unwrap_or_else(|| {
            format!(
                "unresolved: {}",
                resolved_entry
                    .resolve_error
                    .as_deref()
                    .unwrap_or("not found in the plugin catalog")
            )
        });
        let caps = if resolved_entry.index_capabilities.is_empty() {
            "(shown at install)".to_owned()
        } else {
            resolved_entry.index_capabilities.join(", ")
        };
        println!(
            "{display:<32} {source:<40} {:<12} {caps}",
            &resolved_entry.entry.reference[..12.min(resolved_entry.entry.reference.len())]
        );
    }
    if !pack.config.is_empty() {
        println!();
        println!("Config seeds (plugins.entries.<id>, non-secret):");
        for (plugin_id, seed) in &pack.config {
            for (key, value) in seed {
                println!("  {plugin_id}.{key} = {value}");
            }
        }
    }
    if !pack.skills.is_empty() {
        println!();
        println!(
            "Pack lists skills (NOT auto-installed yet): {}",
            pack.skills.join(", ")
        );
        println!("Install them manually, e.g. `hermes skills install <id>`.");
    }
    println!();
    println!(
        "Installing a pack runs third-party code × {} plugins. Each plugin's declared capabilities still require individual consent after install — a pack never bulk-grants.",
        resolved.len()
    );
}

pub(crate) fn pack_show(root: &Path, source: &str) -> Result<()> {
    let pack = load_pack(source)?;
    let resolved = resolve_pack_plugins(root, &pack);
    render_pack_review(&pack, &resolved);
    let unresolved = resolved
        .iter()
        .filter(|entry| entry.identifier.is_none())
        .count();
    if unresolved > 0 {
        println!();
        println!(
            "{} entr{} could not be resolved — install would skip them and exit non-zero.",
            unresolved,
            if unresolved == 1 { "y" } else { "ies" }
        );
    }
    println!();
    println!("Dry run only. Install with `hermes plugins pack install ...`.");
    Ok(())
}

fn seed_plugin_config(root: &Path, plugin_id: &str, seed: &Map<String, Value>) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    let mut text = if text.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        text
    };
    if text.trim() == "{}" {
        text = String::new();
    }
    let mut wrote = false;
    for (key, value) in seed {
        let config = if text.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            doc::parse_document(&text).context("parse config.yaml")?
        };
        let path = format!("plugins.entries.{plugin_id}.{key}");
        if doc::get_path(&config, &path).ok().flatten().is_some() {
            println!("  plugins.entries.{plugin_id}.{key} already set — keeping your value.");
            continue;
        }
        text = doc::set_text(&text, &path, value, false).with_context(|| format!("seed {path}"))?;
        wrote = true;
    }
    if wrote {
        fs::write(root.join("config.yaml"), text).context("write config.yaml")?;
        println!("  Seeded plugins.entries.{plugin_id} from pack.");
    }
    Ok(())
}

pub(crate) fn pack_install(
    root: &Path,
    source: &str,
    force: bool,
    assume_yes: bool,
) -> Result<bool> {
    let pack = load_pack(source)?;
    let resolved = resolve_pack_plugins(root, &pack);
    render_pack_review(&pack, &resolved);
    if !assume_yes {
        if !crate::plugin_install::is_tty() {
            bail!(
                "Pack install requires an interactive terminal to review and confirm the pack contents (pass --yes to confirm non-interactively after reviewing)."
            );
        }
        let prompt = format!(
            "\nInstall {} plugin(s) from pack '{}'? [y/N] ",
            resolved.len(),
            pack.name
        );
        print!("{prompt}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .context("read pack confirmation")?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            bail!("Aborted — nothing installed.");
        }
    }
    let mut installed = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for resolved_entry in &resolved {
        let display = resolved_entry.entry.display();
        let Some(identifier) = resolved_entry.identifier.as_deref() else {
            let error = resolved_entry
                .resolve_error
                .clone()
                .unwrap_or_else(|| "not found in the plugin catalog".to_owned());
            println!("\u{2717} {display}: {error}");
            failed.push((display, error));
            continue;
        };
        if resolved_entry.entry.repo.is_none()
            && let Some(catalog_name) = resolved_entry.entry.name.as_deref()
            && let Some(removed) = plugin_catalog::find_removed(root, catalog_name)
        {
            let error = format!(
                "Plugin '{}' was removed from the Hermes plugin catalog and is blocked from installation: {}",
                removed.name,
                plugin_catalog::removed_detail(&removed)
            );
            println!("\u{2717} {display}: {error}");
            failed.push((display, error));
            continue;
        }
        println!(
            "Installing {display} @ {}...",
            &resolved_entry.entry.reference[..12.min(resolved_entry.entry.reference.len())]
        );
        let catalog_hint = if resolved_entry.entry.repo.is_none() {
            resolved_entry.entry.name.as_deref()
        } else {
            None
        };
        let outcome = match crate::plugin_install::install_pack_entry(
            root,
            identifier,
            &resolved_entry.entry.reference,
            force,
            catalog_hint,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                let message = format!("{error:#}");
                println!("\u{2717} {display}: {message}");
                failed.push((display, message));
                continue;
            }
        };
        if let Err(error) = crate::plugins_cmd::toggle_plugin(root, &outcome.name, true) {
            let message = format!("{error:#}");
            println!("\u{2717} {display}: {message}");
            failed.push((display, message));
            continue;
        }
        let seed = pack.config.get(&outcome.name).or_else(|| {
            resolved_entry
                .entry
                .name
                .as_ref()
                .and_then(|name| pack.config.get(name))
        });
        if let Some(seed) = seed
            && let Err(error) = seed_plugin_config(root, &outcome.name, seed)
        {
            println!("warning: {error:#}");
        }
        println!("\u{2713} {display} installed as {}.", outcome.name);
        installed.push(outcome.name);
    }
    println!();
    println!(
        "Pack '{}': {} installed, {} failed.",
        pack.name,
        installed.len(),
        failed.len()
    );
    for (display, error) in &failed {
        println!("  \u{2717} {display}: {error}");
    }
    if !installed.is_empty() {
        println!("Restart the gateway for the plugins to take effect:");
        println!("  hermes gateway restart");
    }
    Ok(failed.is_empty())
}

fn source_to_repo_subdir(source: &str) -> (Option<String>, Option<String>) {
    let source = source.trim();
    if source.is_empty() {
        return (None, None);
    }
    let mut parts = source.splitn(2, '#');
    let base = parts.next().unwrap_or_default().trim();
    let subdir = parts
        .next()
        .map(|subdir| subdir.trim_matches('/').to_owned())
        .filter(|subdir| !subdir.is_empty());
    let cleaned = base.trim_end_matches('/');
    let cleaned = if let Some(rest) = cleaned.strip_prefix("https://github.com/") {
        Some(rest.strip_suffix(".git").unwrap_or(rest).to_owned())
    } else if let Some(rest) = cleaned.strip_prefix("git@github.com:") {
        Some(rest.strip_suffix(".git").unwrap_or(rest).to_owned())
    } else {
        None
    };
    let repo = match cleaned {
        Some(rest) if rest.matches('/').count() == 1 => rest,
        _ => base.to_owned(),
    };
    (if repo.is_empty() { None } else { Some(repo) }, subdir)
}

fn is_full_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn git_remote_head(dir: &Path) -> Option<(String, String)> {
    let remote = plugin_git::run_git(Some(dir), &["remote", "get-url", "origin"]).ok()?;
    if !remote.success {
        return None;
    }
    let remote = remote.stdout.trim().to_owned();
    if remote.is_empty() {
        return None;
    }
    let head = plugin_git::git_head_revision(dir).ok()?;
    Some((remote, head))
}

pub(crate) fn pack_export(root: &Path, enabled_only: bool, name: &str) -> Result<()> {
    let config_text = crate::profiles::read_config(root)?;
    let config = if config_text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        doc::parse_document(&config_text)?
    };
    let enabled = config_string_set(doc::get_path(&config, "plugins.enabled").ok().flatten());
    let plugins_dir = root.join("plugins");
    let mut directories = Vec::new();
    if let Ok(entries) = fs::read_dir(&plugins_dir) {
        directories = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| !name.starts_with('.') && !name.starts_with('.'))
            })
            .collect();
    }
    directories.sort();
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut seeds = Map::new();
    for dir in directories {
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let manifest = crate::plugin_store::read_manifest_value(&dir);
        let manifest_name = manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&dir_name)
            .to_owned();
        if enabled_only && !enabled.contains(&dir_name) && !enabled.contains(&manifest_name) {
            continue;
        }
        // Upstream exports from the installer-owned metadata record (authoritative, works for
        // catalog/subdir installs with no in-tree .git); fall back to the git checkout for
        // pre-metadata/self-cloned plugins so legacy checkouts still export.
        let record = crate::plugin_store::read_record(root, &dir_name);
        let recorded_source = record
            .as_ref()
            .and_then(|record| record.get("source").and_then(Value::as_str));
        let recorded_revision = record
            .as_ref()
            .and_then(|record| record.get("revision").and_then(Value::as_str))
            .map(str::trim)
            .filter(|revision| is_full_sha(revision))
            .map(str::to_ascii_lowercase);
        let (repo, subdir, revision) = match (recorded_source, recorded_revision) {
            (Some(source), Some(revision)) => {
                let (repo, subdir) = source_to_repo_subdir(source);
                (repo, subdir, Some(revision))
            }
            _ => {
                if !dir.join(".git").is_dir() {
                    warnings.push(format!(
                        "{dir_name}: no Git provenance (local-only or pre-metadata install) — listed as a comment, not installable from this pack."
                    ));
                    continue;
                }
                let Some((remote, head)) = git_remote_head(&dir) else {
                    warnings.push(format!(
                        "{dir_name}: no Git origin remote — listed as a comment, not installable from this pack."
                    ));
                    continue;
                };
                let source_subdir = recorded_source.and_then(|source| {
                    source
                        .split_once('#')
                        .map(|(_, subdir)| subdir.trim_matches('/').to_owned())
                        .filter(|subdir| !subdir.is_empty())
                });
                let (repo, _) = source_to_repo_subdir(&remote);
                (repo, source_subdir, Some(head.to_ascii_lowercase()))
            }
        };
        let Some(repo) = repo else {
            warnings.push(format!(
                "{dir_name}: no recorded source — listed as a comment, not installable from this pack."
            ));
            continue;
        };
        let Some(revision) = revision else {
            warnings.push(format!(
                "{dir_name}: no full Git revision recorded — listed as a comment, not installable from this pack."
            ));
            continue;
        };
        let mut entry = serde_json::json!({
            "repo": repo,
            "ref": revision,
        });
        if let Some(subdir) = subdir {
            entry["subdir"] = Value::String(subdir);
        }
        entries.push(entry);
        if let Some(raw_entry) = doc::get_path(&config, &format!("plugins.entries.{dir_name}"))
            .ok()
            .flatten()
            && raw_entry.is_object()
        {
            let sanitized = strip_forbidden_keys(raw_entry);
            if sanitized.as_object().is_some_and(|map| !map.is_empty()) {
                seeds.insert(dir_name.clone(), sanitized);
            }
        }
    }
    let mut document = serde_json::json!({
        "name": name,
        "description": "Exported by `hermes plugins pack export`.",
        "version": "1.0.0",
        "plugins": entries,
    });
    if !seeds.is_empty() {
        document["config"] = Value::Object(seeds);
    }
    let mut text = String::new();
    for warning in &warnings {
        text.push_str(&format!("# WARNING (not exported): {warning}\n"));
    }
    text.push_str(&doc::render_value(&document, false));
    text.push('\n');
    print!("{text}");
    Ok(())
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
