//! Full archive restore and quick-snapshot restore plumbing.
//!
//! Ports upstream `hermes_cli/backup_restore.py` and the restore slice of `hermes_cli/backup.py`:
//! manifestless upstream ZIPs (normalizing `./`/backslash/directory prefix edges and
//! `.hermes/`/`hermes/` prefixes), `_external/` home-relative memory-provider state, symlink/mode
//! metadata, `auth.json` OAuth grant merging, `--keep-host` root merges plus replace/delete and
//! undo-point semantics, host runtime exclusions, SQLite backup-API restore coordination with
//! foreign/deleted holder detection, restore maintenance reservations, atomic publication with
//! rollback and profile wrapper recreation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use hermes_config::document as doc;
use hermes_config::file_lock::FileLock;
use hermes_config::oauth_grants::merge_snapshot_auth_preserving_live_single_use_grants;
use serde_json::{Map, Value, json};

use crate::backup_archive::{
    BackupManifest, MANIFEST_NAME, ZipMember, atomic_write, decode_zip_entries, is_sqlite_name,
    remove_sqlite_sidecars, restore_sqlite_bytes, restore_sqlite_file, safe_relative_path,
    sha256_hex, verify_sqlite_file,
};
use crate::backup_cmd::{file_mode, import_skipped, is_secret_name};
use crate::profile_alias;

const EXTERNAL_PREFIX: &str = "_external/";
const UNDO_PREFIX: &str = "pre-transfer-";
const UNDO_KEEP: usize = 3;
const UNFINISHED_MARKER: &str = ".transfer-unfinished";
const PROFILES_MANIFEST: &str = ".keep-host-profiles.json";
const SHARED_NOUS_STORE: [&str; 2] = ["shared", "nous_auth.json"];
const HOST_ROOT_FILES: [&str; 2] = ["install_id", "gateway.sock"];
const HOST_ROOT_DIRS: [&str; 3] = ["webapp", "portal-recovery", "lost+found"];
const RUNTIME_ENTRIES: [&str; 8] = [
    "logs",
    "state",
    "runtime",
    ".local",
    "spawn-ledger.json",
    "channel_directory.json",
    "gateway-starts.log",
    "plugin-update-checks",
];
const AGENT_DOTFILES: [&str; 4] = [
    ".env",
    ".op.env",
    ".anthropic_oauth.json",
    ".hermes_history",
];
const CONTENT_TREES: [&str; 2] = ["skills", "plugins"];
/// Upstream `backup_keep_host.HOST_CONFIG_KEYS`.
const HOST_CONFIG_KEYS: [&str; 17] = [
    "model",
    "providers",
    "fallback_providers",
    "fallback",
    "auxiliary",
    "nous",
    "auth",
    "web",
    "image_gen",
    "video_gen",
    "tts",
    "stt",
    "dashboard",
    "webapp",
    "cron",
    "max_concurrent_sessions",
    "max_live_sessions",
];
const HOST_ENV_PREFIXES: [&str; 3] = ["NOUS_", "HERMES_", "TOOL_GATEWAY_"];
const HOST_ENV_NAMES: [&str; 1] = ["API_SERVER_KEY"];

/// Options for [`restore_with_options`].
#[derive(Clone, Debug, Default)]
pub struct RestoreOptions {
    pub force: bool,
    pub dry_run: bool,
    pub keep_host: bool,
    pub messaging_off: bool,
    /// Optional `/proc` root injected by tests to exercise DB holder detection.
    pub proc_root: Option<PathBuf>,
}

struct RestoreItem {
    label: String,
    base: PathBuf,
    relative: PathBuf,
    data: Vec<u8>,
    mode: Option<u32>,
    symlink: Option<String>,
}

struct RestoreReservation {
    files: Vec<File>,
}

impl RestoreReservation {
    fn acquire(homes: &[PathBuf]) -> Result<Self> {
        let mut unique: BTreeSet<PathBuf> = BTreeSet::new();
        for home in homes {
            unique.insert(home.clone());
        }
        let mut files = Vec::new();
        for home in unique {
            if let Some(pid) = hermes_config::gateway_pid::read(&home)
                && hermes_config::gateway_pid::alive(&pid)
                && pid.pid != std::process::id()
            {
                bail!(
                    "Gateway runtime already owns profile {} (pid {})",
                    home.display(),
                    pid.pid
                );
            }
            fs::create_dir_all(&home).with_context(|| format!("create {}", home.display()))?;
            let lock_path = home.join("gateway.lock");
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&lock_path)
                .with_context(|| format!("open {}", lock_path.display()))?;
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    bail!("Gateway runtime already owns profile {}", home.display());
                }
                Err(fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("lock {}", lock_path.display()));
                }
            }
            let record = json!({
                "pid": std::process::id(),
                "kind": "hermes-restore",
                "hermes_home": fs::canonicalize(&home).unwrap_or_else(|_| home.clone()).display().to_string(),
                "purpose": "maintenance-restore",
            });
            file.seek(SeekFrom::Start(0))?;
            file.set_len(0)?;
            file.write_all(record.to_string().as_bytes())?;
            file.sync_all()?;
            files.push(file);
        }
        Ok(Self { files })
    }
}

impl Drop for RestoreReservation {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = file.unlock();
        }
    }
}

fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
        .context("cannot restore external memory-provider state without a home directory")
}

fn normalize_auth_snapshot(bytes: &[u8]) -> Result<Value> {
    let text = std::str::from_utf8(bytes).context("auth.json is not valid UTF-8")?;
    let text = text.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(text).context("auth.json is not valid JSON")?;
    let Some(object) = value.as_object() else {
        bail!("auth.json top level is not an object");
    };
    let providers = object.get("providers").is_some_and(Value::is_object);
    let pool = object.get("credential_pool").is_some_and(Value::is_object);
    let systems = object.get("systems").is_some_and(Value::is_object);
    if !providers && !pool && !systems {
        bail!("auth.json has an unrecognized auth-store shape");
    }
    if !providers && !pool && systems {
        // Legacy "systems" stores are valid snapshot input; migrate without touching the snapshot.
        let systems = object
            .get("systems")
            .and_then(Value::as_object)
            .context("legacy auth store systems block")?;
        let mut migrated_providers = Map::new();
        if let Some(portal) = systems.get("nous_portal") {
            migrated_providers.insert("nous".to_owned(), portal.clone());
        }
        let active = if migrated_providers.is_empty() {
            Value::Null
        } else {
            Value::String("nous".to_owned())
        };
        return Ok(json!({
            "providers": Value::Object(migrated_providers),
            "active_provider": active,
        }));
    }
    Ok(value)
}

/// Normalize lexical `..`/`.` components without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_within(base: &Path, candidate: &Path) -> bool {
    let base = fs::canonicalize(base).unwrap_or_else(|_| normalize_lexical(base));
    let candidate = if candidate.exists() {
        fs::canonicalize(candidate).unwrap_or_else(|_| normalize_lexical(candidate))
    } else {
        let parent = candidate
            .parent()
            .map(|parent| fs::canonicalize(parent).unwrap_or_else(|_| normalize_lexical(parent)));
        match parent {
            Some(parent) => normalize_lexical(
                &parent.join(
                    candidate
                        .file_name()
                        .map(Path::new)
                        .unwrap_or_else(|| Path::new("")),
                ),
            ),
            None => normalize_lexical(candidate),
        }
    };
    candidate.starts_with(&base)
}

fn trusted_root_auth(base: &Path, resolved: &Path) -> bool {
    // Named profile homes live at <state-root>/profiles/<name>; their auth.json may be a
    // deliberate symlink alias of <state-root>/auth.json.
    let Some(profiles_dir) = base.parent() else {
        return false;
    };
    let is_named_profile = profiles_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "profiles");
    if !is_named_profile {
        return false;
    }
    let Some(state_root) = profiles_dir.parent() else {
        return false;
    };
    let trusted = state_root.join("auth.json");
    match (fs::canonicalize(trusted), fs::canonicalize(resolved)) {
        (Ok(trusted), Ok(resolved)) => trusted == resolved,
        _ => false,
    }
}

fn auth_write_target(base: &Path, target: &Path) -> Result<PathBuf> {
    if let Ok(metadata) = fs::symlink_metadata(target) {
        if metadata.file_type().is_symlink() {
            let link = fs::read_link(target)
                .with_context(|| format!("read auth.json symlink {}", target.display()))?;
            let parent = target.parent().unwrap_or_else(|| Path::new("."));
            let resolved = if link.is_absolute() {
                normalize_lexical(&link)
            } else {
                normalize_lexical(&parent.join(link))
            };
            if !path_within(base, &resolved) && !trusted_root_auth(base, &resolved) {
                bail!(
                    "refusing auth.json restore through a symlink outside {}: {}",
                    base.display(),
                    resolved.display()
                );
            }
            if hard_link_count(&resolved) > 1 {
                bail!(
                    "refusing auth.json restore to {}: it has multiple hard links",
                    resolved.display()
                );
            }
            return Ok(resolved);
        }
        if metadata_links(&metadata) > 1 {
            bail!(
                "refusing auth.json restore to {}: it has multiple hard links",
                target.display()
            );
        }
    }
    Ok(target.to_path_buf())
}

#[cfg(unix)]
fn metadata_links(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(not(unix))]
fn metadata_links(metadata: &fs::Metadata) -> u64 {
    let _ = metadata;
    1
}

fn hard_link_count(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .map(|metadata| metadata_links(&metadata))
        .unwrap_or(1)
}

