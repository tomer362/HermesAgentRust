//! `hermes backup` and `hermes import` — full ZIP archives with manifests and integrity checks,
//! plus quick state snapshots and `/backup snapshot` support.
//!
//! Ports the bounded backup/restore slice of upstream `hermes_cli/backup.py`: timestamped quick
//! snapshots under `state-snapshots/`, full archives of the selected profile with exclusion rules
//! and a SHA-256 manifest, memory-provider `_external/` state, retention pruning, cross-process
//! backup locking, and restore (implemented in [`crate::backup_restore`]) with manifestless
//! upstream ZIPs, `.hermes/`/`hermes/` prefix normalization and rollback on publish failure.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::backup_archive::{
    ArchiveEntry, BackupManifest, MANIFEST_NAME, ManifestFile, atomic_write, encode_zip,
    is_sqlite_name, relative_archive_path, sha256_hex, snapshot_sqlite_file,
};
use crate::backup_external::collect_external_entries;
pub use crate::backup_restore::{RestoreOptions, restore_with_options};

/// Host-managed root directories (Hermes Cloud portal recovery and volume `lost+found`).
pub(crate) const HOST_MANAGED_ROOT_DIRS: [&str; 2] = ["portal-recovery", "lost+found"];
/// Root-only regenerable credential cache files upstream `SECRET_CACHE_FILES` keeps out of backups.
const SECRET_CACHE_FILES: [&str; 4] = [
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
];
/// Per-profile runtime paths that never belong in a portable archive (gateway control socket,
/// provider plugin snapshots, WhatsApp bridge logs).
const RUNTIME_ROOT_ENTRIES: [&str; 4] = [
    "gateway.sock",
    "gateway.sock.path",
    "spawn-ledger.json",
    ".local",
];
const BRIDGE_LOG_PARTS: [(&str, &str); 4] = [
    ("platforms", "bridge.log"),
    ("platforms", "bridge.log.1"),
    ("whatsapp", "bridge.log"),
    ("whatsapp", "bridge.log.1"),
];

/// Files the quick snapshot protects, mapped to the Rust profile store and upstream
/// `_QUICK_STATE_FILES`.
const QUICK_FILES: [&str; 18] = [
    "sessions.sqlite3",
    "state.db",
    "config.yaml",
    ".env",
    "auth.json",
    "cron/jobs.json",
    "cron/executions.db",
    "gateway_state.json",
    "channel_directory.json",
    "channel_aliases.json",
    "processes.json",
    "gateway/discord_message_recovery.db",
    "projects.db",
    "response_store.db",
    "memory_store.db",
    "verification_evidence.db",
    "kanban.db",
    "feishu_comment_pairing.json",
];
/// Directory entries in the quick snapshot set (recursive).
const QUICK_DIRS: [&str; 3] = ["pairing", "platforms/pairing", "kanban/boards"];
/// Upstream `_QUICK_DEFAULT_KEEP`.
const QUICK_DEFAULT_KEEP: usize = 20;
const SNAPSHOT_DIR: &str = "state-snapshots";
/// Upstream `_backup_operation_lock` default timeout.
const BACKUP_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const BACKUP_LOCK_POLL: Duration = Duration::from_millis(50);

/// Cross-process advisory lock on `<root>/.backup.lock` (full and quick snapshots).
#[derive(Debug)]
pub struct BackupLock {
    file: fs::File,
}

impl BackupLock {
    pub fn acquire(root: &Path) -> Result<Self> {
        Self::acquire_with_timeout(root, BACKUP_LOCK_TIMEOUT)
    }

    pub fn acquire_with_timeout(root: &Path, timeout: Duration) -> Result<Self> {
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        let path = root.join(".backup.lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .with_context(|| format!("open backup lock {}", path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        bail!("another Hermes backup is already running");
                    }
                    std::thread::sleep(BACKUP_LOCK_POLL);
                }
                Err(fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("lock {}", path.display()));
                }
            }
        }
    }
}

