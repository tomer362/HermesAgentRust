//! `hermes backup` and `hermes import` — full ZIP archives with manifests and integrity checks,
//! plus the existing `--quick` state snapshots.
//!
//! Ports the bounded backup/restore slice of upstream `hermes_cli/backup.py` and
//! `hermes_cli/backup_restore.py`: timestamped quick snapshots under `state-snapshots/`, full
//! archives of the selected profile with exclusion rules and a SHA-256 manifest, retention
//! pruning, and restore with validation, dry-run, confirmation and rollback on publish failure.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::backup_archive::{
    ArchiveEntry, BackupManifest, MANIFEST_NAME, ManifestFile, atomic_write, decode_zip,
    encode_zip, is_sqlite_name, relative_archive_path, safe_relative_path, sha256_hex,
    snapshot_sqlite_file, verify_sqlite_file,
};

/// Files the quick snapshot protects, mapped to the Rust profile store.
const QUICK_FILES: [&str; 5] = [
    "sessions.sqlite3",
    "config.yaml",
    ".env",
    "auth.json",
    "cron/jobs.json",
];
/// Upstream `_QUICK_DEFAULT_KEEP`.
const QUICK_DEFAULT_KEEP: usize = 20;
const SNAPSHOT_DIR: &str = "state-snapshots";

/// Create one quick snapshot and prune old ones.
pub fn quick(root: &Path, label: Option<&str>) -> Result<()> {
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    snapshot(root, label, &timestamp)
}

/// Create one snapshot at an explicit timestamp (tests need a fixed clock).
fn snapshot(root: &Path, label: Option<&str>, timestamp: &str) -> Result<()> {
    let root = root.to_owned();
    let snapshots = root.join(SNAPSHOT_DIR);
    let base = match label.filter(|label| !label.trim().is_empty()) {
        Some(label) => format!("{timestamp}-{}", sanitize(label)),
        None => timestamp.to_owned(),
    };
    let mut id = base.clone();
    let mut suffix = 2;
    while snapshots.join(&id).exists() {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    let staging = snapshots.join(format!(".{id}.{}.partial", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&snapshots).with_context(|| format!("create {}", snapshots.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&snapshots, fs::Permissions::from_mode(0o700));
    }
    fs::create_dir(&staging).with_context(|| format!("create {}", staging.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o700));
    }

    let copied = match stage(&root, &staging, &id, timestamp, label) {
        Ok(copied) => copied,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if copied == 0 {
        let _ = fs::remove_dir_all(&staging);
        println!("No state files found to snapshot.");
        return Ok(());
    }
    let destination = snapshots.join(&id);
    if let Err(error) = fs::rename(&staging, &destination) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error).with_context(|| format!("publish {}", destination.display()));
    }
    prune(&snapshots, QUICK_DEFAULT_KEEP)?;

    println!("State snapshot created: {id}");
    let count = list(&root).len();
    println!(
        "  {count} snapshot(s) stored in {}/{SNAPSHOT_DIR}/",
        root.display()
    );
    println!("  Restore with: /backup snapshot restore {id}");
    Ok(())
}

/// Copy the critical files and the manifest into `staging`; the number of files copied.
fn stage(
    root: &Path,
    staging: &Path,
    id: &str,
    timestamp: &str,
    label: Option<&str>,
) -> Result<usize> {
    let mut manifest = serde_json::Map::new();
    let mut copied = 0;
    for relative in QUICK_FILES {
        let source = root.join(relative);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_file() => {
                if relative.ends_with(".sqlite3") {
                    for suffix in ["-journal", "-wal", "-shm"] {
                        if source
                            .with_file_name(format!(
                                "{}{suffix}",
                                source.file_name().unwrap_or_default().to_string_lossy()
                            ))
                            .exists()
                        {
                            bail!(
                                "{} has an active SQLite {suffix} sidecar; snapshot needs a clean store",
                                source.display()
                            );
                        }
                    }
                }
                let destination = staging.join(relative);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&source, &destination)
                    .with_context(|| format!("copy {}", source.display()))?;
                manifest.insert(
                    relative.to_owned(),
                    json!(fs::metadata(&destination)?.len()),
                );
                copied += 1;
            }
            Ok(_) => bail!("snapshot source {} is not a regular file", source.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect snapshot source"),
        }
    }
    if copied > 0 {
        // Upstream `_create_quick_snapshot_locked` manifest shape (backup.py:1311-1322).
        let total: u64 = manifest
            .values()
            .filter_map(serde_json::Value::as_u64)
            .sum();
        let meta = json!({
            "id": id,
            "timestamp": timestamp,
            "label": label.filter(|label| !label.is_empty()),
            "file_count": manifest.len(),
            "total_size": total,
            "files": manifest,
            "failed_dbs": [],
            "oversized_skipped": [],
        });
        fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
    }
    Ok(copied)
}

