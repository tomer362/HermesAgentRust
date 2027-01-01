//! Curator whole-tree snapshots and rollback (`agent/curator_backup.py`).
//!
//! Before any mutating curator pass `skills/` is archived as a `.tar.gz` under
//! `skills/.curator_backups/<utc-iso>/` with a `manifest.json`. Rollback first snapshots the
//! current tree (so it is itself undoable), stages current top-level entries, extracts the chosen
//! snapshot into place, carries excluded subtrees (nested `.git`, ...) over from staging, and
//! restores cron `skills`/`skill` links from the snapshot's `cron-jobs.json` for jobs that still
//! exist live. The tar reader rejects absolute/traversal paths and link members.
//!
//! Excluded anywhere in the tree: `.curator_backups`, `.hub`, `.locks`, `.git`, `.archive`,
//! `.curator_ledger.jsonl`, plus regeneratable directory trees (`venv`, `node_modules`, caches).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use hermes_config::file_lock::FileLock;

const EXCLUDE_TOP_LEVEL: [&str; 6] = [
    ".curator_backups",
    ".hub",
    ".locks",
    ".git",
    ".archive",
    ".curator_ledger.jsonl",
];
const TRANSIENT_DIRS: [&str; 11] = [
    ".venv",
    "venv",
    "env",
    ".env",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".git",
    "site-packages",
];
const DEFAULT_KEEP: usize = 2;
const ARCHIVE_NAME: &str = "skills.tar.gz";
const CRON_JOBS_FILENAME: &str = "cron-jobs.json";
const STAGING_PREFIX: &str = ".rollback-staging-";
const UNRESTORED_PREFIX: &str = ".rollback-unrestored-";
const TAR_BLOCK: usize = 512;
const MAX_TAR_BYTES: usize = 512 * 1024 * 1024;
const MAX_MEMBER_BYTES: usize = 256 * 1024 * 1024;

pub fn skills_dir(profile: &Path) -> PathBuf {
    profile.join("skills")
}

pub fn backups_dir(profile: &Path) -> PathBuf {
    skills_dir(profile).join(".curator_backups")
}

fn config(profile: &Path) -> Value {
    hermes_config::skills::read_skills_config(profile)
}

fn config_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Null) | None => default,
        Some(_) => default,
    }
}

pub fn is_enabled(profile: &Path) -> bool {
    let cfg = config(profile);
    let value = cfg
        .get("curator")
        .and_then(|curator| curator.get("backup"))
        .and_then(|backup| backup.get("enabled"));
    config_bool(value, true)
}

pub fn get_keep(profile: &Path) -> usize {
    let cfg = config(profile);
    let value = cfg
        .get("curator")
        .and_then(|curator| curator.get("backup"))
        .and_then(|backup| backup.get("keep"));
    let parsed = match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed
        .map(|keep| usize::try_from(keep.max(1)).unwrap_or(DEFAULT_KEEP))
        .unwrap_or(DEFAULT_KEEP)
}

fn utc_id(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%dT%H-%M-%SZ").to_string()
}

fn valid_id_re() -> &'static Regex {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    ID_RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}Z(-\d{2})?$").unwrap())
}

fn is_excluded_component(name: &str) -> bool {
    EXCLUDE_TOP_LEVEL.contains(&name)
}

fn is_transient_dir(name: &str) -> bool {
    TRANSIENT_DIRS.contains(&name)
}

// ── Minimal ustar tar writer/reader (gzip via flate2) ────────────────────────────────────────

fn write_octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    let bytes = text.as_bytes();
    let start = width.saturating_sub(bytes.len());
    field[..width].fill(b'0');
    field[start..width].copy_from_slice(&bytes[bytes.len().saturating_sub(width)..]);
    field[width] = 0;
}

fn split_ustar_name(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    for (index, ch) in path.char_indices().rev() {
        if ch != '/' {
            continue;
        }
        let prefix = &path[..index];
        let name = &path[index + 1..];
        if !name.is_empty() && name.len() <= 100 && prefix.len() <= 155 {
            return Ok((prefix, name));
        }
    }
    Err(format!("tar path too long: {path}"))
}

fn tar_header(path: &str, size: u64, mtime: u64, type_flag: u8) -> Result<[u8; TAR_BLOCK], String> {
    let (prefix, name) = split_ustar_name(path)?;
    let mut header = [0u8; TAR_BLOCK];
    header[..name.len()].copy_from_slice(name.as_bytes());
    write_octal(
        &mut header[100..108],
        if type_flag == b'5' { 0o755 } else { 0o644 },
    );
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], size);
    write_octal(&mut header[136..148], mtime);
    header[148..156].fill(b' ');
    header[156] = type_flag;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let rendered = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(rendered.as_bytes());
    Ok(header)
}

struct TarBuilder {
    bytes: Vec<u8>,
}