impl Drop for BackupLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Create one quick snapshot at the current clock and return its id.
pub fn create_quick_snapshot(
    root: &Path,
    label: Option<&str>,
    keep: Option<usize>,
    max_file_size: Option<u64>,
) -> Result<Option<String>> {
    let lock = BackupLock::acquire(root)?;
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    snapshot_at(
        root,
        label,
        &timestamp,
        keep.or(Some(QUICK_DEFAULT_KEEP)),
        max_file_size,
        Some(&lock),
    )
}

/// Create one quick snapshot and prune old ones.
pub fn quick(root: &Path, label: Option<&str>) -> Result<()> {
    let id = create_quick_snapshot(root, label, Some(QUICK_DEFAULT_KEEP), None)?;
    if let Some(id) = id {
        println!("State snapshot created: {id}");
        let count = list(root).len();
        println!(
            "  {count} snapshot(s) stored in {}/{SNAPSHOT_DIR}/",
            root.display()
        );
        println!("  Restore with: /backup snapshot restore {id}");
    } else {
        println!("No state files found to snapshot.");
    }
    Ok(())
}

/// Create a snapshot at an explicit timestamp (tests need a fixed clock), holding the backup
/// slot when one is not already held.
pub(crate) fn snapshot_at(
    root: &Path,
    label: Option<&str>,
    timestamp: &str,
    keep: Option<usize>,
    max_file_size: Option<u64>,
    held_lock: Option<&BackupLock>,
) -> Result<Option<String>> {
    let _owned_lock = if held_lock.is_none() {
        Some(BackupLock::acquire(root)?)
    } else {
        None
    };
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

    let staged = match stage(&root, &staging, &id, timestamp, label, max_file_size) {
        Ok(staged) => staged,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if staged.copied == 0 {
        let _ = fs::remove_dir_all(&staging);
        return Ok(None);
    }
    tighten_snapshot_tree(&staging);
    let destination = snapshots.join(&id);
    if let Err(error) = fs::rename(&staging, &destination) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error).with_context(|| format!("publish {}", destination.display()));
    }
    if staged.oversized_skipped.is_empty()
        && let Some(keep) = keep
    {
        prune(&snapshots, keep)?;
    }
    Ok(Some(id))
}

struct Staged {
    copied: usize,
    oversized_skipped: Vec<String>,
}

fn copy_quick_file(
    root: &Path,
    staging: &Path,
    relative: &str,
    manifest: &mut serde_json::Map<String, serde_json::Value>,
    oversized: &mut Vec<String>,
    max_file_size: Option<u64>,
) -> Result<bool> {
    let source = root.join(relative);
    let metadata = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("inspect snapshot source"),
    };
    if !metadata.file_type().is_file() {
        bail!("snapshot source {} is not a regular file", source.display());
    }
    if let Some(max) = max_file_size
        && metadata.len() > max
    {
        println!(
            "  \u{26a0} Snapshot: skipping {relative} ({} bytes exceeds {max} byte limit)",
            metadata.len()
        );
        if is_sqlite_name(relative) {
            oversized.push(relative.to_owned());
        }
        return Ok(false);
    }
    if is_sqlite_name(relative) {
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = source.with_file_name(format!(
                "{}{suffix}",
                source.file_name().unwrap_or_default().to_string_lossy()
            ));
            if sidecar.exists() {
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
    fs::copy(&source, &destination).with_context(|| format!("copy {}", source.display()))?;
    manifest.insert(
        relative.to_owned(),
        json!(fs::metadata(&destination)?.len()),
    );
    Ok(true)
}

fn copy_quick_dir(
    root: &Path,
    staging: &Path,
    relative_dir: &str,
    manifest: &mut serde_json::Map<String, serde_json::Value>,
    oversized: &mut Vec<String>,
    max_file_size: Option<u64>,
) -> Result<usize> {
    let base = root.join(relative_dir);
    if !base.is_dir() {
        return Ok(0);
    }
    let mut stack = vec![base];
    let mut copied = 0;
    while let Some(directory) = stack.pop() {
        let mut children: Vec<_> = fs::read_dir(&directory)
            .with_context(|| format!("read {}", directory.display()))?
            .collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|entry| entry.file_name());
        for entry in children {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .context("snapshot path outside root")?;
            let relative_text = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if relative_text.contains("/workspaces/") || relative_text.contains("/attachments/") {
                continue;
            }
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.file_type().is_file()
                && copy_quick_file(
                    root,
                    staging,
                    &relative_text,
                    manifest,
                    oversized,
                    max_file_size,
                )?
            {
                copied += 1;
            }
        }
    }
    Ok(copied)
}