/// Published snapshot directories; hidden names (in-flight `.partial` staging) are not ones.
fn snapshot_dirs(snapshots: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(fs::read_dir(snapshots)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
        })
        .collect())
}

/// Excluded directory names anywhere in the tree (upstream `_EXCLUDED_DIRS`).
const EXCLUDED_DIRS: [&str; 12] = [
    "__pycache__",
    ".git",
    "node_modules",
    "backups",
    "state-snapshots",
    "checkpoints",
    "browser-profiles",
    "browser-profile",
    ".venv",
    "venv",
    "site-packages",
    ".cache",
];
/// Additional cache/build directories pruned anywhere (upstream `_EXCLUDED_DIRS`).
const EXCLUDED_CACHE_DIRS: [&str; 5] = [
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];
/// Regenerable runtime trees matched at a profile root (or under `profiles/<name>/`).
const EXCLUDED_ROOT_DIRS: [&str; 7] = [
    "hermes-agent",
    "backups",
    "state-snapshots",
    "models",
    "runtimes",
    "node",
    "browser_profiles",
];
/// Only these cache subdirectories hold durable user artifacts (upstream `_KEPT_CACHE_SUBDIRS`).
const KEPT_CACHE_SUBDIRS: [&str; 7] = [
    "images",
    "audio",
    "videos",
    "documents",
    "screenshots",
    "citations",
    "generated",
];
const EXCLUDED_NAMES: [&str; 3] = [".backup.lock", "gateway.pid", "cron.pid"];
const EXCLUDED_PREFIXES: [&str; 3] = [
    "state.db.pre-update-emergency-",
    "state.db.replaced-",
    "state.db.retired-wal-",
];
const EXCLUDED_SUFFIXES: [&str; 5] = [".pyc", ".pyo", ".db-wal", ".db-shm", ".db-journal"];
const IMPORT_SKIP_NAMES: [&str; 5] = [
    "gateway_state.json",
    "gateway.pid",
    "cron.pid",
    "gateway.lock",
    "processes.json",
];
const BACKUP_PREFIX: &str = "hermes-backup-";

fn should_exclude(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect();
    if parts.is_empty() {
        return false;
    }
    let mut root_parts: &[String] = &parts;
    if parts.len() >= 3 && parts[0] == "profiles" {
        root_parts = &parts[2..];
    }
    if let Some(first) = root_parts.first() {
        if EXCLUDED_ROOT_DIRS.contains(&first.as_str()) {
            return true;
        }
        if first == "cache"
            && !root_parts
                .get(1)
                .is_some_and(|sub| KEPT_CACHE_SUBDIRS.contains(&sub.as_str()))
        {
            return true;
        }
    }
    if parts.iter().any(|part| {
        EXCLUDED_DIRS.contains(&part.as_str()) || EXCLUDED_CACHE_DIRS.contains(&part.as_str())
    }) {
        return true;
    }
    let name = parts.last().map(String::as_str).unwrap_or_default();
    name == MANIFEST_NAME
        || EXCLUDED_NAMES.contains(&name)
        || EXCLUDED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || EXCLUDED_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn absolute_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn collect_backup_files(
    root: &Path,
    current: &Path,
    output: &Path,
    files: &mut Vec<(PathBuf, String)>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(current)
        .with_context(|| format!("read directory {}", current.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("inspect {}", path.display()))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
        if should_exclude(relative) {
            continue;
        }
        if metadata.is_dir() {
            collect_backup_files(root, &path, output, files)?;
        } else if metadata.file_type().is_file() {
            if absolute_lexical(&path) == absolute_lexical(output) {
                continue;
            }
            let relative = relative_archive_path(root, &path)?;
            files.push((path, relative));
        }
    }
    Ok(())
}

fn default_backup_name() -> String {
    format!(
        "{BACKUP_PREFIX}{}.zip",
        chrono::Local::now().format("%Y-%m-%d-%H%M%S")
    )
}

fn resolve_backup_output(output: Option<PathBuf>) -> Result<PathBuf> {
    let default_name = default_backup_name();
    let mut out = match output {
        Some(path) => {
            let expanded = if let Some(text) = path.to_str()
                && let Some(rest) = text.strip_prefix("~/")
            {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                home.join(rest)
            } else {
                path
            };
            if expanded.is_dir() {
                expanded.join(default_name)
            } else {
                expanded
            }
        }
        None => {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            home.join(default_name)
        }
    };
    if !out.to_string_lossy().to_ascii_lowercase().ends_with(".zip") {
        let mut text = out.into_os_string();
        text.push(".zip");
        out = PathBuf::from(text);
    }
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }
    Ok(out)
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn prune_default_zips(directory: &Path, keep: usize) -> Result<usize> {
    if keep == 0 {
        return Ok(0);
    }
    let mut names: Vec<PathBuf> = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(BACKUP_PREFIX)
                            && name.to_ascii_lowercase().ends_with(".zip")
                    })
        })
        .collect();
    names.sort();
    let excess = names.len().saturating_sub(keep);
    for path in names.into_iter().take(excess) {
        fs::remove_file(&path).with_context(|| format!("prune {}", path.display()))?;
    }
    Ok(excess)
}

