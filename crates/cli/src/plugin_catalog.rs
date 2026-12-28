//! Curated plugin catalog: `plugin-catalog/*.yaml` parsing, `removed.yaml` kill list, and the
//! live JSON catalog (`entries` + `removed`) fetched through the deterministic download seam.
//!
//! Mirrors the in-tree format and validation rules of pinned upstream
//! `hermes_cli/plugin_catalog.py`. Callers may configure the local catalog directory with
//! `HERMES_PLUGIN_CATALOG_DIR` / `<profile>/plugin-catalog` and/or a live catalog JSON source
//! with `HERMES_PLUGIN_CATALOG_URL` (https, loopback HTTP under the explicit test seam, or a
//! local path). Live entries and removals are unioned with the local kill list.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use hermes_config::document as doc;
use serde_json::Value;

use crate::plugin_download::{MAX_CATALOG_BYTES, fetch_text};

const LIVE_CATALOG_TTL_SECONDS: f64 = 6.0 * 60.0 * 60.0;
const LIVE_CATALOG_MAX_STALE_SECONDS: f64 = 24.0 * 60.0 * 60.0;
const LIVE_CATALOG_FAILURE_TTL_SECONDS: f64 = 60.0;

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
    pub image: String,
    pub screenshots: Vec<String>,
    pub readme: bool,
    pub title: String,
    pub onboarding: bool,
    pub default: bool,
    pub known_issues: Vec<String>,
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
            "image": self.image,
            "screenshots": self.screenshots,
            "readme": self.readme,
            "title": self.title,
            "onboarding": self.onboarding,
            "default": self.default,
            "platforms": self.platforms,
            "known_issues": self.known_issues,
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

/// Catalog images may only come from GitHub: the Desktop catalog browser never fans out to
/// third-party hosts (mirrors upstream `is_allowed_image_url`).
fn allowed_image_url(value: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(value.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "raw.githubusercontent.com"
        || host == "github.com"
        || host.ends_with(".githubusercontent.com")
}

fn valid_default_spec(spec: &str) -> bool {
    let spec = spec.trim();
    !spec.is_empty()
        && spec.split(',').all(|clause| {
            let clause = clause.trim();
            let rest = [">=", "<=", "==", "!=", ">", "<"]
                .iter()
                .find_map(|operator| clause.strip_prefix(operator).map(|rest| rest.trim()));
            let Some(rest) = rest else {
                return false;
            };
            !rest.is_empty()
                && rest
                    .trim_start_matches(['v', 'V'])
                    .split('.')
                    .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        })
}

fn default_here(raw: Option<&Value>) -> bool {
    match raw {
        Some(Value::Bool(true)) => true,
        Some(Value::String(spec)) if valid_default_spec(spec) => {
            version_satisfies(spec, &running_hermes_version())
        }
        _ => false,
    }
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
    let mut image = map
        .get("image")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !image.is_empty() && !allowed_image_url(&image) {
        warnings.push(format!(
            "Plugin catalog: {label}: ignoring image {image:?} (must be https on a GitHub host)"
        ));
        image.clear();
    }
    let raw_screenshots = string_list(map.get("screenshots"));
    let screenshots = raw_screenshots
        .iter()
        .filter(|url| allowed_image_url(url))
        .cloned()
        .collect::<Vec<_>>();
    if screenshots.len() != raw_screenshots.len() {
        warnings.push(format!(
            "Plugin catalog: {label}: ignoring screenshots off GitHub hosts"
        ));
    }
    let mut default = default_here(map.get("default"));
    if default && !matches!(tier.as_str(), "official" | "verified") {
        warnings.push(format!(
            "Plugin catalog: {label}: ignoring default: true (tier {tier}; only official/verified entries ship by default)"
        ));
        default = false;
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
        image,
        screenshots,
        readme: map
            .get("readme")
            .is_none_or(|value| value != &Value::Bool(false)),
        title: map
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        onboarding: map.get("onboarding").and_then(Value::as_bool) == Some(true),
        default,
        known_issues: string_list(map.get("known_issues")),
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

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(default)
}

fn catalog_now() -> f64 {
    if let Some(value) = std::env::var("HERMES_PLUGIN_CATALOG_NOW")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
    {
        return value;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn catalog_ttl_seconds() -> f64 {
    env_f64(
        "HERMES_PLUGIN_CATALOG_TTL_SECONDS",
        LIVE_CATALOG_TTL_SECONDS,
    )
}

fn catalog_max_stale_seconds() -> f64 {
    env_f64(
        "HERMES_PLUGIN_CATALOG_MAX_STALE_SECONDS",
        LIVE_CATALOG_MAX_STALE_SECONDS,
    )
}

fn catalog_failure_ttl_seconds() -> f64 {
    env_f64(
        "HERMES_PLUGIN_CATALOG_FAILURE_TTL_SECONDS",
        LIVE_CATALOG_FAILURE_TTL_SECONDS,
    )
}

fn live_cache_path(profile: &Path) -> PathBuf {
    profile.join("cache").join("plugin-catalog.json")
}

fn live_failure_path(profile: &Path) -> PathBuf {
    profile.join("cache").join("plugin-catalog.failure")
}

fn live_source_path(profile: &Path) -> PathBuf {
    profile.join("cache").join("plugin-catalog.source")
}

/// A pre-existing cache without the source sidecar (manual seed/older layout) is accepted; a
/// cache written for another `HERMES_PLUGIN_CATALOG_URL` is not.
fn cache_source_matches(profile: &Path, source: &str) -> bool {
    match fs::read_to_string(live_source_path(profile)) {
        Ok(recorded) => recorded.trim() == source.trim(),
        Err(_) => true,
    }
}

fn write_cache_source(profile: &Path, source: &str) {
    let path = live_source_path(profile);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{source}\n"));
}

fn file_mtime_epoch(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64()),
    )
}

fn valid_live_payload(data: &Value) -> bool {
    data.as_object()
        .is_some_and(|map| map.get("entries").is_some_and(Value::is_array))
}

fn read_cache_object(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    valid_live_payload(&data).then_some(data)
}

fn atomic_write_cache(path: &Path, data: &Value) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let temporary = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("plugin-catalog.json"),
        std::process::id(),
        stamp
    ));
    let Ok(bytes) = serde_json::to_vec(data) else {
        return;
    };
    if fs::write(&temporary, bytes).is_err() {
        let _ = fs::remove_file(&temporary);
        return;
    }
    if fs::rename(&temporary, path).is_err() {
        let _ = fs::remove_file(path);
        if fs::rename(&temporary, path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }
}