impl TarBuilder {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn add_dir(&mut self, path: &str, mtime: u64) -> Result<(), String> {
        let dir_path = if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        };
        self.bytes
            .extend_from_slice(&tar_header(&dir_path, 0, mtime, b'5')?);
        Ok(())
    }

    fn add_file(&mut self, path: &str, data: &[u8], mtime: u64) -> Result<(), String> {
        self.bytes
            .extend_from_slice(&tar_header(path, data.len() as u64, mtime, b'0')?);
        self.bytes.extend_from_slice(data);
        let padding = (TAR_BLOCK - (data.len() % TAR_BLOCK)) % TAR_BLOCK;
        self.bytes.resize(self.bytes.len() + padding, 0);
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, String> {
        self.bytes.extend_from_slice(&[0u8; TAR_BLOCK]);
        self.bytes.extend_from_slice(&[0u8; TAR_BLOCK]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(&self.bytes)
            .and_then(|()| encoder.finish())
            .map_err(|error| error.to_string())
    }
}

fn mtime_secs(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn collect_tree(
    dir: &Path,
    prefix: &str,
    builder: &mut TarBuilder,
    skill_files: &mut usize,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|error| error.to_string())?;
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|entry| entry.file_name());
    for entry in items {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_excluded_component(&name) {
            continue;
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
        if metadata.is_symlink() {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if metadata.is_dir() {
            if is_transient_dir(&name) {
                continue;
            }
            builder.add_dir(&rel, mtime_secs(&metadata))?;
            collect_tree(&path, &rel, builder, skill_files)?;
        } else if metadata.is_file() {
            if name == "SKILL.md" {
                *skill_files += 1;
            }
            if metadata.len() > MAX_MEMBER_BYTES as u64 {
                continue;
            }
            let bytes = fs::read(&path).map_err(|error| error.to_string())?;
            builder.add_file(&rel, &bytes, mtime_secs(&metadata))?;
        }
    }
    Ok(())
}

struct TarEntry {
    path: String,
    dir: bool,
    bytes: Vec<u8>,
}

fn parse_octal(field: &[u8]) -> Option<u64> {
    let text = field
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| *byte as char)
        .collect::<String>();
    u64::from_str_radix(text.trim(), 8).ok()
}

fn field_string(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn validate_member_path(raw: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.contains('\0')
    {
        return Err(format!("refusing to extract unsafe path: {raw:?}"));
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(format!("refusing to extract unsafe path: {raw:?}")),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(format!("refusing to extract unsafe path: {raw:?}"));
    }
    if is_excluded_component(parts[0]) {
        return Err(format!("refusing to extract excluded path: {raw:?}"));
    }
    Ok(parts.join("/"))
}

fn extract_tar_gz(archive: &[u8]) -> Result<Vec<TarEntry>, String> {
    let mut decoder = flate2::read::GzDecoder::new(archive);
    let mut tar = Vec::new();
    decoder
        .by_ref()
        .take((MAX_TAR_BYTES + 1) as u64)
        .read_to_end(&mut tar)
        .map_err(|error| error.to_string())?;
    if tar.len() > MAX_TAR_BYTES {
        return Err("snapshot archive exceeds the size limit".to_owned());
    }
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while offset + TAR_BLOCK <= tar.len() {
        let header = &tar[offset..offset + TAR_BLOCK];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let name = field_string(&header[0..100]);
        let prefix = field_string(&header[345..500]);
        let raw_path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let type_flag = header[156];
        if !matches!(type_flag, 0 | b'0' | b'5') {
            return Err(format!(
                "refusing to extract non-file member {:?} (type {:?})",
                raw_path, type_flag as char
            ));
        }
        let size = parse_octal(&header[124..136])
            .ok_or_else(|| format!("malformed tar member size for {raw_path:?}"))?;
        if size > MAX_MEMBER_BYTES as u64 {
            return Err(format!("snapshot member too large: {raw_path:?}"));
        }
        let clean = validate_member_path(raw_path.trim_end_matches('/'))?;
        let data_start = offset + TAR_BLOCK;
        let size = usize::try_from(size).map_err(|_| "member size overflow".to_owned())?;
        let data_end = data_start
            .checked_add(size)
            .filter(|end| *end <= tar.len())
            .ok_or_else(|| format!("truncated tar member {raw_path:?}"))?;
        let padded = size.div_ceil(TAR_BLOCK) * TAR_BLOCK;
        offset = data_start
            .checked_add(padded)
            .filter(|next| *next <= tar.len())
            .ok_or_else(|| format!("truncated tar member {raw_path:?}"))?;
        if type_flag == b'5' || raw_path.ends_with('/') {
            entries.push(TarEntry {
                path: clean,
                dir: true,
                bytes: Vec::new(),
            });
        } else {
            entries.push(TarEntry {
                path: clean,
                dir: false,
                bytes: tar[data_start..data_end].to_vec(),
            });
        }
    }
    Ok(entries)
}

// ── Snapshot ─────────────────────────────────────────────────────────────────────────────────

fn rows_list(parsed: &Value) -> Option<&Vec<Value>> {
    let jobs = match parsed {
        Value::Object(map) => map.get("jobs"),
        other => Some(other),
    };
    jobs.and_then(Value::as_array)
}

fn backup_cron_jobs_into(profile: &Path, dest: &Path) -> Value {
    let source = profile.join("cron").join("jobs.json");
    if !source.exists() {
        return json!({"backed_up": false, "jobs_count": 0, "reason": "no cron/jobs.json present"});
    }
    let raw = match fs::read_to_string(&source) {
        Ok(text) => text,
        Err(error) => {
            return json!({"backed_up": false, "jobs_count": 0, "reason": format!("read error: {error}")});
        }
    };
    let mut parse_warning = None;
    let jobs_count = match serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) {
        Ok(parsed) => rows_list(&parsed).map(Vec::len).unwrap_or(0),
        Err(_) => {
            parse_warning = Some("jobs.json was not valid JSON at snapshot time");
            0
        }
    };
    if let Err(error) = fs::write(dest.join(CRON_JOBS_FILENAME), raw.as_bytes()) {
        return json!({"backed_up": false, "jobs_count": 0, "reason": format!("write error: {error}")});
    }
    let mut info = json!({"backed_up": true, "jobs_count": jobs_count});
    if let Some(warning) = parse_warning {
        info["parse_warning"] = json!(warning);
    }
    info
}

fn write_manifest(
    dest: &Path,
    reason: &str,
    archive: &Path,
    skill_files: usize,
    cron_info: &Value,
) -> Result<(), String> {
    let mut cron_jobs = Map::new();
    let backed_up = cron_info
        .get("backed_up")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    cron_jobs.insert("backed_up".into(), json!(backed_up));
    cron_jobs.insert(
        "jobs_count".into(),
        cron_info.get("jobs_count").cloned().unwrap_or(json!(0)),
    );
    if !backed_up && let Some(reason) = cron_info.get("reason").and_then(Value::as_str) {
        cron_jobs.insert("reason".into(), json!(reason));
    }
    if let Some(warning) = cron_info.get("parse_warning").and_then(Value::as_str) {
        cron_jobs.insert("parse_warning".into(), json!(warning));
    }
    let manifest = json!({
        "id": dest.file_name().and_then(|name| name.to_str()).unwrap_or(""),
        "reason": reason,
        "created_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "archive": archive.file_name().and_then(|name| name.to_str()).unwrap_or(ARCHIVE_NAME),
        "archive_bytes": fs::metadata(archive).map(|meta| meta.len()).unwrap_or(0),
        "skill_files": skill_files,
        "cron_jobs": Value::Object(cron_jobs),
    });
    let rendered = serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?;
    fs::write(dest.join("manifest.json"), format!("{rendered}\n"))
        .map_err(|error| error.to_string())
}

fn sync_file(path: &Path) {
    if let Ok(file) = fs::File::open(path) {
        let _ = file.sync_all();
    }
}

/// Best-effort directory fsync so a completed snapshot's directory entries are durable.
fn sync_dir(path: &Path) {
    if let Ok(dir) = fs::File::open(path) {
        let _ = dir.sync_all();
    }
}

fn is_cross_device(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(17) {
        return true;
    }
    false
}

/// Remove a file, symlink, or directory tree (missing paths are a success).
fn remove_any(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Recursively copy `source` to `dest` without following symlinks. Used only as the
/// cross-device fallback for snapshot staging/restoring moves.
fn copy_tree(source: &Path, dest: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dest.join(entry.file_name()))?;
        }
        fs::set_permissions(dest, metadata.permissions())?;
        return Ok(());
    }
    if metadata.is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(source)?;
            if dest.exists() || fs::symlink_metadata(dest).is_ok() {
                let _ = remove_any(dest);
            }
            std::os::unix::fs::symlink(target, dest)?;
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "cannot copy a symlink across devices",
            ));
        }
    }
    fs::copy(source, dest)?;
    Ok(())
}