/// Create a full ZIP backup of the profile tree with a SHA-256 manifest.
pub fn full(root: &Path, output: Option<PathBuf>, keep: usize) -> Result<()> {
    if !root.is_dir() {
        bail!("Hermes home directory not found at {}", root.display());
    }
    let out_path = resolve_backup_output(output)?;
    println!("Scanning {} ...", root.display());
    let mut files = Vec::new();
    collect_backup_files(root, root, &out_path, &mut files)?;
    if files.is_empty() {
        println!("No files to back up.");
        return Ok(());
    }
    println!("Backing up {} files ...", files.len());
    let started = Instant::now();
    let scratch = tempfile::tempdir().context("create backup staging directory")?;
    let mut manifest_files = Vec::with_capacity(files.len());
    let mut entries = Vec::with_capacity(files.len() + 1);
    let mut total_bytes = 0u64;
    for (index, (path, relative)) in files.into_iter().enumerate() {
        let data = if is_sqlite_name(&relative) {
            let snapshot = scratch.path().join(format!("snapshot-{index}.db"));
            snapshot_sqlite_file(&path, &snapshot)?;
            fs::read(&snapshot).with_context(|| format!("read snapshot of {}", path.display()))?
        } else {
            fs::read(&path).with_context(|| format!("read {}", path.display()))?
        };
        total_bytes += data.len() as u64;
        manifest_files.push(ManifestFile {
            path: relative.clone(),
            size: data.len() as u64,
            sha256: sha256_hex(&data),
        });
        entries.push(ArchiveEntry {
            name: relative,
            data,
        });
    }
    let manifest = BackupManifest::new(chrono::Utc::now().to_rfc3339(), manifest_files);
    let mut with_manifest = vec![ArchiveEntry {
        name: MANIFEST_NAME.to_owned(),
        data: serde_json::to_vec_pretty(&manifest)?,
    }];
    with_manifest.extend(entries);
    let archive = encode_zip(&with_manifest)?;
    atomic_write(&out_path, &archive, Some(0o600))?;
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "\nBackup complete: {}\n  Files:       {}\n  Original:    {}\n  Compressed:  {}\n  Time:        {:.1}s",
        out_path.display(),
        manifest.files.len(),
        format_size(total_bytes),
        format_size(archive.len() as u64),
        elapsed
    );
    println!(
        "\nRestore with: hermes import {}",
        out_path.file_name().unwrap_or_default().to_string_lossy()
    );
    let default_name = out_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(BACKUP_PREFIX));
    if keep > 0
        && default_name
        && let Some(parent) = out_path.parent()
    {
        let pruned = prune_default_zips(parent, keep)?;
        if pruned > 0 {
            println!("  Pruned {pruned} older {BACKUP_PREFIX}*.zip (keeping {keep}).");
        }
    }
    Ok(())
}

fn is_secret_name(name: &str) -> bool {
    matches!(
        name,
        ".env" | "auth.json" | "state.db" | "sessions.sqlite3" | "vault.key" | "vault.json.enc"
    )
}

fn restore_mode(relative: &Path, existing: Option<u32>) -> u32 {
    if let Some(mode) = existing {
        return mode & !0o6000;
    }
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if is_secret_name(name) || name == "config.yaml" {
        0o600
    } else {
        0o644
    }
}

fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn import_skipped(relative: &str) -> bool {
    let name = Path::new(relative)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(relative);
    IMPORT_SKIP_NAMES.contains(&name)
        || EXCLUDED_SUFFIXES
            .iter()
            .any(|suffix| relative.ends_with(suffix))
}

fn reject_symlink_components(root: &Path, relative: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(root)
        && metadata.file_type().is_symlink()
    {
        bail!(
            "refusing to restore through a linked target root {}",
            root.display()
        );
    }
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!(
                    "refusing to restore through linked path {}",
                    current.display()
                )
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", current.display()));
            }
        }
    }
    Ok(())
}

fn ensure_dirs_tracked(root: &Path, parent: &Path, created: &mut Vec<PathBuf>) -> Result<()> {
    if parent.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = parent.to_path_buf();
    loop {
        if cursor.exists() {
            break;
        }
        if cursor == root || cursor.parent().is_none() {
            break;
        }
        missing.push(cursor.clone());
        let Some(next) = cursor.parent() else {
            break;
        };
        cursor = next.to_path_buf();
    }
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    missing.reverse();
    for directory in missing {
        if directory != root {
            created.push(directory);
        }
    }
    Ok(())
}

struct JournalEntry {
    target: PathBuf,
    previous: Option<(Vec<u8>, Option<u32>)>,
}