fn clear_failure_window(profile: &Path) {
    let _ = fs::remove_file(live_failure_path(profile));
}

fn mark_failure_window(profile: &Path, until: f64) {
    let path = live_failure_path(profile);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{until}\n"));
}

fn failure_window_active(profile: &Path, now: f64) -> bool {
    let Ok(text) = fs::read_to_string(live_failure_path(profile)) else {
        return false;
    };
    text.trim()
        .parse::<f64>()
        .ok()
        .is_some_and(|until| now < until)
}

fn stale_live_cache(profile: &Path, cache: &Path, now: f64, source: &str) -> Option<Value> {
    if !cache_source_matches(profile, source) {
        return None;
    }
    let data = read_cache_object(cache)?;
    let stale_limit = catalog_max_stale_seconds();
    if let Some(modified) = file_mtime_epoch(cache)
        && now - modified > stale_limit
    {
        let mut object = data.as_object().cloned().unwrap_or_default();
        object.insert("entries".to_owned(), Value::Array(Vec::new()));
        return Some(Value::Object(object));
    }
    Some(data)
}

/// Fetch the live catalog JSON with a disk cache (`<profile>/cache/plugin-catalog.json`), a
/// success TTL, a bounded stale window and a failed-fetch backoff window. `force` bypasses both
/// cache windows. Returns `None` on any failure so callers fall back to the in-tree catalog.
pub fn fetch_live_catalog(profile: &Path, force: bool) -> Option<Value> {
    let now = catalog_now();
    let cache = live_cache_path(profile);
    let source = live_catalog_source()?;
    if !force
        && cache_source_matches(profile, &source)
        && let Some(modified) = file_mtime_epoch(&cache)
        && now - modified < catalog_ttl_seconds()
        && let Some(data) = read_cache_object(&cache)
    {
        clear_failure_window(profile);
        return Some(data);
    }
    if !force && failure_window_active(profile, now) {
        return stale_live_cache(profile, &cache, now, &source);
    }
    let fetched = fetch_text(&source, "plugin catalog", MAX_CATALOG_BYTES)
        .and_then(|text| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                .map_err(|error| anyhow::anyhow!("invalid live catalog JSON: {error}"))
        })
        .ok()
        .filter(valid_live_payload);
    match fetched {
        Some(data) => {
            atomic_write_cache(&cache, &data);
            write_cache_source(profile, &source);
            clear_failure_window(profile);
            Some(data)
        }
        None => {
            mark_failure_window(profile, now + catalog_failure_ttl_seconds());
            stale_live_cache(profile, &cache, now, &source)
        }
    }
}