fn restore_auth_value(base: &Path, target: &Path, snapshot: &Value) -> Result<()> {
    let write_target = auth_write_target(base, target)?;
    let parent = write_target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let _lock = FileLock::acquire(&parent.join("auth.lock"))
        .context("lock the auth store while restoring auth.json")?;
    let live = match fs::read_to_string(&write_target) {
        Ok(text) if !text.trim().is_empty() => {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}))
        }
        _ => json!({}),
    };
    let merged = merge_snapshot_auth_preserving_live_single_use_grants(snapshot, &live);
    let mut bytes = serde_json::to_vec_pretty(&merged)?;
    bytes.push(b'\n');
    atomic_write(&write_target, &bytes, Some(0o600))
}

fn is_external_secret(relative: &Path) -> bool {
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    is_secret_name(name)
        || relative
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| matches!(extension, "json" | "env" | "conf"))
}

fn restore_mode(
    relative: &Path,
    existing: Option<u32>,
    archived: Option<u32>,
    external: bool,
) -> u32 {
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if is_secret_name(name) || (external && is_external_secret(relative)) {
        return 0o600;
    }
    if let Some(mode) = existing {
        return mode & !0o6000;
    }
    if name == "config.yaml" {
        return 0o600;
    }
    if let Some(mode) = archived {
        let mode = mode & 0o777 & !0o6000;
        if mode != 0 {
            return mode;
        }
    }
    0o644
}

fn detect_prefix(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut first: Option<&str> = None;
    for name in names {
        let mut parts = name.split('/');
        let head = parts.next()?;
        parts.next()?;
        match first {
            None => first = Some(head),
            Some(existing) if existing != head => return None,
            Some(_) => {}
        }
    }
    match first {
        Some(prefix) if matches!(prefix, ".hermes" | "hermes") => Some(format!("{prefix}/")),
        _ => None,
    }
}

fn reject_symlink_components(base: &Path, relative: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(base)
        && metadata.file_type().is_symlink()
    {
        bail!(
            "refusing to restore through a linked target root {}",
            base.display()
        );
    }
    let components: Vec<_> = relative.components().collect();
    let mut current = base.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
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

fn ensure_dirs_tracked(base: &Path, parent: &Path, created: &mut Vec<PathBuf>) -> Result<()> {
    if parent.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = parent.to_path_buf();
    loop {
        if cursor.exists() || cursor == base || cursor.parent().is_none() {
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
        if directory != base {
            created.push(directory);
        }
    }
    Ok(())
}

fn validate_symlink_target(relative: &Path, target: &str) -> Result<()> {
    if target.is_empty() || target.contains('\0') || target.contains('\\') {
        bail!("unsafe symlink target {target:?}");
    }
    let target_path = Path::new(target);
    if target_path.is_absolute()
        || target_path
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
    {
        bail!("unsafe symlink target {target:?}");
    }
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let mut stack: Vec<std::ffi::OsString> = parent
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect();
    for component in target_path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => stack.push(part.to_os_string()),
            Component::ParentDir => {
                if stack.pop().is_none() {
                    bail!("symlink target escapes the restore root: {target:?}");
                }
            }
            _ => bail!("unsafe symlink target {target:?}"),
        }
    }
    Ok(())
}

fn path_parts(relative: &Path) -> Vec<String> {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str().map(str::to_owned),
            _ => None,
        })
        .collect()
}

fn home_parts(parts: &[String]) -> Vec<String> {
    if parts.len() >= 3 && parts[0] == "profiles" {
        parts[2..].to_vec()
    } else {
        parts.to_vec()
    }
}

/// Members the destination keeps its own copy of under `--keep-host` (upstream
/// `KeepHostImport.skips`): shared Nous auth, install identity, host webapp state, host-managed
/// root trees, `.lock` kernel files outside content trees, and the undo profile list manifest.
fn keep_host_skips(parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let home = home_parts(parts);
    parts.len() >= 2
        && parts[parts.len() - 2] == SHARED_NOUS_STORE[0]
        && parts[parts.len() - 1] == SHARED_NOUS_STORE[1]
        || (parts.len() == 1 && HOST_ROOT_FILES.contains(&parts[0].as_str()))
        || parts.len() == 1 && parts[0].as_str() == PROFILES_MANIFEST
        || HOST_ROOT_DIRS.contains(&parts[0].as_str())
        || (parts.last().is_some_and(|name| name.ends_with(".lock"))
            && !home
                .first()
                .is_some_and(|first| CONTENT_TREES.contains(&first.as_str())))
}

fn profile_identity_markers() -> [&'static str; 6] {
    [
        "config.yaml",
        ".env",
        "SOUL.md",
        "profile.yaml",
        "auth.json",
        "state.db",
    ]
}

fn existing_profile_names(root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Ok(entries) = fs::read_dir(root.join("profiles")) else {
        return names;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.')
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            continue;
        }
        let home = entry.path();
        let has_identity = profile_identity_markers().iter().any(|marker| {
            let path = home.join(marker);
            path.is_file()
                || fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
        });
        if has_identity {
            names.insert(name);
        }
    }
    names
}

fn archive_profile_names(ordered: &[RestoreItem], root: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for item in ordered {
        if item.base != root {
            continue;
        }
        let parts = path_parts(&item.relative);
        if parts.len() >= 3
            && parts[0] == "profiles"
            && !keep_host_skips(&parts)
            && let Some(name) = parts.get(1)
        {
            names.insert(name.clone());
        }
    }
    names
}

fn refuse_linked_folders(
    root: &Path,
    ordered: &[RestoreItem],
    created_profiles: &BTreeSet<String>,
) -> Result<()> {
    let mut folders: BTreeSet<PathBuf> = BTreeSet::new();
    for item in ordered {
        if item.base != root {
            continue;
        }
        let mut cursor = item.relative.parent().unwrap_or_else(|| Path::new(""));
        while !cursor.as_os_str().is_empty() {
            folders.insert(cursor.to_path_buf());
            cursor = cursor.parent().unwrap_or_else(|| Path::new(""));
        }
    }
    for name in created_profiles {
        folders.insert(PathBuf::from("profiles").join(name));
    }
    for folder in folders {
        let target = root.join(&folder);
        if fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            bail!(
                "{} is a linked folder; nothing was restored. Replace the link with a real folder, or import without --keep-host",
                folder.to_string_lossy().replace('\\', "/")
            );
        }
    }
    Ok(())
}

fn is_auth_store(parts: &[String]) -> bool {
    (parts.len() == 1 && parts[0] == "auth.json")
        || (parts.len() == 3 && parts[0] == "profiles" && parts[2] == "auth.json")
}

fn replaceable_for_keep_host(relative: &Path) -> bool {
    let parts = path_parts(relative);
    if parts.is_empty() {
        return false;
    }
    if parts[0] == "profiles" && (parts.len() < 3 || parts[1].starts_with('.')) {
        return false;
    }
    // Home-directory entries (workspace/, home/) and non-Hermes root dotfiles belong to the
    // host that owns HOME; the archive's own copies still land, but absent ones are never pruned.
    if matches!(parts[0].as_str(), "workspace" | "home") {
        return false;
    }
    if parts[0].starts_with('.') && !AGENT_DOTFILES.contains(&parts[0].as_str()) {
        return false;
    }
    if (parts.len() == 1 && matches!(parts[0].as_str(), "config.yaml" | ".env"))
        || is_auth_store(&parts)
        || keep_host_skips(&parts)
    {
        return false;
    }
    let home = home_parts(&parts);
    if home.is_empty() {
        return false;
    }
    if RUNTIME_ENTRIES.contains(&home[0].as_str()) {
        return false;
    }
    if home.len() == 2
        && home[0] == "cron"
        && matches!(home[1].as_str(), "ticker_last_success" | "ticker_heartbeat")
    {
        return false;
    }
    if home.len() >= 2 && home[0] == "runtime" && home[1] == "provider-plugins" {
        return false;
    }
    if parts.last().is_some_and(|name| {
        [".db", ".db-wal", ".db-shm", ".db-journal"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    }) {
        return false;
    }
    if crate::backup_cmd::import_skipped(&parts.join("/"))
        || crate::backup_cmd::should_exclude(relative)
    {
        return false;
    }
    true
}

fn prune_absent_files(root: &Path, ordered: &[RestoreItem]) -> Result<usize> {
    let archive_rels: BTreeSet<String> = ordered
        .iter()
        .filter(|item| item.base == root && item.symlink.is_none())
        .map(|item| path_parts(&item.relative).join("/"))
        .collect();
    let archive_profiles = archive_profile_names(ordered, root);
    let homes = {
        let mut homes = BTreeSet::new();
        homes.insert(root.to_path_buf());
        homes.insert(root.join("profiles"));
        for name in &archive_profiles {
            homes.insert(root.join("profiles").join(name));
        }
        homes
    };
    let mut stale = Vec::new();
    fn walk(
        root: &Path,
        current: &Path,
        archive_rels: &BTreeSet<String>,
        archive_profiles: &BTreeSet<String>,
        stale: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let entries = match fs::read_dir(current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).with_context(|| format!("read {}", current.display())),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("{} outside {}", path.display(), root.display()))?
                .to_path_buf();
            let parts = path_parts(&relative);
            if parts.is_empty() {
                continue;
            }
            if parts[0] == "profiles" {
                if parts.len() >= 2 && parts[1] == ".deleted" {
                    continue;
                }
                if parts.len() >= 2 && !archive_profiles.contains(&parts[1]) {
                    continue;
                }
            }
            if crate::backup_cmd::should_exclude(&relative)
                || parts.iter().any(|part| {
                    matches!(
                        part.as_str(),
                        ".git"
                            | "backups"
                            | "state-snapshots"
                            | "checkpoints"
                            | "node_modules"
                            | ".cache"
                    )
                })
                || parts.first().is_some_and(|first| {
                    matches!(
                        first.as_str(),
                        "logs" | "state" | "runtime" | ".local" | "backups"
                    )
                })
            {
                continue;
            }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                walk(root, &path, archive_rels, archive_profiles, stale)?;
            } else if metadata.file_type().is_file() {
                let rel_text = parts.join("/");
                if !archive_rels.contains(&rel_text) && replaceable_for_keep_host(&relative) {
                    stale.push(path);
                }
            }
        }
        Ok(())
    }
    walk(root, root, &archive_rels, &archive_profiles, &mut stale)?;
    let mut removed = 0usize;
    let mut parents = BTreeSet::new();
    for path in &stale {
        match fs::remove_file(path) {
            Ok(()) => {
                removed += 1;
                if let Some(parent) = path.parent() {
                    parents.insert(parent.to_path_buf());
                }
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("remove {} the backup does not have", path.display())
                });
            }
        }
    }
    let mut dirs: Vec<PathBuf> = parents.into_iter().collect();
    dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for mut folder in dirs {
        while !homes.contains(&folder) && folder.is_dir() {
            let empty = fs::read_dir(&folder).is_ok_and(|mut entries| entries.next().is_none());
            if !empty {
                break;
            }
            let _ = fs::remove_dir(&folder);
            let Some(parent) = folder.parent() else {
                break;
            };
            folder = parent.to_path_buf();
        }
    }
    Ok(removed)
}