/// Restore a full backup archive into `root`.
///
/// The archive is fully decompressed, CRC-checked, matched against its manifest (sizes and
/// SHA-256) and its SQLite members are integrity-checked before any target file changes. Existing
/// files are backed up and every publish is atomic; a failure mid-publish rolls back all files
/// already replaced.
pub fn restore(root: &Path, archive_path: &Path, force: bool, dry_run: bool) -> Result<()> {
    let archive_path = if archive_path.is_absolute() {
        archive_path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(archive_path)
    };
    if !archive_path.is_file() {
        bail!("File not found: {}", archive_path.display());
    }
    let raw = fs::read(&archive_path)
        .with_context(|| format!("read backup archive {}", archive_path.display()))?;
    let members = decode_zip(&raw)
        .with_context(|| format!("Not a valid zip file: {}", archive_path.display()))?;
    let manifest_bytes = members.get(MANIFEST_NAME).with_context(|| {
        format!(
            "zip does not appear to be a Hermes backup: missing {MANIFEST_NAME} (manifestless upstream archives are not yet supported)"
        )
    })?;
    let manifest: BackupManifest =
        serde_json::from_slice(manifest_bytes).context("backup manifest is not valid JSON")?;
    if manifest.format != crate::backup_archive::MANIFEST_FORMAT {
        bail!("unsupported backup manifest format {:?}", manifest.format);
    }
    if manifest.version != crate::backup_archive::MANIFEST_VERSION {
        bail!("unsupported backup manifest version {}", manifest.version);
    }
    let mut listed = BTreeSet::new();
    for file in &manifest.files {
        if file.path == MANIFEST_NAME {
            bail!("manifest lists its own reserved path");
        }
        safe_relative_path(&file.path)
            .with_context(|| format!("backup manifest contains an unsafe path: {:?}", file.path))?;
        if !listed.insert(file.path.clone()) {
            bail!("backup manifest lists {} more than once", file.path);
        }
    }
    let archive_names: BTreeSet<String> = members
        .keys()
        .filter(|name| name.as_str() != MANIFEST_NAME)
        .cloned()
        .collect();
    for name in &archive_names {
        safe_relative_path(name)
            .with_context(|| format!("archive contains an unsafe member path: {name:?}"))?;
    }
    if listed != archive_names {
        let missing: Vec<_> = listed.difference(&archive_names).cloned().collect();
        let extra: Vec<_> = archive_names.difference(&listed).cloned().collect();
        bail!("backup archive does not match its manifest (missing={missing:?}, extra={extra:?})");
    }
    for file in &manifest.files {
        let data = members
            .get(&file.path)
            .with_context(|| format!("missing archive member {}", file.path))?;
        if data.len() as u64 != file.size {
            bail!(
                "backup member {} size mismatch: manifest {}, archive {}",
                file.path,
                file.size,
                data.len()
            );
        }
        let digest = sha256_hex(data);
        if !digest.eq_ignore_ascii_case(&file.sha256) {
            bail!("backup member {} failed SHA-256 integrity check", file.path);
        }
        if is_sqlite_name(&file.path) {
            let scratch = tempfile::Builder::new()
                .prefix("hermes-restore-check.")
                .suffix(".db")
                .tempfile()
                .context("create SQLite validation file")?;
            fs::write(scratch.path(), data)?;
            verify_sqlite_file(scratch.path())
                .with_context(|| format!("archived database {} is invalid", file.path))?;
        }
    }

    let mut ordered: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
    let mut skipped = Vec::new();
    for file in &manifest.files {
        let relative = safe_relative_path(&file.path)?;
        if import_skipped(&file.path) {
            skipped.push(file.path.clone());
            continue;
        }
        let data = members
            .get(&file.path)
            .context("validated archive member disappeared")?
            .clone();
        ordered.push((file.path.clone(), relative, data));
    }

    println!("Backup contains {} files", manifest.files.len());
    println!("Target: {}", root.display());
    if !skipped.is_empty() {
        println!(
            "Preserving host runtime state ({} file(s) skipped):",
            skipped.len()
        );
        for path in &skipped {
            println!("  {path}");
        }
    }
    let has_existing = root.join("config.yaml").exists() || root.join(".env").exists();
    if dry_run {
        println!("\nDry run: no files changed.");
        println!(
            "Would restore {} file(s) into {} ({} runtime file(s) skipped).",
            ordered.len(),
            root.display(),
            skipped.len()
        );
        if has_existing {
            println!("Would overwrite existing Hermes configuration.");
        }
        for (path, _, _) in ordered.iter().take(50) {
            println!("  {path}");
        }
        if ordered.len() > 50 {
            println!("  ... and {} more", ordered.len() - 50);
        }
        return Ok(());
    }
    if has_existing && !force {
        println!();
        println!("Warning: Target directory already has Hermes configuration.");
        println!("Importing will overwrite existing files with backup contents.");
        println!();
        print!("Continue? [y/N] ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let read = io::stdin().read_line(&mut answer);
        if read.is_err() || read.unwrap_or(0) == 0 {
            println!("\nAborted.");
            bail!("Aborted.");
        }
        let answer = answer.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            println!("Aborted.");
            return Ok(());
        }
    }

    let started = Instant::now();
    let root_created = !root.exists();
    fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
    let mut created_dirs = Vec::new();
    let mut journal: Vec<JournalEntry> = Vec::new();
    let publish = (|| -> Result<()> {
        for (label, relative, data) in &ordered {
            reject_symlink_components(root, relative)?;
            let target = root.join(relative);
            if let Some(parent) = target.parent() {
                ensure_dirs_tracked(root, parent, &mut created_dirs)?;
            }
            let previous = match fs::symlink_metadata(&target) {
                Ok(metadata) if metadata.file_type().is_file() => Some((
                    fs::read(&target)
                        .with_context(|| format!("read existing {}", target.display()))?,
                    file_mode(&metadata),
                )),
                Ok(_) => bail!("{} exists and is not a regular file", target.display()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", target.display()));
                }
            };
            let mode = restore_mode(relative, previous.as_ref().and_then(|(_, mode)| *mode));
            atomic_write(&target, data, Some(mode))
                .with_context(|| format!("restore {}", label))?;
            journal.push(JournalEntry { target, previous });
        }
        Ok(())
    })();
    if let Err(error) = publish {
        let mut rollback_errors = Vec::new();
        for entry in journal.into_iter().rev() {
            match entry.previous {
                Some((bytes, mode)) => {
                    if let Err(rollback) = atomic_write(&entry.target, &bytes, mode) {
                        rollback_errors.push(format!("{}: {rollback:#}", entry.target.display()));
                    }
                }
                None => {
                    let _ = fs::remove_file(&entry.target);
                }
            }
        }
        for directory in created_dirs.into_iter().rev() {
            let _ = fs::remove_dir(&directory);
        }
        if root_created {
            let _ = fs::remove_dir(root);
        }
        if rollback_errors.is_empty() {
            return Err(error.context("restore failed; previous files were rolled back"));
        }
        bail!(
            "restore failed ({error:#}) and rollback was incomplete: {}",
            rollback_errors.join("; ")
        );
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "\nImport complete: {} files restored in {:.1}s",
        journal.len(),
        elapsed
    );
    println!("  Target: {}", root.display());
    println!("\nDone. Your Hermes configuration has been restored.");
    Ok(())
}

