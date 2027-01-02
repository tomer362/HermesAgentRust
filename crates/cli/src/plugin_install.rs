//! Plugin install and update core: local directories, ZIP archives, Git/catalog pins, feed updates,
//! manifest/permission/scan gates, user-file preservation and rollback-safe publication.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use serde_json::{Map, Value};

use crate::backup_archive::sha256_hex;
use crate::plugin_catalog::{self, CatalogEntry};
use crate::plugin_download::{MAX_FEED_BYTES, fetch_archive_bytes, fetch_text, https_update_url};
use crate::plugin_git;
use crate::plugin_scan::{format_scan_report, scan_plugin};
use crate::plugin_store::{
    self, MAX_PLUGIN_BYTES, carry_user_files, catalog_block, collect_user_files,
    copy_example_files, modify_install_metadata, read_install_metadata, read_record,
    stage_archive_plugin, stage_local_plugin, update_install_metadata, validate_install_manifest,
    write_catalog_sidecar,
};

#[derive(Clone, Debug)]
pub(crate) struct InstallOutcome {
    pub target: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct InstallOptions<'a> {
    pub force: bool,
    pub reference: Option<&'a str>,
    pub allow_removed: bool,
    pub enable: Option<bool>,
    pub no_deps: bool,
    pub yes_deps: bool,
    pub yes_node: bool,
    pub quiet: bool,
    pub catalog_hint: Option<&'a str>,
}

pub(crate) fn fetch_feed(update_url: &str) -> Result<Feed> {
    let text = fetch_text(update_url, "plugin update feed", MAX_FEED_BYTES)?;
    parse_feed(&text)
}

#[derive(Clone, Debug)]
pub(crate) struct Feed {
    pub version: String,
    pub min_hermes: Option<String>,
    pub artifacts: BTreeMap<String, String>,
    pub notes_url: Option<String>,
}

pub(crate) fn parse_feed(text: &str) -> Result<Feed> {
    let data =
        doc::parse_document(text).map_err(|error| anyhow::anyhow!("invalid feed YAML: {error}"))?;
    let Some(map) = data.as_object() else {
        bail!("feed must be a YAML mapping");
    };
    let version = map
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .ok_or_else(|| anyhow::anyhow!("feed missing 'version'"))?
        .to_owned();
    let min_hermes = map
        .get("min_hermes")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let notes_url = map
        .get("notes_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut artifacts = BTreeMap::new();
    if let Some(raw) = map.get("artifacts") {
        let Some(raw) = raw.as_object() else {
            bail!("feed artifacts must be a mapping");
        };
        if let Some(git) = raw.get("git")
            && !git.is_string()
            && !git.is_null()
        {
            bail!("feed artifacts.git must be a string");
        }
        for (key, value) in raw {
            if let Some(text) = value.as_str() {
                artifacts.insert(key.clone(), text.trim().to_owned());
            }
        }
    }
    Ok(Feed {
        version,
        min_hermes,
        artifacts,
        notes_url,
    })
}

pub(crate) fn is_tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn ask_yes(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }
}

fn normalize_exact_revision(reference: &str) -> Result<String> {
    let reference = reference.trim();
    if !matches!(reference.len(), 40 | 64) || !reference.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("--ref must be a full 40-character commit SHA.");
    }
    Ok(reference.to_ascii_lowercase())
}

/// Resolve `plugins.clone_timeout_seconds` (default 300, clamped to 3600). Invalid values warn
/// and fall back so a typo cannot make clone timeouts unbounded.
pub(crate) fn clone_timeout_seconds(root: &Path) -> u64 {
    let value = crate::profiles::read_config(root)
        .ok()
        .and_then(|text| {
            if text.trim().is_empty() {
                return None;
            }
            doc::parse_document(&text).ok()
        })
        .and_then(|config| {
            doc::get_path(&config, "plugins.clone_timeout_seconds")
                .ok()
                .flatten()
                .cloned()
        });
    clone_timeout_from_value(value.as_ref())
}

fn clone_timeout_from_value(value: Option<&Value>) -> u64 {
    match value {
        None => plugin_git::DEFAULT_CLONE_TIMEOUT_SECONDS,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(seconds) if seconds >= 1 => {
                let seconds = seconds as u64;
                if seconds > plugin_git::MAX_CLONE_TIMEOUT_SECONDS {
                    eprintln!(
                        "warning: plugins.clone_timeout_seconds exceeds {}s; clamping",
                        plugin_git::MAX_CLONE_TIMEOUT_SECONDS
                    );
                    plugin_git::MAX_CLONE_TIMEOUT_SECONDS
                } else {
                    seconds
                }
            }
            _ => {
                eprintln!(
                    "warning: plugins.clone_timeout_seconds must be a positive integer; using {}s",
                    plugin_git::DEFAULT_CLONE_TIMEOUT_SECONDS
                );
                plugin_git::DEFAULT_CLONE_TIMEOUT_SECONDS
            }
        },
        Some(_) => {
            eprintln!(
                "warning: plugins.clone_timeout_seconds must be a positive integer; using {}s",
                plugin_git::DEFAULT_CLONE_TIMEOUT_SECONDS
            );
            plugin_git::DEFAULT_CLONE_TIMEOUT_SECONDS
        }
    }
}

pub(crate) fn check_removed_candidates(
    root: &Path,
    candidates: &[&str],
    allow_removed: bool,
) -> Result<()> {
    if allow_removed {
        return Ok(());
    }
    for candidate in candidates {
        if let Some(removed) = plugin_catalog::find_removed(root, candidate) {
            bail!(
                "Plugin '{}' was removed from the Hermes plugin catalog and is blocked from installation: {}",
                removed.name,
                plugin_catalog::removed_detail(&removed)
            );
        }
    }
    Ok(())
}