fn keep_host_profiles_manifest(root: &Path) -> Vec<u8> {
    let names: Vec<String> = existing_profile_names(root).into_iter().collect();
    let mut bytes = serde_json::to_vec(&names).unwrap_or_else(|_| b"[]".to_vec());
    bytes.push(b'\n');
    bytes
}

fn existing_external_extra_entries(ordered: &[RestoreItem]) -> Vec<(String, Vec<u8>)> {
    let Ok(home) = user_home() else {
        return Vec::new();
    };
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for item in ordered {
        if item.base == home
            && item.symlink.is_none()
            && let Ok(metadata) = fs::symlink_metadata(item.base.join(&item.relative))
            && metadata.file_type().is_file()
            && let Ok(data) = fs::read(item.base.join(&item.relative))
        {
            entries.insert(
                format!("{EXTERNAL_PREFIX}{}", path_parts(&item.relative).join("/")),
                data,
            );
        }
    }
    entries.into_iter().collect()
}

fn prepare_undo_point(root: &Path, source: &Path, ordered: &[RestoreItem]) -> Result<PathBuf> {
    let backups = root.join("backups");
    fs::create_dir_all(&backups).with_context(|| format!("create {}", backups.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&backups, fs::Permissions::from_mode(0o700));
    }
    let marker = backups.join(UNFINISHED_MARKER);
    if let Ok(text) = fs::read_to_string(&marker) {
        let candidate = PathBuf::from(text.trim_start_matches('\u{feff}').trim());
        let name = candidate
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let same_source = candidate.canonicalize().ok() == source.canonicalize().ok();
        let valid_zip = fs::read(&candidate).is_ok_and(|bytes| bytes.starts_with(b"PK"));
        if name.starts_with(UNDO_PREFIX)
            && !same_source
            && valid_zip
            && fs::metadata(&candidate).is_ok_and(|meta| meta.is_file())
        {
            println!(
                "  An earlier transfer into this agent did not finish; its undo point still applies."
            );
            println!("Undo point: {}", candidate.display());
            println!(
                "  To put this agent back: hermes import {} --force --keep-host",
                candidate.display()
            );
            return Ok(candidate);
        }
    }
    let mut extra = existing_external_extra_entries(ordered);
    extra.push((
        PROFILES_MANIFEST.to_owned(),
        keep_host_profiles_manifest(root),
    ));
    let out = backups.join(format!(
        "{UNDO_PREFIX}{}-{}.zip",
        chrono::Local::now().format("%Y-%m-%d-%H%M%S"),
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    let built = crate::backup_cmd::build_full_archive(root, &out, &extra)
        .context("could not back up this agent first (the undo point)")?
        .context("could not back up this agent first (the undo point); nothing was restored")?;
    atomic_write(&out, &built.archive, Some(0o600))
        .with_context(|| format!("write undo point {}", out.display()))?;
    atomic_write(&marker, out.display().to_string().as_bytes(), Some(0o600))
        .with_context(|| format!("write {}", marker.display()))?;
    println!("Undo point: {}", out.display());
    println!(
        "  To put this agent back: hermes import {} --force --keep-host",
        out.display()
    );
    Ok(out)
}

fn prune_undo_points(root: &Path) -> Result<()> {
    let backups = root.join("backups");
    let Ok(entries) = fs::read_dir(&backups) else {
        return Ok(());
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(UNDO_PREFIX) && name.ends_with(".zip"))
        })
        .collect();
    names.sort();
    if names.len() <= UNDO_KEEP {
        return Ok(());
    }
    let excess = names.len() - UNDO_KEEP;
    for path in names.into_iter().take(excess) {
        let _ = fs::remove_file(&path);
    }
    Ok(())
}

fn mark_profile_deleted(root: &Path, name: &str, incomplete: bool) -> Result<()> {
    let tombstone_dir = root.join("profiles").join(".deleted");
    fs::create_dir_all(&tombstone_dir)
        .with_context(|| format!("create {}", tombstone_dir.display()))?;
    let marker = tombstone_dir.join(name);
    let bytes: &[u8] = if incomplete {
        b"incomplete\n"
    } else {
        b"deleted\n"
    };
    atomic_write(&marker, bytes, Some(0o600)).with_context(|| format!("tombstone profile {}", name))
}

/// Normalize a manifestless (upstream) archive member name: fold Windows separators and strip
/// leading `./` components. Directory entries were already dropped by the ZIP decoder.
fn normalize_manifestless_name(name: &str) -> Option<String> {
    let folded = name.replace('\\', "/");
    let mut rest = folded.as_str();
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped;
    }
    if rest.is_empty() || rest.ends_with('/') {
        return None;
    }
    Some(rest.to_owned())
}

fn host_env_name(line: &str) -> String {
    let body = line.trim();
    if body.is_empty() || body.starts_with('#') || !body.contains('=') {
        return String::new();
    }
    let body = body.strip_prefix("export ").unwrap_or(body);
    body.split_once('=')
        .map(|(name, _)| name)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn host_env_key(name: &str) -> bool {
    !name.is_empty()
        && (HOST_ENV_NAMES.contains(&name)
            || HOST_ENV_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix)))
}

fn host_env_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| host_env_key(&host_env_name(line)))
        .map(str::to_owned)
        .collect()
}

/// Upstream `backup_keep_host.merge_env`: archive `.env` with every host-owned assignment taken
/// from the destination (in place), dropped when the destination lacks it, and the destination's
/// other host-owned lines appended.
fn merge_host_env(archive_text: &str, host_text: &str) -> String {
    if host_env_lines(archive_text) == host_env_lines(host_text) {
        return archive_text.to_owned();
    }
    let mut host: BTreeMap<String, String> = BTreeMap::new();
    for line in host_text.lines() {
        let name = host_env_name(line);
        if host_env_key(&name) {
            host.insert(name, line.to_owned());
        }
    }
    let mut out: Vec<String> = Vec::new();
    for line in archive_text.lines() {
        let name = host_env_name(line);
        if host_env_key(&name) {
            if let Some(host_line) = host.remove(&name) {
                out.push(host_line);
            }
        } else {
            out.push(line.to_owned());
        }
    }
    out.extend(host.into_values());
    let mut merged = out.join("\n");
    merged.push('\n');
    merged
}

/// Upstream `backup_keep_host.merge_config` with the comment-preserving editor and a rendered
/// fallback for shapes the line editor cannot edit.
fn merge_host_config(archive_text: &str, host_text: &str) -> Result<String> {
    let archive = if archive_text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        doc::parse_document(archive_text)
            .context("keep-host: archive config.yaml is not a valid mapping")?
    };
    let host = if host_text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        doc::parse_document(host_text)
            .context("keep-host: host config.yaml is not a valid mapping")?
    };
    let Some(archive_obj) = archive.as_object() else {
        bail!("keep-host: archive config.yaml is not a mapping");
    };
    let host_obj = host.as_object().cloned().unwrap_or_default();
    let mut text = archive_text.to_owned();
    let mut fallback = false;
    for key in HOST_CONFIG_KEYS {
        if let Some(value) = host_obj.get(key) {
            match doc::set_text(&text, key, value, true) {
                Ok(updated) => text = updated,
                Err(_) => {
                    fallback = true;
                    break;
                }
            }
        } else if archive_obj.contains_key(key) {
            match doc::unset_text(&text, key) {
                Ok(Some(updated)) => text = updated,
                Ok(None) => {}
                Err(_) => {
                    fallback = true;
                    break;
                }
            }
        }
    }
    if fallback {
        let mut merged = archive_obj.clone();
        for key in HOST_CONFIG_KEYS {
            if let Some(value) = host_obj.get(key) {
                merged.insert(key.to_owned(), value.clone());
            } else {
                merged.remove(key);
            }
        }
        text = doc::render_value(&Value::Object(merged), false);
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    Ok(text)
}

