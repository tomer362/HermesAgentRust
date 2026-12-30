//! Full archive restore and quick-snapshot restore plumbing.
//!
//! Ports upstream `hermes_cli/backup_restore.py` and the restore slice of `hermes_cli/backup.py`:
//! manifestless upstream ZIPs (normalizing `./`/backslash/directory prefix edges and
//! `.hermes/`/`hermes/` prefixes), `_external/` home-relative memory-provider state, symlink/mode
//! metadata, `auth.json` OAuth grant merging, bounded `--keep-host` root merges, SQLite backup-API
//! restore coordination, restore maintenance reservations, atomic publication with rollback and
//! profile wrapper recreation.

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
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions {
    pub force: bool,
    pub dry_run: bool,
    pub keep_host: bool,
    pub messaging_off: bool,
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
    let archive = doc::parse_document(archive_text)
        .context("keep-host: archive config.yaml is not a valid mapping")?;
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

fn host_auth_has_nous(host_auth: &Value) -> bool {
    let Some(object) = host_auth.as_object() else {
        return false;
    };
    ["providers", "credential_pool"].iter().any(|section| {
        object
            .get(*section)
            .and_then(Value::as_object)
            .is_some_and(|rows| rows.contains_key("nous"))
    }) || object
        .get("active_provider")
        .and_then(Value::as_str)
        .is_some_and(|value| value == "nous")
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
    let host = read_host_root_state(root);
    let mut has_root_env = false;
    let mut has_root_auth = false;
    let mut has_root_config = false;
    let mut profile_envs: BTreeMap<String, String> = BTreeMap::new();
    for item in items.iter() {
        if item.base != root || item.symlink.is_some() {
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
                    &host.env_text,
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
            let env_text = profile_envs
                .get(&name)
                .cloned()
                .or_else(|| fs::read_to_string(root.join("profiles").join(&name).join(".env")).ok())
                .unwrap_or_default();
            let (updated, labels) =
                crate::backup_messaging_off::switch_off_messaging_config(text, &env_text)?;
            if !labels.is_empty() {
                switched_off.push((format!("profile {name}"), labels));
            }
            item.data = updated.into_bytes();
        }
    }
    let mut synthetic = Vec::new();
    if messaging_off {
        if !has_root_config && !host.config_text.trim().is_empty() {
            let host_env = fs::read_to_string(root.join(".env")).unwrap_or_default();
            let (updated, labels) = crate::backup_messaging_off::switch_off_messaging_config(
                &host.config_text,
                &host_env,
            )?;
            if !labels.is_empty() {
                switched_off.push(("root".to_owned(), labels));
                synthetic.push(RestoreItem {
                    label: "config.yaml".to_owned(),
                    base: root.to_path_buf(),
                    relative: PathBuf::from("config.yaml"),
                    data: updated.into_bytes(),
                    mode: None,
                    symlink: None,
                });
            }
        }
        let profile_config_names: BTreeSet<String> = items
            .iter()
            .filter(|item| item.base == root && item.symlink.is_none())
            .filter_map(|item| match profile_env_relatives(&item.relative) {
                Some((name, false)) => Some(name),
                _ => None,
            })
            .collect();
        for (name, env_text) in &profile_envs {
            if profile_config_names.contains(name) {
                continue;
            }
            let (value, labels) =
                crate::backup_messaging_off::switch_off_messaging_value(&json!({}), env_text)?;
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
            switched_off.push((format!("profile {name}"), labels));
        }
    }
    if !has_root_env && !host_env_lines(&host.env_text).is_empty() {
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
    if !has_root_auth && host_auth_has_nous(&host.auth) {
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
        if import_skipped(&path) {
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
        (ordered, skipped, file_count) =
            classify_items(root, &members, Some(manifest), prefix.as_deref())?;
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
        (ordered, skipped, file_count) = classify_items(root, &members, None, prefix.as_deref())?;
    }

    let mut switched_off = Vec::new();
    if options.keep_host {
        switched_off = apply_keep_host_policy(&mut ordered, root, options.messaging_off)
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
    let homes: Vec<PathBuf> = homes.into_iter().collect();
    let _reservation = RestoreReservation::acquire(&homes)
        .map_err(|error| anyhow::anyhow!("Import refused; no files restored: {error:#}"))?;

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
    if external_restored > 0 {
        println!(
            "\n  Restored {external_restored} memory-provider file(s) to their original location(s) outside {}.",
            root.display()
        );
    }
    let _ = restore_profile_wrappers(root);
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
    let _reservation = RestoreReservation::acquire(&[root.to_path_buf()])?;
    let snapshot_resolved = fs::canonicalize(&snapshot).context("resolve snapshot directory")?;
    let home_resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut restored = 0usize;
    let mut failed = false;
    let mut auth_failed = false;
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
            failed = true;
            continue;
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
            let existing_mode = fs::symlink_metadata(&effective)
                .ok()
                .and_then(|metadata| file_mode(&metadata));
            let mode = restore_mode(&relative, existing_mode, None, false);
            if let Err(error) = restore_sqlite_file(&source, &effective, Some(mode)) {
                eprintln!("Failed to restore {name}: {error:#}");
                failed = true;
                continue;
            }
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
        let existing_mode = fs::symlink_metadata(&effective).ok().and_then(|metadata| {
            metadata
                .file_type()
                .is_file()
                .then(|| file_mode(&metadata))
                .flatten()
        });
        let mode = restore_mode(&relative, existing_mode, None, false);
        if let Err(error) = atomic_write(&effective, &data, Some(mode)) {
            eprintln!("Failed to restore {name}: {error:#}");
            failed = true;
            continue;
        }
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
}
