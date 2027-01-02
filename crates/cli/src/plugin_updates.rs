//! Plugin provenance, update checks, update-all planning, adopt and trust-update-url.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::plugin_cadence;
use crate::plugin_catalog;
use crate::plugin_download::{MAX_FEED_BYTES, fetch_text, https_update_url};
use crate::plugin_git;
use crate::plugin_install;
use crate::plugin_store::{
    catalog_block, modify_install_record, read_install_metadata, read_manifest_value,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckResult {
    pub name: String,
    pub class: String,
    pub current: Option<String>,
    pub latest: Option<String>,
    pub update_available: Option<bool>,
    pub needs_fixing: Option<String>,
    pub min_hermes: Option<String>,
    pub reason: String,
}

impl CheckResult {
    fn new(name: &str, class: &str) -> Self {
        Self {
            name: name.to_owned(),
            class: class.to_owned(),
            current: None,
            latest: None,
            update_available: None,
            needs_fixing: None,
            min_hermes: None,
            reason: String::new(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "class": self.class,
            "current": self.current,
            "latest": self.latest,
            "update_available": self.update_available,
            "needs_fixing": self.needs_fixing,
            "min_hermes": self.min_hermes,
            "reason": self.reason,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Provenance {
    pub name: String,
    pub class: String,
    pub path: PathBuf,
    pub row: Option<Map<String, Value>>,
    pub saved_update_url: Option<String>,
}

fn is_skipped_plugin_dir(name: &str) -> bool {
    name.starts_with('.')
        || name.starts_with("__")
        || matches!(name, ".git" | "node_modules" | "__pycache__")
}

fn dir_has_manifest(dir: &Path) -> bool {
    ["plugin.yaml", "plugin.yml", "plugin.json"]
        .iter()
        .any(|name| dir.join(name).is_file())
}

fn source_prefix(source: &str) -> Option<&'static str> {
    if source.starts_with("local:") {
        Some("local")
    } else if source.starts_with("archive:") {
        Some("archive")
    } else {
        None
    }
}

fn classify(directory: &Path, row: Option<&Map<String, Value>>) -> (String, Option<String>) {
    let has_git = directory.join(".git").exists();
    let source = row
        .and_then(|record| record.get("source"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if row.is_some() && has_git {
        return ("git".to_owned(), None);
    }
    if row.is_none() && has_git {
        return (
            "self-cloned".to_owned(),
            plugin_git::git_origin_url(directory),
        );
    }
    if row.is_none() && !has_git {
        return ("manual".to_owned(), None);
    }
    // row present, no .git
    if let Some(prefix) = source_prefix(source) {
        return (prefix.to_owned(), None);
    }
    let saved_url = row
        .and_then(|record| record.get("update_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if saved_url.is_some() {
        // Feed-tracked install (including bundle/archive updates applied from a feed).
        return ("git".to_owned(), None);
    }
    ("drift".to_owned(), None)
}

pub(crate) fn plugins_provenance(plugins_dir: &Path) -> Vec<Provenance> {
    let rows = crate::plugin_store::read_install_metadata(
        plugins_dir.parent().unwrap_or_else(|| Path::new(".")),
    )
    .unwrap_or_default();
    let Ok(entries) = fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut dirs = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    dirs.sort();
    let mut out = Vec::new();
    for directory in dirs {
        let Some(name) = directory.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !directory.is_dir() || is_skipped_plugin_dir(name) {
            continue;
        }
        let row = rows.get(name).and_then(Value::as_object).cloned();
        if row.is_none() && !directory.join(".git").exists() && !dir_has_manifest(&directory) {
            continue;
        }
        let (class, _origin_url) = classify(&directory, row.as_ref());
        let saved_update_url = row
            .as_ref()
            .and_then(|record| record.get("update_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        out.push(Provenance {
            name: name.to_owned(),
            class,
            path: directory,
            row,
            saved_update_url,
        });
    }
    out
}

fn manifest_field(plugin_dir: &Path, key: &str) -> Option<String> {
    let manifest = read_manifest_value(plugin_dir);
    manifest
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn self_cloned_next_step(path: &Path) -> String {
    if path.is_symlink() {
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        return format!(
            "linked to {}; pull updates in that checkout",
            real.display()
        );
    }
    "self-cloned; run `hermes plugins adopt` first".to_owned()
}

pub(crate) fn held_for_newer_hermes(result: &CheckResult) -> Option<String> {
    let spec = result.min_hermes.as_deref()?.trim();
    if spec.is_empty() {
        return None;
    }
    let current = plugin_catalog::running_hermes_version();
    if plugin_catalog::version_satisfies(spec, &current) {
        return None;
    }
    Some(format!("needs Hermes {spec}; this is {current}"))
}

pub(crate) fn check_local_provenance(prov: &Provenance) -> CheckResult {
    let mut result = CheckResult::new(&prov.name, &prov.class);
    match prov.class.as_str() {
        "manual" => {
            result.reason = "no provenance; not auto-updatable".to_owned();
            return result;
        }
        "drift" => {
            let source = prov
                .row
                .as_ref()
                .and_then(|row| row.get("source"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            result.reason = format!(
                "provenance drift — sidecar records {source:?} but the dir has no .git; reinstall from the recorded source"
            );
            return result;
        }
        "self-cloned" => {
            result.reason = self_cloned_next_step(&prov.path);
            return result;
        }
        "local" => {
            result.reason = "local install; run `hermes plugins update <name>` to reinstall from the recorded source".to_owned();
            return result;
        }
        "archive" => {
            result.reason = "archive install; run `hermes plugins update <name>` to reinstall from the recorded archive".to_owned();
            return result;
        }
        _ => {}
    }
    let row = prov.row.clone().unwrap_or_default();
    result.current = row
        .get("revision")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if row.get("pinned").and_then(Value::as_bool) == Some(true) {
        result.update_available = Some(false);
        let current = result.current.as_deref().unwrap_or_default();
        result.reason = format!(
            "pinned @ {}",
            if current.len() >= 12 {
                &current[..12]
            } else if current.is_empty() {
                "sha"
            } else {
                current
            }
        );
        return result;
    }
    let saved = row
        .get("update_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let claimed = manifest_field(&prov.path, "update_url");
    match (&saved, &claimed) {
        (None, Some(claimed)) => {
            result.needs_fixing = Some(format!(
                "manifest declares update_url {claimed:?} but no url was saved at install; run `hermes plugins trust-update-url` after review"
            ));
            return result;
        }
        (Some(saved), Some(claimed)) if saved != claimed => {
            result.needs_fixing = Some(format!(
                "update_url mismatch: saved {saved:?}, manifest declares {claimed:?}; run `hermes plugins trust-update-url` after review"
            ));
            return result;
        }
        (Some(saved), None) => {
            result.needs_fixing = Some(format!(
                "update_url mismatch: saved {saved:?}, manifest declares no update_url; run `hermes plugins trust-update-url` after review"
            ));
            return result;
        }
        _ => {}
    }
    result
}

pub(crate) fn check_provenanced(
    prov: &Provenance,
    fetch: &dyn Fn(&str) -> Result<String>,
    ls_remote: &dyn Fn(&str) -> Result<String>,
    catalog_entries: &[plugin_catalog::CatalogEntry],
    removed: &[plugin_catalog::RemovedEntry],
) -> CheckResult {
    let row = prov.row.clone().unwrap_or_default();
    if let Some(block) = catalog_block(&row).filter(|block| block.get("name").is_some()) {
        let catalog_name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut result = CheckResult::new(&prov.name, "catalog");
        result.current = row
            .get("revision")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if row.get("allow_removed").and_then(Value::as_bool) != Some(true) {
            let repo = block
                .get("repo")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let source = row
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .split('#')
                .next()
                .unwrap_or_default()
                .to_owned();
            for candidate in [catalog_name.as_str(), repo.as_str(), source.as_str()] {
                if candidate.is_empty() {
                    continue;
                }
                let normalized = plugin_catalog::normalize_repo(candidate);
                if let Some(removed_entry) = removed.iter().find(|entry| {
                    entry.name.eq_ignore_ascii_case(candidate)
                        || entry.name.eq_ignore_ascii_case(&normalized)
                        || (!entry.repo.is_empty()
                            && plugin_catalog::normalize_repo(&entry.repo) == normalized)
                }) {
                    result.reason = format!(
                        "removed from catalog: {}",
                        if removed_entry.reason.is_empty() {
                            "no reason recorded"
                        } else {
                            &removed_entry.reason
                        }
                    );
                    return result;
                }
            }
        }
        let Some(entry) = catalog_entries
            .iter()
            .find(|entry| entry.name == catalog_name)
        else {
            result.reason = "catalog entry is unavailable; installed pin retained".to_owned();
            return result;
        };
        let installed = block
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let pin = block
            .get("pin")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        result.latest = Some(entry.sha.to_ascii_lowercase());
        result.update_available = Some(
            !(installed == entry.sha.to_ascii_lowercase() || pin == entry.sha.to_ascii_lowercase()),
        );
        result.min_hermes = Some(entry.requires_hermes.clone()).filter(|value| !value.is_empty());
        return result;
    }
    let mut result = check_local_provenance(prov);
    if !result.reason.is_empty() || result.needs_fixing.is_some() {
        return result;
    }
    if let Some(saved) = prov.saved_update_url.as_deref() {
        let feed_text = match fetch(saved) {
            Ok(text) => text,
            Err(error) => {
                result.reason = format!("feed fetch failed: {error:#}");
                return result;
            }
        };
        let feed = match plugin_install::parse_feed(&feed_text) {
            Ok(feed) => feed,
            Err(error) => {
                result.reason = format!("feed unparseable: {error}");
                return result;
            }
        };
        result.latest = Some(feed.version.clone());
        result.min_hermes = feed.min_hermes.clone();
        let feed_git = feed.artifacts.get("git").cloned().unwrap_or_default();
        if matches!(feed_git.len(), 40 | 64) && feed_git.chars().all(|ch| ch.is_ascii_hexdigit()) {
            let Some(current) = result.current.clone() else {
                result.update_available = None;
                result.reason =
                    "feed declares a git sha but the install records no full revision sha to compare".to_owned();
                return result;
            };
            if !matches!(current.len(), 40 | 64)
                || !current.chars().all(|ch| ch.is_ascii_hexdigit())
            {
                result.update_available = None;
                result.reason =
                    "feed declares a git sha but the install records no full revision sha to compare".to_owned();
                return result;
            }
            result.latest = Some(feed_git.to_ascii_lowercase());
            result.update_available = Some(!feed_git.eq_ignore_ascii_case(&current));
            return result;
        }
        let Some(installed_version) = manifest_field(&prov.path, "version") else {
            result.update_available = None;
            result.reason = format!(
                "feed declares version {:?} but the installed plugin.yaml records no version to compare",
                feed.version
            );
            return result;
        };
        result.current = Some(installed_version.clone());
        result.update_available =
            plugin_catalog::version_is_newer(&feed.version, &installed_version);
        if result.update_available.is_none() {
            result.reason = format!(
                "cannot compare feed version {:?} with installed version {installed_version:?}",
                feed.version
            );
        }
        return result;
    }
    let source = row
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default();
    if source.is_empty() {
        result.reason = "no recorded source".to_owned();
        return result;
    }
    match ls_remote(&source) {
        Ok(head) => {
            result.latest = if head.is_empty() {
                None
            } else {
                Some(head.clone())
            };
            result.update_available =
                Some(!head.is_empty() && Some(head.clone()) != result.current);
        }
        Err(error) => {
            result.reason = format!("ls-remote failed: {error}");
        }
    }
    result
}

pub(crate) fn run_checks(root: &Path) -> Vec<CheckResult> {
    let plugins_dir = root.join("plugins");
    let provenance = plugins_provenance(&plugins_dir);
    let (catalog_entries, _) = plugin_catalog::load_catalog_live(root);
    let removed = plugin_catalog::load_removed_entries(root);
    let fetch = |url: &str| fetch_text(url, "plugin update feed", MAX_FEED_BYTES);
    let ls_remote = |source: &str| plugin_git::git_ls_remote(source);
    let mut results = provenance
        .iter()
        .map(|prov| check_provenanced(prov, &fetch, &ls_remote, &catalog_entries, &removed))
        .collect::<Vec<_>>();
    let options = hermes_tools::plugins::PluginDiscoveryOptions::from_env();
    let (entrypoints, _) =
        hermes_tools::plugins::discover_entrypoint_manifests(&options.entry_point_paths);
    for manifest in entrypoints {
        if results.iter().any(|row| row.name == manifest.name) {
            continue;
        }
        results.push(check_pip_entrypoint(&manifest));
    }
    results
}

/// Resolve the PyPI JSON probe base (`HERMES_PLUGIN_PYPI_BASE` is a deterministic loopback/seam
/// override; default is the public PyPI JSON API).
fn pypi_base() -> String {
    std::env::var("HERMES_PLUGIN_PYPI_BASE")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://pypi.org".to_owned())
}

fn percent_encode_path(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// PyPI JSON API latest version for a distribution; `None` when unknown / not on PyPI.
pub(crate) fn pypi_latest(dist: &str) -> Option<String> {
    let dist = dist.trim();
    if dist.is_empty() {
        return None;
    }
    let url = format!("{}/pypi/{}/json", pypi_base(), percent_encode_path(dist));
    let text = fetch_text(&url, "PyPI package metadata", MAX_FEED_BYTES).ok()?;
    let data = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()?;
    data.get("info")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
}

/// Stateless pip world: one entry-point manifest vs its owning distribution on PyPI.
pub(crate) fn check_pip_entrypoint(
    manifest: &hermes_tools::plugins::PluginManifest,
) -> CheckResult {
    let mut result = CheckResult::new(&manifest.name, "pip");
    let distribution = manifest
        .distribution
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let Some(distribution) = distribution else {
        result.reason =
            "entry point has no owning distribution metadata; cannot determine what to check"
                .to_owned();
        return result;
    };
    let current = manifest.version.trim();
    if current.is_empty() {
        result.reason = format!("distribution {distribution:?} not importable");
        return result;
    }
    result.current = Some(current.to_owned());
    let Some(latest) = pypi_latest(distribution) else {
        result.reason = "unknown (not on PyPI)".to_owned();
        return result;
    };
    result.latest = Some(latest.clone());
    result.update_available = plugin_catalog::version_is_newer(&latest, current);
    if result.update_available.is_none() {
        result.reason =
            format!("cannot compare PyPI version {latest:?} with installed {current:?}");
    }
    result
}

fn status_text(row: &CheckResult) -> String {
    if let Some(fixing) = &row.needs_fixing {
        return format!("needs fixing: {fixing}");
    }
    match row.update_available {
        Some(true) => match held_for_newer_hermes(row) {
            Some(held) => format!("update available after updating Hermes ({held})"),
            None => "update available".to_owned(),
        },
        Some(false) => "up to date".to_owned(),
        None => {
            let reason = row.reason.trim();
            if reason.is_empty() {
                "unknown".to_owned()
            } else {
                format!("unknown: {reason}")
            }
        }
    }
}

pub(crate) fn check_updates(root: &Path, json: bool) -> Result<()> {
    let checked = plugin_cadence::snapshot_installs(root);
    let results = run_checks(root);
    plugin_cadence::record_check_results(root, &results, &checked);
    if json {
        let rows = results.iter().map(CheckResult::to_json).collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    println!();
    println!("Plugin updates");
    println!(
        "{:<20} {:<12} {:<14} {:<14} STATUS",
        "Name", "Class", "Current", "Latest"
    );
    for row in &results {
        let current = row.current.as_deref().unwrap_or("-");
        let current = if current.len() > 12 {
            &current[..12]
        } else {
            current
        };
        println!(
            "{:<20} {:<12} {:<14} {:<14} {}",
            row.name,
            row.class,
            current,
            row.latest.as_deref().unwrap_or("-"),
            status_text(row)
        );
    }
    println!();
    println!(
        "Check-only. Apply with: hermes plugins update <name>, or hermes plugins update to update them all"
    );
    Ok(())
}

fn find_installed(root: &Path, name: &str) -> Result<(String, PathBuf, Value)> {
    let Some((dir_name, dir, manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, name)
    else {
        bail!("Plugin '{name}' not found.\nList installed plugins: hermes plugins list");
    };
    Ok((dir_name, dir, manifest))
}

pub(crate) fn adopt(root: &Path, name: &str) -> Result<()> {
    let (dir_name, dir, _manifest) = find_installed(root, name)?;
    let metadata = read_install_metadata(root)?;
    let row = metadata.get(&dir_name).and_then(Value::as_object);
    let (class, origin_url) = classify(&dir, row);
    if class != "self-cloned" {
        bail!("Plugin '{name}' is {class}, not self-cloned — there is nothing to adopt.");
    }
    let Some(origin_url) = origin_url else {
        bail!(
            "Plugin '{name}' has no readable git origin remote. Add one (git remote add origin <url>) and retry."
        );
    };
    plugin_git::resolve_git_url(&origin_url)
        .map_err(|error| anyhow::anyhow!("The dir's origin url is not installable: {error}"))?;
    if metadata.contains_key(&dir_name) {
        bail!("Plugin '{name}' already has a provenance row.");
    }
    let revision = plugin_git::git_head_revision(&dir).unwrap_or_default();
    modify_install_record(root, &dir_name, |current| {
        if current.is_some() {
            bail!("Plugin '{name}' already has a provenance row.");
        }
        Ok(Some(serde_json::json!({
            "pinned": false,
            "revision": revision,
            "source": plugin_git::canonical_source(&origin_url, None),
        })))
    })?;
    let short = if revision.len() > 12 {
        &revision[..12]
    } else if revision.is_empty() {
        "unknown"
    } else {
        &revision
    };
    println!(
        "\u{2713} Adopted {name} (source: {origin_url}, revision: {short}). It is now a tracked git install."
    );
    Ok(())
}

pub(crate) fn trust_update_url(root: &Path, name: &str) -> Result<()> {
    let (dir_name, dir, _manifest) = find_installed(root, name)?;
    let metadata = read_install_metadata(root)?;
    let Some(row) = metadata.get(&dir_name).and_then(Value::as_object).cloned() else {
        bail!("Plugin '{name}' has no provenance row — nothing to trust. Reinstall it instead.");
    };
    let saved = row
        .get("update_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let claimed = manifest_field(&dir, "update_url");
    if claimed == saved {
        println!("Nothing to trust: '{name}' has no update_url mismatch.");
        return Ok(());
    }
    let normalized = match &claimed {
        Some(claimed) => Some(
            https_update_url(claimed)
                .map_err(|error| anyhow::anyhow!("Plugin '{name}' {error}. Not trusted."))?,
        ),
        None => None,
    };
    modify_install_record(root, &dir_name, |current| {
        let Some(mut updated) = current.and_then(|value| value.as_object().cloned()) else {
            bail!(
                "Plugin '{name}' has no provenance row — nothing to trust. Reinstall it instead."
            );
        };
        match &normalized {
            Some(url) => {
                updated.insert("update_url".to_owned(), Value::String(url.clone()));
            }
            None => {
                updated.remove("update_url");
            }
        }
        Ok(Some(Value::Object(updated)))
    })?;
    println!(
        "\u{2713} Trusted {name} update_url:\n  old: {}\n  new: {}",
        saved.as_deref().unwrap_or("(none)"),
        normalized.as_deref().unwrap_or("(none)")
    );
    Ok(())
}

pub(crate) struct UpdatePlan {
    pub movable: Vec<CheckResult>,
    pub skipped: Vec<(CheckResult, String)>,
    pub current: usize,
}

pub(crate) fn plan_update_all(
    results: Vec<CheckResult>,
    records: &Map<String, Value>,
) -> UpdatePlan {
    let mut plan = UpdatePlan {
        movable: Vec::new(),
        skipped: Vec::new(),
        current: 0,
    };
    for row in results {
        if let Some(fixing) = &row.needs_fixing {
            plan.skipped
                .push((row.clone(), format!("needs fixing: {fixing}")));
            continue;
        }
        if row.update_available == Some(true) {
            if let Some(held) = held_for_newer_hermes(&row) {
                plan.skipped.push((
                    row.clone(),
                    format!("update available after updating Hermes ({held})"),
                ));
                continue;
            }
            if plugin_cadence::held_with_ref(records.get(&row.name)) {
                plan.skipped.push((
                    row.clone(),
                    format!(
                        "held with --ref (installed off the catalog pin); `hermes plugins update {}` moves it",
                        row.name
                    ),
                ));
                continue;
            }
            if matches!(row.class.as_str(), "catalog" | "git" | "archive") {
                plan.movable.push(row);
            } else {
                plan.skipped.push((
                    row.clone(),
                    format!("{} distribution; Hermes does not upgrade it", row.class),
                ));
            }
            continue;
        }
        if row.update_available.is_none() || !row.reason.is_empty() {
            plan.skipped.push((row.clone(), row.reason.clone()));
        } else {
            plan.current += 1;
        }
    }
    plan
}

fn print_plan(plan: &UpdatePlan) {
    println!();
    println!("Plugin updates available");
    println!(
        "{:<4} {:<18} {:<14} {:<14} UPDATE",
        "#", "Plugin", "Current", "Latest"
    );
    for (index, row) in plan.movable.iter().enumerate() {
        let kind = match row.class.as_str() {
            "catalog" => "catalog re-pin",
            "archive" => "archive reinstall",
            _ => "git pull",
        };
        let current = row.current.as_deref().unwrap_or("-");
        let current = if current.len() > 12 {
            &current[..12]
        } else {
            current
        };
        let latest = row.latest.as_deref().unwrap_or("-");
        let latest = if latest.len() > 12 {
            &latest[..12]
        } else {
            latest
        };
        println!(
            "{:<4} {:<18} {:<14} {:<14} {}",
            index + 1,
            row.name,
            current,
            latest,
            kind
        );
    }
    for (row, reason) in &plan.skipped {
        println!("  skipped {} ({}): {reason}", row.name, row.class);
    }
}

pub(crate) fn update_all(root: &Path, yes: bool, yes_deps: bool, yes_node: bool) -> Result<bool> {
    println!("Checking installed plugins for updates...");
    let checked = plugin_cadence::snapshot_installs(root);
    let results = run_checks(root);
    plugin_cadence::record_check_results(root, &results, &checked);
    let records = checked;
    let plan = plan_update_all(results, &records);
    if plan.movable.is_empty() {
        for (row, reason) in &plan.skipped {
            println!("  skipped {} ({}): {reason}", row.name, row.class);
        }
        println!("\u{2713} No plugin updates to apply.");
        return Ok(true);
    }
    print_plan(&plan);
    let count = plan.movable.len();
    let tty = plugin_install::is_tty();
    if !yes {
        if !tty {
            bail!(
                "Not updating: no terminal to confirm. Re-run with --yes to update these {count} plugin(s)."
            );
        }
        print!("\nUpdate all {count}? [Y/n]: ");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .context("read confirmation")?;
        let answer = line.trim().to_ascii_lowercase();
        if !matches!(answer.as_str(), "" | "y" | "yes") {
            println!("Cancelled. Nothing was updated.");
            return Ok(true);
        }
    }
    let mut outcomes: Vec<(String, &'static str, String)> = Vec::new();
    for row in &plan.movable {
        println!("\n\u{2500}\u{2500} {}", row.name);
        match plugin_install::update_named_with_deps(
            root, &row.name, false, tty, yes_deps, yes_node,
        ) {
            Ok(true) => {
                let current = row.current.as_deref().unwrap_or("");
                let latest = row.latest.as_deref().unwrap_or("");
                outcomes.push((
                    row.name.clone(),
                    "updated",
                    format!(
                        "{}..{}",
                        &current[..current.len().min(8)],
                        &latest[..latest.len().min(8)]
                    ),
                ));
            }
            Ok(false) => outcomes.push((row.name.clone(), "current", String::new())),
            Err(error) => {
                let detail = format!("{error:#}");
                println!("Error: {detail}");
                outcomes.push((row.name.clone(), "failed", detail));
            }
        }
    }
    println!("\nSummary");
    for (name, status, detail) in &outcomes {
        let mark = match *status {
            "updated" => "\u{2713} updated",
            "current" => "= already current",
            _ => "\u{2717} failed",
        };
        if detail.is_empty() {
            println!("  {mark}  {name}");
        } else {
            println!("  {mark}  {name}  {detail}");
        }
    }
    Ok(!outcomes.iter().any(|(_, status, _)| *status == "failed"))
}