/// Upstream `backup_keep_host.merge_auth`: archive auth store with the destination's Nous Portal
/// rows in place of its own.
fn merge_host_auth(archive_store: &Value, host_store: &Value) -> Value {
    let mut merged = archive_store.clone();
    let Some(merged_obj) = merged.as_object_mut() else {
        return merged;
    };
    let host_obj = host_store.as_object();
    for section in ["providers", "credential_pool"] {
        let ours = host_obj
            .and_then(|object| object.get(section))
            .and_then(Value::as_object);
        let has_nous = ours.is_some_and(|ours| ours.contains_key("nous"));
        if !merged_obj.get(section).is_some_and(Value::is_object) {
            if !has_nous {
                continue;
            }
            merged_obj.insert(section.to_owned(), json!({}));
        }
        if let Some(theirs) = merged_obj.get_mut(section).and_then(Value::as_object_mut) {
            theirs.remove("nous");
            if let Some(nous) = ours.and_then(|ours| ours.get("nous")) {
                theirs.insert("nous".to_owned(), nous.clone());
            }
        }
    }
    let active_is_nous = merged_obj
        .get("active_provider")
        .and_then(Value::as_str)
        .is_some_and(|value| value == "nous")
        || host_obj
            .and_then(|object| object.get("active_provider"))
            .and_then(Value::as_str)
            .is_some_and(|value| value == "nous");
    if active_is_nous {
        let host_active = host_obj
            .and_then(|object| object.get("active_provider"))
            .cloned()
            .unwrap_or(Value::Null);
        merged_obj.insert("active_provider".to_owned(), host_active);
    }
    merged
}

fn strip_nous_auth(archive_store: &Value) -> Value {
    merge_host_auth(archive_store, &json!({}))
}

struct HostRootState {
    config_text: String,
    env_text: String,
    auth: Value,
}

fn read_host_root_state(root: &Path) -> HostRootState {
    let read_text = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    let auth = fs::read_to_string(root.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    HostRootState {
        config_text: read_text("config.yaml"),
        env_text: read_text(".env"),
        auth,
    }
}

fn profile_auth_relative(relative: &Path) -> bool {
    let components: Vec<_> = relative.components().collect();
    components.len() == 3
        && components[0].as_os_str() == "profiles"
        && components[2].as_os_str() == "auth.json"
}

fn profile_env_relatives(relative: &Path) -> Option<(String, bool)> {
    let components: Vec<_> = relative.components().collect();
    if components.len() == 3
        && components[0].as_os_str() == "profiles"
        && components[2].as_os_str() == ".env"
    {
        return components[1]
            .as_os_str()
            .to_str()
            .map(|name| (name.to_owned(), true));
    }
    if components.len() == 3
        && components[0].as_os_str() == "profiles"
        && components[2].as_os_str() == "config.yaml"
    {
        return components[1]
            .as_os_str()
            .to_str()
            .map(|name| (name.to_owned(), false));
    }
    None
}

fn apply_keep_host_policy(
    items: &mut Vec<RestoreItem>,
    root: &Path,
    messaging_off: bool,
) -> Result<Vec<(String, Vec<String>)>> {
    for name in ["config.yaml", ".env", "auth.json"] {
        let target = root.join(name);
        if fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            bail!("keep-host: refusing symlinked root {name}");
        }
    }
    let host = read_host_root_state(root);
    let host_root_auth_exists =
        fs::symlink_metadata(root.join("auth.json")).is_ok_and(|meta| meta.file_type().is_file());
    let mut has_root_env = false;
    let mut has_root_auth = false;
    let mut has_root_config = false;
    let mut profile_envs: BTreeMap<String, String> = BTreeMap::new();
    let mut carried_profiles: BTreeSet<String> = BTreeSet::new();
    let mut archive_root_env = String::new();
    let mut archive_has_root_env = false;
    for item in items.iter() {
        if item.base != root {
            continue;
        }
        if item.relative == Path::new(".env") && item.symlink.is_none() {
            archive_root_env = std::str::from_utf8(&item.data)
                .unwrap_or_default()
                .to_owned();
            archive_has_root_env = true;
        }
        let parts = path_parts(&item.relative);
        if parts.len() >= 3
            && parts[0] == "profiles"
            && !parts[1].starts_with('.')
            && !keep_host_skips(&parts)
        {
            carried_profiles.insert(parts[1].clone());
        }
        if item.symlink.is_some() {
            continue;
        }
        if let Some((name, true)) = profile_env_relatives(&item.relative)
            && let Ok(text) = std::str::from_utf8(&item.data)
        {
            profile_envs.insert(name, text.to_owned());
        }
    }
    let mut switched_off: Vec<(String, Vec<String>)> = Vec::new();
    for item in items.iter_mut() {
        if item.base != root {
            continue;
        }
        if item.relative == Path::new("config.yaml") {
            has_root_config = true;
            if item.symlink.is_some() {
                bail!("keep-host: refusing symlinked root config.yaml");
            }
            let text = std::str::from_utf8(&item.data)
                .context("keep-host: root config.yaml is not valid UTF-8")?;
            let mut merged = merge_host_config(text, &host.config_text)?;
            if messaging_off {
                let (updated, labels) = crate::backup_messaging_off::switch_off_messaging_config(
                    &merged,
                    &archive_root_env,
                )?;
                merged = updated;
                if !labels.is_empty() {
                    switched_off.push(("root".to_owned(), labels));
                }
            }
            item.data = merged.into_bytes();
        } else if item.relative == Path::new(".env") {
            if item.symlink.is_some() {
                bail!("keep-host: refusing symlinked root .env");
            }
            let text = std::str::from_utf8(&item.data)
                .context("keep-host: root .env is not valid UTF-8")?;
            item.data = merge_host_env(text, &host.env_text).into_bytes();
            has_root_env = true;
        } else if item.relative == Path::new("auth.json") {
            if item.symlink.is_some() {
                bail!("keep-host: refusing symlinked root auth.json");
            }
            let snapshot = normalize_auth_snapshot(&item.data)
                .context("keep-host: archive root auth.json is invalid")?;
            let merged = merge_host_auth(&snapshot, &host.auth);
            let mut bytes = serde_json::to_vec_pretty(&merged)?;
            bytes.push(b'\n');
            item.data = bytes;
            has_root_auth = true;
        } else if profile_auth_relative(&item.relative) {
            if item.symlink.is_some() {
                bail!("keep-host: refusing symlinked profile auth.json");
            }
            let snapshot = normalize_auth_snapshot(&item.data)
                .with_context(|| format!("keep-host: {} is invalid", item.label))?;
            let stripped = strip_nous_auth(&snapshot);
            let mut bytes = serde_json::to_vec_pretty(&stripped)?;
            bytes.push(b'\n');
            item.data = bytes;
        } else if messaging_off && let Some((name, false)) = profile_env_relatives(&item.relative) {
            if item.symlink.is_some() {
                bail!("keep-host: refusing symlinked profile config.yaml");
            }
            let text = std::str::from_utf8(&item.data)
                .with_context(|| format!("keep-host: {} is not valid UTF-8", item.label))?;
            let env_text = profile_envs.get(&name).cloned().unwrap_or_default();
            let (updated, labels) =
                crate::backup_messaging_off::switch_off_messaging_config(text, &env_text)?;
            if !labels.is_empty() {
                switched_off.push((format!("profile {name}"), labels));
            }
            item.data = updated.into_bytes();
        }
    }
    let mut synthetic = Vec::new();
    if !has_root_config && !host.config_text.trim().is_empty() {
        let mut kept = merge_host_config("", &host.config_text)?;
        if messaging_off {
            let env_after = if archive_has_root_env {
                merge_host_env(&archive_root_env, &host.env_text)
            } else {
                merge_host_env("", &host.env_text)
            };
            let (updated, labels) =
                crate::backup_messaging_off::switch_off_messaging_config(&kept, &env_after)?;
            kept = updated;
            if !labels.is_empty() {
                switched_off.push(("root".to_owned(), labels));
            }
        }
        if !kept.ends_with('\n') {
            kept.push('\n');
        }
        synthetic.push(RestoreItem {
            label: "config.yaml".to_owned(),
            base: root.to_path_buf(),
            relative: PathBuf::from("config.yaml"),
            data: kept.into_bytes(),
            mode: None,
            symlink: None,
        });
    }
    if messaging_off {
        let mut profile_config_names: BTreeSet<String> = items
            .iter()
            .filter(|item| item.base == root && item.symlink.is_none())
            .filter_map(|item| match profile_env_relatives(&item.relative) {
                Some((name, false)) => Some(name),
                _ => None,
            })
            .collect();
        for name in &carried_profiles {
            if profile_config_names.contains(name) {
                continue;
            }
            let env_text = profile_envs
                .get(name)
                .cloned()
                .or_else(|| fs::read_to_string(root.join("profiles").join(name).join(".env")).ok())
                .unwrap_or_default();
            let (value, labels) =
                crate::backup_messaging_off::switch_off_messaging_value(&json!({}), &env_text)?;
            if labels.is_empty() {
                continue;
            }
            let mut text = doc::render_value(&value, false);
            if !text.ends_with('\n') {
                text.push('\n');
            }
            synthetic.push(RestoreItem {
                label: format!("profiles/{name}/config.yaml"),
                base: root.to_path_buf(),
                relative: PathBuf::from("profiles").join(name).join("config.yaml"),
                data: text.into_bytes(),
                mode: None,
                symlink: None,
            });
            profile_config_names.insert(name.clone());
            switched_off.push((format!("profile {name}"), labels));
        }
    }
    if !has_root_env && !host.env_text.is_empty() {
        let mut text = host_env_lines(&host.env_text).join("\n");
        text.push('\n');
        synthetic.push(RestoreItem {
            label: ".env".to_owned(),
            base: root.to_path_buf(),
            relative: PathBuf::from(".env"),
            data: text.into_bytes(),
            mode: None,
            symlink: None,
        });
    }
    if !has_root_auth && host_root_auth_exists {
        let merged = merge_host_auth(&json!({}), &host.auth);
        let mut bytes = serde_json::to_vec_pretty(&merged)?;
        bytes.push(b'\n');
        synthetic.push(RestoreItem {
            label: "auth.json".to_owned(),
            base: root.to_path_buf(),
            relative: PathBuf::from("auth.json"),
            data: bytes,
            mode: None,
            symlink: None,
        });
    }
    // A profile config carried by the archive that has no archived auth.json keeps only the
    // destination's host-owned Nous rows (upstream `_clear_absent_host_files`).
    for name in &carried_profiles {
        let rel = PathBuf::from("profiles").join(name).join("auth.json");
        if items
            .iter()
            .any(|item| item.base == root && item.relative == rel)
            || synthetic
                .iter()
                .any(|item| item.base == root && item.relative == rel)
        {
            continue;
        }
        let target = root.join(&rel);
        if !fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_file()) {
            continue;
        }
        let host_profile_auth = fs::read_to_string(&target)
            .ok()
            .and_then(|text| {
                serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
            })
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let merged = merge_host_auth(&json!({}), &host_profile_auth);
        let mut bytes = serde_json::to_vec_pretty(&merged)?;
        bytes.push(b'\n');
        synthetic.push(RestoreItem {
            label: format!("profiles/{name}/auth.json"),
            base: root.to_path_buf(),
            relative: rel,
            data: bytes,
            mode: None,
            symlink: None,
        });
    }
    // Keep an archive that omits the root config untouched unless --messaging-off rewrote bots:
    // destination config (including any non-host keys) remains as it was otherwise.
    items.extend(synthetic);
    Ok(switched_off)
}

