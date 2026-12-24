//! Curated plugin catalog: `plugin-catalog/*.yaml` parsing, `removed.yaml` kill list, and the
//! live JSON catalog (`entries` + `removed`) fetched through the deterministic download seam.
//!
//! Mirrors the in-tree format and validation rules of pinned upstream
//! `hermes_cli/plugin_catalog.py`. Callers may configure the local catalog directory with
//! `HERMES_PLUGIN_CATALOG_DIR` / `<profile>/plugin-catalog` and/or a live catalog JSON source
//! with `HERMES_PLUGIN_CATALOG_URL` (https, loopback HTTP under the explicit test seam, or a
//! local path). Live entries and removals are unioned with the local kill list.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use hermes_config::document as doc;
use serde_json::Value;

use crate::plugin_download::{MAX_CATALOG_BYTES, fetch_text};

const TIERS: [&str; 3] = ["official", "verified", "community"];
const CATEGORIES: [&str; 9] = [
    "desktop",
    "memory",
    "platform",
    "web",
    "tools",
    "voice",
    "automation",
    "models",
    "general",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogCapabilities {
    pub provides_tools: Vec<String>,
    pub provides_hooks: Vec<String>,
    pub provides_middleware: Vec<String>,
    pub requires_env: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub name: String,
    pub repo: String,
    pub sha: String,
    pub description: String,
    pub maintainer: String,
    pub tier: String,
    pub category: String,
    pub requires_hermes: String,
    pub subdir: String,
    pub docs_url: String,
    pub version: String,
    pub title: String,
    pub platforms: Vec<String>,
    pub capabilities: CatalogCapabilities,
}

impl CatalogEntry {
    pub fn capability_summary(&self) -> String {
        let mut parts = Vec::new();
        for (label, items) in [
            ("tools", &self.capabilities.provides_tools),
            ("hooks", &self.capabilities.provides_hooks),
            ("middleware", &self.capabilities.provides_middleware),
            ("env", &self.capabilities.requires_env),
        ] {
            if !items.is_empty() {
                parts.push(format!("{label}: {}", items.join(", ")));
            }
        }
        if parts.is_empty() {
            "no declared tools/hooks/middleware/env".to_owned()
        } else {
            parts.join("; ")
        }
    }

    /// Identifier passed to the installer: `repo#subdir` for monorepo entries.
    pub fn install_identifier(&self) -> String {
        if self.subdir.is_empty() {
            self.repo.clone()
        } else {
            format!("{}#{}", self.repo, self.subdir)
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "repo": self.repo,
            "sha": self.sha,
            "description": self.description,
            "maintainer": self.maintainer,
            "tier": self.tier,
            "category": self.category,
            "requires_hermes": self.requires_hermes,
            "subdir": self.subdir,
            "docs_url": self.docs_url,
            "version": self.version,
            "title": self.title,
            "platforms": self.platforms,
            "capabilities": {
                "provides_tools": self.capabilities.provides_tools,
                "provides_hooks": self.capabilities.provides_hooks,
                "provides_middleware": self.capabilities.provides_middleware,
                "requires_env": self.capabilities.requires_env,
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedEntry {
    pub name: String,
    pub repo: String,
    pub reason: String,
    pub date: String,
}

/// Resolve the local catalog directory. The remote live catalog is deliberately not fetched.
pub fn catalog_dir(profile: &Path) -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("HERMES_PLUGIN_CATALOG_DIR") {
        return Some(PathBuf::from(value));
    }
    let mut candidates = vec![profile.join("plugin-catalog")];
    if let Some(profiles_dir) = profile.parent()
        && let Some(state_root) = profiles_dir.parent()
    {
        candidates.push(state_root.join("plugin-catalog"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("plugin-catalog"));
    }
    candidates.into_iter().find(|path| path.is_dir())
}

fn string_list(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| matches!(item, Value::String(_) | Value::Number(_)))
                .map(|item| match item {
                    Value::String(text) => text.trim().to_owned(),
                    other => other.to_string(),
                })
                .filter(|text| !text.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn valid_version(version: &str) -> bool {
    version.len() <= 32
        && version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-'))
}

fn https_url(value: &str) -> bool {
    value.starts_with("https://")
        && value.len() > "https://".len()
        && !value.chars().any(char::is_whitespace)
}

pub fn entry_from_mapping(
    data: &Value,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<CatalogEntry> {
    let Some(map) = data.as_object() else {
        warnings.push(format!("Plugin catalog: {label}: entry must be a mapping"));
        return None;
    };
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let repo = map
        .get("repo")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let sha = map
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let tier = map
        .get("tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tier| !tier.is_empty())
        .unwrap_or("community")
        .to_owned();
    let category = map
        .get("category")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|category| !category.is_empty())
        .unwrap_or("desktop")
        .to_owned();
    if !valid_name(&name) {
        warnings.push(format!(
            "Plugin catalog: {label}: invalid name {name:?} (must match [a-z0-9_-]{{1,64}})"
        ));
        return None;
    }
    if !https_url(&repo) {
        warnings.push(format!(
            "Plugin catalog: {label}: repo must be an https:// URL (got {repo:?})"
        ));
        return None;
    }
    if !valid_sha(&sha) {
        warnings.push(format!(
            "Plugin catalog: {label}: sha must be a full 40-character hex commit SHA"
        ));
        return None;
    }
    if !TIERS.contains(&tier.as_str()) {
        warnings.push(format!(
            "Plugin catalog: {label}: tier must be one of {} (got {tier:?})",
            TIERS.join("/")
        ));
        return None;
    }
    if !CATEGORIES.contains(&category.as_str()) {
        warnings.push(format!(
            "Plugin catalog: {label}: category must be one of {} (got {category:?})",
            CATEGORIES.join("/")
        ));
        return None;
    }
    let mut version = map
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !version.is_empty() && !valid_version(&version) {
        warnings.push(format!(
            "Plugin catalog: {label}: ignoring invalid version {version:?}"
        ));
        version.clear();
    }
    let mut docs_url = map
        .get("docs_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !docs_url.is_empty() && !https_url(&docs_url) {
        warnings.push(format!(
            "Plugin catalog: {label}: ignoring docs_url {docs_url:?} (must be an https URL)"
        ));
        docs_url.clear();
    }
    let capabilities = map
        .get("capabilities")
        .and_then(Value::as_object)
        .map(|caps| CatalogCapabilities {
            provides_tools: string_list(caps.get("provides_tools")),
            provides_hooks: string_list(caps.get("provides_hooks")),
            provides_middleware: string_list(caps.get("provides_middleware")),
            requires_env: string_list(caps.get("requires_env")),
        })
        .unwrap_or_default();
    Some(CatalogEntry {
        name,
        repo,
        sha,
        description: map
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        maintainer: map
            .get("maintainer")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        tier,
        category,
        requires_hermes: map
            .get("requires_hermes")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        subdir: map
            .get("subdir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .trim_matches('/')
            .to_owned(),
        docs_url,
        version,
        title: map
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        platforms: string_list(map.get("platforms")),
        capabilities,
    })
}

/// Load every valid `*.yaml` entry from `dir` (`removed.yaml` excluded), sorted by file name.
pub fn load_catalog(dir: &Path) -> (Vec<CatalogEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let Ok(read_dir) = fs::read_dir(dir) else {
        return (entries, warnings);
    };
    let mut files = read_dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "yaml"))
        .filter(|path| path.file_name().is_some_and(|name| name != "removed.yaml"))
        .collect::<Vec<_>>();
    files.sort();
    for path in files {
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("entry.yaml")
            .to_owned();
        let Ok(text) = fs::read_to_string(&path) else {
            warnings.push(format!("Plugin catalog: failed to read {}", path.display()));
            continue;
        };
        let Ok(data) = doc::parse_document(&text) else {
            warnings.push(format!("Plugin catalog: failed to parse {label}"));
            continue;
        };
        if let Some(entry) = entry_from_mapping(&data, &label, &mut warnings) {
            entries.push(entry);
        }
    }
    (entries, warnings)
}

pub fn filter_entries<'a>(entries: &'a [CatalogEntry], query: &str) -> Vec<&'a CatalogEntry> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return entries.iter().collect();
    }
    entries
        .iter()
        .filter(|entry| {
            entry.name.to_lowercase().contains(&query)
                || entry.description.to_lowercase().contains(&query)
                || entry
                    .capabilities
                    .provides_tools
                    .iter()
                    .any(|tool| tool.to_lowercase().contains(&query))
        })
        .collect()
}

fn live_catalog_source() -> Option<String> {
    std::env::var("HERMES_PLUGIN_CATALOG_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn removed_items(raw: Option<&Value>) -> Vec<RemovedEntry> {
    raw.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let map = item.as_object()?;
                    let name = map.get("name").and_then(Value::as_str)?.trim();
                    (!name.is_empty()).then(|| RemovedEntry {
                        name: name.to_owned(),
                        repo: map
                            .get("repo")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                        reason: map
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                        date: map
                            .get("date")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_live_payload(
    data: &Value,
    label: &str,
) -> Option<(Vec<CatalogEntry>, Vec<RemovedEntry>, Vec<String>)> {
    let map = data.as_object()?;
    let raw_entries = map.get("entries")?.as_array()?;
    if raw_entries.is_empty() {
        return None;
    }
    let mut warnings = Vec::new();
    let mut entries = Vec::new();
    for (index, raw) in raw_entries.iter().enumerate() {
        if let Some(entry) = entry_from_mapping(raw, &format!("{label}#{index}"), &mut warnings) {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return None;
    }
    let removed = map
        .get("removed")
        .map(|raw| removed_items(Some(raw)))
        .unwrap_or_default();
    Some((entries, removed, warnings))
}

/// Load the effective curated catalog: the live JSON document when configured and valid, else the
/// local `plugin-catalog/` directory. Live validation warnings are returned for presentation.
pub fn load_catalog_live(profile: &Path) -> (Vec<CatalogEntry>, Vec<String>) {
    let mut warnings = Vec::new();
    let local = catalog_dir(profile).map(|dir| load_catalog(&dir));
    if let Some(source) = live_catalog_source() {
        match fetch_text(&source, "plugin catalog", MAX_CATALOG_BYTES).and_then(|text| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                .map_err(|error| anyhow::anyhow!("invalid live catalog JSON: {error}"))
        }) {
            Ok(data) => match parse_live_payload(&data, &source) {
                Some((entries, _removed, live_warnings)) => {
                    warnings.extend(live_warnings);
                    return (entries, warnings);
                }
                None => warnings.push(format!(
                    "Plugin catalog: live payload from {source} is not a valid non-empty catalog"
                )),
            },
            Err(error) => warnings.push(format!("Plugin catalog: live fetch failed: {error:#}")),
        }
    }
    if let Some((entries, mut local_warnings)) = local {
        warnings.append(&mut local_warnings);
        return (entries, warnings);
    }
    (Vec::new(), warnings)
}

fn live_payload() -> Option<(Vec<CatalogEntry>, Vec<RemovedEntry>, Vec<String>)> {
    let source = live_catalog_source()?;
    let text = fetch_text(&source, "plugin catalog", MAX_CATALOG_BYTES).ok()?;
    let data = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()?;
    parse_live_payload(&data, &source)
}

/// Every removal entry from both the live catalog and the local `removed.yaml` kill list.
pub fn load_removed_entries(profile: &Path) -> Vec<RemovedEntry> {
    let mut removed = Vec::new();
    if let Some((_, live_removed, _)) = live_payload() {
        removed.extend(live_removed);
    }
    if let Some(dir) = catalog_dir(profile) {
        for entry in load_removed(&dir) {
            if !removed.iter().any(|existing| {
                existing.name.eq_ignore_ascii_case(&entry.name)
                    && existing.repo.eq_ignore_ascii_case(&entry.repo)
            }) {
                removed.push(entry);
            }
        }
    }
    removed
}

pub fn find_catalog_entry(profile: &Path, name: &str) -> Option<CatalogEntry> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return None;
    }
    let (entries, _) = load_catalog_live(profile);
    entries.into_iter().find(|entry| {
        entry.name == wanted.to_ascii_lowercase() || entry.name.eq_ignore_ascii_case(wanted)
    })
}

pub fn load_removed(dir: &Path) -> Vec<RemovedEntry> {
    let path = dir.join("removed.yaml");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(data) = doc::parse_document(&text) else {
        return Vec::new();
    };
    removed_items(data.get("removed"))
}

const PLATFORM_ALIASES: [(&str, &str); 2] = [("windows", "win32"), ("macos", "darwin")];

pub(crate) fn host_platform() -> String {
    let raw = std::env::consts::OS.to_ascii_lowercase();
    PLATFORM_ALIASES
        .iter()
        .find(|(name, _)| *name == raw)
        .map(|(_, alias)| (*alias).to_owned())
        .unwrap_or(raw)
}

pub(crate) fn normalized_platforms(platforms: &[String]) -> BTreeSet<String> {
    platforms
        .iter()
        .map(|value| value.trim().to_ascii_lowercase())
        .map(|value| {
            PLATFORM_ALIASES
                .iter()
                .find(|(name, _)| *name == value)
                .map(|(_, alias)| (*alias).to_owned())
                .unwrap_or(value)
        })
        .filter(|value| !value.is_empty())
        .collect()
}

pub(crate) fn platform_error(entry: &CatalogEntry) -> Option<String> {
    if entry.platforms.is_empty() {
        return None;
    }
    let current = host_platform();
    let supported = normalized_platforms(&entry.platforms);
    (!supported.contains(&current)).then(|| {
        format!(
            "Plugin '{}' is unavailable on {current}; supported platforms: {}.",
            entry.name,
            entry.platforms.join(", ")
        )
    })
}

pub(crate) fn running_hermes_version() -> String {
    std::env::var("HERMES_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

pub(crate) fn version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let core = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or_default();
    let mut parts = core.split('.').map(|segment| {
        let digits = segment
            .trim()
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect::<String>();
        if digits.is_empty() {
            None
        } else {
            digits.parse::<u64>().ok()
        }
    });
    let major = parts.next()??;
    let minor = match parts.next() {
        Some(value) => value?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(value) => value?,
        None => 0,
    };
    Some((major, minor, patch))
}

pub(crate) fn version_satisfies(spec: &str, current: &str) -> bool {
    let Some(current) = version_tuple(current) else {
        return true;
    };
    for clause in spec
        .split(',')
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
    {
        let (operator, target) = if let Some(rest) = clause.strip_prefix(">=") {
            (">=", rest)
        } else if let Some(rest) = clause.strip_prefix("<=") {
            ("<=", rest)
        } else if let Some(rest) = clause.strip_prefix("==") {
            ("==", rest)
        } else if let Some(rest) = clause.strip_prefix("!=") {
            ("!=", rest)
        } else if let Some(rest) = clause.strip_prefix('>') {
            (">", rest)
        } else if let Some(rest) = clause.strip_prefix('<') {
            ("<", rest)
        } else {
            (">=", clause)
        };
        let Some(target) = version_tuple(target) else {
            continue;
        };
        let matches = match operator {
            ">=" => current >= target,
            "<=" => current <= target,
            "==" => current == target,
            "!=" => current != target,
            ">" => current > target,
            "<" => current < target,
            _ => true,
        };
        if !matches {
            return false;
        }
    }
    true
}

pub(crate) fn version_is_newer(latest: &str, current: &str) -> Option<bool> {
    let latest = version_tuple(latest)?;
    let current = version_tuple(current)?;
    Some(latest > current)
}

pub(crate) fn catalog_hermes_error(entry: &CatalogEntry) -> Option<String> {
    if entry.requires_hermes.trim().is_empty() {
        return None;
    }
    let current = running_hermes_version();
    if version_satisfies(&entry.requires_hermes, &current) {
        return None;
    }
    Some(format!(
        "{} needs Hermes {}; this is {current}.",
        entry.name, entry.requires_hermes
    ))
}

pub(crate) fn refuse_incompatible_catalog_entry(entry: &CatalogEntry) -> Result<()> {
    if let Some(reason) = platform_error(entry) {
        bail!("{reason}");
    }
    if let Some(reason) = catalog_hermes_error(entry) {
        bail!("{reason} Update Hermes and install again.");
    }
    Ok(())
}

pub(crate) fn removed_detail(removed: &RemovedEntry) -> String {
    let mut detail = if removed.reason.is_empty() {
        "no reason recorded".to_owned()
    } else {
        removed.reason.clone()
    };
    if !removed.date.is_empty() {
        detail.push_str(&format!(" (removed {})", removed.date));
    }
    detail
}

/// Canonical `host/path` spelling for repo URL comparisons (scheme/user/www/.git ignored).
pub fn normalize_repo(url: &str) -> String {
    let text = url.trim();
    let text = text
        .strip_prefix("git@")
        .map(|rest| rest.replacen(':', "/", 1))
        .unwrap_or_else(|| text.to_owned());
    let path = if let Some((_, rest)) = text.split_once("://") {
        rest.split_once('/')
    } else {
        text.split_once('/')
    };
    let Some((host, path)) = path else {
        return text
            .trim_end_matches(".git")
            .trim_end_matches('/')
            .to_ascii_lowercase();
    };
    let host = host
        .rsplit_once('@')
        .map_or(host, |(_, host)| host)
        .to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let path = path
        .trim_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if host.is_empty() {
        path
    } else {
        format!("{host}/{path}")
    }
}

pub fn find_removed(profile: &Path, candidate: &str) -> Option<RemovedEntry> {
    let candidate = candidate.trim();
    if candidate.is_empty() {
        return None;
    }
    let removed = load_removed_entries(profile);
    if removed.is_empty() {
        return None;
    }
    let normalized = normalize_repo(candidate);
    removed.into_iter().find(|entry| {
        entry.name.eq_ignore_ascii_case(candidate)
            || entry.name.eq_ignore_ascii_case(&normalized)
            || (!entry.repo.is_empty() && normalize_repo(&entry.repo) == normalized)
    })
}

fn require_catalog_source(profile: &Path) -> Result<()> {
    if live_catalog_source().is_some() {
        return Ok(());
    }
    let Some(dir) = catalog_dir(profile) else {
        bail!(
            "no plugin catalog configured: place curated catalog YAML files in `{}/plugin-catalog`, or set HERMES_PLUGIN_CATALOG_DIR or HERMES_PLUGIN_CATALOG_URL",
            profile.display()
        );
    };
    if !dir.is_dir() {
        bail!(
            "plugin catalog directory '{}' does not exist; set HERMES_PLUGIN_CATALOG_URL or create the directory",
            dir.display()
        );
    }
    Ok(())
}

pub(crate) fn search(profile: &Path, term: &str, json: bool) -> Result<()> {
    require_catalog_source(profile)?;
    let (entries, warnings) = load_catalog_live(profile);
    let matches = filter_entries(&entries, term);
    if json {
        let rows = matches
            .iter()
            .map(|entry| {
                let mut row = entry.to_json();
                row["needs_newer_hermes"] = match catalog_hermes_error(entry) {
                    Some(reason) => Value::String(reason),
                    None => Value::Null,
                };
                row
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "query": term,
                "results": rows,
            }))?
        );
        return Ok(());
    }
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    if matches.is_empty() {
        if term.trim().is_empty() {
            println!("No catalog entries available.");
        } else {
            println!("No catalog entries matched '{}'", term.trim());
        }
        return Ok(());
    }
    println!();
    for entry in matches {
        let version = if entry.version.is_empty() {
            String::new()
        } else {
            format!(" v{}", entry.version)
        };
        println!(
            "{} [{}] {}{} pinned @ {}",
            entry.name,
            entry.tier,
            entry.category,
            version,
            &entry.sha[..8]
        );
        if !entry.description.is_empty() {
            println!("  {}", entry.description.replace('\n', " "));
        }
        println!("  {}", entry.capability_summary());
    }
    println!();
    println!("Details: hermes plugins info <name>    Install: hermes plugins install <name>");
    Ok(())
}

pub(crate) fn info(profile: &Path, name: &str) -> Result<()> {
    require_catalog_source(profile)?;
    let (entries, _warnings) = load_catalog_live(profile);
    let Some(entry) = entries
        .into_iter()
        .find(|entry| entry.name == name.trim().to_lowercase())
    else {
        bail!("'{name}' is not in the Hermes plugin catalog");
    };
    println!();
    println!("{} [{}]", entry.name, entry.tier);
    if !entry.description.is_empty() {
        println!("{}", entry.description);
    }
    println!();
    for (label, value) in [
        ("Repo", entry.repo.clone()),
        ("Subdir", entry.subdir.clone()),
        ("Version", entry.version.clone()),
        ("Pinned SHA", entry.sha.clone()),
        ("Maintainer", entry.maintainer.clone()),
        ("Requires", entry.requires_hermes.clone()),
        ("Platforms", entry.platforms.join(", ")),
        ("Docs", entry.docs_url.clone()),
    ] {
        if !value.is_empty() {
            println!("{label:<12} {value}");
        }
    }
    println!();
    println!(
        "Tools:       {}",
        entry.capabilities.provides_tools.join(", ")
    );
    println!(
        "Hooks:       {}",
        entry.capabilities.provides_hooks.join(", ")
    );
    println!(
        "Middleware:  {}",
        entry.capabilities.provides_middleware.join(", ")
    );
    println!(
        "Env vars:    {}",
        entry.capabilities.requires_env.join(", ")
    );
    println!();
    if let Some(removed) =
        find_removed(profile, &entry.name).or_else(|| find_removed(profile, &entry.repo))
    {
        println!(
            "\u{2717} REMOVED from catalog: {}",
            removed_detail(&removed)
        );
        println!();
    }
    if let Some(reason) = platform_error(&entry).or_else(|| catalog_hermes_error(&entry)) {
        println!("\u{26a0} {reason} Update Hermes to install it.");
        println!();
    }
    println!("Install:     hermes plugins install {}", entry.name);
    println!();
    Ok(())
}