fn scan_enabled(root: &Path) -> bool {
    let Ok(text) = crate::profiles::read_config(root) else {
        return true;
    };
    let Ok(config) = doc::parse_document(&text) else {
        return true;
    };
    doc::get_path(&config, "plugins.scan_on_install")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn scan_gate(
    root: &Path,
    stage: &Path,
    force: bool,
    interactive: bool,
    reviewed: bool,
) -> Result<()> {
    if !scan_enabled(root) {
        return Ok(());
    }
    let scan = scan_plugin(stage);
    if scan.is_dangerous() {
        bail!(
            "Security scan blocked plugin install: Blocked (dangerous verdict, {}). --force does not override a dangerous verdict.\n\n{}\n\nReview the findings above. Install only plugins from sources you trust. (Scanning can be configured via plugins.scan_on_install in config.yaml.)",
            scan.findings.len(),
            format_scan_report(&scan)
        );
    }
    if scan.verdict == "caution" {
        if force || reviewed {
            return Ok(());
        }
        if interactive
            && ask_yes(&format!(
                "Security scan found {} caution finding(s). Install anyway? [y/N]: ",
                scan.findings.len()
            ))
        {
            return Ok(());
        }
        bail!(
            "Security scan blocked plugin install: Requires confirmation (caution verdict, {} findings)\n\n{}\n\nReview the findings above. Install only plugins from sources you trust. (Scanning can be configured via plugins.scan_on_install in config.yaml.)",
            scan.findings.len(),
            format_scan_report(&scan)
        );
    }
    Ok(())
}

fn update_url_from_manifest(manifest: &Value) -> Result<Option<String>> {
    let Some(url) = manifest.get("update_url").and_then(Value::as_str) else {
        return Ok(None);
    };
    let url = url.trim();
    if url.is_empty() {
        return Ok(None);
    }
    https_update_url(url)
        .map(Some)
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn record_value(record: &Map<String, Value>) -> Value {
    Value::Object(record.clone())
}

fn local_identifier(identifier: &str) -> Option<LocalIdentifier> {
    if let Some(rest) = identifier.strip_prefix("file://") {
        let path = crate::plugin_download::file_url_path(&format!("file://{rest}"));
        if path.is_dir() {
            let git_checkout = path.join(".git").exists()
                || (path.join("HEAD").is_file() && path.join("objects").is_dir());
            if git_checkout {
                return None;
            }
            return Some(LocalIdentifier::Directory(path));
        }
        if path.is_file() {
            if path.extension().is_some_and(|ext| ext == "zip") {
                return Some(LocalIdentifier::Archive(path));
            }
            return Some(LocalIdentifier::Directory(path));
        }
        return None;
    }
    let path = PathBuf::from(identifier);
    if path.exists() {
        if path.is_file() && path.extension().is_some_and(|ext| ext == "zip") {
            return Some(LocalIdentifier::Archive(path));
        }
        return Some(LocalIdentifier::Directory(path));
    }
    None
}

enum LocalIdentifier {
    Directory(PathBuf),
    Archive(PathBuf),
}

struct StagedGit {
    stage: PathBuf,
    temp_parent: PathBuf,
    manifest: Value,
    name: String,
    actual: String,
    subdir: Option<String>,
}

fn stage_git_candidate(
    root: &Path,
    url: &str,
    revision: Option<&str>,
    subdir: Option<&str>,
    fallback_name: &str,
) -> Result<StagedGit> {
    let plugins_dir = root.join("plugins");
    fs::create_dir_all(&plugins_dir).context("create plugins directory")?;
    let temp_parent = plugins_dir.join(format!(".update-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&temp_parent).context("create git staging directory")?;
    let clone_root = temp_parent.join("plugin");
    let timeout = clone_timeout_seconds(root);
    let actual = match plugin_git::clone_pinned(
        &clone_root,
        url,
        revision,
        subdir,
        std::time::Duration::from_secs(timeout),
    ) {
        Ok(actual) => actual,
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    };
    let stage = if let Some(subdir) = subdir {
        match plugin_git::resolve_subdir_within(&clone_root, subdir) {
            Ok(path) => path,
            Err(error) => {
                plugin_store::remove_stage(&temp_parent);
                return Err(error);
            }
        }
    } else {
        clone_root.clone()
    };
    let fallback = if fallback_name.trim().is_empty() {
        plugin_git::repo_name_from_url(url)
    } else {
        fallback_name.trim().to_owned()
    };
    let (name, manifest) = match validate_install_manifest(&stage, &fallback) {
        Ok(result) => result,
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    };
    Ok(StagedGit {
        stage,
        temp_parent,
        manifest,
        name,
        actual,
        subdir: subdir.map(str::to_owned),
    })
}

/// Plugin surface used for update consent: newly added capabilities/tools/hooks/dependencies/
/// desktop halves require explicit review before publication.
pub(crate) fn plugin_surface(
    manifest: &Value,
    tree: &Path,
) -> BTreeMap<&'static str, BTreeSet<String>> {
    fn list(manifest: &Value, keys: &[&str]) -> BTreeSet<String> {
        for key in keys {
            if let Some(items) = manifest.get(*key).and_then(Value::as_array) {
                return items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(text) => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    })
                    .collect();
            }
        }
        BTreeSet::new()
    }
    let mut capabilities = list(manifest, &["capabilities"]);
    if let Some(legacy) = manifest.get("capabilities").and_then(Value::as_object) {
        capabilities = legacy.keys().cloned().collect();
    }
    let mut oauth = BTreeSet::new();
    if let Some(raw) = manifest.get("oauth") {
        if let Some(items) = raw.as_array() {
            for item in items {
                if let Some(map) = item.as_object()
                    && let Some(client_id) = map.get("client_id").and_then(Value::as_str)
                {
                    oauth.insert(client_id.to_owned());
                }
            }
        } else if let Some(map) = raw.as_object() {
            oauth.extend(map.keys().cloned());
        }
    }
    let mut surface = BTreeMap::new();
    surface.insert("capabilities", capabilities);
    surface.insert("tools", list(manifest, &["provides_tools"]));
    surface.insert("hooks", list(manifest, &["provides_hooks", "hooks"]));
    let python_dependencies: BTreeSet<String> =
        match hermes_tools::plugins::pm::read_python_declaration(tree) {
            Ok(declaration) => declaration.install_requirements().into_iter().collect(),
            Err(_) => list(manifest, &["python_dependencies"]),
        };
    surface.insert("python_dependencies", python_dependencies);
    surface.insert("requires_auth", list(manifest, &["requires_auth"]));
    surface.insert("oauth", oauth);
    let mut desktop = BTreeSet::new();
    if tree.join("desktop/plugin.js").is_file() {
        desktop.insert("desktop/plugin.js".to_owned());
    } else if tree.join("plugin.js").is_file() {
        desktop.insert("plugin.js".to_owned());
    }
    surface.insert("desktop", desktop);
    surface
}

pub(crate) fn surface_delta(
    old: &BTreeMap<&'static str, BTreeSet<String>>,
    new: &BTreeMap<&'static str, BTreeSet<String>>,
) -> BTreeMap<&'static str, Vec<String>> {
    let mut delta = BTreeMap::new();
    for key in [
        "capabilities",
        "tools",
        "hooks",
        "python_dependencies",
        "requires_auth",
        "oauth",
        "desktop",
    ] {
        let old_set = old.get(key).cloned().unwrap_or_default();
        let new_set = new.get(key).cloned().unwrap_or_default();
        let added = if key == "desktop" {
            if old_set.is_empty() {
                new_set.into_iter().collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        } else {
            new_set.difference(&old_set).cloned().collect::<Vec<_>>()
        };
        if !added.is_empty() {
            delta.insert(key, added);
        }
    }
    delta
}

pub(crate) fn surface_delta_lines(delta: &BTreeMap<&'static str, Vec<String>>) -> Vec<String> {
    let labels = [
        ("capabilities", "host capabilities"),
        ("tools", "tools"),
        ("hooks", "hooks"),
        ("python_dependencies", "Python dependencies"),
        ("requires_auth", "your sign-in for"),
        ("oauth", "your OAuth sign-in for"),
        ("desktop", "Desktop UI half"),
    ];
    let mut lines = Vec::new();
    for (key, label) in labels {
        if let Some(items) = delta.get(key) {
            lines.push(format!("{label}: {}", items.join(", ")));
        }
    }
    lines
}

fn confirm_surface_delta(
    name: &str,
    sha: &str,
    delta: &BTreeMap<&'static str, Vec<String>>,
    interactive: bool,
    allow_python_dependencies: bool,
) -> Result<()> {
    let mut effective = delta.clone();
    if allow_python_dependencies {
        effective.remove("python_dependencies");
    }
    if effective.is_empty() {
        return Ok(());
    }
    let delta = &effective;
    let lines = surface_delta_lines(delta);
    if interactive {
        println!(
            "\n  The new pin of {name}{} adds:",
            if sha.is_empty() {
                String::new()
            } else {
                format!(" to {}", &sha[..sha.len().min(8)])
            }
        );
        for line in &lines {
            println!("    {line}");
        }
        if ask_yes("  Apply this update? [y/N]: ") {
            return Ok(());
        }
    }
    bail!(
        "Updating '{name}'{} adds {}. Confirm to continue.",
        if sha.is_empty() {
            String::new()
        } else {
            format!(" to {}", &sha[..sha.len().min(8)])
        },
        lines.join("; ")
    )
}

pub(crate) fn check_installed_removed(
    root: &Path,
    name: &str,
    dir: &Path,
    record: &Map<String, Value>,
) -> Result<()> {
    if record.get("allow_removed").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let mut candidates = vec![
        name.to_owned(),
        dir.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned(),
    ];
    if let Some(source) = record.get("source").and_then(Value::as_str) {
        candidates.push(source.split('#').next().unwrap_or(source).to_owned());
        candidates.push(source.to_owned());
    }
    if let Some(block) = catalog_block(record) {
        if let Some(catalog_name) = block.get("name").and_then(Value::as_str) {
            candidates.push(catalog_name.to_owned());
        }
        if let Some(repo) = block.get("repo").and_then(Value::as_str) {
            candidates.push(repo.to_owned());
        }
    }
    for candidate in candidates {
        if candidate.trim().is_empty() {
            continue;
        }
        if let Some(removed) = plugin_catalog::find_removed(root, &candidate) {
            bail!(
                "Plugin '{name}' was removed from the Hermes plugin catalog: {}. Remove it with `hermes plugins remove {name}`, or reinstall with `hermes plugins install <source> --force --allow-removed` if you trust it.",
                removed.reason
            );
        }
    }
    Ok(())
}

fn print_outcome(
    root: &Path,
    outcome: &InstallOutcome,
    options: &InstallOptions<'_>,
) -> Result<()> {
    let quiet = options.quiet;
    if !quiet {
        println!(
            "\u{2713} Plugin {} installed to {}",
            outcome.name,
            outcome.target.display()
        );
    }
    let enable_now = options.enable == Some(true);
    if options.no_deps {
        if enable_now {
            bail!(
                "Plugin '{}' was installed but --no-deps cannot enable it; run `hermes plugins enable {}` after resolving dependencies.",
                outcome.name,
                outcome.name
            );
        }
        if !quiet {
            println!("--no-deps: skipping dependency consent; the plugin stays disabled.");
        }
        return Ok(());
    }
    if !enable_now && !options.yes_deps && !options.yes_node {
        if !quiet {
            println!(
                "Plugin installed but not enabled. Run `hermes plugins enable {}` to activate.",
                outcome.name
            );
        }
        return Ok(());
    }
    let gate = crate::plugin_pm::prepare_install_dependencies(
        root,
        &outcome.name,
        &outcome.target,
        options.yes_deps,
        options.yes_node,
        is_tty(),
    )?;
    match gate {
        crate::plugin_pm::DependencyGate::Ready {
            installed,
            warnings,
        } => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !installed.is_empty() && !quiet {
                println!(
                    "\u{2713} Python dependencies admitted: {}",
                    installed.join(", ")
                );
            }
            if enable_now {
                crate::plugins_cmd::toggle_plugin(root, &outcome.name, true)?;
            } else if !quiet {
                println!(
                    "Plugin installed but not enabled. Run `hermes plugins enable {}` to activate.",
                    outcome.name
                );
            }
        }
        crate::plugin_pm::DependencyGate::Skipped { reason, warnings } => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !quiet {
                if enable_now {
                    println!(
                        "\u{2717} Cannot enable {}: {reason}. The plugin stays installed but disabled; resolve dependencies and run `hermes plugins enable {}`.",
                        outcome.name, outcome.name
                    );
                } else {
                    println!(
                        "Plugin installed but not enabled ({reason}). Run `hermes plugins enable {}` after resolving dependencies.",
                        outcome.name
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn install(
    root: &Path,
    identifier: &str,
    options: InstallOptions<'_>,
) -> Result<InstallOutcome> {
    let identifier = identifier.trim();
    if identifier.is_empty() {
        bail!("hermes plugins install needs a local plugin directory, catalog name, or Git URL.");
    }
    if options.reference.is_some() && local_identifier(identifier).is_some() {
        bail!(
            "--ref is only supported for pinned Git installs (local directory installs have no commit to pin). Install a local plugin directory instead."
        );
    }
    if let Some(local) = local_identifier(identifier) {
        return match local {
            LocalIdentifier::Directory(source) => install_local_directory(root, &source, options),
            LocalIdentifier::Archive(archive) => install_local_archive(root, &archive, options),
        };
    }
    if plugin_git::looks_like_catalog_name(identifier) {
        let entry = plugin_catalog::find_catalog_entry(root, identifier)
            .or_else(|| {
                options
                    .catalog_hint
                    .and_then(|hint| plugin_catalog::find_catalog_entry(root, hint))
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "'{identifier}' is not in the Hermes plugin catalog and is not a Git URL or owner/repo shorthand. Browse entries with `hermes plugins search`."
                )
            })?;
        return install_catalog_entry(root, &entry, options);
    }
    let source = plugin_git::resolve_git_url(identifier)?;
    install_git_source(root, identifier, &source, None, options)
}

fn install_local_directory(
    root: &Path,
    source: &Path,
    options: InstallOptions<'_>,
) -> Result<InstallOutcome> {
    let source = fs::canonicalize(source)
        .with_context(|| format!("resolve plugin source '{}'", source.display()))?;
    check_removed_candidates(root, &[&source.to_string_lossy()], options.allow_removed)?;
    let (name, _manifest, source, stage) = stage_local_plugin(root, &source)?;
    check_removed_candidates(root, &[&name], options.allow_removed)?;
    if let Err(error) = scan_gate(root, &stage, options.force, is_tty(), false) {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    let target = plugin_store::publish_staged_plugin(root, &name, &stage, options.force)?;
    let record = serde_json::json!({
        "pinned": false,
        "revision": "local",
        "source": format!("local:{}", source.display()),
    });
    if let Err(error) = update_install_metadata(root, &name, Some(record)) {
        eprintln!("warning: could not record plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let outcome = InstallOutcome { target, name };
    print_outcome(root, &outcome, &options)?;
    Ok(outcome)
}

fn install_local_archive(
    root: &Path,
    archive: &Path,
    options: InstallOptions<'_>,
) -> Result<InstallOutcome> {
    let archive = fs::canonicalize(archive)
        .with_context(|| format!("resolve plugin archive '{}'", archive.display()))?;
    check_removed_candidates(root, &[&archive.to_string_lossy()], options.allow_removed)?;
    let metadata = fs::metadata(&archive)
        .with_context(|| format!("inspect plugin archive '{}'", archive.display()))?;
    if metadata.len() > MAX_PLUGIN_BYTES {
        bail!("Plugin archive exceeds the 128 MiB size limit.");
    }
    let bytes = fs::read(&archive)
        .with_context(|| format!("read plugin archive '{}'", archive.display()))?;
    let digest = sha256_hex(&bytes);
    let fallback = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("plugin")
        .trim_end_matches(".zip")
        .to_owned();
    let (name, _manifest, stage, _) = stage_archive_plugin(root, &bytes, None, &fallback)?;
    check_removed_candidates(root, &[&name], options.allow_removed)?;
    if let Err(error) = scan_gate(root, &stage, options.force, is_tty(), false) {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    let target = plugin_store::publish_staged_plugin(root, &name, &stage, options.force)?;
    let source = format!("archive:{}", archive.display());
    let record = serde_json::json!({
        "pinned": false,
        "revision": digest,
        "source": source,
    });
    if let Err(error) = update_install_metadata(root, &name, Some(record)) {
        eprintln!("warning: could not record plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let outcome = InstallOutcome { target, name };
    print_outcome(root, &outcome, &options)?;
    Ok(outcome)
}

fn install_catalog_entry(
    root: &Path,
    entry: &CatalogEntry,
    options: InstallOptions<'_>,
) -> Result<InstallOutcome> {
    if options.allow_removed {
        println!(
            "WARNING: --allow-removed set — skipping the catalog kill-list check. This plugin may have been removed for security reasons."
        );
    } else {
        check_removed_candidates(root, &[&entry.name, &entry.repo], false)?;
    }
    plugin_catalog::refuse_incompatible_catalog_entry(entry)?;
    let requested_revision = match options.reference {
        Some(reference) => normalize_exact_revision(reference)?,
        None => entry.sha.to_ascii_lowercase(),
    };
    let resolved = plugin_git::resolve_git_url(&entry.install_identifier())?;
    let source = plugin_git::canonical_source(&resolved.url, resolved.subdir.as_deref());
    check_removed_candidates(root, &[&source], options.allow_removed)?;
    if !options.quiet {
        println!(
            "{} [{}] pinned @ {}",
            entry.name,
            entry.tier,
            &entry.sha[..entry.sha.len().min(8)]
        );
    }
    let staged = stage_git_candidate(
        root,
        &resolved.url,
        Some(&requested_revision),
        resolved.subdir.as_deref(),
        &entry.name,
    )?;
    let StagedGit {
        stage,
        temp_parent,
        manifest,
        name,
        actual,
        subdir: _,
    } = staged;
    let cleanup = |error: anyhow::Error| -> anyhow::Error {
        plugin_store::remove_stage(&temp_parent);
        error
    };
    if let Err(error) = check_removed_candidates(root, &[&name, &entry.name], options.allow_removed)
    {
        return Err(cleanup(error));
    }
    let at_pin = requested_revision == entry.sha.to_ascii_lowercase();
    if let Err(error) = scan_gate(root, &stage, options.force, is_tty(), at_pin) {
        return Err(cleanup(error));
    }
    let block = Map::from_iter([
        ("name".to_owned(), Value::String(entry.name.clone())),
        ("repo".to_owned(), Value::String(entry.repo.clone())),
        ("tier".to_owned(), Value::String(entry.tier.clone())),
        (
            "pin".to_owned(),
            Value::String(if at_pin {
                entry.sha.to_ascii_lowercase()
            } else {
                String::new()
            }),
        ),
        ("sha".to_owned(), Value::String(actual.clone())),
    ]);
    if let Err(error) = write_catalog_sidecar(&stage, &block, &actual) {
        return Err(cleanup(error));
    }
    let mut record = Map::new();
    record.insert("pinned".to_owned(), Value::Bool(true));
    record.insert("revision".to_owned(), Value::String(actual.clone()));
    record.insert("source".to_owned(), Value::String(source.clone()));
    record.insert("catalog".to_owned(), Value::Object(block));
    match update_url_from_manifest(&manifest) {
        Ok(Some(url)) => {
            record.insert("update_url".to_owned(), Value::String(url));
        }
        Ok(None) => {}
        Err(error) => return Err(cleanup(error)),
    }
    if options.allow_removed {
        record.insert("allow_removed".to_owned(), Value::Bool(true));
    }
    let target = match plugin_store::publish_staged_plugin(root, &name, &stage, options.force) {
        Ok(target) => target,
        Err(error) => return Err(cleanup(error)),
    };
    plugin_store::remove_stage(&temp_parent);
    if let Err(error) = update_install_metadata(root, &name, Some(record_value(&record))) {
        eprintln!("warning: could not record plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let outcome = InstallOutcome { target, name };
    print_outcome(root, &outcome, &options)?;
    Ok(outcome)
}

fn install_git_source(
    root: &Path,
    identifier: &str,
    source: &plugin_git::GitSource,
    catalog_block: Option<Map<String, Value>>,
    options: InstallOptions<'_>,
) -> Result<InstallOutcome> {
    let requested = match options.reference {
        Some(reference) => Some(normalize_exact_revision(reference)?),
        None => None,
    };
    let canonical = plugin_git::canonical_source(&source.url, source.subdir.as_deref());
    let requested = match requested {
        Some(revision) => Some(revision),
        None => {
            let metadata = read_install_metadata(root).unwrap_or_default();
            metadata
                .values()
                .filter_map(Value::as_object)
                .find(|record| {
                    record.get("pinned").and_then(Value::as_bool) == Some(true)
                        && record.get("source").and_then(Value::as_str) == Some(canonical.as_str())
                })
                .and_then(|record| record.get("revision").and_then(Value::as_str))
                .filter(|revision| {
                    matches!(revision.len(), 40 | 64)
                        && revision.chars().all(|ch| ch.is_ascii_hexdigit())
                })
                .map(|revision| revision.to_ascii_lowercase())
        }
    };
    check_removed_candidates(
        root,
        &[identifier, &source.url, &canonical],
        options.allow_removed,
    )?;
    let staged = stage_git_candidate(
        root,
        &source.url,
        requested.as_deref(),
        source.subdir.as_deref(),
        options.catalog_hint.unwrap_or_default(),
    )?;
    let StagedGit {
        stage,
        temp_parent,
        manifest,
        name,
        actual,
        subdir,
    } = staged;
    let cleanup = |error: anyhow::Error| -> anyhow::Error {
        plugin_store::remove_stage(&temp_parent);
        error
    };
    if let Err(error) = check_removed_candidates(root, &[&name, identifier], options.allow_removed)
    {
        return Err(cleanup(error));
    }
    let reviewed = catalog_block.is_some() && requested.as_deref() == Some(actual.as_str());
    if let Err(error) = scan_gate(root, &stage, options.force, is_tty(), reviewed) {
        return Err(cleanup(error));
    }
    let resolved_subdir = subdir.or_else(|| source.subdir.clone());
    let source_canonical = plugin_git::canonical_source(&source.url, resolved_subdir.as_deref());
    let mut record = Map::new();
    record.insert("pinned".to_owned(), Value::Bool(requested.is_some()));
    record.insert("revision".to_owned(), Value::String(actual.clone()));
    record.insert("source".to_owned(), Value::String(source_canonical.clone()));
    match update_url_from_manifest(&manifest) {
        Ok(Some(url)) => {
            record.insert("update_url".to_owned(), Value::String(url));
        }
        Ok(None) => {}
        Err(error) => return Err(cleanup(error)),
    }
    if let Some(mut block) = catalog_block {
        block
            .entry("sha".to_owned())
            .or_insert_with(|| Value::String(actual.clone()));
        record.insert("catalog".to_owned(), Value::Object(block));
    }
    if options.allow_removed {
        record.insert("allow_removed".to_owned(), Value::Bool(true));
    }
    let target = match plugin_store::publish_staged_plugin(root, &name, &stage, options.force) {
        Ok(target) => target,
        Err(error) => return Err(cleanup(error)),
    };
    plugin_store::remove_stage(&temp_parent);
    if let Err(error) = update_install_metadata(root, &name, Some(record_value(&record))) {
        eprintln!("warning: could not record plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let outcome = InstallOutcome { target, name };
    print_outcome(root, &outcome, &options)?;
    Ok(outcome)
}

/// Install a pinned pack entry (pack fan-out): no enabling/config output, caller handles it.
pub(crate) fn install_pack_entry(
    root: &Path,
    identifier: &str,
    reference: &str,
    force: bool,
    catalog_hint: Option<&str>,
) -> Result<InstallOutcome> {
    let options = InstallOptions {
        force,
        reference: Some(reference),
        allow_removed: false,
        enable: Some(false),
        no_deps: true,
        yes_deps: false,
        yes_node: false,
        quiet: true,
        catalog_hint,
    };
    if let Some(entry) =
        catalog_hint.and_then(|hint| plugin_catalog::find_catalog_entry(root, hint))
        && let Ok(resolved) = plugin_git::resolve_git_url(identifier)
    {
        let normalized_ref = normalize_exact_revision(reference)?;
        let at_pin = normalized_ref == entry.sha.to_ascii_lowercase();
        let block = Map::from_iter([
            ("name".to_owned(), Value::String(entry.name.clone())),
            ("repo".to_owned(), Value::String(entry.repo.clone())),
            ("tier".to_owned(), Value::String(entry.tier.clone())),
            (
                "pin".to_owned(),
                Value::String(if at_pin {
                    entry.sha.to_ascii_lowercase()
                } else {
                    String::new()
                }),
            ),
        ]);
        return install_git_source(root, identifier, &resolved, Some(block), options);
    }
    let source = plugin_git::resolve_git_url(identifier)?;
    install_git_source(root, identifier, &source, None, options)
}

fn copy_tree_all(source: &Path, destination: &Path) -> Result<()> {
    let entries =
        fs::read_dir(source).with_context(|| format!("read directory '{}'", source.display()))?;
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        let Some(name) = child.file_name() else {
            continue;
        };
        if name == "__pycache__" || name == ".pytest_cache" {
            continue;
        }
        let metadata = fs::symlink_metadata(&child)?;
        if metadata.file_type().is_symlink() {
            bail!(
                "Plugin tree contains a symbolic link '{}'; symlinks are not supported by the plugin updater.",
                child.strip_prefix(source).unwrap_or(&child).display()
            );
        }
        let target = destination.join(name);
        if metadata.is_dir() {
            fs::create_dir_all(&target)?;
            copy_tree_all(&child, &target)?;
        } else if metadata.is_file() {
            fs::copy(&child, &target)?;
        }
    }
    Ok(())
}

fn read_installed_version(manifest: &Value) -> Option<String> {
    manifest
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .map(str::to_owned)
}

fn update_manifest_error(record: &Map<String, Value>, manifest: &Value) -> Result<()> {
    let saved = record
        .get("update_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let claimed = manifest
        .get("update_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    match (saved, claimed) {
        (None, None) => Ok(()),
        (Some(saved), Some(claimed)) if saved == claimed => Ok(()),
        (None, Some(claimed)) => bail!(
            "manifest declares update_url {claimed:?} but no url was saved at install; run `hermes plugins trust-update-url` after review"
        ),
        (Some(saved), Some(claimed)) => bail!(
            "update_url mismatch: saved {saved:?}, manifest declares {claimed:?}; run `hermes plugins trust-update-url` after review"
        ),
        (Some(saved), None) => bail!(
            "update_url mismatch: saved {saved:?}, manifest declares no update_url; run `hermes plugins trust-update-url` after review"
        ),
    }
}

fn publish_update(
    root: &Path,
    old_name: &str,
    new_name: &str,
    stage: &Path,
    record: &Map<String, Value>,
    moved_old_selection: bool,
) -> Result<PathBuf> {
    let target = plugin_store::publish_staged_plugin(root, new_name, stage, true)?;
    if new_name != old_name {
        let old_target = root.join("plugins").join(old_name);
        if old_target.exists() {
            let _ = fs::remove_dir_all(&old_target);
        }
        if let Err(error) = modify_install_metadata(root, |metadata| {
            metadata.remove(old_name);
            metadata.insert(new_name.to_owned(), record_value(record));
            Ok(true)
        }) {
            eprintln!("warning: could not update plugin install metadata: {error:#}");
        }
        if moved_old_selection && let Err(error) = move_selection(root, old_name, new_name) {
            eprintln!("warning: could not move plugin selection: {error:#}");
        }
    } else if let Err(error) = update_install_metadata(root, old_name, Some(record_value(record))) {
        eprintln!("warning: could not update plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    Ok(target)
}

fn move_selection(root: &Path, old_name: &str, new_name: &str) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    if text.trim().is_empty() {
        return Ok(());
    }
    let mut text = text;
    let config = doc::parse_document(&text)?;
    let mut changed = false;
    for path in ["plugins.enabled", "plugins.disabled"] {
        if let Some(Value::Array(items)) = doc::get_path(&config, path).ok().flatten() {
            let mut updated = items.clone();
            let mut path_changed = false;
            for item in &mut updated {
                if item.as_str() == Some(old_name) {
                    *item = Value::String(new_name.to_owned());
                    path_changed = true;
                }
            }
            if path_changed {
                text = doc::set_text(&text, path, &Value::Array(updated), false)?;
                changed = true;
            }
        }
    }
    if let Some(old_entry) = doc::get_path(&config, &format!("plugins.entries.{old_name}"))
        .ok()
        .flatten()
        .cloned()
    {
        let new_key = format!("plugins.entries.{new_name}");
        if doc::get_path(&config, &new_key).ok().flatten().is_none() {
            text = doc::set_text(&text, &new_key, &old_entry, false)?;
            if let Some(without_old) =
                doc::unset_text(&text, &format!("plugins.entries.{old_name}"))?
            {
                text = without_old;
            }
            changed = true;
        }
    }
    if changed {
        fs::write(root.join("config.yaml"), text).context("write config.yaml")?;
    }
    Ok(())
}

fn collect_and_carry(
    root: &Path,
    old_dir: &Path,
    new_stage: &Path,
    old_revision: &str,
) -> Result<(Vec<String>, Option<PathBuf>, Vec<String>)> {
    let is_git = old_dir.join(".git").exists();
    let (git_local, modified) = if is_git {
        plugin_git::git_local_changes(old_dir)?
    } else {
        (None, Vec::new())
    };
    let user_files = collect_user_files(old_dir, is_git, git_local.as_deref())?;
    let backup = if is_git && !modified.is_empty() {
        plugin_git::backup_tracked_edits(root, old_dir, old_revision, &modified)?
    } else {
        None
    };
    let carried = carry_user_files(old_dir, new_stage, &user_files)?;
    let mut warnings = Vec::new();
    if let Some(backup) = &backup {
        warnings.push(format!(
            "Local edits to {} tracked file(s) were not carried over; copies are under {} (the previous version's files, re-apply by hand).",
            modified.len(),
            backup.display()
        ));
    }
    Ok((carried, backup, warnings))
}

/// Update one installed plugin under the per-plugin updater lock. Returns `true` when the
/// installed tree moved.
#[allow(dead_code)]
pub(crate) fn update_named(
    root: &Path,
    name: &str,
    force: bool,
    interactive: bool,
) -> Result<bool> {
    update_named_with_deps(root, name, force, interactive, false, false)
}

/// Update one plugin and run the post-update Python dependency admission gate. `yes_deps`
/// answers the dependency consent question for non-interactive callers.
pub(crate) fn update_named_with_deps(
    root: &Path,
    name: &str,
    force: bool,
    interactive: bool,
    yes_deps: bool,
    yes_node: bool,
) -> Result<bool> {
    let Some((dir_name, _dir, _manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, name)
    else {
        crate::plugins_cmd::plugin_not_found(name);
    };
    let _lock = crate::plugin_cadence::PluginUpdateLock::acquire(root, &dir_name)?;
    let changed = update_named_inner(root, name, force, interactive, yes_deps)?;
    if changed {
        crate::plugin_pm::admit_after_update(root, name, interactive, yes_deps, yes_node)?;
    }
    Ok(changed)
}

/// Unattended update path (update-all / gateway auto-apply): under the per-plugin lock, refuse a
/// `--ref` hold recorded after the check and never accept a widened surface on the user's behalf.
pub(crate) fn update_named_unattended(root: &Path, name: &str) -> Result<bool> {
    let Some((dir_name, _dir, _manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, name)
    else {
        bail!("Plugin '{name}' is no longer installed.");
    };
    let _lock = crate::plugin_cadence::PluginUpdateLock::acquire(root, &dir_name)?;
    let record_value = read_record(root, &dir_name).map(Value::Object);
    if crate::plugin_cadence::held_with_ref(record_value.as_ref()) {
        bail!("{}", crate::plugin_cadence::held_with_ref_message(name));
    }
    update_named_inner(root, name, false, false, false)
}

fn update_named_inner(
    root: &Path,
    name: &str,
    force: bool,
    interactive: bool,
    yes_deps: bool,
) -> Result<bool> {
    let Some((dir_name, dir, manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, name)
    else {
        crate::plugins_cmd::plugin_not_found(name);
    };
    if manifest.is_object()
        && !manifest.as_object().is_some_and(|map| map.is_empty())
        && dir_name.is_empty()
    {
        crate::plugins_cmd::plugin_not_found(name);
    }
    let record = read_record(root, &dir_name).unwrap_or_default();
    if catalog_block(&record).is_some() {
        return update_catalog(
            root,
            name,
            &dir_name,
            &dir,
            &manifest,
            &record,
            interactive,
            force,
            yes_deps,
        );
    }
    if record.get("pinned").and_then(Value::as_bool) == Some(true) {
        let revision = record
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let source = record
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("<source>");
        bail!(
            "Plugin '{name}' is pinned to {revision}. To move it, run `hermes plugins install {source} --force --ref <40-character commit SHA>`."
        );
    }
    check_installed_removed(root, name, &dir, &record)?;
    let recorded_source = record
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(source) = &recorded_source
        && let Some(local) = source.strip_prefix("local:")
    {
        return update_local(
            root,
            name,
            &dir_name,
            &dir,
            Path::new(local),
            force,
            interactive,
            yes_deps,
        );
    }
    if let Some(source) = &recorded_source
        && let Some(archive) = source.strip_prefix("archive:")
    {
        return update_archive(
            root,
            name,
            &dir_name,
            &dir,
            &manifest,
            Path::new(archive),
            force,
            interactive,
            yes_deps,
        );
    }
    if let Some(saved_url) = record
        .get("update_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return update_from_feed(
            root,
            name,
            &dir_name,
            &dir,
            &manifest,
            &record,
            saved_url,
            force,
            interactive,
            yes_deps,
        );
    }
    if dir.join(".git").exists() {
        return update_git_pull(
            root,
            name,
            &dir_name,
            &dir,
            &manifest,
            &record,
            force,
            interactive,
            yes_deps,
        );
    }
    if let Some(source) = recorded_source {
        let base = source.split('#').next().unwrap_or(&source).to_owned();
        let source_subdir = source.split_once('#').map(|(_, subdir)| subdir.to_owned());
        let resolved =
            plugin_git::resolve_git_url(&source).or_else(|_| plugin_git::resolve_git_url(&base))?;
        let subdir = resolved.subdir.or(source_subdir);
        let staged = stage_git_candidate(root, &resolved.url, None, subdir.as_deref(), &dir_name)?;
        let StagedGit {
            stage,
            temp_parent,
            manifest: new_manifest,
            name: new_name,
            actual,
            ..
        } = staged;
        if new_name != dir_name {
            plugin_store::remove_stage(&temp_parent);
            bail!("The updated plugin changed its installed name; reinstall it explicitly.");
        }
        if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
        let (carried, _backup, warnings) = match collect_and_carry(
            root,
            &dir,
            &stage,
            record.get("revision").and_then(Value::as_str).unwrap_or(""),
        ) {
            Ok(result) => result,
            Err(error) => {
                plugin_store::remove_stage(&temp_parent);
                return Err(error);
            }
        };
        let mut new_record = record.clone();
        new_record.insert("revision".to_owned(), Value::String(actual.clone()));
        new_record.insert(
            "source".to_owned(),
            Value::String(plugin_git::canonical_source(
                &resolved.url,
                subdir.as_deref(),
            )),
        );
        match update_url_from_manifest(&new_manifest) {
            Ok(Some(url)) => {
                new_record.insert("update_url".to_owned(), Value::String(url));
            }
            Ok(None) => {}
            Err(error) => {
                plugin_store::remove_stage(&temp_parent);
                return Err(error);
            }
        }
        let target = match publish_update(root, &dir_name, &dir_name, &stage, &new_record, false) {
            Ok(target) => target,
            Err(error) => {
                plugin_store::remove_stage(&temp_parent);
                return Err(error);
            }
        };
        plugin_store::remove_stage(&temp_parent);
        plugin_store::clear_bytecode(&target);
        if !carried.is_empty() {
            // carried files are part of the new tree
        }
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        println!("\u{2713} Plugin {name} updated.");
        return Ok(true);
    }
    bail!("Plugin '{name}' has no recorded install source; reinstall it explicitly.")
}

#[allow(clippy::too_many_arguments)]
fn update_local(
    root: &Path,
    name: &str,
    dir_name: &str,
    dir: &Path,
    source_path: &Path,
    force: bool,
    interactive: bool,
    _yes_deps: bool,
) -> Result<bool> {
    if !source_path.is_dir() {
        bail!(
            "Plugin '{name}' was installed from '{}', which no longer exists; reinstall it with `hermes plugins install <path>`.",
            source_path.display()
        );
    }
    let (staged_name, manifest, canonical_source, stage) = stage_local_plugin(root, source_path)?;
    if staged_name != dir_name {
        plugin_store::remove_stage(&stage);
        bail!(
            "Local source '{}' now declares plugin name '{staged_name}', not '{dir_name}'.",
            source_path.display()
        );
    }
    if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    if let Err(error) = collect_and_carry(root, dir, &stage, "local") {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    let record = serde_json::json!({
        "pinned": false,
        "revision": "local",
        "source": format!("local:{}", canonical_source.display()),
    });
    let target = plugin_store::publish_staged_plugin(root, dir_name, &stage, true)?;
    if let Err(error) = update_install_metadata(root, dir_name, Some(record)) {
        eprintln!("warning: could not update plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let _ = manifest;
    println!(
        "\u{2713} Plugin {name} updated from {}.",
        source_path.display()
    );
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn update_archive(
    root: &Path,
    name: &str,
    dir_name: &str,
    dir: &Path,
    _manifest: &Value,
    archive: &Path,
    force: bool,
    interactive: bool,
    _yes_deps: bool,
) -> Result<bool> {
    if !archive.is_file() {
        bail!(
            "Plugin '{name}' was installed from archive '{}', which no longer exists; reinstall it with `hermes plugins install <path.zip>`.",
            archive.display()
        );
    }
    let metadata = fs::metadata(archive)?;
    if metadata.len() > MAX_PLUGIN_BYTES {
        bail!("Plugin archive exceeds the 128 MiB size limit.");
    }
    let bytes = fs::read(archive)?;
    let digest = sha256_hex(&bytes);
    let (staged_name, new_manifest, stage, _) = stage_archive_plugin(root, &bytes, None, dir_name)?;
    if staged_name != dir_name {
        plugin_store::remove_stage(&stage);
        bail!("Plugin archive now declares name '{staged_name}', not '{dir_name}'.");
    }
    if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    if let Err(error) = collect_and_carry(root, dir, &stage, "") {
        plugin_store::remove_stage(&stage);
        return Err(error);
    }
    let old_digest = read_record(root, dir_name)
        .and_then(|record| {
            record
                .get("revision")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let unchanged = old_digest == digest;
    let record = serde_json::json!({
        "pinned": false,
        "revision": digest,
        "source": format!("archive:{}", fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf()).display()),
    });
    let target = plugin_store::publish_staged_plugin(root, dir_name, &stage, true)?;
    if let Err(error) = update_install_metadata(root, dir_name, Some(record)) {
        eprintln!("warning: could not update plugin install metadata: {error:#}");
    }
    let _ = copy_example_files(&target);
    let _ = new_manifest;
    if unchanged {
        println!("\u{2713} Plugin {name} is already up to date.");
        return Ok(false);
    }
    println!("\u{2713} Plugin {name} updated.");
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn update_catalog(
    root: &Path,
    name: &str,
    dir_name: &str,
    dir: &Path,
    manifest: &Value,
    record: &Map<String, Value>,
    interactive: bool,
    force: bool,
    yes_deps: bool,
) -> Result<bool> {
    let block = catalog_block(record).unwrap_or_default();
    let catalog_name = block
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Plugin '{name}' has an invalid catalog install record."))?;
    let Some(entry) = plugin_catalog::find_catalog_entry(root, &catalog_name) else {
        bail!(
            "Plugin '{catalog_name}' is no longer in the catalog — it may have been removed. See `hermes plugins info` and the removed blocklist."
        );
    };
    check_installed_removed(root, name, dir, record)?;
    let installed_sha = block
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let installed_pin = block
        .get("pin")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let entry_sha = entry.sha.to_ascii_lowercase();
    if installed_sha == entry_sha || installed_pin == entry_sha {
        println!(
            "\u{2713} Plugin {name} is already at catalog pin {}.",
            &entry_sha[..entry_sha.len().min(8)]
        );
        return Ok(false);
    }
    if let Some(reason) = plugin_catalog::platform_error(&entry)
        .or_else(|| plugin_catalog::catalog_hermes_error(&entry))
    {
        bail!(
            "Update of {catalog_name} to {} not applied: {reason} {catalog_name} stays at {}; the update is available after you update Hermes.",
            &entry_sha[..entry_sha.len().min(8)],
            if installed_sha.is_empty() {
                "its installed version".to_owned()
            } else {
                installed_sha[..installed_sha.len().min(8)].to_owned()
            }
        );
    }
    let resolved = plugin_git::resolve_git_url(&entry.install_identifier())?;
    let staged = stage_git_candidate(
        root,
        &resolved.url,
        Some(&entry.sha),
        resolved.subdir.as_deref(),
        &catalog_name,
    )?;
    let StagedGit {
        stage,
        temp_parent,
        manifest: new_manifest,
        name: manifest_name,
        actual,
        subdir,
    } = staged;
    let cleanup = |error: anyhow::Error| -> anyhow::Error {
        plugin_store::remove_stage(&temp_parent);
        error
    };
    let new_name = if manifest_name.is_empty() {
        dir_name.to_owned()
    } else {
        manifest_name
    };
    let renamed = new_name != dir_name;
    if renamed && root.join("plugins").join(&new_name).exists() {
        return Err(cleanup(anyhow::anyhow!(
            "The updated plugin renamed itself to '{new_name}', but that plugin already exists."
        )));
    }
    let old_surface = plugin_surface(manifest, dir);
    let new_surface = plugin_surface(&new_manifest, &stage);
    let delta = surface_delta(&old_surface, &new_surface);
    if let Err(error) =
        confirm_surface_delta(&catalog_name, &entry_sha, &delta, interactive, yes_deps)
    {
        return Err(cleanup(error));
    }
    let old_revision = block
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let (_carried, _backup, warnings) = match collect_and_carry(root, dir, &stage, &old_revision) {
        Ok(result) => result,
        Err(error) => return Err(cleanup(error)),
    };
    if let Err(error) = scan_gate(root, &stage, force, interactive, true) {
        return Err(cleanup(error));
    }
    let new_block = Map::from_iter([
        ("name".to_owned(), Value::String(entry.name.clone())),
        ("repo".to_owned(), Value::String(entry.repo.clone())),
        ("tier".to_owned(), Value::String(entry.tier.clone())),
        (
            "pin".to_owned(),
            Value::String(entry.sha.to_ascii_lowercase()),
        ),
        ("sha".to_owned(), Value::String(actual.clone())),
    ]);
    if let Err(error) = write_catalog_sidecar(&stage, &new_block, &actual) {
        return Err(cleanup(error));
    }
    let mut new_record = record.clone();
    new_record.insert("pinned".to_owned(), Value::Bool(true));
    new_record.insert("revision".to_owned(), Value::String(actual.clone()));
    new_record.insert(
        "source".to_owned(),
        Value::String(plugin_git::canonical_source(
            &resolved.url,
            subdir.as_deref(),
        )),
    );
    new_record.insert("catalog".to_owned(), Value::Object(new_block));
    new_record.remove("catalog_name");
    new_record.remove("catalog_tier");
    let target = match publish_update(root, dir_name, &new_name, &stage, &new_record, renamed) {
        Ok(target) => target,
        Err(error) => return Err(cleanup(error)),
    };
    plugin_store::remove_stage(&temp_parent);
    plugin_store::clear_bytecode(&target);
    println!(
        "\u{2713} Plugin {new_name} updated to {}.",
        &entry_sha[..entry_sha.len().min(8)]
    );
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    if renamed {
        println!(
            "Plugin renamed itself from '{dir_name}' to '{new_name}'; the old directory was removed."
        );
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn update_git_pull(
    root: &Path,
    name: &str,
    dir_name: &str,
    dir: &Path,
    manifest: &Value,
    record: &Map<String, Value>,
    force: bool,
    interactive: bool,
    yes_deps: bool,
) -> Result<bool> {
    let plugins_dir = root.join("plugins");
    let temp_parent = plugins_dir.join(format!(".update-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&temp_parent).context("create update staging directory")?;
    let stage = temp_parent.join("plugin");
    fs::create_dir_all(&stage)?;
    if let Err(error) = copy_tree_all(dir, &stage) {
        plugin_store::remove_stage(&temp_parent);
        return Err(error);
    }
    let output = match plugin_git::git_pull_plugin_dir(&stage) {
        Ok(output) => output,
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    };
    let (new_name, new_manifest) = match validate_install_manifest(&stage, dir_name) {
        Ok(result) => result,
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    };
    if new_name != dir_name {
        plugin_store::remove_stage(&temp_parent);
        bail!("The updated plugin changed its installed name; reinstall it explicitly.");
    }
    if let Err(error) = update_manifest_error(record, &new_manifest) {
        plugin_store::remove_stage(&temp_parent);
        return Err(error);
    }
    let old_surface = plugin_surface(manifest, dir);
    let new_surface = plugin_surface(&new_manifest, &stage);
    let delta = surface_delta(&old_surface, &new_surface);
    if let Err(error) = confirm_surface_delta(name, "", &delta, interactive, yes_deps) {
        plugin_store::remove_stage(&temp_parent);
        return Err(error);
    }
    if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
        plugin_store::remove_stage(&temp_parent);
        return Err(error);
    }
    let revision = plugin_git::git_head_revision(&stage).unwrap_or_else(|_| {
        record
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    });
    let mut new_record = record.clone();
    new_record.insert("revision".to_owned(), Value::String(revision));
    match update_url_from_manifest(&new_manifest) {
        Ok(Some(url)) => {
            new_record.insert("update_url".to_owned(), Value::String(url));
        }
        Ok(None) => {}
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    }
    let target = match publish_update(root, dir_name, dir_name, &stage, &new_record, false) {
        Ok(target) => target,
        Err(error) => {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
    };
    plugin_store::remove_stage(&temp_parent);
    plugin_store::clear_bytecode(&target);
    if output.contains("Already up to date") || output.contains("up to date") {
        println!("\u{2713} Plugin {name} is already up to date.");
        return Ok(false);
    }
    println!("\u{2713} Plugin {name} updated.");
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        println!("  {line}");
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn update_from_feed(
    root: &Path,
    name: &str,
    dir_name: &str,
    dir: &Path,
    manifest: &Value,
    record: &Map<String, Value>,
    saved_url: &str,
    force: bool,
    interactive: bool,
    yes_deps: bool,
) -> Result<bool> {
    update_manifest_error(record, manifest)?;
    let feed = fetch_feed(saved_url)?;
    if let Some(min_hermes) = &feed.min_hermes {
        let current = plugin_catalog::running_hermes_version();
        if !plugin_catalog::version_satisfies(min_hermes, &current) {
            bail!("Update requires Hermes {min_hermes}; this is {current}.");
        }
    }
    let recorded_source = record
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let feed_git = feed.artifacts.get("git").cloned().unwrap_or_default();
    let is_sha =
        matches!(feed_git.len(), 40 | 64) && feed_git.chars().all(|ch| ch.is_ascii_hexdigit());
    if is_sha {
        let resolved = plugin_git::resolve_git_url(&recorded_source).or_else(|_| {
            plugin_git::resolve_git_url(
                recorded_source
                    .split('#')
                    .next()
                    .unwrap_or(&recorded_source),
            )
        })?;
        let staged = stage_git_candidate(
            root,
            &resolved.url,
            Some(&feed_git.to_ascii_lowercase()),
            resolved.subdir.as_deref(),
            dir_name,
        )?;
        let StagedGit {
            stage,
            temp_parent,
            manifest: new_manifest,
            name: new_name,
            actual,
            ..
        } = staged;
        if new_name != dir_name {
            plugin_store::remove_stage(&temp_parent);
            bail!("The updated plugin changed its installed name; reinstall it explicitly.");
        }
        if let Err(error) = update_manifest_error(record, &new_manifest) {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
        let old_surface = plugin_surface(manifest, dir);
        let new_surface = plugin_surface(&new_manifest, &stage);
        let delta = surface_delta(&old_surface, &new_surface);
        if let Err(error) = confirm_surface_delta(name, &feed_git, &delta, interactive, yes_deps) {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
        let old_revision = record
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let (_carried, _backup, warnings) =
            match collect_and_carry(root, dir, &stage, &old_revision) {
                Ok(result) => result,
                Err(error) => {
                    plugin_store::remove_stage(&temp_parent);
                    return Err(error);
                }
            };
        if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
            plugin_store::remove_stage(&temp_parent);
            return Err(error);
        }
        let mut new_record = record.clone();
        new_record.insert("revision".to_owned(), Value::String(actual.clone()));
        new_record.remove("bundle_sha256");
        let target = match publish_update(root, dir_name, dir_name, &stage, &new_record, false) {
            Ok(target) => target,
            Err(error) => {
                plugin_store::remove_stage(&temp_parent);
                return Err(error);
            }
        };
        plugin_store::remove_stage(&temp_parent);
        plugin_store::clear_bytecode(&target);
        println!(
            "\u{2713} Plugin {name} updated to feed commit {}.",
            &actual[..8.min(actual.len())]
        );
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        return Ok(true);
    }
    if let Some(bundle_url) = feed
        .artifacts
        .get("bundle")
        .filter(|value| !value.is_empty())
    {
        let expected_sha = feed
            .artifacts
            .get("bundle_sha256")
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Update feed bundle artifact is missing artifacts.bundle_sha256.")
            })?;
        if expected_sha.len() != 64 || !expected_sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("Update feed artifacts.bundle_sha256 must be a 64-character hex sha256.");
        }
        let installed_version = read_installed_version(manifest).ok_or_else(|| {
            anyhow::anyhow!(
                "Update feed declares version {:?} but the installed plugin.yaml records no version to compare.",
                feed.version
            )
        })?;
        if plugin_catalog::version_is_newer(&feed.version, &installed_version) != Some(true) {
            bail!(
                "Update feed version {:?} is not newer than installed version {installed_version:?}.",
                feed.version
            );
        }
        let bytes = fetch_archive_bytes(bundle_url)?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != expected_sha {
            bail!("Plugin archive checksum mismatch: expected {expected_sha}, got {actual_sha}");
        }
        let (staged_name, new_manifest, stage, _) =
            stage_archive_plugin(root, &bytes, Some(&expected_sha), dir_name)?;
        if staged_name != dir_name {
            plugin_store::remove_stage(&stage);
            bail!("The updated plugin changed its installed name; reinstall it explicitly.");
        }
        if let Err(error) = update_manifest_error(record, &new_manifest) {
            plugin_store::remove_stage(&stage);
            return Err(error);
        }
        let old_surface = plugin_surface(manifest, dir);
        let new_surface = plugin_surface(&new_manifest, &stage);
        let delta = surface_delta(&old_surface, &new_surface);
        if let Err(error) =
            confirm_surface_delta(name, &expected_sha, &delta, interactive, yes_deps)
        {
            plugin_store::remove_stage(&stage);
            return Err(error);
        }
        let old_revision = record
            .get("revision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let (_carried, _backup, warnings) =
            match collect_and_carry(root, dir, &stage, &old_revision) {
                Ok(result) => result,
                Err(error) => {
                    plugin_store::remove_stage(&stage);
                    return Err(error);
                }
            };
        if let Err(error) = scan_gate(root, &stage, force, interactive, false) {
            plugin_store::remove_stage(&stage);
            return Err(error);
        }
        if !recorded_source.is_empty() {
            let _ = recorded_source;
        }
        let mut new_record = record.clone();
        new_record.insert(
            "bundle_sha256".to_owned(),
            Value::String(expected_sha.clone()),
        );
        if !new_record
            .get("revision")
            .and_then(Value::as_str)
            .is_some_and(|revision| !revision.is_empty())
        {
            new_record.insert("revision".to_owned(), Value::String(expected_sha.clone()));
        }
        let target = publish_update(root, dir_name, dir_name, &stage, &new_record, false)?;
        let _ = copy_example_files(&target);
        println!(
            "\u{2713} Plugin {name} updated to {} (sha256 {}).",
            feed.version,
            &expected_sha[..8]
        );
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        return Ok(true);
    }
    if !feed_git.is_empty()
        && (feed_git == recorded_source
            || feed_git
                == recorded_source
                    .split('#')
                    .next()
                    .unwrap_or(&recorded_source))
        && dir.join(".git").exists()
    {
        return update_git_pull(
            root,
            name,
            dir_name,
            dir,
            manifest,
            record,
            force,
            interactive,
            yes_deps,
        );
    }
    if let Some(notes) = &feed.notes_url {
        let _ = notes;
    }
    bail!("Update feed must select a commit or bundle artifact.");
}

#[cfg(test)]
mod tests {
    use super::clone_timeout_from_value;
    use serde_json::json;

    #[test]
    fn clone_timeout_config_defaults_clamps_and_rejects_invalid_values() {
        assert_eq!(clone_timeout_from_value(None), 300);
        assert_eq!(clone_timeout_from_value(Some(&json!(45))), 45);
        assert_eq!(clone_timeout_from_value(Some(&json!(9999))), 3600);
        assert_eq!(clone_timeout_from_value(Some(&json!(0))), 300);
        assert_eq!(clone_timeout_from_value(Some(&json!(-5))), 300);
        assert_eq!(clone_timeout_from_value(Some(&json!("slow"))), 300);
        assert_eq!(clone_timeout_from_value(Some(&json!(true))), 300);
    }
}