enum Previous {
    None,
    File { bytes: Vec<u8>, mode: Option<u32> },
    Symlink { target: PathBuf },
}

struct JournalEntry {
    target: PathBuf,
    previous: Previous,
    sqlite: bool,
}

fn previous_for_file(target: &Path) -> Result<Previous> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Previous::File {
            bytes: fs::read(target)
                .with_context(|| format!("read existing {}", target.display()))?,
            mode: file_mode(&metadata),
        }),
        Ok(metadata) if metadata.file_type().is_symlink() => Ok(Previous::Symlink {
            target: fs::read_link(target)
                .with_context(|| format!("read existing symlink {}", target.display()))?,
        }),
        Ok(_) => bail!("{} exists and is not a regular file", target.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Previous::None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", target.display())),
    }
}

fn resolve_writable_target(base: &Path, target: &Path) -> Result<PathBuf> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(target.to_path_buf()),
        Err(error) => return Err(error).context("inspect restore target"),
    };
    if metadata.file_type().is_symlink() {
        let link =
            fs::read_link(target).with_context(|| format!("read symlink {}", target.display()))?;
        let resolved = if link.is_absolute() {
            normalize_lexical(&link)
        } else {
            normalize_lexical(&target.parent().unwrap_or_else(|| Path::new(".")).join(link))
        };
        if !path_within(base, &resolved) {
            bail!(
                "refusing to restore through symlink {} outside {}",
                target.display(),
                base.display()
            );
        }
        return Ok(resolved);
    }
    if metadata.is_dir() {
        bail!("{} exists and is not a regular file", target.display());
    }
    Ok(target.to_path_buf())
}

fn create_symlink(target: &Path, link_target: &str) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link_target, target)
            .with_context(|| format!("create symlink {}", target.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link_target);
        bail!("restoring symlinks is not supported on this platform")
    }
}

fn restore_profile_wrappers(root: &Path) -> Vec<(String, bool)> {
    let profiles_dir = root.join("profiles");
    if !profiles_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&profiles_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| {
            let dir = profiles_dir.join(name);
            dir.join("config.yaml").is_file() || dir.join(".env").is_file()
        })
        .collect();
    names.sort();
    let mut restored = Vec::new();
    for name in names {
        if let Some(collision) = profile_alias::check_alias_collision(&name) {
            println!("  Skipped alias '{name}': {collision}");
            restored.push((name, false));
            continue;
        }
        let created = matches!(
            profile_alias::create_wrapper_script(&name, None),
            Ok(Some(_))
        );
        restored.push((name, created));
    }
    if !restored.is_empty() {
        let created: Vec<&str> = restored
            .iter()
            .filter(|(_, ok)| *ok)
            .map(|(name, _)| name.as_str())
            .collect();
        let skipped: Vec<&str> = restored
            .iter()
            .filter(|(_, ok)| !*ok)
            .map(|(name, _)| name.as_str())
            .collect();
        if !created.is_empty() {
            println!("\n  Profile aliases restored: {}", created.join(", "));
        }
        if !skipped.is_empty() {
            println!("  Profile aliases skipped:  {}", skipped.join(", "));
        }
        if !profile_alias::wrapper_dir_in_path()
            && let Ok(dir) = profile_alias::wrapper_dir()
        {
            println!("\n  Note: {} is not in your PATH.", dir.display());
            println!("  Add to your shell config (~/.bashrc or ~/.zshrc):");
            println!("    export PATH=\"$HOME/.local/bin:$PATH\"");
        }
    }
    restored
}

fn classify_items(
    root: &Path,
    members: &BTreeMap<String, ZipMember>,
    manifest: Option<&BackupManifest>,
    prefix: Option<&str>,
    keep_host: bool,
) -> Result<(Vec<RestoreItem>, Vec<String>, usize)> {
    let home = if members.keys().any(|name| name.starts_with(EXTERNAL_PREFIX)) {
        Some(user_home()?)
    } else {
        None
    };
    let mut ordered = Vec::new();
    let mut skipped = Vec::new();
    let mut file_count = 0usize;
    let _ = prefix;
    let entries: Vec<(String, Option<u32>, Option<String>)> = if let Some(manifest) = manifest {
        manifest
            .files
            .iter()
            .map(|file| (file.path.clone(), file.mode, file.symlink.clone()))
            .collect()
    } else {
        members
            .keys()
            .filter(|name| name.as_str() != MANIFEST_NAME)
            .map(|name| (name.clone(), None, None))
            .collect()
    };
    for (path, manifest_mode, manifest_symlink) in entries {
        if path == MANIFEST_NAME {
            continue;
        }
        let member = members
            .get(&path)
            .with_context(|| format!("missing archive member {path}"))?;
        file_count += 1;
        if let Some(rest) = path.strip_prefix(EXTERNAL_PREFIX) {
            if rest.is_empty() {
                continue;
            }
            let relative = safe_relative_path(rest)
                .with_context(|| format!("archive contains an unsafe member path: {path:?}"))?;
            let base = home
                .clone()
                .context("external member has no home directory")?;
            let symlink = if let Some(target) = manifest_symlink.clone() {
                Some(target)
            } else if member.symlink {
                Some(
                    std::str::from_utf8(&member.data)
                        .context("symlink member target is not UTF-8")?
                        .to_owned(),
                )
            } else {
                None
            };
            if let Some(target) = &symlink {
                validate_symlink_target(&relative, target)?;
            }
            ordered.push(RestoreItem {
                label: path,
                base,
                relative,
                data: member.data.clone(),
                mode: manifest_mode.or(member.mode),
                symlink,
            });
            continue;
        }
        let relative = safe_relative_path(&path)?;
        let parts = path_parts(&relative);
        if import_skipped(&path) || (keep_host && keep_host_skips(&parts)) {
            skipped.push(path);
            continue;
        }
        let symlink = if let Some(target) = manifest_symlink.clone() {
            Some(target)
        } else if member.symlink {
            Some(
                std::str::from_utf8(&member.data)
                    .context("symlink member target is not UTF-8")?
                    .to_owned(),
            )
        } else {
            None
        };
        if let Some(target) = &symlink {
            validate_symlink_target(&relative, target)?;
        }
        ordered.push(RestoreItem {
            label: path,
            base: root.to_path_buf(),
            relative,
            data: member.data.clone(),
            mode: manifest_mode.or(member.mode),
            symlink,
        });
    }
    Ok((ordered, skipped, file_count))
}