fn sanitize(label: &str) -> String {
    label
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Delete snapshot directories beyond the newest `keep`.
fn prune(snapshots: &Path, keep: usize) -> Result<()> {
    let mut entries =
        snapshot_dirs(snapshots).with_context(|| format!("read {}", snapshots.display()))?;
    entries.sort();
    let excess = entries.len().saturating_sub(keep);
    for path in entries.into_iter().take(excess) {
        fs::remove_dir_all(&path).with_context(|| format!("prune {}", path.display()))?;
    }
    Ok(())
}

/// Snapshot ids currently stored, newest first.
pub fn list(root: &Path) -> Vec<String> {
    let Ok(entries) = snapshot_dirs(&root.join(SNAPSHOT_DIR)) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .iter()
        .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
        .collect();
    ids.sort_by(|left, right| right.cmp(left));
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(root: &Path) {
        fs::create_dir_all(root.join("cron")).unwrap();
        fs::write(root.join("config.yaml"), "model: {}\n").unwrap();
        fs::write(root.join(".env"), "KEY=value\n").unwrap();
        fs::write(root.join("sessions.sqlite3"), b"db").unwrap();
        fs::write(root.join("cron/jobs.json"), "{}").unwrap();
    }

    #[test]
    fn quick_snapshot_copies_files_and_writes_a_manifest() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        quick(temporary.path(), None).unwrap();
        let ids = list(temporary.path());
        assert_eq!(ids.len(), 1);
        let snapshot = temporary.path().join(SNAPSHOT_DIR).join(&ids[0]);
        assert!(snapshot.join("config.yaml").is_file());
        assert!(snapshot.join(".env").is_file());
        assert!(snapshot.join("sessions.sqlite3").is_file());
        assert!(snapshot.join("cron/jobs.json").is_file());
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(snapshot.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["files"]["config.yaml"], json!(10));
        assert_eq!(manifest["files"][".env"], json!(10));
        assert_eq!(manifest["id"], json!(ids[0]));
        assert_eq!(manifest["file_count"], json!(4));
        assert_eq!(manifest["label"], json!(null));
        assert!(manifest["timestamp"].is_string());
        assert_eq!(manifest["failed_dbs"], json!([]));
        assert_eq!(manifest["oversized_skipped"], json!([]));
    }

    #[test]
    fn labels_collide_into_a_suffix_and_prune_keeps_the_newest() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        snapshot(temporary.path(), Some("test"), "20261207-120000").unwrap();
        snapshot(temporary.path(), Some("test"), "20261207-120000").unwrap();
        let ids = list(temporary.path());
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|id| id.ends_with("-test")));
        assert!(ids.iter().any(|id| id.ends_with("-test-2")));
    }

    #[test]
    fn pruning_deletes_old_directories() {
        let temporary = tempfile::tempdir().unwrap();
        let snapshots = temporary.path().join(SNAPSHOT_DIR);
        fs::create_dir_all(&snapshots).unwrap();
        for name in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            fs::create_dir(snapshots.join(name)).unwrap();
        }
        prune(&snapshots, 2).unwrap();
        assert_eq!(
            list(temporary.path()),
            vec!["20260103-000000".to_owned(), "20260102-000000".to_owned()]
        );
    }

    #[test]
    fn a_failed_snapshot_leaves_no_staging_and_hidden_dirs_are_not_snapshots() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        fs::write(temporary.path().join("sessions.sqlite3-wal"), b"busy").unwrap();
        let error = snapshot(temporary.path(), None, "20261207-120000").unwrap_err();
        assert!(error.to_string().contains("sidecar"), "{error}");
        let snapshots = temporary.path().join(SNAPSHOT_DIR);
        assert_eq!(fs::read_dir(&snapshots).unwrap().count(), 0);

        fs::create_dir(snapshots.join(".20261207-130000.1.partial")).unwrap();
        fs::create_dir(snapshots.join("20261207-110000")).unwrap();
        prune(&snapshots, 1).unwrap();
        assert_eq!(list(temporary.path()), vec!["20261207-110000".to_owned()]);
        assert!(snapshots.join(".20261207-130000.1.partial").is_dir());
    }

    #[test]
    fn no_state_files_reports_empty_without_publishing() {
        let temporary = tempfile::tempdir().unwrap();
        quick(temporary.path(), None).unwrap();
        assert!(list(temporary.path()).is_empty());
    }
}