fn parse_epoch_iso(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(parsed.timestamp() as f64 + f64::from(parsed.timestamp_subsec_nanos()) / 1e9);
    }
    if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return Some(parsed.and_utc().timestamp() as f64);
    }
    None
}

fn live_generated_time(data: &Value) -> Option<f64> {
    data.get("generated_at")
        .and_then(Value::as_str)
        .and_then(parse_epoch_iso)
}

fn catalog_worktree_mtime(dir: &Path) -> Option<f64> {
    fn walk(dir: &Path, count: &mut usize, newest: &mut Option<f64>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if *count >= 2_000 {
                return;
            }
            let path = entry.path();
            if path.is_symlink() {
                continue;
            }
            if path.is_dir() {
                walk(&path, count, newest);
            } else if path.is_file() {
                *count += 1;
                if let Some(modified) = file_mtime_epoch(&path)
                    && newest.is_none_or(|current| modified > current)
                {
                    *newest = Some(modified);
                }
            }
        }
    }
    let mut count = 0;
    let mut newest = None;
    walk(dir, &mut count, &mut newest);
    newest
}

/// Commit time (epoch) of the last change to this checkout's `plugin-catalog/`, falling back to
/// the newest checked-out catalog file mtime on treeless/offline clones; `None` outside a git
/// checkout (a release install's in-tree copy defers to the live doc).
pub(crate) fn in_tree_catalog_time(profile: &Path) -> Option<f64> {
    let dir = catalog_dir(profile)?;
    let root = dir.parent()?;
    if !root.join(".git").exists() {
        return None;
    }
    let relative = dir
        .strip_prefix(root)
        .unwrap_or(Path::new("plugin-catalog"))
        .to_string_lossy()
        .into_owned();
    let args = vec![
        std::ffi::OsString::from("-C"),
        root.as_os_str().to_owned(),
        std::ffi::OsString::from("log"),
        std::ffi::OsString::from("-1"),
        std::ffi::OsString::from("--format=%ct"),
        std::ffi::OsString::from("--"),
        std::ffi::OsString::from(relative),
    ];
    if let Ok(output) = crate::plugin_git::run_git_os(None, &args, Duration::from_secs(5))
        && output.success
        && let Ok(epoch) = output.stdout.trim().parse::<f64>()
    {
        return Some(epoch);
    }
    catalog_worktree_mtime(&dir)
}

fn prefer_in_tree_entry(
    tree: &CatalogEntry,
    live: &CatalogEntry,
    tree_is_newer: Option<bool>,
) -> bool {
    if tree.sha.eq_ignore_ascii_case(&live.sha) {
        return false;
    }
    if let Some(newer) = tree_is_newer {
        return newer;
    }
    if !tree.version.is_empty() && !live.version.is_empty() {
        if let (Some(tree_version), Some(live_version)) =
            (version_tuple(&tree.version), version_tuple(&live.version))
        {
            return tree_version > live_version;
        }
        return tree.version > live.version;
    }
    false
}