/// Restore a full backup archive into `root`.
///
/// Accepts both Rust archives with a `.hermes-backup-manifest.json` and manifestless upstream ZIPs
/// (validated by CRC-32 and Hermes markers), normalizes a common `.hermes/`/`hermes/` wrapper
/// prefix, verifies SQLite members and OAuth snapshots, restores `_external/` state under the user
/// home, reserves the affected profile homes, publishes atomically with rollback, merges live
/// single-use OAuth grants into `auth.json` and restores profile alias wrappers.
/// Restore a full backup archive into `root` with explicit options.
pub fn restore_with_options(
    root: &Path,
    archive_path: &Path,
    options: &RestoreOptions,
) -> Result<()> {
    let force = options.force;
    let dry_run = options.dry_run;
    if options.messaging_off && !options.keep_host {
        bail!("--messaging-off needs --keep-host");
    }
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
    let mut raw_members = decode_zip_entries(&raw)
        .with_context(|| format!("Not a valid zip file: {}", archive_path.display()))?;
    let manifest_member = raw_members
        .keys()
        .any(|name| name == MANIFEST_NAME || name.ends_with(&format!("/{MANIFEST_NAME}")));
    if !manifest_member {
        let mut normalized = BTreeMap::new();
        for (name, member) in raw_members {
            let Some(clean) = normalize_manifestless_name(&name) else {
                continue;
            };
            if normalized.insert(clean.clone(), member).is_some() {
                bail!("duplicate zip member after path normalization: {clean}");
            }
        }
        raw_members = normalized;
    }
    let names: Vec<String> = raw_members.keys().cloned().collect();
    let prefix = detect_prefix(&names);
    let members: BTreeMap<String, ZipMember> = if let Some(prefix) = &prefix {
        let mut stripped = BTreeMap::new();
        for (name, member) in raw_members {
            let Some(rest) = name.strip_prefix(prefix) else {
                bail!("archive member {name:?} does not share the detected prefix {prefix:?}");
            };
            if rest.is_empty() {
                continue;
            }
            if stripped.insert(rest.to_owned(), member).is_some() {
                bail!("duplicate zip member after prefix normalization: {rest}");
            }
        }
        stripped
    } else {
        raw_members
    };
    if members.is_empty() {
        bail!("zip archive is empty");
    }
    let had_profiles: Option<BTreeSet<String>> = match members.get(PROFILES_MANIFEST) {
        Some(member) => {
            let value: Value = serde_json::from_slice(&member.data).map_err(|error| {
                anyhow::anyhow!(
                    "the undo point's profile list is unreadable ({error}); nothing was restored"
                )
            })?;
            let Some(array) = value.as_array() else {
                bail!("the undo point's profile list is unreadable; nothing was restored");
            };
            Some(
                array
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            )
        }
        None => None,
    };

    let manifest: Option<BackupManifest> = if let Some(manifest_bytes) = members.get(MANIFEST_NAME)
    {
        let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes.data)
            .context("backup manifest is not valid JSON")?;
        if manifest.format != crate::backup_archive::MANIFEST_FORMAT {
            bail!("unsupported backup manifest format {:?}", manifest.format);
        }
        if manifest.version != crate::backup_archive::MANIFEST_VERSION {
            bail!("unsupported backup manifest version {}", manifest.version);
        }
        Some(manifest)
    } else {
        None
    };

    let mut ordered: Vec<RestoreItem>;
    let skipped: Vec<String>;
    let file_count: usize;
    if let Some(manifest) = &manifest {
        let mut listed = BTreeSet::new();
        for file in &manifest.files {
            if file.path == MANIFEST_NAME {
                bail!("manifest lists its own reserved path");
            }
            safe_relative_path(&file.path).with_context(|| {
                format!("backup manifest contains an unsafe path: {:?}", file.path)
            })?;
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
            bail!(
                "backup archive does not match its manifest (missing={missing:?}, extra={extra:?})"
            );
        }
        for file in &manifest.files {
            let member = members
                .get(&file.path)
                .with_context(|| format!("missing archive member {}", file.path))?;
            if member.data.len() as u64 != file.size {
                bail!(
                    "backup member {} size mismatch: manifest {}, archive {}",
                    file.path,
                    file.size,
                    member.data.len()
                );
            }
            let digest = sha256_hex(&member.data);
            if !digest.eq_ignore_ascii_case(&file.sha256) {
                bail!("backup member {} failed SHA-256 integrity check", file.path);
            }
            if is_sqlite_name(&file.path) && file.symlink.is_none() && !member.symlink {
                let scratch = tempfile::Builder::new()
                    .prefix("hermes-restore-check.")
                    .suffix(".db")
                    .tempfile()
                    .context("create SQLite validation file")?;
                fs::write(scratch.path(), &member.data)?;
                verify_sqlite_file(scratch.path())
                    .with_context(|| format!("archived database {} is invalid", file.path))?;
            }
        }
        (ordered, skipped, file_count) = classify_items(
            root,
            &members,
            Some(manifest),
            prefix.as_deref(),
            options.keep_host,
        )?;
    } else {
        let markers = ["config.yaml", ".env", "state.db", "sessions.sqlite3"];
        let has_marker = members.keys().any(|name| {
            Path::new(name)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|base| markers.contains(&base))
        });
        if !has_marker {
            bail!(
                "zip does not appear to be a Hermes backup (no config.yaml, .env, or state databases found)"
            );
        }
        for name in members.keys() {
            safe_relative_path(name)
                .with_context(|| format!("archive contains an unsafe member path: {name:?}"))?;
        }
        (ordered, skipped, file_count) =
            classify_items(root, &members, None, prefix.as_deref(), options.keep_host)?;
    }

    let mut switched_off = Vec::new();
    let mut created_profiles: BTreeSet<String> = BTreeSet::new();
    if options.keep_host {
        switched_off = apply_keep_host_policy(&mut ordered, root, options.messaging_off)
            .context("keep-host import refused; no files restored")?;
        let existing = existing_profile_names(root);
        let archive_profiles = archive_profile_names(&ordered, root);
        if let Some(had) = &had_profiles {
            created_profiles = existing
                .difference(had)
                .filter(|name| !archive_profiles.contains(*name))
                .cloned()
                .collect();
        }
        refuse_linked_folders(root, &ordered, &created_profiles)
            .context("keep-host import refused; no files restored")?;
    }

    // Preflight auth stores before touching any file.
    let mut auth_snapshots: BTreeMap<usize, Value> = BTreeMap::new();
    for (index, item) in ordered.iter().enumerate() {
        if item.symlink.is_none()
            && item
                .relative
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "auth.json")
        {
            let value = normalize_auth_snapshot(&item.data)
                .with_context(|| format!("refusing invalid auth.json member {}", item.label))?;
            auth_snapshots.insert(index, value);
        }
    }

    println!("Backup contains {file_count} files");
    println!("Target: {}", root.display());
    if let Some(prefix) = &prefix {
        println!("Detected archive prefix: {prefix:?} (will be stripped)");
    }
    if options.keep_host {
        println!(
            "Keep-host mode: host-owned root config sections, .env names and Nous sign-in preserved"
        );
    }
    if options.messaging_off && !switched_off.is_empty() {
        let mut seen = BTreeSet::new();
        let mut names = Vec::new();
        for (_, labels) in &switched_off {
            for label in labels {
                if seen.insert(label.clone()) {
                    names.push(label.clone());
                }
            }
        }
        println!("Messaging switched off: {}", names.join(", "));
        for (home, labels) in &switched_off {
            println!(
                "  {home}: {} (token and settings kept; turn on on the Messaging page)",
                labels.join(", ")
            );
        }
    }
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
        for item in ordered.iter().take(50) {
            println!("  {}", item.label);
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

    let mut homes = BTreeSet::new();
    homes.insert(root.to_path_buf());
    for item in &ordered {
        if item.base != root {
            continue;
        }
        let components: Vec<_> = item.relative.components().collect();
        if components.len() >= 3
            && components[0].as_os_str() == "profiles"
            && let (Component::Normal(name), Component::Normal(_)) =
                (&components[1], &components[2])
            && let Some(name) = name.to_str()
        {
            homes.insert(root.join("profiles").join(name));
        }
    }
    for item in &ordered {
        if item.symlink.is_some() || item.base != root || !is_sqlite_name(&item.label) {
            continue;
        }
        let target = root.join(&item.relative);
        let holders = match &options.proc_root {
            Some(proc_root) => {
                crate::backup_holders::foreign_db_holder_pids_with_proc(proc_root, &target)
            }
            None => crate::backup_holders::foreign_db_holder_pids(&target),
        };
        if let Some(holders) = holders
            && !holders.is_empty()
        {
            let pids = holders
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let message = if target.exists() {
                format!(
                    "{} is still open in PID(s) {pids}; close those processes before restoring the database",
                    target.display()
                )
            } else {
                format!(
                    "{} was deleted but is still open in PID(s) {pids}; publishing a new file would leave them writing an invisible database. Stop those processes and re-run the import.",
                    target.display()
                )
            };
            bail!("Import refused; no files restored: {message}");
        }
    }
    let homes: Vec<PathBuf> = homes.into_iter().collect();
    let reservation = RestoreReservation::acquire(&homes)
        .map_err(|error| anyhow::anyhow!("Import refused; no files restored: {error:#}"))?;

    let undo_point = if options.keep_host {
        Some(
            prepare_undo_point(root, &archive_path, &ordered)
                .context("keep-host import refused; no files restored")?,
        )
    } else {
        None
    };

    let started = std::time::Instant::now();
    let mut bases: BTreeSet<PathBuf> = BTreeSet::new();
    for item in &ordered {
        bases.insert(item.base.clone());
    }
    let mut created_bases = Vec::new();
    for base in &bases {
        if !base.exists() {
            fs::create_dir_all(base).with_context(|| format!("create {}", base.display()))?;
            created_bases.push(base.clone());
        }
    }
    let mut created_dirs = Vec::new();
    let mut external_restored = 0usize;
    let mut journal: Vec<JournalEntry> = Vec::new();
    let publish = (|| -> Result<()> {
        for (index, item) in ordered.iter().enumerate() {
            reject_symlink_components(&item.base, &item.relative)?;
            let target = item.base.join(&item.relative);
            if let Some(parent) = target.parent() {
                ensure_dirs_tracked(&item.base, parent, &mut created_dirs)?;
            }
            if let Some(link_target) = &item.symlink {
                validate_symlink_target(&item.relative, link_target)?;
                if let Ok(metadata) = fs::symlink_metadata(&target)
                    && metadata.is_dir()
                {
                    bail!("{} exists and is not a regular file", target.display());
                }
                let previous = match fs::symlink_metadata(&target) {
                    Ok(metadata) if metadata.file_type().is_file() => Previous::File {
                        bytes: fs::read(&target)
                            .with_context(|| format!("read existing {}", target.display()))?,
                        mode: file_mode(&metadata),
                    },
                    Ok(metadata) if metadata.file_type().is_symlink() => Previous::Symlink {
                        target: fs::read_link(&target).with_context(|| {
                            format!("read existing symlink {}", target.display())
                        })?,
                    },
                    Ok(_) => bail!("{} exists and is not a regular file", target.display()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Previous::None,
                    Err(error) => {
                        return Err(error).with_context(|| format!("inspect {}", target.display()));
                    }
                };
                match fs::symlink_metadata(&target) {
                    Ok(_) => {
                        fs::remove_file(&target)
                            .with_context(|| format!("replace {}", target.display()))?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| format!("inspect {}", target.display()));
                    }
                }
                create_symlink(&target, link_target)?;
                journal.push(JournalEntry {
                    target,
                    previous,
                    sqlite: false,
                });
                continue;
            }
            let effective = resolve_writable_target(&item.base, &target)?;
            let previous = previous_for_file(&effective)?;
            let existing_mode = match &previous {
                Previous::File { mode, .. } => *mode,
                _ => None,
            };
            let sqlite = is_sqlite_name(&item.label);
            if let Some(snapshot) = auth_snapshots.get(&index) {
                restore_auth_value(&item.base, &effective, snapshot)
                    .with_context(|| format!("restore {}", item.label))?;
            } else {
                let mode =
                    restore_mode(&item.relative, existing_mode, item.mode, item.base != root);
                if sqlite && !(matches!(previous, Previous::None) && item.data.is_empty()) {
                    restore_sqlite_bytes(&effective, &item.data, Some(mode))
                        .with_context(|| format!("restore SQLite database {}", item.label))?;
                } else {
                    atomic_write(&effective, &item.data, Some(mode))
                        .with_context(|| format!("restore {}", item.label))?;
                }
            }
            if item.base != root {
                external_restored += 1;
            }
            journal.push(JournalEntry {
                target: effective,
                previous,
                sqlite,
            });
        }
        Ok(())
    })();
    if let Err(error) = publish {
        let mut rollback_errors = Vec::new();
        for entry in journal.into_iter().rev() {
            match entry.previous {
                Previous::None => {
                    let _ = fs::remove_file(&entry.target);
                    if entry.sqlite {
                        let _ = remove_sqlite_sidecars(&entry.target);
                    }
                }
                Previous::File { bytes, mode } => {
                    if entry.sqlite {
                        let _ = remove_sqlite_sidecars(&entry.target);
                    }
                    if let Err(rollback) = atomic_write(&entry.target, &bytes, mode) {
                        rollback_errors.push(format!("{}: {rollback:#}", entry.target.display()));
                    }
                }
                Previous::Symlink { target } => {
                    let _ = fs::remove_file(&entry.target);
                    if let Some(text) = target.to_str() {
                        if let Err(rollback) = create_symlink(&entry.target, text) {
                            rollback_errors
                                .push(format!("{}: {rollback:#}", entry.target.display()));
                        }
                    } else {
                        rollback_errors.push(format!(
                            "{}: non-UTF-8 symlink target cannot be recreated",
                            entry.target.display()
                        ));
                    }
                }
            }
        }
        for directory in created_dirs.into_iter().rev() {
            let _ = fs::remove_dir(&directory);
        }
        for base in created_bases.into_iter().rev() {
            let _ = fs::remove_dir(&base);
        }
        if let Some(undo) = &undo_point {
            println!(
                "\n  The restore did not finish. To put this agent back: hermes import {} --force --keep-host",
                undo.display()
            );
        }
        if rollback_errors.is_empty() {
            return Err(error.context("restore failed; previous files were rolled back"));
        }
        bail!(
            "restore failed ({error:#}) and rollback was incomplete: {}",
            rollback_errors.join("; ")
        );
    }
    if options.keep_host {
        match prune_absent_files(root, &ordered) {
            Ok(0) => {}
            Ok(removed) => println!("  Removed {removed} file(s) the backup does not have."),
            Err(error) => {
                if let Some(undo) = &undo_point {
                    println!(
                        "\n  The restore did not finish. To put this agent back: hermes import {} --force --keep-host",
                        undo.display()
                    );
                }
                return Err(error.context(
                    "restore did not finish while removing files the backup does not have",
                ));
            }
        }
    }
    if undo_point.is_some() {
        let marker = root.join("backups").join(UNFINISHED_MARKER);
        let _ = fs::remove_file(&marker);
        let _ = prune_undo_points(root);
    }
    for name in &created_profiles {
        mark_profile_deleted(root, name, true)?;
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "\nImport complete: {} files restored in {:.1}s",
        journal.len(),
        elapsed
    );
    println!("  Target: {}", root.display());
    if external_restored > 0 {
        println!(
            "\n  Restored {external_restored} memory-provider file(s) to their original location(s) outside {}.",
            root.display()
        );
    }
    let _ = restore_profile_wrappers(root);
    drop(reservation);
    for name in &created_profiles {
        let home = root.join("profiles").join(name);
        match fs::remove_dir_all(&home) {
            Ok(()) => {
                let _ = mark_profile_deleted(root, name, false);
                let _ = profile_alias::remove_wrapper_script(name);
                println!("  Removed profile {name} (the transfer brought it).");
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                println!(
                    "\n  The restore did not finish. To put this agent back: hermes import {} --force --keep-host",
                    undo_point
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default()
                );
                return Err(error).with_context(|| format!("removed profile {name}"));
            }
        }
    }
    println!("\nDone. Your Hermes configuration has been restored.");
    Ok(())
}