/// Move `source` to `dest`, falling back to copy-then-remove when `rename` fails because the
/// paths live on different devices (EXDEV / ERROR_NOT_SAME_DEVICE). The destination is cleaned
/// up if a fallback copy or the source removal fails, so the caller never sees a half move.
fn move_path_with(
    source: &Path,
    dest: &Path,
    rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
    cross_device: &dyn Fn(&std::io::Error) -> bool,
) -> Result<(), String> {
    match rename(source, dest) {
        Ok(()) => return Ok(()),
        Err(error) if cross_device(&error) => {}
        Err(error) => return Err(error.to_string()),
    }
    if let Some(parent) = dest.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        return Err(error.to_string());
    }
    if let Err(error) = copy_tree(source, dest) {
        let _ = remove_any(dest);
        return Err(error.to_string());
    }
    if let Err(error) = remove_any(source) {
        let _ = remove_any(dest);
        return Err(error.to_string());
    }
    Ok(())
}

fn move_path(source: &Path, dest: &Path) -> Result<(), String> {
    move_path_with(
        source,
        dest,
        &|from, to| fs::rename(from, to),
        &is_cross_device,
    )
}

pub fn snapshot_skills(profile: &Path, reason: &str) -> Option<PathBuf> {
    snapshot_skills_at(profile, reason, Utc::now(), &[])
}

/// Snapshot with an injectable clock and protected ids (tests / rollback's safety snapshot).
pub fn snapshot_skills_at(
    profile: &Path,
    reason: &str,
    now: DateTime<Utc>,
    protect_ids: &[String],
) -> Option<PathBuf> {
    if !is_enabled(profile) {
        return None;
    }
    let skills = skills_dir(profile);
    if !skills.is_dir() {
        return None;
    }
    let backups = backups_dir(profile);
    if fs::create_dir_all(&backups).is_err() {
        return None;
    }
    let base_id = utc_id(now);
    let mut snapshot_id = base_id.clone();
    let mut suffix = 1usize;
    while backups.join(&snapshot_id).exists() {
        snapshot_id = format!("{base_id}-{suffix:02}");
        suffix += 1;
    }
    let dest = backups.join(&snapshot_id);
    if fs::create_dir(&dest).is_err() {
        return None;
    }
    let archive_path = dest.join(ARCHIVE_NAME);
    let mut builder = TarBuilder::new();
    let mut skill_files = 0usize;
    let build = (|| -> Result<(), String> {
        collect_tree(&skills, "", &mut builder, &mut skill_files)?;
        let bytes = builder.finish()?;
        fs::write(&archive_path, bytes).map_err(|error| error.to_string())?;
        let cron_info = backup_cron_jobs_into(profile, &dest);
        write_manifest(&dest, reason, &archive_path, skill_files, &cron_info)?;
        Ok(())
    })();
    if build.is_err() {
        let _ = fs::remove_dir_all(&dest);
        return None;
    }
    sync_file(&archive_path);
    sync_file(&dest.join("manifest.json"));
    let cron_path = dest.join(CRON_JOBS_FILENAME);
    if cron_path.exists() {
        sync_file(&cron_path);
    }
    sync_dir(&dest);
    sync_dir(&backups);
    let mut protect: BTreeSet<String> = protect_ids.iter().cloned().collect();
    protect.insert(snapshot_id);
    prune_old(profile, get_keep(profile), &protect);
    Some(dest)
}

