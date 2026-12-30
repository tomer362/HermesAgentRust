//! Per-mutation skill audit ledger + single-edit rollback.
//!
//! Ports upstream `tools/skill_ledger.py`: every successful skill mutation appends one JSONL
//! entry to `skills/.curator_ledger.jsonl` with before/after file manifests stored
//! content-addressed (sha256) under `.curator_backups/blobs/`. Telemetry is best-effort and
//! never blocks a mutation; `rollback_entry` fails closed when its safety capture or blobs fail.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use hermes_config::file_lock::FileLock;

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
const VALID_ACTORS: [&str; 3] = ["curator", "agent", "user"];
const BLOB_GC_GRACE_SECS: u64 = 3600;

thread_local! {
    static ACTOR_OVERRIDE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Bind an explicit ledger actor for the duration of `action` (upstream `set_ledger_actor`).
pub fn with_actor<T>(actor: &str, action: impl FnOnce() -> T) -> T {
    let previous = ACTOR_OVERRIDE.with(|slot| slot.replace(Some(actor.to_owned())));
    let result = action();
    ACTOR_OVERRIDE.with(|slot| {
        *slot.borrow_mut() = previous;
    });
    result
}

pub fn derive_actor() -> String {
    ACTOR_OVERRIDE.with(|slot| {
        slot.borrow()
            .as_deref()
            .filter(|actor| VALID_ACTORS.contains(actor))
            .unwrap_or("agent")
            .to_owned()
    })
}

fn process_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn skills_dir(profile: &Path) -> PathBuf {
    profile.join("skills")
}

pub fn ledger_path(profile: &Path) -> PathBuf {
    skills_dir(profile).join(".curator_ledger.jsonl")
}

pub fn blobs_dir(profile: &Path) -> PathBuf {
    profile.join(".curator_backups").join("blobs")
}

fn config(profile: &Path) -> Value {
    hermes_config::skills::read_skills_config(profile)
}

pub fn ledger_enabled(profile: &Path) -> bool {
    hermes_config::skills::ledger_enabled(&config(profile))
}

fn max_ledger_bytes(profile: &Path) -> usize {
    hermes_config::skills::ledger_max_bytes(&config(profile))
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn store_blob(profile: &Path, bytes: &[u8]) -> Result<String, String> {
    let digest = hex_encode(&Sha256::digest(bytes));
    let dir = blobs_dir(profile);
    let dest = dir.join(&digest);
    if dest.exists() {
        return Ok(digest);
    }
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let temp = dir.join(format!(".tmp-{}-{digest}", std::process::id()));
    fs::write(&temp, bytes).map_err(|error| error.to_string())?;
    fs::rename(&temp, &dest).map_err(|error| {
        let _ = fs::remove_file(&temp);
        error.to_string()
    })?;
    Ok(digest)
}

pub fn read_blob(profile: &Path, sha256: &str) -> Option<Vec<u8>> {
    if sha256.is_empty()
        || !sha256
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    {
        return None;
    }
    fs::read(blobs_dir(profile).join(sha256)).ok()
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if root.is_file() {
        out.push(root.to_path_buf());
        return Ok(());
    }
    if !root.is_dir() {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|error| error.to_string())?;
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if TRANSIENT_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push(path);
            } else if metadata.is_file() {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn normalized_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        text.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        text
    }
}

const PACKAGE_RESTORE_ACTIONS: [&str; 3] = ["delete", "archive", "purge"];
const NON_PACKAGE_TOPS: [&str; 4] = [".curator_backups", ".hub", ".archive", ".locks"];

fn relative_to_skills(profile: &Path, path: &Path) -> Option<String> {
    let skills = skills_dir(profile);
    let relative = path.strip_prefix(&skills).ok()?;
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn package_prefixes(
    profile: &Path,
    root: Option<&Path>,
    skill: Option<&str>,
    existing: &[Value],
) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    if let Some(root) = root
        && let Some(relative) = relative_to_skills(profile, root)
    {
        let top = relative.split('/').next().unwrap_or("");
        if !NON_PACKAGE_TOPS.contains(&top) {
            prefixes.push(relative);
        }
    }
    for item in existing {
        let Some(path) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let path = Path::new(path);
        if path.file_name().is_some_and(|name| name == "SKILL.md")
            && let Some(parent) = path.parent()
            && let Some(relative) = relative_to_skills(profile, parent)
        {
            prefixes.push(relative);
        }
    }
    if let Some(skill) = skill.filter(|skill| !skill.trim().is_empty()) {
        prefixes.push(skill.trim().to_owned());
        if let Some((base, suffix)) = skill.trim().rsplit_once('-')
            && suffix.len() == 14
            && suffix.chars().all(|ch| ch.is_ascii_digit())
        {
            prefixes.push(base.to_owned());
        }
    }
    let mut deduped = Vec::new();
    for prefix in prefixes {
        let prefix = prefix.trim_matches('/').to_owned();
        if !prefix.is_empty() && !deduped.contains(&prefix) {
            deduped.push(prefix);
        }
    }
    deduped
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_is_within(root: &Path, path: &Path) -> bool {
    let root = normalize_for_compare(root);
    let path = normalize_for_compare(path);
    path.starts_with(&root)
}

fn fill_snapshot_from_curator_backup(
    profile: &Path,
    root: Option<&Path>,
    existing: Vec<Value>,
    skill: Option<&str>,
) -> Vec<Value> {
    let prefixes = package_prefixes(profile, root, skill, &existing);
    if prefixes.is_empty() {
        return existing;
    }
    let extra = crate::curator_backup::latest_backup_package_files(profile, &prefixes);
    if extra.is_empty() {
        return existing;
    }
    let skills = skills_dir(profile);
    let home = profile;
    let package_names: Vec<String> = root
        .map(|root| {
            let name = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stripped = name
                .rsplit_once('-')
                .filter(|(_, suffix)| {
                    suffix.len() == 14 && suffix.chars().all(|ch| ch.is_ascii_digit())
                })
                .map(|(base, _)| base.to_owned())
                .unwrap_or_else(|| name.clone());
            vec![name, stripped]
        })
        .unwrap_or_default();
    let mut have: BTreeSet<String> = existing
        .iter()
        .filter_map(|item| relative_to_skills(profile, Path::new(item.get("path")?.as_str()?)))
        .collect();
    let mut out = existing;
    for (rel, bytes) in extra {
        let mut parts: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
        if !package_names.is_empty()
            && parts
                .first()
                .is_some_and(|first| package_names.iter().any(|name| name == first))
        {
            parts.remove(0);
        }
        if parts.is_empty()
            || parts
                .iter()
                .any(|part| *part == "." || *part == ".." || part.contains('\0'))
        {
            continue;
        }
        let destination = match root {
            Some(root) => root.join(parts.join("/")),
            None => skills.join(parts.join("/")),
        };
        if !path_is_within(&skills, &destination) || !path_is_within(home, &destination) {
            continue;
        }
        let Some(rel_key) = relative_to_skills(profile, &destination) else {
            continue;
        };
        if have.contains(&rel_key) {
            continue;
        }
        if let Ok(digest) = store_blob(profile, &bytes) {
            out.push(json!({
                "path": normalize_for_compare(&absolute(&destination)).to_string_lossy(),
                "sha256": digest,
            }));
            have.insert(rel_key);
        }
    }
    out
}

/// `{path, sha256}` for every regular file under `root`, each stored as a blob.
pub fn capture_before(
    profile: &Path,
    root: Option<&Path>,
    complete_package: bool,
    skill: Option<&str>,
) -> Option<Vec<Value>> {
    if !ledger_enabled(profile) {
        return None;
    }
    let root = root?;
    let mut files = Vec::new();
    collect_files(root, &mut files).ok()?;
    files.sort_by_key(|path| normalized_key(path));
    let mut entries = Vec::new();
    for path in files {
        let bytes = fs::read(&path).ok()?;
        let digest = store_blob(profile, &bytes).ok()?;
        entries.push(json!({
            "path": absolute(&path).to_string_lossy(),
            "sha256": digest,
        }));
    }
    if complete_package {
        entries = fill_snapshot_from_curator_backup(profile, Some(root), entries, skill);
    }
    Some(entries)
}

fn snapshot_root(profile: &Path, root: Option<&Path>) -> Vec<Value> {
    let Some(root) = root else {
        return Vec::new();
    };
    let mut files = Vec::new();
    if collect_files(root, &mut files).is_err() {
        return Vec::new();
    }
    files.sort_by_key(|path| normalized_key(path));
    let mut entries = Vec::new();
    for path in files {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(digest) = store_blob(profile, &bytes) else {
            continue;
        };
        entries.push(json!({
            "path": absolute(&path).to_string_lossy(),
            "sha256": digest,
        }));
    }
    entries
}

fn delta(before: &[Value], after: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let before_sha: std::collections::BTreeMap<String, String> = before
        .iter()
        .filter_map(|item| {
            Some((
                item.get("path")?.as_str()?.to_owned(),
                item.get("sha256")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let after_sha: std::collections::BTreeMap<String, String> = after
        .iter()
        .filter_map(|item| {
            Some((
                item.get("path")?.as_str()?.to_owned(),
                item.get("sha256")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let same: std::collections::BTreeSet<String> = before_sha
        .iter()
        .filter(|(path, sha)| after_sha.get(*path) == Some(*sha))
        .map(|(path, _)| path.clone())
        .collect();
    (
        before
            .iter()
            .filter(|item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .is_none_or(|path| !same.contains(path))
            })
            .cloned()
            .collect(),
        after
            .iter()
            .filter(|item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .is_none_or(|path| !same.contains(path))
            })
            .cloned()
            .collect(),
    )
}

fn ledger_lock(profile: &Path) -> Result<FileLock, String> {
    let dir = skills_dir(profile).join(".locks");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    FileLock::acquire(&dir.join("ledger.lock")).map_err(|error| error.to_string())
}

fn append_raw(
    profile: &Path,
    action: &str,
    skill: &str,
    before: Vec<Value>,
    after: Vec<Value>,
    evidence: Value,
    actor: Option<&str>,
) -> Option<String> {
    if !ledger_enabled(profile) {
        return None;
    }
    let (before, after) = if action == "pre-rollback" {
        (before, after)
    } else {
        delta(&before, &after)
    };
    let actor = actor
        .filter(|actor| VALID_ACTORS.contains(actor))
        .map(str::to_owned)
        .unwrap_or_else(derive_actor);
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
    let entry = json!({
        "id": id,
        "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
        "actor": actor,
        "action": action,
        "skill": skill,
        "evidence": evidence,
        "before": before,
        "after": after,
    });
    let path = ledger_path(profile);
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return None;
    }
    let _process = process_lock();
    let _file = ledger_lock(profile).ok()?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    writeln!(file, "{entry}").ok()?;
    drop(file);
    drop(_file);
    drop(_process);
    maintain_size(profile);
    Some(id)
}

/// Append one ledger row; `None` when disabled or the write failed.
pub fn append_entry(
    profile: &Path,
    action: &str,
    skill: &str,
    before: Vec<Value>,
    after: Vec<Value>,
    evidence: Option<Value>,
) -> Option<String> {
    append_entry_with_actor(profile, action, skill, before, after, evidence, None)
}

/// Append one ledger row with an explicit actor (`"user"`, `"curator"`, `"agent"`); `None`
/// falls back to the derived actor. Used by CLI purge so the audit row records user action.
pub fn append_entry_with_actor(
    profile: &Path,
    action: &str,
    skill: &str,
    before: Vec<Value>,
    after: Vec<Value>,
    evidence: Option<Value>,
    actor: Option<&str>,
) -> Option<String> {
    append_raw(
        profile,
        action,
        skill,
        before,
        after,
        evidence.unwrap_or_else(|| json!({})),
        actor,
    )
}

/// After-mutation hook: snapshot `after_root`, append the delta row. Never raises.
pub fn record_mutation(
    profile: &Path,
    action: &str,
    skill: &str,
    mut before: Vec<Value>,
    after_root: Option<&Path>,
    evidence: Option<Value>,
) -> Option<String> {
    if !ledger_enabled(profile) {
        return None;
    }
    if PACKAGE_RESTORE_ACTIONS.contains(&action) {
        let before_root = before
            .iter()
            .find_map(|item| item.get("path").and_then(Value::as_str))
            .map(Path::new)
            .and_then(|path| path.parent())
            .map(Path::to_path_buf);
        if let Some(before_root) = before_root {
            before =
                fill_snapshot_from_curator_backup(profile, Some(&before_root), before, Some(skill));
        } else if !before.is_empty() {
            before = fill_snapshot_from_curator_backup(profile, None, before, Some(skill));
        }
    }
    let after = snapshot_root(profile, after_root);
    append_raw(
        profile,
        action,
        skill,
        before,
        after,
        evidence.unwrap_or_else(|| json!({})),
        None,
    )
}

fn read_ledger(profile: &Path) -> Option<Vec<u8>> {
    let raw = fs::read(ledger_path(profile)).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let trimmed = text.trim_start_matches('\u{feff}');
    Some(trimmed.as_bytes().to_vec())
}

/// Ledger entries newest first; malformed lines are skipped.
pub fn list_entries(profile: &Path, skill: Option<&str>, limit: Option<usize>) -> Vec<Value> {
    let Some(raw) = read_ledger(profile) else {
        return Vec::new();
    };
    let mut rows: Vec<Value> = String::from_utf8_lossy(&raw)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.is_object())
        .filter(|row| {
            skill.is_none_or(|skill| row.get("skill").and_then(Value::as_str) == Some(skill))
        })
        .collect();
    rows.reverse();
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    rows
}

pub fn get_entry(profile: &Path, entry_id: &str) -> Option<Value> {
    if entry_id.is_empty() {
        return None;
    }
    list_entries(profile, None, None)
        .into_iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(entry_id))
}

fn canonicalish(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let absolute = absolute(path);
    let mut ancestor = absolute.parent().map(Path::to_path_buf);
    let mut suffix = absolute
        .file_name()
        .map(|name| vec![name.to_os_string()])
        .unwrap_or_default();
    while let Some(parent) = ancestor {
        if let Ok(mut canonical) = fs::canonicalize(&parent) {
            for part in suffix.iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        if let Some(name) = parent.file_name() {
            suffix.push(name.to_os_string());
        }
        ancestor = parent.parent().map(Path::to_path_buf);
    }
    absolute
}

fn validate_entry_paths(profile: &Path, entry: &Value) -> Option<String> {
    let home = absolute(profile);
    let canonical_home = canonicalish(profile);
    for section in ["before", "after"] {
        let Some(items) = entry.get(section).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(raw) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let path = Path::new(raw);
            let has_parent = path
                .components()
                .any(|component| matches!(component, Component::ParentDir));
            let lexical = path.is_absolute() && absolute(path).starts_with(&home);
            let resolved = canonicalish(path).starts_with(&canonical_home);
            if !path.is_absolute() || has_parent || !(lexical || resolved) {
                return Some(format!(
                    "entry references a path outside {}: {}",
                    home.display(),
                    path.display()
                ));
            }
        }
    }
    None
}

fn entry_items(entry: &Value, section: &str) -> Vec<(String, String)> {
    entry
        .get(section)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some((
                        item.get("path")?.as_str()?.to_owned(),
                        item.get("sha256")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Restore the before-state of mutation `entry_id`, fail-closed: every before-blob must exist
/// before any change, a pre-rollback safety entry captures the current state first, and only
/// paths inside the profile root are accepted.
pub fn rollback_entry(profile: &Path, entry_id: &str) -> (bool, String) {
    let Some(entry) = get_entry(profile, entry_id) else {
        return (false, format!("no ledger entry with id '{entry_id}'"));
    };
    if let Some(error) = validate_entry_paths(profile, &entry) {
        return (false, format!("refusing rollback: {error}"));
    }
    let mut before = entry_items(&entry, "before");
    let after = entry_items(&entry, "after");
    let action = entry.get("action").and_then(Value::as_str).unwrap_or("");
    if PACKAGE_RESTORE_ACTIONS.contains(&action) {
        let before_values: Vec<Value> = before
            .iter()
            .map(|(path, sha)| json!({"path": path, "sha256": sha}))
            .collect();
        let root = before.iter().find_map(|(path, _)| {
            let path = Path::new(path);
            (path.file_name().is_some_and(|name| name == "SKILL.md"))
                .then(|| path.parent().map(Path::to_path_buf))
                .flatten()
        });
        let filled = fill_snapshot_from_curator_backup(
            profile,
            root.as_deref(),
            before_values,
            entry.get("skill").and_then(Value::as_str),
        );
        before = entry_items(&json!({"before": filled}), "before");
        let mut combined = entry.clone();
        combined["before"] = json!(
            before
                .iter()
                .map(|(path, sha)| json!({"path": path, "sha256": sha}))
                .collect::<Vec<_>>()
        );
        if let Some(error) = validate_entry_paths(profile, &combined) {
            return (false, format!("refusing rollback: {error}"));
        }
    }
    for (path, sha) in &before {
        if read_blob(profile, sha).is_none() {
            return (
                false,
                format!("missing blob {sha} for {path}; rollback aborted, nothing was changed"),
            );
        }
    }
    let mut touched: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (path, _) in before.iter().chain(after.iter()) {
        touched.insert(path.clone());
    }
    let mut safety = Vec::new();
    for path in &touched {
        let file = Path::new(path);
        if file.is_file()
            && let Ok(bytes) = fs::read(file)
            && let Ok(digest) = store_blob(profile, &bytes)
        {
            safety.push(json!({"path": path, "sha256": digest}));
        }
    }
    let Some(safety_id) = append_raw(
        profile,
        "pre-rollback",
        entry.get("skill").and_then(Value::as_str).unwrap_or("?"),
        safety.clone(),
        safety.clone(),
        json!({"rollback_target": entry_id}),
        None,
    ) else {
        return (
            false,
            "pre-rollback safety capture failed (ledger disabled or unwritable); rollback aborted and current skills were not changed".to_owned(),
        );
    };
    let before_paths: std::collections::BTreeSet<String> =
        before.iter().map(|(path, _)| path.clone()).collect();
    for (path, sha) in &before {
        let Some(bytes) = read_blob(profile, sha) else {
            return (
                false,
                format!("missing blob {sha} for {path}; rollback aborted"),
            );
        };
        let target = Path::new(path);
        if let Some(parent) = target.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            return (
                false,
                format!("could not create {}: {error}", parent.display()),
            );
        }
        if let Err(error) = fs::write(target, bytes) {
            return (false, format!("could not restore {path}: {error}"));
        }
    }
    let mut removed = 0usize;
    for (path, _) in &after {
        if before_paths.contains(path) {
            continue;
        }
        let target = Path::new(path);
        if target.is_file() && fs::remove_file(target).is_ok() {
            removed += 1;
        }
    }
    let before_values: Vec<Value> = before
        .iter()
        .map(|(path, sha)| json!({"path": path, "sha256": sha}))
        .collect();
    let _ = append_raw(
        profile,
        "rollback",
        entry.get("skill").and_then(Value::as_str).unwrap_or("?"),
        safety,
        before_values,
        json!({
            "rollback_target": entry_id,
            "restored": before.len(),
            "removed": removed,
        }),
        None,
    );
    (
        true,
        format!(
            "rolled back entry {entry_id} ({} on '{}'): {} file(s) restored, {removed} removed. Safety entry {safety_id} captured the pre-rollback state.",
            entry.get("action").and_then(Value::as_str).unwrap_or("?"),
            entry.get("skill").and_then(Value::as_str).unwrap_or("?"),
            before.len()
        ),
    )
}

fn rewrite_ledger(profile: &Path, lines: &[String]) -> Result<Vec<u8>, String> {
    let path = ledger_path(profile);
    let data = if lines.is_empty() {
        Vec::new()
    } else {
        format!("{}\n", lines.join("\n")).into_bytes()
    };
    let temp = path.with_extension("jsonl.tmp");
    fs::write(&temp, &data).map_err(|error| error.to_string())?;
    fs::rename(&temp, &path).map_err(|error| error.to_string())?;
    Ok(data)
}

/// Rewrite the ledger dropping unchanged paths from every entry; returns
/// `(entries, bytes_before, bytes_after)`. Malformed lines are preserved verbatim.
pub fn compact_ledger(profile: &Path) -> (usize, usize, usize) {
    let _process = process_lock();
    let _file = ledger_lock(profile).ok();
    let Some(raw) = read_ledger(profile) else {
        return (0, 0, 0);
    };
    let text = String::from_utf8_lossy(&raw).into_owned();
    let mut out = Vec::new();
    let mut kept = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(mut row)) = serde_json::from_str::<Value>(line) else {
            out.push(line.to_owned());
            kept += 1;
            continue;
        };
        if row.get("action").and_then(Value::as_str) != Some("pre-rollback") {
            let before = row
                .get("before")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let after = row
                .get("after")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let (before, after) = delta(&before, &after);
            row.insert("before".into(), Value::Array(before));
            row.insert("after".into(), Value::Array(after));
        }
        out.push(Value::Object(row).to_string());
        kept += 1;
    }
    let candidate = if out.is_empty() {
        Vec::new()
    } else {
        format!("{}\n", out.join("\n")).into_bytes()
    };
    if candidate == raw {
        return (kept, raw.len(), raw.len());
    }
    let size_after = candidate.len();
    if rewrite_ledger(profile, &out).is_err() {
        return (kept, raw.len(), raw.len());
    }
    (kept, raw.len(), size_after)
}

fn trim_oldest(profile: &Path, max_bytes: usize) -> usize {
    let Some(raw) = read_ledger(profile) else {
        return 0;
    };
    let mut lines: Vec<String> = String::from_utf8_lossy(&raw)
        .split('\n')
        .map(str::to_owned)
        .collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let mut kept: Vec<String> = Vec::new();
    let mut size = 0usize;
    for line in lines.iter().rev() {
        let addition = line.len() + 1;
        if !kept.is_empty() && size + addition > max_bytes {
            break;
        }
        kept.push(line.clone());
        size += addition;
    }
    kept.reverse();
    let dropped = lines.len() - kept.len();
    if dropped == 0 {
        return 0;
    }
    let _ = rewrite_ledger(profile, &kept);
    dropped
}

/// Keep the ledger bounded: once it crosses `skills.ledger_max_bytes`, compact and trim the
/// oldest entries to a low-water mark; only then garbage-collect unreferenced blobs.
pub fn maintain_size(profile: &Path) -> (usize, usize) {
    let max = max_ledger_bytes(profile);
    if max == 0 {
        return (0, 0);
    }
    let Ok(metadata) = fs::metadata(ledger_path(profile)) else {
        return (0, 0);
    };
    if metadata.len() <= max as u64 {
        return (0, 0);
    }
    let (_, _, after_size) = compact_ledger(profile);
    let low_water = (max as f64 * 0.8) as usize;
    let dropped = if after_size > low_water {
        trim_oldest(profile, low_water)
    } else {
        0
    };
    if dropped > 0 {
        gc_blobs(profile)
    } else {
        (0, 0)
    }
}

fn entry_referenced_shas(profile: &Path) -> Option<std::collections::BTreeSet<String>> {
    let raw = read_ledger(profile)?;
    let mut referenced = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&raw).lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        for section in ["before", "after"] {
            if let Some(items) = row.get(section).and_then(Value::as_array) {
                for item in items {
                    if let Some(sha) = item.get("sha256").and_then(Value::as_str) {
                        referenced.insert(sha.to_owned());
                    }
                }
            }
        }
    }
    Some(referenced)
}

/// Delete blobs no ledger entry references. Malformed/unreadable ledgers abort the sweep;
/// blobs newer than a one-hour grace period are kept for in-flight captures.
pub fn gc_blobs(profile: &Path) -> (usize, usize) {
    let dir = blobs_dir(profile);
    if !dir.is_dir() {
        return (0, 0);
    }
    let Some(referenced) = entry_referenced_shas(profile) else {
        return (0, 0);
    };
    let now = SystemTime::now();
    let mut deleted = 0usize;
    let mut freed = 0usize;
    let Ok(entries) = fs::read_dir(&dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if referenced.contains(&name) {
            continue;
        }
        if metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age < Duration::from_secs(BLOB_GC_GRACE_SECS))
        {
            continue;
        }
        let size = metadata.len() as usize;
        if fs::remove_file(&path).is_ok() {
            deleted += 1;
            freed += size;
        }
    }
    (deleted, freed)
}

/// Current wall-clock helper for CLI/summary code.
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(profile: &Path, name: &str, body: &str) -> PathBuf {
        let dir = skills_dir(profile).join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Demo.\n---\n{body}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn delta_drops_unchanged_paths_and_entry_round_trips() {
        let before = vec![
            json!({"path": "/p/a", "sha256": "1"}),
            json!({"path": "/p/b", "sha256": "2"}),
        ];
        let after = vec![
            json!({"path": "/p/a", "sha256": "1"}),
            json!({"path": "/p/b", "sha256": "3"}),
        ];
        let (b, a) = delta(&before, &after);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0]["path"], "/p/b");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0]["sha256"], "3");

        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let skill = seed(profile, "demo", "Original body.");
        let captured = capture_before(profile, Some(&skill), false, Some("demo")).unwrap();
        assert_eq!(captured.len(), 1);
        let id = record_mutation(profile, "patch", "demo", captured, Some(&skill), None).unwrap();
        let rows = list_entries(profile, Some("demo"), None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], id);
        assert_eq!(rows[0]["actor"], "agent");
        assert!(rows[0]["before"].as_array().unwrap().is_empty());
        assert!(rows[0]["after"].as_array().unwrap().is_empty());
    }

    #[test]
    fn rollback_restores_before_state_and_records_safety_entry() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let skill = seed(profile, "demo", "Original body.");
        let original = fs::read(skill.join("SKILL.md")).unwrap();
        let captured = capture_before(profile, Some(&skill), false, Some("demo")).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo.\n---\nUpdated body.\n",
        )
        .unwrap();
        let id = record_mutation(profile, "patch", "demo", captured, Some(&skill), None).unwrap();
        let (ok, msg) = rollback_entry(profile, &id);
        assert!(ok, "{msg}");
        assert_eq!(fs::read(skill.join("SKILL.md")).unwrap(), original);
        let rows = list_entries(profile, Some("demo"), None);
        assert!(rows.iter().any(|row| row["action"] == "pre-rollback"));
        assert!(rows.iter().any(|row| row["action"] == "rollback"));
    }

    #[test]
    fn rollback_refuses_outside_paths_and_missing_blobs_before_changes() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let seed_dir = skills_dir(profile).join("demo");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::write(seed_dir.join("SKILL.md"), "current").unwrap();
        let id = append_entry(
            profile,
            "patch",
            "demo",
            vec![json!({"path": "/etc/passwd", "sha256": "0".repeat(64)})],
            vec![],
            None,
        )
        .unwrap();
        let (ok, msg) = rollback_entry(profile, &id);
        assert!(!ok);
        assert!(msg.contains("outside"));
        let id = append_entry(
            profile,
            "patch",
            "demo",
            vec![json!({"path": seed_dir.join("SKILL.md").to_string_lossy(), "sha256": "a".repeat(64)})],
            vec![],
            None,
        )
        .unwrap();
        let current = fs::read(seed_dir.join("SKILL.md")).unwrap();
        let (ok, msg) = rollback_entry(profile, &id);
        assert!(!ok);
        assert!(msg.contains("missing blob"));
        assert_eq!(fs::read(seed_dir.join("SKILL.md")).unwrap(), current);
    }

    #[test]
    fn ledger_disabled_and_actor_override() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        fs::write(profile.join("config.yaml"), "skills:\n  ledger: false\n").unwrap();
        let skill = seed(profile, "demo", "Body.");
        assert!(capture_before(profile, Some(&skill), false, None).is_none());
        assert!(append_entry(profile, "patch", "demo", vec![], vec![], None).is_none());
        fs::write(profile.join("config.yaml"), "skills:\n  ledger: true\n").unwrap();
        with_actor("user", || {
            let id = append_entry(profile, "archive", "demo", vec![], vec![], None).unwrap();
            let row = get_entry(profile, &id).unwrap();
            assert_eq!(row["actor"], "user");
        });
    }

    #[test]
    fn compact_and_trim_bound_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let seed_dir = skills_dir(profile).join("demo");
        fs::create_dir_all(&seed_dir).unwrap();
        let file = seed_dir.join("SKILL.md");
        fs::write(&file, "same").unwrap();
        let same = vec![
            json!({"path": file.to_string_lossy(), "sha256": hex_encode(&Sha256::digest(b"same"))}),
        ];
        append_entry(profile, "patch", "demo", same.clone(), same, None).unwrap();
        let (entries, before, after) = compact_ledger(profile);
        assert_eq!(entries, 1);
        assert!(after <= before);
        let rows = list_entries(profile, None, None);
        assert!(rows[0]["before"].as_array().unwrap().is_empty());
        for index in 0..5 {
            let path = seed_dir.join(format!("SKILL.md.{index}"));
            fs::write(&path, format!("body {index}")).unwrap();
            append_entry(
                profile,
                "patch",
                "demo",
                vec![json!({"path": path.to_string_lossy(), "sha256": hex_encode(&Sha256::digest(format!("body {index}").as_bytes()))})],
                vec![],
                None,
            )
            .unwrap();
        }
        fs::write(
            profile.join("config.yaml"),
            "skills:\n  ledger_max_bytes: 700\n",
        )
        .unwrap();
        let _ = maintain_size(profile);
        let lines = fs::read_to_string(ledger_path(profile))
            .unwrap()
            .lines()
            .count();
        assert!(lines > 0 && lines < 6, "{lines}");
        assert!(
            list_entries(profile, None, None)
                .iter()
                .any(|row| row["action"] == "patch")
        );
    }

    #[test]
    fn complete_package_fill_restores_support_files_from_curator_backup() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let skill = seed(profile, "demo", "Original body.");
        fs::create_dir_all(skill.join("references")).unwrap();
        fs::write(skill.join("references/notes.md"), "notes\n").unwrap();
        assert!(crate::curator_backup::snapshot_skills(profile, "pre-ledger").is_some());
        fs::remove_file(skill.join("references/notes.md")).unwrap();

        // Complete-package before capture unions the missing support file back in from the
        // newest curator snapshot, even though it is gone from disk.
        let captured = capture_before(profile, Some(&skill), true, Some("demo")).unwrap();
        let paths: Vec<&str> = captured
            .iter()
            .filter_map(|item| item["path"].as_str())
            .collect();
        assert!(
            paths.iter().any(|path| path.ends_with("SKILL.md")),
            "{paths:?}"
        );
        assert!(
            paths
                .iter()
                .any(|path| path.replace('\\', "/").ends_with("references/notes.md")),
            "{paths:?}"
        );

        // A historical hollow archive entry (SKILL.md only) is filled from the backup before
        // rollback, so the support file is restored too.
        let hollow = capture_before(profile, Some(&skill), false, None).unwrap();
        assert_eq!(hollow.len(), 1);
        let entry_id = append_entry(profile, "archive", "demo", hollow, vec![], None).unwrap();
        fs::remove_dir_all(&skill).unwrap();
        assert!(!skill.exists());
        let (ok, message) = rollback_entry(profile, &entry_id);
        assert!(ok, "{message}");
        assert!(skill.join("SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(skill.join("references/notes.md")).unwrap(),
            "notes\n"
        );
    }
}