/// The directory of a restorable quick snapshot, or `None` for an invalid or missing id.
pub fn quick_snapshot_dir(root: &Path, snapshot_id: &str) -> Option<PathBuf> {
    if snapshot_id.is_empty()
        || snapshot_id.contains('/')
        || snapshot_id.contains('\\')
        || snapshot_id.contains('\0')
        || snapshot_id == "."
        || snapshot_id == ".."
    {
        return None;
    }
    let snapshots = root.join("state-snapshots");
    let snapshot = snapshots.join(snapshot_id);
    let snapshots_resolved = fs::canonicalize(&snapshots).ok()?;
    let snapshot_resolved = fs::canonicalize(&snapshot).ok()?;
    if !snapshot_resolved.starts_with(&snapshots_resolved)
        || !snapshot_resolved.is_dir()
        || !snapshot_resolved.join("manifest.json").is_file()
    {
        return None;
    }
    Some(snapshot_resolved)
}

fn destination_resolved_parent_fallback(root: &Path, relative: &Path) -> PathBuf {
    let base = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    normalize_lexical(&base.join(parent))
}

/// Restore state from a quick snapshot. Returns `true` when at least one file was restored and no
/// listed `auth.json` was refused or skipped; `false` when the snapshot was found but incomplete.
pub fn restore_quick_snapshot(root: &Path, snapshot_id: &str) -> Result<bool> {
    restore_quick_snapshot_with_proc(root, snapshot_id, None)
}