pub fn prune_old_snapshots(profile: &Path) -> Vec<String> {
    prune_old(profile, get_keep(profile), &BTreeSet::new())
}

fn prune_old(profile: &Path, keep: usize, protect: &BTreeSet<String>) -> Vec<String> {
    let backups = backups_dir(profile);
    let Ok(entries) = fs::read_dir(&backups) else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.path())
        .collect();
    let mut snapshot_dirs: Vec<PathBuf> = dirs
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| valid_id_re().is_match(name))
        })
        .cloned()
        .collect();
    snapshot_dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    let mut deleted = Vec::new();
    for path in snapshot_dirs.into_iter().skip(keep) {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if protect.contains(&name) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            deleted.push(name);
        }
    }
    for path in dirs {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if name.starts_with(STAGING_PREFIX) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    deleted
}

// ── List / resolve ───────────────────────────────────────────────────────────────────────────

fn read_manifest(snapshot_dir: &Path) -> Map<String, Value> {
    fs::read_to_string(snapshot_dir.join("manifest.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn is_restorable(child: &Path) -> bool {
    child.is_dir()
        && child
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| valid_id_re().is_match(name))
        && child.join(ARCHIVE_NAME).is_file()
}

fn restorable_snapshots(profile: &Path) -> Vec<PathBuf> {
    let backups = backups_dir(profile);
    let Ok(entries) = fs::read_dir(&backups) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_restorable(path))
        .collect();
    paths.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    paths
}