fn merge_curated_fields(live: &CatalogEntry, tree: &CatalogEntry, raw: &Value) -> CatalogEntry {
    if !tree.sha.eq_ignore_ascii_case(&live.sha) {
        return live.clone();
    }
    let mut merged = live.clone();
    let raw_map = raw.as_object();
    let carries = |key: &str| raw_map.is_some_and(|map| map.contains_key(key));
    if !carries("title") && merged.title.is_empty() && !tree.title.is_empty() {
        merged.title = tree.title.clone();
    }
    if !carries("onboarding") {
        merged.onboarding = tree.onboarding;
    }
    if !carries("default") {
        merged.default = tree.default;
    }
    merged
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
    profile: &Path,
    data: &Value,
    label: &str,
    local_override: Option<&[CatalogEntry]>,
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
    let local_owned;
    let local: &[CatalogEntry] = match local_override {
        Some(entries) => entries,
        None => {
            local_owned = catalog_dir(profile)
                .map(|dir| load_catalog(&dir).0)
                .unwrap_or_default();
            &local_owned
        }
    };
    let local_by_name: BTreeMap<&str, &CatalogEntry> = local
        .iter()
        .map(|entry| (entry.name.as_str(), entry))
        .collect();
    let live_time = live_generated_time(data);
    let tree_time = in_tree_catalog_time(profile);
    let tree_is_newer = match (tree_time, live_time) {
        (Some(tree), Some(live)) => Some(tree > live),
        _ => None,
    };
    let raw_by_name: BTreeMap<&str, &Value> = raw_entries
        .iter()
        .filter_map(|raw| {
            let name = raw.get("name").and_then(Value::as_str)?;
            Some((name, raw))
        })
        .collect();
    let merged = entries
        .into_iter()
        .map(|live| {
            let Some(tree) = local_by_name.get(live.name.as_str()) else {
                return live;
            };
            if prefer_in_tree_entry(tree, &live, tree_is_newer) {
                (*tree).clone()
            } else {
                let raw = raw_by_name
                    .get(live.name.as_str())
                    .copied()
                    .unwrap_or(&Value::Null);
                merge_curated_fields(&live, tree, raw)
            }
        })
        .collect();
    let removed = map
        .get("removed")
        .map(|raw| removed_items(Some(raw)))
        .unwrap_or_default();
    Some((merged, removed, warnings))
}

/// Load the effective curated catalog: the live JSON document (disk cache + TTL + failure
/// backoff, newer-pin merge against the in-tree catalog) when configured and valid, else the
/// local `plugin-catalog/` directory. Live validation warnings are returned for presentation.
pub fn load_catalog_live(profile: &Path) -> (Vec<CatalogEntry>, Vec<String>) {
    let mut warnings = Vec::new();
    let local_owned = catalog_dir(profile).map(|dir| load_catalog(&dir));
    let local_entries = local_owned
        .as_ref()
        .map(|(entries, _)| entries.as_slice())
        .unwrap_or(&[]);
    if live_catalog_source().is_some() {
        if let Some(data) = fetch_live_catalog(profile, false) {
            if let Some((entries, _removed, live_warnings)) =
                parse_live_payload(profile, &data, "live", Some(local_entries))
            {
                warnings.extend(live_warnings);
                return (entries, warnings);
            }
            warnings.push(
                "Plugin catalog: live payload is not a valid non-empty catalog; using in-tree catalog"
                    .to_owned(),
            );
        } else {
            warnings.push(
                "Plugin catalog: live fetch failed; using in-tree catalog if available".to_owned(),
            );
        }
    }
    if let Some((entries, mut local_warnings)) = local_owned {
        warnings.append(&mut local_warnings);
        return (entries, warnings);
    }
    (Vec::new(), warnings)
}

/// Every removal entry from both the live catalog (cached/fetched) and the local `removed.yaml`
/// kill list.
pub fn load_removed_entries(profile: &Path) -> Vec<RemovedEntry> {
    let mut removed = Vec::new();
    if live_catalog_source().is_some()
        && let Some(data) = fetch_live_catalog(profile, false)
        && let Some(raw) = data.get("removed")
    {
        removed.extend(removed_items(Some(raw)));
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
        ("Image", entry.image.clone()),
        ("Maintainer", entry.maintainer.clone()),
        ("Requires", entry.requires_hermes.clone()),
        ("Platforms", entry.platforms.join(", ")),
        ("Docs", entry.docs_url.clone()),
    ] {
        if !value.is_empty() {
            println!("{label:<12} {value}");
        }
    }
    if !entry.title.is_empty() {
        println!("{:<12} {}", "Title", entry.title);
    }
    if !entry.known_issues.is_empty() {
        println!("{:<12} {}", "Known issues", entry.known_issues.join("; "));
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