/// Copy the critical files and the manifest into `staging`; the number of files copied.
fn stage(
    root: &Path,
    staging: &Path,
    id: &str,
    timestamp: &str,
    label: Option<&str>,
    max_file_size: Option<u64>,
) -> Result<Staged> {
    let mut manifest = serde_json::Map::new();
    let mut oversized = Vec::new();
    let mut copied = 0;
    for relative in QUICK_FILES {
        if copy_quick_file(
            root,
            staging,
            relative,
            &mut manifest,
            &mut oversized,
            max_file_size,
        )? {
            copied += 1;
        }
    }
    for relative in QUICK_DIRS {
        copied += copy_quick_dir(
            root,
            staging,
            relative,
            &mut manifest,
            &mut oversized,
            max_file_size,
        )?;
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
            "oversized_skipped": oversized,
        });
        fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
    }
    Ok(Staged {
        copied,
        oversized_skipped: oversized,
    })
}

/// Publish a quick snapshot tree owner-only (upstream `publish_private_tree`).
fn tighten_snapshot_tree(staging: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![staging.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
                if let Ok(entries) = fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        stack.push(entry.path());
                    }
                }
            } else if metadata.file_type().is_file() {
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = staging;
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
pub(crate) const EXCLUDED_DIRS: [&str; 12] = [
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
pub(crate) const EXCLUDED_CACHE_DIRS: [&str; 5] = [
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
pub(crate) const EXCLUDED_NAMES: [&str; 6] = [
    ".backup.lock",
    "gateway.pid",
    "gateway.lock",
    "cron.pid",
    "gateway.sock",
    "gateway.sock.path",
];
const EXCLUDED_PREFIXES: [&str; 3] = [
    "state.db.pre-update-emergency-",
    "state.db.replaced-",
    "state.db.retired-wal-",
];
pub(crate) const EXCLUDED_SUFFIXES: [&str; 5] =
    [".pyc", ".pyo", ".db-wal", ".db-shm", ".db-journal"];
pub(crate) const IMPORT_SKIP_NAMES: [&str; 7] = [
    "gateway_state.json",
    "gateway.pid",
    "cron.pid",
    "gateway.lock",
    "processes.json",
    "gateway.sock",
    "gateway.sock.path",
];
const BACKUP_PREFIX: &str = "hermes-backup-";
const PRE_MIGRATION_PREFIX: &str = "pre-migration-";
const PRE_MIGRATION_DEFAULT_KEEP: usize = 5;

pub(crate) fn should_exclude(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect();
    if parts.is_empty() {
        return false;
    }
    // Host-managed trees live only at the Hermes root; same-named folders inside a skill or
    // named profile are user data.
    if HOST_MANAGED_ROOT_DIRS.contains(&parts[0].as_str()) {
        return true;
    }
    let mut root_parts: &[String] = &parts;
    if parts.len() >= 3 && parts[0] == "profiles" {
        root_parts = &parts[2..];
    }
    if let Some(first) = root_parts.first() {
        // Root-only regenerable credential caches (`SECRET_CACHE_FILES`) are excluded at every
        // profile home root, matching upstream `_in_excluded_root_dir`.
        if SECRET_CACHE_FILES.contains(&first.as_str()) {
            return true;
        }
        if EXCLUDED_ROOT_DIRS.contains(&first.as_str())
            || RUNTIME_ROOT_ENTRIES.contains(&first.as_str())
        {
            return true;
        }
        if first == "runtime"
            && root_parts
                .get(1)
                .is_some_and(|part| part == "provider-plugins")
        {
            return true;
        }
        if first == "cache"
            && !root_parts
                .get(1)
                .is_some_and(|sub| KEPT_CACHE_SUBDIRS.contains(&sub.as_str()))
        {
            return true;
        }
        if root_parts.len() == 2
            && root_parts[0] == "cron"
            && matches!(
                root_parts[1].as_str(),
                "ticker_last_success" | "ticker_heartbeat"
            )
        {
            return true;
        }
        if root_parts.len() == 2
            && BRIDGE_LOG_PARTS
                .iter()
                .any(|(parent, name)| root_parts[0] == *parent && root_parts[1] == *name)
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

/// True when a symlink target stays inside the backup root without escaping it.
fn symlink_target_safe(root: &Path, path: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(relative_parent) = parent.strip_prefix(root).ok() else {
        return false;
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in relative_parent.components() {
        if let Component::Normal(part) = component {
            parts.push(part.to_os_string());
        }
    }
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

struct BackupFile {
    path: PathBuf,
    relative: String,
    symlink: Option<String>,
    mode: Option<u32>,
}

fn collect_backup_files(
    root: &Path,
    current: &Path,
    output: &Path,
    files: &mut Vec<BackupFile>,
) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(current)
        .with_context(|| format!("read directory {}", current.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).with_context(|| format!("inspect {}", path.display()))?;
        let relative = path
            .strip_prefix(root)
            .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
        if should_exclude(relative) {
            continue;
        }
        if metadata.file_type().is_symlink() {
            let target =
                fs::read_link(&path).with_context(|| format!("read symlink {}", path.display()))?;
            if !symlink_target_safe(root, &path, &target) {
                continue;
            }
            let Some(target_text) = target.to_str() else {
                continue;
            };
            let relative = relative_archive_path(root, &path)?;
            files.push(BackupFile {
                path,
                relative,
                symlink: Some(target_text.to_owned()),
                mode: Some(0o777),
            });
            continue;
        }
        if metadata.is_dir() {
            collect_backup_files(root, &path, output, files)?;
        } else if metadata.file_type().is_file() {
            if absolute_lexical(&path) == absolute_lexical(output) {
                continue;
            }
            let relative = relative_archive_path(root, &path)?;
            files.push(BackupFile {
                path,
                relative,
                symlink: None,
                mode: file_mode(&metadata),
            });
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

fn prune_prefixed_zips(directory: &Path, prefix: &str, keep: usize) -> Result<usize> {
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
                        let lower = name.to_ascii_lowercase();
                        name.starts_with(prefix)
                            && lower.ends_with(".zip")
                            && !lower.ends_with(".incomplete.zip")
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

fn prune_default_zips(directory: &Path, keep: usize) -> Result<usize> {
    prune_prefixed_zips(directory, BACKUP_PREFIX, keep)
}

/// Create a full pre-migration backup under `<root>/backups/pre-migration-<timestamp>.zip` and
/// prune older same-prefix archives beyond `keep`. Returns `None` when the profile has nothing
/// to back up. The archive has the same manifest layout as `hermes backup`, so `hermes import`
/// restores it.
pub(crate) fn create_pre_migration_backup(root: &Path) -> Result<Option<PathBuf>> {
    let timestamp = chrono::Local::now().format("%Y-%m-%d-%H%M%S").to_string();
    create_pre_migration_backup_at(root, &timestamp, PRE_MIGRATION_DEFAULT_KEEP)
}

/// Deterministic-timestamp variant used by tests and injectable callers.
pub(crate) fn create_pre_migration_backup_at(
    root: &Path,
    timestamp: &str,
    keep: usize,
) -> Result<Option<PathBuf>> {
    if !root.is_dir() {
        return Ok(None);
    }
    let backup_dir = root.join("backups");
    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("create backup directory {}", backup_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&backup_dir, fs::Permissions::from_mode(0o700));
    }
    let _lock = BackupLock::acquire(root)?;
    let out_path = backup_dir.join(format!("{PRE_MIGRATION_PREFIX}{timestamp}.zip"));
    let Some(built) = build_full_archive(root, &out_path, &[])? else {
        return Ok(None);
    };
    atomic_write(&out_path, &built.archive, Some(0o600))?;
    prune_prefixed_zips(&backup_dir, PRE_MIGRATION_PREFIX, keep)?;
    Ok(Some(out_path))
}

/// Built in-memory full backup archive (manifest + ZIP bytes).
pub(crate) struct BuiltFullArchive {
    pub manifest: BackupManifest,
    pub archive: Vec<u8>,
    pub total_files: usize,
    pub total_bytes: u64,
    pub skipped_external: Vec<String>,
}

/// Build a full backup archive of `root` without writing it; `extra_entries` are appended to the
/// manifest and archive (used by keep-host undo points for their profile list and external files).
pub(crate) fn build_full_archive(
    root: &Path,
    out_path: &Path,
    extra_entries: &[(String, Vec<u8>)],
) -> Result<Option<BuiltFullArchive>> {
    let mut files = Vec::new();
    collect_backup_files(root, root, out_path, &mut files)?;
    let (external, skipped_external) = collect_external_entries(root)?;
    if files.is_empty() && external.is_empty() && extra_entries.is_empty() {
        return Ok(None);
    }
    let total_files = files.len() + external.len() + extra_entries.len();
    let scratch = tempfile::tempdir().context("create backup staging directory")?;
    let mut manifest_files = Vec::with_capacity(total_files);
    let mut entries = Vec::with_capacity(total_files + 1);
    let mut total_bytes = 0u64;
    for (index, file) in files.into_iter().enumerate() {
        let data = if let Some(target) = &file.symlink {
            target.as_bytes().to_vec()
        } else if is_sqlite_name(&file.relative) {
            let snapshot = scratch.path().join(format!("snapshot-{index}.db"));
            snapshot_sqlite_file(&file.path, &snapshot)?;
            fs::read(&snapshot)
                .with_context(|| format!("read snapshot of {}", file.path.display()))?
        } else {
            fs::read(&file.path).with_context(|| format!("read {}", file.path.display()))?
        };
        total_bytes += data.len() as u64;
        manifest_files.push(ManifestFile {
            path: file.relative.clone(),
            size: data.len() as u64,
            sha256: sha256_hex(&data),
            mode: file.mode,
            symlink: file.symlink.clone(),
        });
        entries.push(ArchiveEntry {
            name: file.relative,
            data,
            mode: file.mode,
            symlink: file.symlink.is_some(),
        });
    }
    for file in external {
        let data = fs::read(&file.path).with_context(|| format!("read {}", file.path.display()))?;
        total_bytes += data.len() as u64;
        manifest_files.push(ManifestFile {
            path: file.arcname.clone(),
            size: data.len() as u64,
            sha256: sha256_hex(&data),
            mode: file.mode,
            symlink: None,
        });
        entries.push(ArchiveEntry {
            name: file.arcname,
            data,
            mode: file.mode,
            symlink: false,
        });
    }
    let mut seen: std::collections::BTreeSet<String> = manifest_files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    for (name, data) in extra_entries {
        if !seen.insert(name.clone()) {
            continue;
        }
        total_bytes += data.len() as u64;
        manifest_files.push(ManifestFile {
            path: name.clone(),
            size: data.len() as u64,
            sha256: sha256_hex(data),
            mode: Some(0o600),
            symlink: None,
        });
        entries.push(ArchiveEntry {
            name: name.clone(),
            data: data.clone(),
            mode: Some(0o600),
            symlink: false,
        });
    }
    let total_files = manifest_files.len();
    let manifest = BackupManifest::new(chrono::Utc::now().to_rfc3339(), manifest_files);
    let mut with_manifest = vec![ArchiveEntry::file(
        MANIFEST_NAME,
        serde_json::to_vec_pretty(&manifest)?,
    )];
    with_manifest.extend(entries);
    let archive = encode_zip(&with_manifest)?;
    Ok(Some(BuiltFullArchive {
        manifest,
        archive,
        total_files,
        total_bytes,
        skipped_external,
    }))
}

/// Create a full ZIP backup of the profile tree with a SHA-256 manifest.
pub fn full(root: &Path, output: Option<PathBuf>, keep: usize) -> Result<()> {
    if !root.is_dir() {
        bail!("Hermes home directory not found at {}", root.display());
    }
    let _lock = BackupLock::acquire(root)?;
    let out_path = resolve_backup_output(output)?;
    println!("Scanning {} ...", root.display());
    let Some(built) = build_full_archive(root, &out_path, &[])? else {
        println!("No files to back up.");
        return Ok(());
    };
    let BuiltFullArchive {
        manifest,
        archive,
        total_files,
        total_bytes,
        skipped_external,
    } = built;
    println!("Backing up {total_files} files ...");
    let started = Instant::now();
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
    if total_files > 0
        && manifest
            .files
            .iter()
            .any(|file| file.path.starts_with("_external/"))
    {
        let count = manifest
            .files
            .iter()
            .filter(|file| file.path.starts_with("_external/"))
            .count();
        println!(
            "\n  Included {count} memory-provider file(s) stored outside {}.",
            root.display()
        );
    }
    if !skipped_external.is_empty() {
        println!(
            "\n  Skipped {} memory-provider path(s) outside your home directory (not portable):",
            skipped_external.len()
        );
        for path in skipped_external.iter().take(10) {
            println!("    {path}");
        }
    }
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

pub(crate) fn is_secret_name(name: &str) -> bool {
    matches!(
        name,
        ".env"
            | "auth.json"
            | "state.db"
            | "sessions.sqlite3"
            | "vault.key"
            | "vault.keyref"
            | "vault.json.enc"
    )
}

pub(crate) fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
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

pub(crate) fn import_skipped(relative: &str) -> bool {
    let normalized = relative.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let name = parts.last().copied().unwrap_or(relative);
    let home_parts: &[&str] = if parts.len() >= 3 && parts[0] == "profiles" {
        &parts[2..]
    } else {
        &parts[..]
    };
    let root_host_managed = parts
        .first()
        .is_some_and(|part| HOST_MANAGED_ROOT_DIRS.contains(part));
    let pm_runtime_root = home_parts
        .first()
        .is_some_and(|part| matches!(*part, "installs" | "tools" | "cache"));
    let provider_plugin_snapshot =
        home_parts.len() >= 2 && home_parts[0] == "runtime" && home_parts[1] == "provider-plugins";
    let bridge_log = home_parts.len() == 2
        && BRIDGE_LOG_PARTS
            .iter()
            .any(|(parent, log)| home_parts[0] == *parent && home_parts[1] == *log);
    root_host_managed
        || pm_runtime_root
        || provider_plugin_snapshot
        || bridge_log
        || IMPORT_SKIP_NAMES.contains(&name)
        || EXCLUDED_SUFFIXES
            .iter()
            .any(|suffix| relative.ends_with(suffix))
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

/// Delete snapshot directories beyond the newest `keep`; return the count removed.
pub(crate) fn prune(snapshots: &Path, keep: usize) -> Result<usize> {
    let mut entries =
        snapshot_dirs(snapshots).with_context(|| format!("read {}", snapshots.display()))?;
    entries.sort();
    let excess = entries.len().saturating_sub(keep);
    let mut removed = 0;
    for path in entries.into_iter().take(excess) {
        fs::remove_dir_all(&path).with_context(|| format!("prune {}", path.display()))?;
        removed += 1;
    }
    Ok(removed)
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

/// Manifest summaries for snapshots, newest first (`list_quick_snapshots`).
pub fn list_details(root: &Path) -> Vec<serde_json::Value> {
    let mut details = Vec::new();
    for id in list(root) {
        let snapshot = root.join(SNAPSHOT_DIR).join(&id);
        let manifest = snapshot.join("manifest.json");
        if let Ok(text) = fs::read_to_string(&manifest)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
            && value.is_object()
        {
            details.push(value);
            continue;
        }
        details.push(json!({"id": id, "file_count": 0, "total_size": 0}));
    }
    details
}

/// Prune quick snapshots beyond `keep`, returning the number removed (`prune_quick_snapshots`).
pub fn prune_quick(root: &Path, keep: usize) -> Result<usize> {
    let _lock = BackupLock::acquire(root)?;
    prune(&root.join(SNAPSHOT_DIR), keep)
}

const BACKUP_USAGE: &str = "Usage: /backup <subcommand>\n/backup snapshot [list|create [label]|restore <id>|prune [N]] \u{2014} state snapshots of Hermes config/state\n/backup export [profile] [-o output.tar.gz] \u{2014} export a profile to a shareable archive\n/backup import <archive.tar.gz> [--name <name>] \u{2014} import a shared profile archive as a new profile";

/// `/backup snapshot ...` slash-command handler; returns output lines without printing.
pub fn slash(root: &Path, args: &str) -> Vec<String> {
    let mut words = args.split_whitespace();
    let Some(subcommand) = words.next() else {
        return BACKUP_USAGE
            .lines()
            .map(|line| format!("  {line}"))
            .collect();
    };
    match subcommand.to_ascii_lowercase().as_str() {
        "snapshot" => slash_snapshot(root, words.collect()),
        _ => BACKUP_USAGE
            .lines()
            .map(|line| format!("  {line}"))
            .collect(),
    }
}

fn slash_snapshot(root: &Path, parts: Vec<&str>) -> Vec<String> {
    let sub = parts
        .first()
        .map(|part| part.to_ascii_lowercase())
        .unwrap_or_else(|| "list".to_owned());
    match sub.as_str() {
        "list" | "ls" => {
            let details = list_details(root);
            if details.is_empty() {
                return vec![
                    "  No state snapshots yet.".to_owned(),
                    "  Create one: /backup snapshot create [label]".to_owned(),
                ];
            }
            let mut lines = vec![
                format!("  State snapshots ({}/state-snapshots/):", root.display()),
                String::new(),
                "    #  ID                                  Files       Size Label".to_owned(),
            ];
            for (index, snapshot) in details.iter().enumerate() {
                let id = snapshot["id"].as_str().unwrap_or("?");
                let files = snapshot["file_count"].as_u64().unwrap_or(0);
                let size = snapshot["total_size"].as_u64().unwrap_or(0);
                let label = snapshot["label"].as_str().unwrap_or("");
                lines.push(format!(
                    "  {:>3}  {:<35} {:>5} {:>10} {label}",
                    index + 1,
                    id,
                    files,
                    format_size(size)
                ));
            }
            lines
        }
        "create" => {
            let label = if parts.len() > 1 {
                Some(parts[1..].join(" "))
            } else {
                None
            };
            match create_quick_snapshot(root, label.as_deref(), Some(QUICK_DEFAULT_KEEP), None) {
                Ok(Some(id)) => vec![format!("  Snapshot created: {id}")],
                Ok(None) => vec!["  No state files found to snapshot.".to_owned()],
                Err(error) => vec![format!("  Snapshot failed: {error:#}")],
            }
        }
        "restore" | "rewind" => {
            let Some(raw_id) = parts.get(1).copied() else {
                let mut lines = vec!["  Usage: /backup snapshot restore <snapshot-id>".to_owned()];
                if let Some(most_recent) = list_details(root).first()
                    && let Some(id) = most_recent["id"].as_str()
                {
                    lines.push(format!("  Most recent: {id}"));
                }
                return lines;
            };
            let snapshot_id = if let Ok(index) = raw_id.parse::<usize>() {
                let snapshots = list(root);
                if index == 0 || index > snapshots.len() {
                    return vec![format!(
                        "  Invalid snapshot number. Use 1-{}.",
                        snapshots.len()
                    )];
                }
                snapshots[index - 1].clone()
            } else {
                raw_id.to_owned()
            };
            match crate::backup_restore::restore_quick_snapshot(root, &snapshot_id) {
                Ok(true) => vec![
                    format!("  Restored state from: {snapshot_id}"),
                    "  Restart recommended for gateway/dashboard processes to pick up state.db changes."
                        .to_owned(),
                ],
                Ok(false) => vec![format!(
                    "  Snapshot {snapshot_id} was not fully restored; some files were refused (see logs)"
                )],
                Err(_) if crate::backup_restore::quick_snapshot_dir(root, &snapshot_id).is_some() => {
                    vec![format!(
                        "  Snapshot {snapshot_id} was not fully restored; some files were refused (see logs)"
                    )]
                }
                Err(_) => vec![format!("  Snapshot not found: {snapshot_id}")],
            }
        }
        "prune" => {
            let keep = if let Some(raw) = parts.get(1) {
                if !raw.chars().all(|character| character.is_ascii_digit()) || raw.is_empty() {
                    return vec!["  Usage: /backup snapshot prune [keep-count]".to_owned()];
                }
                raw.parse::<usize>().unwrap_or(QUICK_DEFAULT_KEEP)
            } else {
                QUICK_DEFAULT_KEEP
            };
            match prune_quick(root, keep) {
                Ok(deleted) => vec![format!(
                    "  Pruned {deleted} old snapshot(s) (keeping {keep})."
                )],
                Err(error) => vec![format!("  Snapshot prune failed: {error:#}")],
            }
        }
        other => vec![
            format!("  Unknown subcommand: {other}"),
            "  Usage: /backup snapshot [list|create [label]|restore <id>|prune [N]]".to_owned(),
        ],
    }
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(temporary.path().join(SNAPSHOT_DIR))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(snapshot.join("config.yaml"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn labels_collide_into_a_suffix_and_prune_keeps_the_newest() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        snapshot_at(
            temporary.path(),
            Some("test"),
            "20261207-120000",
            None,
            None,
            None,
        )
        .unwrap();
        snapshot_at(
            temporary.path(),
            Some("test"),
            "20261207-120000",
            None,
            None,
            None,
        )
        .unwrap();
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
        let error =
            snapshot_at(temporary.path(), None, "20261207-120000", None, None, None).unwrap_err();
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

    #[test]
    fn backup_lock_rejects_a_second_holder() {
        let temporary = tempfile::tempdir().unwrap();
        let _held = BackupLock::acquire(temporary.path()).unwrap();
        let error = BackupLock::acquire_with_timeout(temporary.path(), Duration::ZERO).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("another Hermes backup is already running"),
            "{error}"
        );
    }

    #[test]
    fn pre_migration_backup_is_prefixed_pruned_and_isolated_from_other_backups() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        fs::write(root.join("config.yaml"), "model: {}\n").unwrap();
        let backups = root.join("backups");
        fs::create_dir_all(&backups).unwrap();
        fs::write(backups.join("pre-update-2020-01-01-000000.zip"), b"update").unwrap();
        fs::write(backups.join("handmade.zip"), b"keep").unwrap();

        let first = create_pre_migration_backup_at(root, "2026-01-01-000000", 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            "pre-migration-2026-01-01-000000.zip"
        );
        let archive = fs::read(&first).unwrap();
        assert_eq!(&archive[..2], b"PK");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&first).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&backups).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        let second = create_pre_migration_backup_at(root, "2026-01-02-000000", 1)
            .unwrap()
            .unwrap();
        assert!(second.is_file());
        assert!(!first.exists());
        assert!(backups.join("pre-update-2020-01-01-000000.zip").is_file());
        assert!(backups.join("handmade.zip").is_file());
    }

    #[test]
    fn pre_migration_backup_returns_none_without_a_profile_or_state() {
        let temporary = tempfile::tempdir().unwrap();
        assert!(
            create_pre_migration_backup_at(&temporary.path().join("missing"), "ts", 5)
                .unwrap()
                .is_none()
        );
        let empty = temporary.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(
            create_pre_migration_backup_at(&empty, "ts", 5)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn oversized_db_suppresses_pruning() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        let first = snapshot_at(
            temporary.path(),
            Some("complete"),
            "20261207-100000",
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        fs::write(temporary.path().join("sessions.sqlite3"), b"too-big-db").unwrap();
        let second = snapshot_at(
            temporary.path(),
            Some("oversized"),
            "20261207-110000",
            Some(1),
            Some(4),
            None,
        )
        .unwrap()
        .unwrap();
        assert_ne!(first, second);
        let ids = list(temporary.path());
        assert!(ids.contains(&first), "{ids:?}");
        let second_dir = temporary.path().join(SNAPSHOT_DIR).join(&second);
        assert!(!second_dir.join("sessions.sqlite3").exists());
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(second_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["oversized_skipped"], json!(["sessions.sqlite3"]));
    }
}