pub(crate) fn restore_quick_snapshot_with_proc(
    root: &Path,
    snapshot_id: &str,
    proc_root: Option<&Path>,
) -> Result<bool> {
    let snapshot = quick_snapshot_dir(root, snapshot_id)
        .with_context(|| format!("Snapshot not found: {snapshot_id}"))?;
    let manifest_text = fs::read_to_string(snapshot.join("manifest.json"))
        .context("read snapshot manifest.json")?;
    let manifest: Value = serde_json::from_str(manifest_text.trim_start_matches('\u{feff}'))
        .context("snapshot manifest.json is not valid JSON")?;
    let files = manifest
        .get("files")
        .and_then(Value::as_object)
        .context("snapshot manifest.json has no files map")?;
    let mut names: Vec<String> = files.keys().cloned().collect();
    names.sort();
    for name in &names {
        if !is_sqlite_name(name) {
            continue;
        }
        let Ok(relative) = safe_relative_path(name) else {
            continue;
        };
        let target = root.join(&relative);
        let holders = match proc_root {
            Some(proc_root) => {
                crate::backup_holders::foreign_db_holder_pids_with_proc(proc_root, &target)
            }
            None => crate::backup_holders::foreign_db_holder_pids(&target),
        };
        if let Some(holders) = holders
            && !holders.is_empty()
        {
            let pids = holders
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            if target.exists() {
                bail!(
                    "Restore refused; no files restored: {} is still open in PID(s) {pids}; close those processes before restoring the database",
                    target.display()
                );
            }
            bail!(
                "Restore refused; no files restored: {} was deleted but is still open in PID(s) {pids}; publishing a new file would leave them writing an invisible database. Stop those processes and re-run the restore.",
                target.display()
            );
        }
    }
    let _reservation = RestoreReservation::acquire(&[root.to_path_buf()])?;
    let snapshot_resolved = fs::canonicalize(&snapshot).context("resolve snapshot directory")?;
    let home_resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut restored = 0usize;
    let mut failed = false;
    let mut auth_failed = false;
    let mut journal: Vec<JournalEntry> = Vec::new();
    fn rollback_quick(journal: &mut Vec<JournalEntry>) {
        for entry in journal.drain(..).rev() {
            match entry.previous {
                Previous::None => {
                    let _ = fs::remove_file(&entry.target);
                    if entry.sqlite {
                        let _ = remove_sqlite_sidecars(&entry.target);
                    }
                }
                Previous::File { bytes, mode } => {
                    if entry.sqlite {
                        let _ = remove_sqlite_sidecars(&entry.target);
                    }
                    let _ = atomic_write(&entry.target, &bytes, mode);
                }
                Previous::Symlink { target } => {
                    let _ = fs::remove_file(&entry.target);
                    if let Some(text) = target.to_str() {
                        let _ = create_symlink(&entry.target, text);
                    }
                }
            }
        }
    }
    for name in names {
        let relative = match safe_relative_path(&name) {
            Ok(relative) => relative,
            Err(_) => {
                failed = true;
                if name == "auth.json" {
                    auth_failed = true;
                }
                continue;
            }
        };
        let source = snapshot.join(&relative);
        let destination = root.join(&relative);
        let source_ok = fs::canonicalize(&source)
            .ok()
            .is_some_and(|resolved| resolved.starts_with(&snapshot_resolved));
        if !source_ok {
            failed = true;
            if name == "auth.json" {
                auth_failed = true;
            }
            continue;
        }
        if !source.exists() {
            failed = true;
            if name == "auth.json" {
                auth_failed = true;
            }
            continue;
        }
        let destination_resolved_parent = destination
            .parent()
            .map(normalize_lexical)
            .unwrap_or_default()
            .canonicalize()
            .unwrap_or_else(|_| destination_resolved_parent_fallback(root, &relative));
        let destination_ok = destination_resolved_parent.starts_with(&home_resolved)
            || (name == "auth.json" && trusted_root_auth(root, &destination));
        if !destination_ok {
            failed = true;
            if name == "auth.json" {
                auth_failed = true;
            }
            continue;
        }
        if let Err(error) = reject_symlink_components(root, &relative) {
            eprintln!("Failed to restore {name}: {error:#}");
            failed = true;
            continue;
        }
        if let Some(parent) = destination.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            eprintln!("Failed to restore {name}: {error}");
            rollback_quick(&mut journal);
            failed = true;
            break;
        }
        let data = match fs::read(&source) {
            Ok(data) => data,
            Err(error) => {
                eprintln!("Failed to restore {name}: {error}");
                failed = true;
                continue;
            }
        };
        if is_sqlite_name(&name) {
            if let Err(error) = verify_sqlite_file(&source) {
                eprintln!("Failed to restore {name}: {error:#}");
                failed = true;
                continue;
            }
            let effective = match resolve_writable_target(root, &destination) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("Failed to restore {name}: {error:#}");
                    failed = true;
                    continue;
                }
            };
            let previous = match previous_for_file(&effective) {
                Ok(previous) => previous,
                Err(error) => {
                    eprintln!("Failed to restore {name}: {error:#}");
                    failed = true;
                    continue;
                }
            };
            let existing_mode = match &previous {
                Previous::File { mode, .. } => *mode,
                _ => None,
            };
            let mode = restore_mode(&relative, existing_mode, None, false);
            if let Err(error) = restore_sqlite_file(&source, &effective, Some(mode)) {
                eprintln!("Failed to restore {name}: {error:#}");
                rollback_quick(&mut journal);
                failed = true;
                break;
            }
            journal.push(JournalEntry {
                target: effective,
                previous,
                sqlite: true,
            });
            restored += 1;
            continue;
        }
        if name == "auth.json" {
            let snapshot_value = match normalize_auth_snapshot(&data) {
                Ok(value) => value,
                Err(error) => {
                    eprintln!("Failed to restore auth.json safely: {error:#}");
                    auth_failed = true;
                    failed = true;
                    continue;
                }
            };
            if let Err(error) = restore_auth_value(root, &destination, &snapshot_value) {
                eprintln!("Failed to restore auth.json safely: {error:#}");
                auth_failed = true;
                failed = true;
                continue;
            }
            restored += 1;
            continue;
        }
        let effective = match resolve_writable_target(root, &destination) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("Failed to restore {name}: {error:#}");
                failed = true;
                continue;
            }
        };
        let previous = match previous_for_file(&effective) {
            Ok(previous) => previous,
            Err(error) => {
                eprintln!("Failed to restore {name}: {error:#}");
                failed = true;
                continue;
            }
        };
        let existing_mode = match &previous {
            Previous::File { mode, .. } => *mode,
            _ => None,
        };
        let mode = restore_mode(&relative, existing_mode, None, false);
        if let Err(error) = atomic_write(&effective, &data, Some(mode)) {
            eprintln!("Failed to restore {name}: {error:#}");
            rollback_quick(&mut journal);
            failed = true;
            break;
        }
        journal.push(JournalEntry {
            target: effective,
            previous,
            sqlite: false,
        });
        restored += 1;
    }
    Ok(restored > 0 && !auth_failed && !failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_snapshot(root: &Path, id: &str, files: &[(&str, &[u8])]) {
        let dir = root.join("state-snapshots").join(id);
        fs::create_dir_all(&dir).unwrap();
        let mut manifest_files = Map::new();
        for (name, data) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, data).unwrap();
            manifest_files.insert((*name).to_owned(), json!(data.len()));
        }
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&json!({"id": id, "files": manifest_files})).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn quick_restore_merges_live_oauth_and_restores_static_auth() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let live = json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": "access-rotated",
                        "refresh_token": "refresh-rotated"
                    }
                }
            },
            "credential_pool": {
                "openai-codex": [{
                    "id": "shared",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "access-rotated",
                    "refresh_token": "refresh-rotated"
                }],
                "openrouter": [{
                    "id": "static",
                    "auth_type": "api_key",
                    "priority": 0,
                    "api_key": "live-static"
                }]
            }
        });
        fs::write(root.join("auth.json"), live.to_string()).unwrap();
        let snapshot = json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {
                        "access_token": "access-spent",
                        "refresh_token": "refresh-spent"
                    }
                }
            },
            "credential_pool": {
                "openai-codex": [{
                    "id": "shared",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "access-spent",
                    "refresh_token": "refresh-spent"
                }],
                "openrouter": [{
                    "id": "static",
                    "auth_type": "api_key",
                    "priority": 0,
                    "api_key": "snapshot-static"
                }]
            }
        });
        write_snapshot(
            root,
            "20260928-before-rotation",
            &[("auth.json", snapshot.to_string().as_bytes())],
        );
        assert!(restore_quick_snapshot(root, "20260928-before-rotation").unwrap());
        let restored: Value =
            serde_json::from_str(&fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
        assert_eq!(
            restored["credential_pool"]["openai-codex"][0]["refresh_token"],
            "refresh-rotated"
        );
        assert_eq!(
            restored["providers"]["openai-codex"]["tokens"]["refresh_token"],
            "refresh-rotated"
        );
        assert_eq!(
            restored["credential_pool"]["openrouter"][0]["api_key"],
            "snapshot-static"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn quick_restore_auth_refusal_is_not_hidden_by_another_restored_file() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("home");
        fs::create_dir_all(&root).unwrap();
        let before = json!({"providers": {}, "sentinel": "live"}).to_string();
        fs::write(root.join("auth.json"), &before).unwrap();
        fs::write(root.join("config.yaml"), "model: live\n").unwrap();
        write_snapshot(
            &root,
            "20260101-000000-pre-update",
            &[
                ("auth.json", b"{invalid-json"),
                ("config.yaml", b"model: snapshot\n"),
            ],
        );
        assert!(!restore_quick_snapshot(&root, "20260101-000000-pre-update").unwrap());
        assert_eq!(fs::read_to_string(root.join("auth.json")).unwrap(), before);
        assert_eq!(
            fs::read_to_string(root.join("config.yaml")).unwrap(),
            "model: snapshot\n"
        );
        assert!(restore_quick_snapshot(&root, "../outside").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn restore_refuses_deleted_but_held_database_before_any_write() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("home");
        fs::create_dir_all(&root).unwrap();
        let db_path = temporary.path().join("snapshot.db");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('x');")
            .unwrap();
        let db_bytes = fs::read(&db_path).unwrap();
        let archive = temporary.path().join("backup.zip");
        let entries = vec![
            crate::backup_archive::ArchiveEntry::file("config.yaml", b"model: {}\n".to_vec()),
            crate::backup_archive::ArchiveEntry::file("state.db", db_bytes),
        ];
        fs::write(
            &archive,
            crate::backup_archive::encode_zip(&entries).unwrap(),
        )
        .unwrap();
        let proc_root = temporary.path().join("proc");
        let fd_dir = proc_root.join("4242").join("fd");
        fs::create_dir_all(&fd_dir).unwrap();
        std::os::unix::fs::symlink(
            format!("{} (deleted)", root.join("state.db").display()),
            fd_dir.join("0"),
        )
        .unwrap();
        let error = restore_with_options(
            &root,
            &archive,
            &RestoreOptions {
                force: true,
                proc_root: Some(proc_root),
                ..RestoreOptions::default()
            },
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("4242"), "{message}");
        assert!(message.contains("still open"), "{message}");
        assert!(!root.join("config.yaml").exists());
        assert!(!root.join("state.db").exists());
    }

    #[test]
    fn quick_restore_refuses_deleted_but_held_database_before_any_write() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("config.yaml"), "model: live\n").unwrap();
        write_snapshot(
            &root,
            "20260101-000000-pre-update",
            &[
                ("config.yaml", b"model: snapshot\n"),
                ("state.db", b"snapshot db placeholder"),
            ],
        );
        let proc_root = temporary.path().join("proc");
        let fd_dir = proc_root.join("4242").join("fd");
        fs::create_dir_all(&fd_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            format!("{} (deleted)", root.join("state.db").display()),
            fd_dir.join("0"),
        )
        .unwrap();
        #[cfg(not(unix))]
        return;
        let error =
            restore_quick_snapshot_with_proc(&root, "20260101-000000-pre-update", Some(&proc_root))
                .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("4242"), "{message}");
        assert!(message.contains("still open"), "{message}");
        assert_eq!(
            fs::read_to_string(root.join("config.yaml")).unwrap(),
            "model: live\n"
        );
    }

    #[test]
    fn quick_restore_rolls_back_published_files_on_write_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("config.yaml"), "model: live\n").unwrap();
        // A file where the snapshot needs a parent directory makes the second publish fail.
        fs::write(root.join("nested"), "not-a-dir").unwrap();
        write_snapshot(
            &root,
            "20260101-000000-pre-update",
            &[
                ("config.yaml", b"model: snapshot\n"),
                ("nested/child.txt", b"child\n"),
            ],
        );
        assert!(!restore_quick_snapshot(&root, "20260101-000000-pre-update").unwrap());
        assert_eq!(
            fs::read_to_string(root.join("config.yaml")).unwrap(),
            "model: live\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("nested")).unwrap(),
            "not-a-dir"
        );
    }
}