/// Read regular files under any of `prefixes` from the newest restorable curator snapshot.
/// Used by the audit ledger's complete-package fill so rollback of a hollow delete/archive entry
/// can still restore support files captured by the pre-curator snapshot. Best-effort: missing or
/// unreadable archives yield an empty map.
pub(crate) fn latest_backup_package_files(
    profile: &Path,
    prefixes: &[String],
) -> BTreeMap<String, Vec<u8>> {
    if prefixes.is_empty() {
        return BTreeMap::new();
    }
    let Some(snapshot) = restorable_snapshots(profile).into_iter().next() else {
        return BTreeMap::new();
    };
    let Ok(archive) = fs::read(snapshot.join(ARCHIVE_NAME)) else {
        return BTreeMap::new();
    };
    let Ok(entries) = extract_tar_gz(&archive) else {
        return BTreeMap::new();
    };
    let normalized: Vec<String> = prefixes
        .iter()
        .map(|prefix| prefix.trim().trim_matches('/').to_owned())
        .filter(|prefix| !prefix.is_empty())
        .collect();
    let mut out = BTreeMap::new();
    for entry in entries {
        if entry.dir {
            continue;
        }
        let matches = normalized.iter().any(|prefix| {
            entry.path == *prefix
                || entry
                    .path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if matches {
            out.insert(entry.path, entry.bytes);
        }
    }
    out
}

pub fn list_backups(profile: &Path) -> Vec<Value> {
    restorable_snapshots(profile)
        .into_iter()
        .map(|child| {
            let mut manifest = read_manifest(&child);
            manifest.entry("id".to_owned()).or_insert_with(|| {
                json!(
                    child
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                )
            });
            manifest
                .entry("path".to_owned())
                .or_insert_with(|| json!(child.display().to_string()));
            manifest
                .entry("archive_bytes".to_owned())
                .or_insert_with(|| {
                    json!(
                        fs::metadata(child.join(ARCHIVE_NAME))
                            .map(|meta| meta.len())
                            .unwrap_or(0)
                    )
                });
            Value::Object(manifest)
        })
        .collect()
}

pub fn resolve_backup(profile: &Path, backup_id: Option<&str>) -> Option<PathBuf> {
    match backup_id {
        Some(id) => {
            if !valid_id_re().is_match(id) {
                return None;
            }
            let target = backups_dir(profile).join(id);
            is_restorable(&target).then_some(target)
        }
        None => restorable_snapshots(profile).into_iter().next(),
    }
}

// ── Cron skill-link restore ──────────────────────────────────────────────────────────────────

fn restore_cron_skill_links(profile: &Path, snapshot_dir: &Path) -> Value {
    let backup_file = snapshot_dir.join(CRON_JOBS_FILENAME);
    if !backup_file.exists() {
        return json!({"attempted": false, "restored": [], "skipped_missing": [], "unchanged": 0,
                      "error": format!("snapshot has no {CRON_JOBS_FILENAME}")});
    }
    let backup_jobs = match fs::read_to_string(&backup_file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .and_then(|value| rows_list(&value).cloned())
    {
        Some(jobs) => jobs,
        None => {
            return json!({"attempted": false, "restored": [], "skipped_missing": [], "unchanged": 0,
                          "error": "failed to load backed-up jobs or no jobs list"});
        }
    };
    let mut backup_by_id: BTreeMap<String, (Value, Value, String)> = BTreeMap::new();
    for job in &backup_jobs {
        let Some(object) = job.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let skills = object.get("skills").cloned().unwrap_or(Value::Null);
        let skill = object.get("skill").cloned().unwrap_or(Value::Null);
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        backup_by_id.insert(id.to_owned(), (skills, skill, name));
    }
    if backup_by_id.is_empty() {
        return json!({"attempted": true, "restored": [], "skipped_missing": [], "unchanged": 0, "error": null});
    }
    let live_path = profile.join("cron").join("jobs.json");
    let mut restored = Vec::new();
    let mut skipped_missing = Vec::new();
    let mut unchanged = 0usize;
    let mut error: Option<String> = None;
    let live_ids: BTreeSet<String>;
    if live_path.is_file() {
        let _lock = FileLock::acquire(&profile.join("cron").join("jobs.json.lock")).ok();
        let parsed = fs::read_to_string(&live_path).ok().and_then(|text| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
        });
        let Some(mut document) = parsed else {
            return json!({"attempted": true, "restored": [], "skipped_missing": [], "unchanged": 0,
                          "error": "failed to load live cron jobs"});
        };
        let live_jobs: Vec<&mut Value> = match &mut document {
            Value::Object(map) => match map.get_mut("jobs") {
                Some(Value::Array(items)) => items.iter_mut().collect(),
                _ => Vec::new(),
            },
            Value::Array(items) => items.iter_mut().collect(),
            _ => Vec::new(),
        };
        let mut ids = BTreeSet::new();
        let mut changed = false;
        for live in live_jobs {
            let Some(object) = live.as_object_mut() else {
                continue;
            };
            let Some(jid) = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            ids.insert(jid.clone());
            let Some((backup_skills, backup_skill, backup_name)) = backup_by_id.get(&jid) else {
                continue;
            };
            let cur_skills = object.get("skills").cloned().unwrap_or(Value::Null);
            let cur_skill = object.get("skill").cloned().unwrap_or(Value::Null);
            if cur_skills == *backup_skills && cur_skill == *backup_skill {
                unchanged += 1;
                continue;
            }
            let mut from = Map::new();
            from.insert("skills".into(), cur_skills);
            from.insert("skill".into(), cur_skill);
            let mut to = Map::new();
            to.insert("skills".into(), backup_skills.clone());
            to.insert("skill".into(), backup_skill.clone());
            for (key, value) in [("skills", backup_skills), ("skill", backup_skill)] {
                if value.is_null() {
                    object.remove(key);
                } else {
                    object.insert(key.to_owned(), value.clone());
                }
            }
            restored.push(json!({
                "job_id": jid,
                "job_name": backup_name,
                "from": Value::Object(from),
                "to": Value::Object(to),
            }));
            changed = true;
        }
        live_ids = ids;
        if changed {
            let rendered = serde_json::to_string_pretty(&document)
                .map(|text| format!("{text}\n"))
                .unwrap_or_default();
            if !rendered.is_empty()
                && let Ok(mut temp) = tempfile::NamedTempFile::new_in(
                    live_path.parent().unwrap_or_else(|| Path::new(".")),
                )
                && temp.write_all(rendered.as_bytes()).is_ok()
                && let Err(write_error) = temp.persist(&live_path)
            {
                error = Some(format!("restore failed mid-flight: {}", write_error.error));
            }
        }
    } else {
        live_ids = BTreeSet::new();
    }
    for (jid, (_, _, name)) in &backup_by_id {
        if !live_ids.contains(jid) {
            skipped_missing.push(json!({"job_id": jid, "job_name": name}));
        }
    }
    json!({
        "attempted": true,
        "restored": restored,
        "skipped_missing": skipped_missing,
        "unchanged": unchanged,
        "error": error,
    })
}

fn cron_summary(report: &Value) -> Option<String> {
    if report.get("attempted").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if let Some(error) = report.get("error").and_then(Value::as_str) {
        return Some(format!("cron links: error — {error}"));
    }
    let restored = report
        .get("restored")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let skipped = report
        .get("skipped_missing")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let unchanged = report.get("unchanged").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut parts = Vec::new();
    if restored > 0 {
        parts.push(format!("{restored} job(s) had skill links restored"));
    }
    if skipped > 0 {
        parts.push(format!(
            "{skipped} backed-up job(s) no longer exist (skipped)"
        ));
    }
    if unchanged > 0 {
        parts.push(format!("{unchanged} already matched"));
    }
    (!parts.is_empty()).then(|| format!("cron links: {}", parts.join(", ")))
}

// ── Rollback ─────────────────────────────────────────────────────────────────────────────────

fn unique_rollback_path(backups: &Path, prefix: &str) -> PathBuf {
    let base = format!("{prefix}{}", utc_id(Utc::now()));
    let mut path = backups.join(&base);
    let mut suffix = 1usize;
    while path.exists() {
        path = backups.join(format!("{base}-{suffix}"));
        suffix += 1;
    }
    path
}

fn remove_entry(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.is_dir() && !metadata.is_symlink() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

fn unstage_entries(moved: &[(PathBuf, PathBuf)]) -> Vec<String> {
    let mut failed = Vec::new();
    for (original, staged) in moved {
        remove_entry(original);
        if move_path(staged, original).is_err() {
            failed.push(
                original
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_owned(),
            );
        }
    }
    failed
}

fn carry_excluded_entries(staged: &Path, skills: &Path) -> Vec<String> {
    fn walk(staged: &Path, skills: &Path, rel: &Path, failed: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(staged) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            let rel_path = rel.join(&name);
            let carried =
                is_excluded_component(&name) || (kind.is_dir() && is_transient_dir(&name));
            if carried {
                let dest = skills.join(&rel_path);
                let parent_ok = dest.parent().is_some_and(Path::is_dir);
                if parent_ok && !dest.exists() && move_path(&entry.path(), &dest).is_err() {
                    failed.push(rel_path.to_string_lossy().replace('\\', "/"));
                }
                continue;
            }
            if kind.is_dir() && !kind.is_symlink() {
                walk(&entry.path(), skills, &rel_path, failed);
            }
        }
    }
    let mut failed = Vec::new();
    walk(staged, skills, Path::new(""), &mut failed);
    failed
}

fn retain_staging(
    staged: &Path,
    unrestored: &[String],
    reason: &str,
) -> (bool, String, Option<PathBuf>) {
    let base = format!(
        "{UNRESTORED_PREFIX}{}",
        staged
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("staging")
            .trim_start_matches(STAGING_PREFIX)
    );
    let mut kept = staged.with_file_name(&base);
    let mut suffix = 1usize;
    while kept.exists() {
        kept = staged.with_file_name(format!("{base}-{suffix}"));
        suffix += 1;
    }
    let mut note = String::new();
    if move_path(staged, &kept).is_err() {
        note = format!(
            " (rename failed; move it before the next curator run or it will be pruned: {})",
            staged.display()
        );
        kept = staged.to_path_buf();
    }
    (
        false,
        format!(
            "{reason} - could not restore {}; staged copies kept at {}{note}",
            unrestored.join(", "),
            kept.display()
        ),
        None,
    )
}

pub fn rollback(profile: &Path, backup_id: Option<&str>) -> (bool, String, Option<PathBuf>) {
    let Some(target) = resolve_backup(profile, backup_id) else {
        return (
            false,
            format!(
                "no matching backup found{}{} (use `hermes curator rollback --list` to see available snapshots)",
                backup_id
                    .map(|id| format!(" for id '{id}'"))
                    .unwrap_or_default(),
                ""
            ),
            None,
        );
    };
    let archive_path = target.join(ARCHIVE_NAME);
    let Ok(archive) = fs::read(&archive_path) else {
        return (
            false,
            format!(
                "snapshot {} has no {ARCHIVE_NAME} — corrupted?",
                target_name(&target)
            ),
            None,
        );
    };
    let skills = skills_dir(profile);
    let backups = backups_dir(profile);
    if fs::create_dir_all(&backups).is_err() {
        return (false, "failed to create backups directory".to_owned(), None);
    }
    let target_id = target_name(&target);
    let safety = snapshot_skills_at(
        profile,
        &format!("pre-rollback to {target_id}"),
        Utc::now(),
        std::slice::from_ref(&target_id),
    );
    if safety.is_none() {
        return (
            false,
            "pre-rollback safety snapshot failed; backups may be disabled or unavailable, and current skills were not changed".to_owned(),
            None,
        );
    }
    let staged = unique_rollback_path(&backups, STAGING_PREFIX);
    if fs::create_dir_all(&staged).is_err() {
        return (false, "failed to create staging dir".to_owned(), None);
    }
    let mut moved = Vec::new();
    if skills.is_dir() {
        let entries: Vec<_> = match fs::read_dir(&skills) {
            Ok(entries) => entries.flatten().collect(),
            Err(error) => {
                let _ = fs::remove_dir_all(&staged);
                return (
                    false,
                    format!("failed to stage current skills: {error}"),
                    None,
                );
            }
        };
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_excluded_component(&name) {
                continue;
            }
            let original = entry.path();
            let staged_path = staged.join(&name);
            if let Err(error) = move_path(&original, &staged_path) {
                let unrestored = unstage_entries(&moved);
                if !unrestored.is_empty() {
                    return retain_staging(
                        &staged,
                        &unrestored,
                        &format!("failed to stage current skills: {error}"),
                    );
                }
                let _ = fs::remove_dir_all(&staged);
                return (
                    false,
                    format!("failed to stage current skills: {error}"),
                    None,
                );
            }
            moved.push((original, staged_path));
        }
    }
    // Validate + parse the snapshot before writing anything into skills/.
    let entries = match extract_tar_gz(&archive) {
        Ok(entries) => entries,
        Err(error) => {
            let unrestored = unstage_entries(&moved);
            if !unrestored.is_empty() {
                return retain_staging(
                    &staged,
                    &unrestored,
                    &format!("snapshot extract failed: {error}"),
                );
            }
            let _ = fs::remove_dir_all(&staged);
            return (
                false,
                format!("snapshot extract failed (state restored): {error}"),
                None,
            );
        }
    };
    if fs::create_dir_all(&skills).is_err() {
        let _ = unstage_entries(&moved);
        let _ = fs::remove_dir_all(&staged);
        return (false, "failed to create skills directory".to_owned(), None);
    }
    let mut write_error: Option<String> = None;
    for entry in &entries {
        let destination = skills.join(&entry.path);
        if entry.dir {
            if let Err(error) = fs::create_dir_all(&destination) {
                write_error = Some(error.to_string());
                break;
            }
            continue;
        }
        if let Some(parent) = destination.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            write_error = Some(error.to_string());
            break;
        }
        if let Err(error) = fs::write(&destination, &entry.bytes) {
            write_error = Some(error.to_string());
            break;
        }
        sync_file(&destination);
    }
    if let Some(error) = write_error {
        let keep: BTreeSet<String> = EXCLUDE_TOP_LEVEL
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        if let Ok(entries) = fs::read_dir(&skills) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !keep.contains(&name) {
                    remove_entry(&entry.path());
                }
            }
        }
        let unrestored = unstage_entries(&moved);
        if !unrestored.is_empty() {
            return retain_staging(
                &staged,
                &unrestored,
                &format!("snapshot extract failed: {error}"),
            );
        }
        let _ = fs::remove_dir_all(&staged);
        return (
            false,
            format!("snapshot extract failed (state restored): {error}"),
            None,
        );
    }
    let unrestored = carry_excluded_entries(&staged, &skills);
    if !unrestored.is_empty() {
        return retain_staging(
            &staged,
            &unrestored,
            "snapshot extracted but excluded entries were not carried over",
        );
    }
    let _ = fs::remove_dir_all(&staged);
    sync_dir(&skills);
    let cron_report = restore_cron_skill_links(profile, &target);
    let message = [
        format!("restored from snapshot {target_id}"),
        cron_summary(&cron_report).unwrap_or_default(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("; ");
    (true, message, Some(target))
}

fn target_name(target: &Path) -> String {
    target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("?")
        .to_owned()
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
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

pub fn summarize_backups(profile: &Path) -> String {
    let rows = list_backups(profile);
    if rows.is_empty() {
        return "No curator snapshots yet.".to_owned();
    }
    let header = format!(
        "{:<24}  {:<40}  {:>6}  {:>8}",
        "id", "reason", "skills", "size"
    );
    let mut lines = vec![header.clone(), "─".repeat(header.len())];
    for row in rows {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("?");
        let reason = row.get("reason").and_then(Value::as_str).unwrap_or("?");
        let reason: String = reason.chars().take(40).collect();
        let skills = row.get("skill_files").and_then(Value::as_u64).unwrap_or(0);
        let bytes = row
            .get("archive_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        lines.push(format!(
            "{id:<24}  {reason:<40}  {skills:>6}  {:>8}",
            format_bytes(bytes)
        ));
    }
    lines.join("\n")
}

pub fn read_backup_manifest(snapshot_dir: &Path) -> Value {
    Value::Object(read_manifest(snapshot_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(skills: &Path, name: &str, body: &str) {
        let dir = skills.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: t\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn snapshot_uniquifies_prunes_and_excludes_internal_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let skills = skills_dir(profile);
        fs::create_dir_all(&skills).unwrap();
        write_skill(&skills, "alpha", "v1");
        fs::write(skills.join(".usage.json"), "{}\n").unwrap();
        fs::create_dir_all(skills.join("alpha/.git")).unwrap();
        fs::write(skills.join("alpha/.git/config"), "secret\n").unwrap();
        fs::create_dir_all(skills.join("alpha/node_modules/pkg")).unwrap();
        fs::write(skills.join("alpha/node_modules/pkg/index.js"), "junk").unwrap();
        fs::create_dir_all(skills.join(".hub")).unwrap();
        fs::write(skills.join(".hub/lock.json"), "{}\n").unwrap();

        let now = DateTime::parse_from_rfc3339("2026-05-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        fs::write(
            profile.join("config.yaml"),
            "curator:\n  backup:\n    keep: 2\n",
        )
        .unwrap();
        let first = snapshot_skills_at(profile, "a", now, &[]).unwrap();
        let second = snapshot_skills_at(profile, "b", now, &[]).unwrap();
        assert_eq!(
            first.file_name().unwrap().to_str().unwrap(),
            "2026-05-01T12-00-00Z"
        );
        assert_eq!(
            second.file_name().unwrap().to_str().unwrap(),
            "2026-05-01T12-00-00Z-01"
        );
        // Archive excludes nested .git/node_modules and top-level .hub.
        let archive = fs::read(first.join(ARCHIVE_NAME)).unwrap();
        let entries = extract_tar_gz(&archive).unwrap();
        let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        assert!(paths.contains(&"alpha/SKILL.md"));
        assert!(paths.contains(&".usage.json"));
        assert!(paths.iter().all(|path| !path.contains(".git")
            && !path.contains("node_modules")
            && !path.contains(".hub")));
        let manifest = read_manifest(&first);
        assert_eq!(manifest["skill_files"], 1);
        assert_eq!(manifest["reason"], "a");

        // Retention keeps the newest two snapshots (each newly written snapshot is protected).
        let third = snapshot_skills_at(
            profile,
            "c",
            DateTime::parse_from_rfc3339("2026-05-02T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            &[],
        )
        .unwrap();
        assert!(!first.exists());
        assert!(second.exists() && third.exists());
        let fourth = snapshot_skills_at(
            profile,
            "d",
            DateTime::parse_from_rfc3339("2026-05-03T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            &[],
        )
        .unwrap();
        assert!(!second.exists());
        assert!(third.exists() && fourth.exists());
    }

    #[test]
    fn rollback_restores_tree_and_takes_undoable_safety_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let skills = skills_dir(profile);
        fs::create_dir_all(&skills).unwrap();
        write_skill(&skills, "alpha", "original");
        let snap = snapshot_skills(profile, "snapshot-of-v1").unwrap();
        let snap_id = snap.file_name().unwrap().to_str().unwrap().to_owned();
        fs::remove_dir_all(skills.join("alpha")).unwrap();
        write_skill(&skills, "beta", "new");
        let (ok, message, restored) = rollback(profile, Some(&snap_id));
        assert!(ok, "{message}");
        assert_eq!(restored, Some(snap));
        assert!(skills.join("alpha/SKILL.md").is_file());
        assert!(!skills.join("beta").exists());
        let rows = list_backups(profile);
        assert!(rows.iter().any(|row| {
            row["reason"]
                .as_str()
                .unwrap_or("")
                .contains("pre-rollback")
        }));
        assert!(
            !backups_dir(profile)
                .read_dir()
                .unwrap()
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(STAGING_PREFIX))
        );
    }

    #[test]
    fn rollback_restores_cron_skill_links_only_for_live_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let skills = skills_dir(profile);
        fs::create_dir_all(&skills).unwrap();
        write_skill(&skills, "alpha", "body");
        fs::create_dir_all(profile.join("cron")).unwrap();
        fs::write(
            profile.join("cron/jobs.json"),
            json!({"jobs": [{"id": "j1", "name": "watcher", "skills": ["alpha"], "skill": "alpha", "prompt": "keep"}]})
                .to_string(),
        )
        .unwrap();
        let snap = snapshot_skills(profile, "cron-snapshot").unwrap();
        assert!(snap.join(CRON_JOBS_FILENAME).is_file());
        fs::write(
            profile.join("cron/jobs.json"),
            json!({"jobs": [
                {"id": "j1", "name": "watcher", "skills": ["beta"], "skill": "beta", "prompt": "changed-elsewhere"},
                {"id": "j2", "name": "live-only", "skills": ["keep"]}
            ]})
            .to_string(),
        )
        .unwrap();
        let snap_id = snap.file_name().unwrap().to_str().unwrap().to_owned();
        let (ok, message, _) = rollback(profile, Some(&snap_id));
        assert!(ok, "{message}");
        let document: Value =
            serde_json::from_str(&fs::read_to_string(profile.join("cron/jobs.json")).unwrap())
                .unwrap();
        let jobs = document["jobs"].as_array().unwrap();
        assert_eq!(jobs[0]["skills"], json!(["alpha"]));
        assert_eq!(jobs[0]["skill"], "alpha");
        assert_eq!(jobs[0]["prompt"], "changed-elsewhere");
        assert_eq!(jobs[1]["skills"], json!(["keep"]));
    }

    #[test]
    fn rollback_rejects_unsafe_tar_paths_and_links() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let skills = skills_dir(profile);
        fs::create_dir_all(&skills).unwrap();
        write_skill(&skills, "alpha", "safe");
        let snap = snapshot_skills(profile, "legit").unwrap();
        let mut builder = TarBuilder::new();
        builder.add_file("../../etc/evil.md", b"evil", 0).unwrap();
        fs::write(snap.join(ARCHIVE_NAME), builder.finish().unwrap()).unwrap();
        let snap_id = snap.file_name().unwrap().to_str().unwrap().to_owned();
        let (ok, message, _) = rollback(profile, Some(&snap_id));
        assert!(!ok);
        assert!(
            message.contains("unsafe") || message.contains("refusing"),
            "{message}"
        );
        assert!(skills.join("alpha/SKILL.md").is_file());

        // Symlink member type is refused before anything is written.
        let profile2 = tempfile::tempdir().unwrap();
        let skills2 = skills_dir(profile2.path());
        fs::create_dir_all(&skills2).unwrap();
        write_skill(&skills2, "alpha", "safe");
        let snap2 = snapshot_skills(profile2.path(), "legit").unwrap();
        let mut builder = TarBuilder::new();
        builder
            .bytes
            .extend_from_slice(&tar_header("evil", 0, 0, b'2').unwrap());
        fs::write(snap2.join(ARCHIVE_NAME), builder.finish().unwrap()).unwrap();
        let snap_id2 = snap2.file_name().unwrap().to_str().unwrap().to_owned();
        let (ok, message, _) = rollback(profile2.path(), Some(&snap_id2));
        assert!(!ok);
        assert!(message.contains("refusing"), "{message}");
        assert!(!skills2.join("evil").exists());
    }

    #[test]
    fn cross_device_move_falls_back_to_copy_then_remove_and_cleans_up_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/SKILL.md"), "body\n").unwrap();
        let dest = dir.path().join("moved/source");
        let cross_fail =
            |_: &Path, _: &Path| std::io::Result::Err(std::io::Error::from_raw_os_error(18));
        let cross_device = |error: &std::io::Error| error.raw_os_error() == Some(18);
        move_path_with(&source, &dest, &cross_fail, &cross_device).unwrap();
        assert!(!source.exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("nested/SKILL.md")).unwrap(),
            "body\n"
        );

        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "data").unwrap();
        let dest_plain = dir.path().join("plain-moved.txt");
        move_path(&plain, &dest_plain).unwrap();
        assert!(!plain.exists());
        assert_eq!(std::fs::read_to_string(&dest_plain).unwrap(), "data");

        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("file.txt"), "keep").unwrap();
        let dest_blocked = dir.path().join("never");
        let denied = |_: &Path, _: &Path| {
            std::io::Result::Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "nope",
            ))
        };
        let error = move_path_with(&blocked, &dest_blocked, &denied, &is_cross_device)
            .expect_err("non cross-device rename failure is surfaced");
        assert!(error.contains("nope"), "{error}");
        assert!(blocked.join("file.txt").is_file());
        assert!(!dest_blocked.exists());
    }
}
