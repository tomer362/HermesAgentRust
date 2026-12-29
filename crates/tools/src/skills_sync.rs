//! Manifest-based seeding and updating of bundled skills.
//!
//! Ports the deterministic core of upstream `tools/skills_sync.py`: copy bundled skills into
//! `skills/`, track each origin hash in `.bundled_manifest` (`name:hash` lines), update only
//! when the user copy still matches its origin hash, skip user-modified copies, honor
//! `.no-bundled-skills`, `.curator_suppressed` and `skills.external_dirs`, and provide reset /
//! list-modified / diff helpers for the CLI.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub mod ops;
pub mod optional;

pub(crate) const TRANSIENT_DIRS: &[&str] = &[
    ".git",
    ".hub",
    ".archive",
    ".locks",
    ".curator_backups",
    ".venv",
    "venv",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];
const ESSENTIAL_SKILLS: &[&str] = &["hermes-agent"];

pub fn manifest_path(profile: &Path) -> PathBuf {
    profile.join("skills").join(".bundled_manifest")
}

pub fn read_manifest(profile: &Path) -> BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(manifest_path(profile)) else {
        return BTreeMap::new();
    };
    let mut manifest = BTreeMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once(':') {
            Some((name, hash)) => {
                manifest.insert(name.trim().to_owned(), hash.trim().to_owned());
            }
            None => {
                manifest.insert(line.to_owned(), String::new());
            }
        }
    }
    manifest
}

pub fn write_manifest(profile: &Path, manifest: &BTreeMap<String, String>) -> Result<(), String> {
    let path = manifest_path(profile);
    let Some(parent) = path.parent() else {
        return Err("manifest has no parent directory".to_owned());
    };
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut text = String::new();
    for (name, hash) in manifest {
        text.push_str(name);
        text.push(':');
        text.push_str(hash);
        text.push('\n');
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    use std::io::Write;
    temp.write_all(text.as_bytes())
        .map_err(|error| error.to_string())?;
    temp.persist(&path)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Deterministic digest of a skill package's relative paths + file bytes, skipping transient
/// runtime/cache directories.
pub fn dir_hash(directory: &Path) -> String {
    let mut files = Vec::new();
    let mut stack = vec![(directory.to_path_buf(), String::new())];
    while let Some((current, prefix)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if !TRANSIENT_DIRS.contains(&name.as_str()) {
                    stack.push((path, rel));
                }
            } else if metadata.is_file() {
                files.push((rel, path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (rel, path) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        if let Ok(bytes) = fs::read(&path) {
            hasher.update(bytes);
        }
    }
    hex(&hasher.finalize())
}

pub(crate) fn copy_dir(src: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|error| error.to_string())?;
    for entry in fs::read_dir(src)
        .map_err(|error| error.to_string())?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
        if metadata.is_symlink() {
            return Err(format!(
                "bundled skill contains a symlink: {}",
                path.display()
            ));
        }
        let target = dest.join(&name);
        if metadata.is_dir() {
            if !TRANSIENT_DIRS.contains(&name.as_str()) {
                copy_dir(&path, &target)?;
            }
        } else if metadata.is_file() {
            fs::copy(&path, &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn replace_dir(src: &Path, dest: &Path) -> Result<(), String> {
    let backup = dest.with_extension("bak");
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    if dest.exists() {
        fs::rename(dest, &backup).map_err(|error| error.to_string())?;
    }
    if let Err(error) = copy_dir(src, dest) {
        let _ = fs::remove_dir_all(dest);
        if backup.exists() {
            let _ = fs::rename(&backup, dest);
        }
        return Err(error);
    }
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

pub(crate) fn frontmatter_name(skill_md: &Path) -> Option<String> {
    let bytes = fs::read(skill_md).ok()?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let line = line.trim();
        if line == "---" {
            break;
        }
        if let Some(rest) = line.strip_prefix("name:") {
            let value = rest.trim().trim_matches(['\'', '"']);
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

pub(crate) fn discover_bundled(bundled_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    if !bundled_dir.is_dir() {
        return found;
    }
    let mut stack = vec![(bundled_dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        if skill_md.is_file() {
            let fallback = dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("skill")
                .to_owned();
            let name = frontmatter_name(&skill_md).unwrap_or(fallback);
            found.push((name, dir));
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            let name = entry.file_name().to_string_lossy().into_owned();
            if TRANSIENT_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && !kind.is_symlink() {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

pub(crate) fn suppressed_names(profile: &Path) -> BTreeSet<String> {
    let path = profile.join("skills").join(".curator_suppressed");
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn external_names(profile: &Path) -> BTreeSet<String> {
    let config = hermes_config::skills::read_skills_config(profile);
    let mut names = BTreeSet::new();
    for root in hermes_config::skills::external_dirs(profile, &config) {
        for (name, dir) in discover_bundled(&root) {
            names.insert(name);
            if let Some(dir_name) = dir.file_name().and_then(|name| name.to_str()) {
                names.insert(dir_name.to_owned());
            }
        }
    }
    names
}

/// Whether an external root provides a skill by this name (directory or frontmatter).
pub fn is_external_skill_name(profile: &Path, name: &str) -> bool {
    external_names(profile).contains(name)
}

fn seed_category_descriptions(
    profile: &Path,
    bundled_dir: &Path,
    essential_only: bool,
    bundled: &[(String, PathBuf)],
) {
    let skills_dir = profile.join("skills");
    let mut allowed_parents = BTreeSet::new();
    if essential_only {
        for (_, source) in bundled {
            if let Ok(relative) = source.strip_prefix(bundled_dir) {
                if let Some(parent) = relative.parent() {
                    allowed_parents.insert(parent.to_path_buf());
                }
            }
        }
    }
    let mut stack = vec![bundled_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if !TRANSIENT_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if metadata.is_file() && name == "DESCRIPTION.md" {
                let Ok(relative) = path.strip_prefix(bundled_dir) else {
                    continue;
                };
                if essential_only
                    && !relative
                        .parent()
                        .is_some_and(|parent| allowed_parents.contains(parent))
                {
                    continue;
                }
                let dest = skills_dir.join(relative);
                if dest.exists() {
                    continue;
                }
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::copy(&path, &dest);
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SyncSummary {
    pub copied: Vec<String>,
    pub updated: Vec<String>,
    pub skipped: usize,
    pub user_modified: Vec<String>,
    pub suppressed: Vec<String>,
    pub shadowed_by_external: Vec<String>,
    pub relocated: Vec<String>,
    pub cleaned: Vec<String>,
    pub total_bundled: usize,
    pub opted_out: bool,
}

/// Hub lock install paths (POSIX relative under `skills/`): owned by the hub and never relocated
/// or renamed by bundled sync.
fn hub_install_paths(profile: &Path) -> BTreeSet<String> {
    let path = profile.join("skills").join(".hub").join("lock.json");
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return BTreeSet::new();
    };
    parsed
        .get("installed")
        .and_then(Value::as_object)
        .map(|installed| {
            installed
                .values()
                .filter_map(|entry| entry.get("install_path").and_then(Value::as_str))
                .map(|path| path.trim_matches('/').to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// A pristine copy of a renamed/recategorized bundled skill still sitting at its old path.
/// Matches the manifest origin hash, skips hub-owned paths and user-modified copies, and returns
/// `(old_path, new_dest)` when a unique candidate exists.
fn find_relocatable_copy(
    profile: &Path,
    skills_dir: &Path,
    name: &str,
    dest: &Path,
    origin_hash: &str,
) -> Option<PathBuf> {
    let hub_paths = hub_install_paths(profile);
    let mut candidates = Vec::new();
    for (found_name, dir) in discover_bundled(skills_dir) {
        if found_name != name || dir == dest {
            continue;
        }
        let Ok(rel) = dir.strip_prefix(skills_dir) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if hub_paths.contains(&rel) {
            continue;
        }
        if dir_hash(&dir) == origin_hash {
            candidates.push(dir);
        }
    }
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

/// Sync bundled skills into the profile's `skills/` tree using `.bundled_manifest`.
/// Opted-out profiles (`.no-bundled-skills`) seed only essential skills.
pub fn sync_skills(profile: &Path, bundled_dir: &Path, quiet: bool) -> Result<SyncSummary, String> {
    let opted_out = profile.join(".no-bundled-skills").exists();
    let mut summary = SyncSummary {
        opted_out,
        ..SyncSummary::default()
    };
    if !bundled_dir.is_dir() {
        return Ok(summary);
    }
    let skills_dir = profile.join("skills");
    fs::create_dir_all(&skills_dir).map_err(|error| error.to_string())?;
    let mut bundled = discover_bundled(bundled_dir);
    if opted_out {
        bundled.retain(|(name, _)| ESSENTIAL_SKILLS.contains(&name.as_str()));
    }
    summary.total_bundled = bundled.len();
    let mut manifest = read_manifest(profile);
    let suppressed = suppressed_names(profile);
    let external = external_names(profile);
    for (name, source) in &bundled {
        if suppressed.contains(name) && !ESSENTIAL_SKILLS.contains(&name.as_str()) {
            summary.suppressed.push(name.clone());
            continue;
        }
        let Ok(relative) = source.strip_prefix(bundled_dir) else {
            continue;
        };
        let dest = skills_dir.join(relative);
        let source_hash = dir_hash(source);
        if !dest.exists() {
            // Recover an interrupted update's orphaned `.bak` copy before treating the skill
            // as user-deleted.
            let orphan = dest.with_extension("bak");
            if orphan.exists() {
                let _ = fs::rename(&orphan, &dest);
            }
        }
        if external.contains(name) {
            summary.shadowed_by_external.push(name.clone());
            summary.skipped += 1;
            if dest.exists() && dir_hash(&dest) == source_hash {
                let _ = fs::remove_dir_all(&dest);
                manifest.remove(name);
            }
            continue;
        }
        match manifest.get(name) {
            None => {
                if dest.exists() {
                    summary.skipped += 1;
                    if dir_hash(&dest) == source_hash {
                        manifest.insert(name.clone(), source_hash);
                    } else if !quiet {
                        println!(
                            "  ⚠ {name}: bundled version shipped but you already have a local skill by this name — yours was kept. Run `hermes skills reset {name}` to replace it with the bundled version."
                        );
                    }
                } else if let Err(error) = copy_dir(source, &dest) {
                    if !quiet {
                        println!("  ! Failed to copy {name}: {error}");
                    }
                } else {
                    manifest.insert(name.clone(), source_hash);
                    summary.copied.push(name.clone());
                    if !quiet {
                        println!("  + {name}");
                    }
                }
            }
            Some(origin) => {
                if origin.is_empty() {
                    if !dest.exists() {
                        summary.skipped += 1;
                        continue;
                    }
                    manifest.insert(name.clone(), dir_hash(&dest));
                    summary.skipped += 1;
                    continue;
                }
                if !dest.exists() {
                    let Some(old_copy) =
                        find_relocatable_copy(profile, &skills_dir, name, &dest, origin)
                    else {
                        summary.skipped += 1;
                        continue;
                    };
                    if let Some(parent) = dest.parent()
                        && let Err(error) = fs::create_dir_all(parent)
                    {
                        if !quiet {
                            println!("  ! Failed to relocate {name}: {error}");
                        }
                        summary.skipped += 1;
                        continue;
                    }
                    if let Err(error) = fs::rename(&old_copy, &dest) {
                        if !quiet {
                            println!("  ! Failed to relocate {name}: {error}");
                        }
                        summary.skipped += 1;
                        continue;
                    }
                    summary.relocated.push(name.clone());
                }
                if *origin == source_hash {
                    summary.skipped += 1;
                    continue;
                }
                if dir_hash(&dest) != *origin {
                    summary.user_modified.push(name.clone());
                    if !quiet {
                        println!("  ~ {name} (user-modified, skipping)");
                    }
                    continue;
                }
                if let Err(error) = replace_dir(source, &dest) {
                    if !quiet {
                        println!("  ! Failed to update {name}: {error}");
                    }
                    continue;
                }
                manifest.insert(name.clone(), source_hash);
                summary.updated.push(name.clone());
                if !quiet {
                    println!("  ↑ {name} (updated)");
                }
            }
        }
    }
    if !opted_out {
        let bundled_names: BTreeSet<&str> = bundled.iter().map(|(name, _)| name.as_str()).collect();
        let removed: Vec<String> = manifest
            .keys()
            .filter(|name| !bundled_names.contains(name.as_str()))
            .cloned()
            .collect();
        let active_names: BTreeSet<String> = discover_bundled(&skills_dir)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let archived_names: BTreeSet<String> = fs::read_dir(skills_dir.join(".archive"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
                    .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        for name in removed {
            if !active_names.contains(&name) && !archived_names.contains(&name) {
                manifest.remove(&name);
                summary.cleaned.push(name);
            }
        }
    }
    seed_category_descriptions(profile, bundled_dir, opted_out, &bundled);
    write_manifest(profile, &manifest)?;
    Ok(summary)
}

/// Bundled skills whose local copy differs from the manifest origin hash.
pub fn list_user_modified(profile: &Path, bundled_dir: &Path) -> Vec<Value> {
    let manifest = read_manifest(profile);
    let skills_dir = profile.join("skills");
    let mut rows = Vec::new();
    for (name, source) in discover_bundled(bundled_dir) {
        let Some(origin) = manifest.get(&name).filter(|hash| !hash.is_empty()) else {
            continue;
        };
        let Ok(relative) = source.strip_prefix(bundled_dir) else {
            continue;
        };
        let dest = skills_dir.join(relative);
        if dest.exists() && dir_hash(&dest) != *origin {
            rows.push(json!({"name": name, "dest": dest, "bundled_src": source}));
        }
    }
    rows.sort_by_key(|row| {
        row.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    });
    rows
}

/// Clear a bundled skill's manifest entry; `restore` also deletes the user's copy first so the
/// follow-up sync re-copies stock. Returns `(ok, action, message)`.
pub fn reset_bundled_skill(
    profile: &Path,
    bundled_dir: &Path,
    name: &str,
    restore: bool,
) -> (bool, String, String) {
    let mut manifest = read_manifest(profile);
    let bundled: BTreeMap<String, PathBuf> = discover_bundled(bundled_dir).into_iter().collect();
    let in_manifest = manifest.contains_key(name);
    let is_bundled = bundled.contains_key(name);
    if !in_manifest && !is_bundled {
        return (
            false,
            "not_in_manifest".to_owned(),
            format!(
                "'{name}' is not a tracked bundled skill. Nothing to reset. (Hub-installed skills use `hermes skills uninstall`.)"
            ),
        );
    }
    if restore {
        let Some(source) = bundled.get(name) else {
            return (
                false,
                "bundled_missing".to_owned(),
                format!(
                    "'{name}' has no bundled source — manifest entry preserved but cannot restore from bundled (skill was removed upstream)."
                ),
            );
        };
        if let Ok(relative) = source.strip_prefix(bundled_dir) {
            let dest = profile.join("skills").join(relative);
            if dest.exists()
                && let Err(error) = fs::remove_dir_all(&dest)
            {
                return (
                    false,
                    "not_reset".to_owned(),
                    format!(
                        "Could not delete user copy at {}: {error}. Manifest entry preserved — nothing was changed.",
                        dest.display()
                    ),
                );
            }
        }
    }
    manifest.remove(name);
    let _ = write_manifest(profile, &manifest);
    let _ = sync_skills(profile, bundled_dir, true);
    if restore {
        (
            true,
            "restored".to_owned(),
            format!("Restored '{name}' from bundled source."),
        )
    } else {
        (
            true,
            "manifest_cleared".to_owned(),
            format!(
                "Cleared manifest entry for '{name}'. Future `hermes update` runs will re-baseline against your current copy and accept upstream changes."
            ),
        )
    }
}

/// Unified diff between the user's copy of a bundled skill and the stock version.
pub fn diff_bundled_skill(profile: &Path, bundled_dir: &Path, name: &str) -> Value {
    let bundled: BTreeMap<String, PathBuf> = discover_bundled(bundled_dir).into_iter().collect();
    let Some(source) = bundled.get(name) else {
        return json!({
            "ok": false,
            "name": name,
            "message": format!("'{name}' is not a tracked bundled skill (no stock version to diff against). Hub-installed skills use `hermes skills inspect`."),
            "diffs": [],
        });
    };
    let Ok(relative) = source.strip_prefix(bundled_dir) else {
        return json!({"ok": false, "name": name, "message": "invalid bundled path", "diffs": []});
    };
    let dest = profile.join("skills").join(relative);
    if !dest.exists() {
        return json!({
            "ok": false,
            "name": name,
            "message": format!("No local copy of '{name}' found at {}.", dest.display()),
            "diffs": [],
        });
    }
    let mut diffs = Vec::new();
    let mut stock_files = BTreeMap::new();
    let mut user_files = BTreeMap::new();
    collect_text_files(source, source, &mut stock_files);
    collect_text_files(&dest, &dest, &mut user_files);
    let keys: BTreeSet<String> = stock_files
        .keys()
        .chain(user_files.keys())
        .cloned()
        .collect();
    for rel in keys {
        match (stock_files.get(&rel), user_files.get(&rel)) {
            (None, Some(_)) => {
                diffs.push(json!({"path": rel, "status": "added", "diff": format!("+ only in your copy: {rel}")}));
            }
            (Some(_), None) => {
                diffs.push(json!({"path": rel, "status": "removed", "diff": format!("- only in bundled: {rel}")}));
            }
            (Some(stock), Some(user)) if stock != user => {
                if stock.is_none() || user.is_none() {
                    diffs.push(
                        json!({"path": rel, "status": "binary", "diff": "binary file differs"}),
                    );
                } else {
                    let diff = similar::TextDiff::from_lines(
                        stock.as_deref().unwrap_or(""),
                        user.as_deref().unwrap_or(""),
                    )
                    .unified_diff()
                    .header(&format!("bundled/{rel}"), &format!("local/{rel}"))
                    .to_string();
                    diffs.push(json!({"path": rel, "status": "modified", "diff": diff}));
                }
            }
            _ => {}
        }
    }
    json!({"ok": true, "name": name, "modified": !diffs.is_empty(), "diffs": diffs})
}

fn collect_text_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<String>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            if !TRANSIENT_DIRS.contains(&name.as_str()) {
                collect_text_files(root, &path, out);
            }
        } else if metadata.is_file() {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let rel = relative.to_string_lossy().replace('\\', "/");
            let bytes = fs::read(&path).unwrap_or_default();
            let text = if bytes.contains(&0) {
                None
            } else {
                String::from_utf8(bytes).ok()
            };
            out.insert(rel, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_skill(dir: &Path, name: &str, body: &str) -> PathBuf {
        let skill = dir.join(format!("cat/{name}"));
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Demo bundled skill.\n---\n{body}\n"),
        )
        .unwrap();
        skill
    }

    fn profile_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn sync_copies_new_updates_pristine_and_skips_user_modified() {
        let bundled = tempfile::tempdir().unwrap();
        let profile = profile_dir();
        let source = source_skill(bundled.path(), "demo", "Original.");
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.copied, ["demo"]);
        let dest = profile.path().join("skills/cat/demo/SKILL.md");
        assert!(dest.is_file());
        assert!(read_manifest(profile.path())["demo"].len() == 64);
        // Unchanged sync skips.
        let again = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(again.skipped, 1);
        // User edit -> skipped and reported.
        fs::write(
            &dest,
            "---\nname: demo\ndescription: Edited.\n---\nEdited.\n",
        )
        .unwrap();
        fs::write(
            source.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo bundled skill.\n---\nNew stock.\n",
        )
        .unwrap();
        let modified = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(modified.user_modified, ["demo"]);
        assert!(fs::read_to_string(&dest).unwrap().contains("Edited."));
        assert_eq!(list_user_modified(profile.path(), bundled.path()).len(), 1);
        let diff = diff_bundled_skill(profile.path(), bundled.path(), "demo");
        assert_eq!(diff["ok"], true);
        assert_eq!(diff["modified"], true);
        // Reset with restore copies stock and clears user-modified state.
        let (ok, action, _) = reset_bundled_skill(profile.path(), bundled.path(), "demo", true);
        assert!(ok);
        assert_eq!(action, "restored");
        assert!(fs::read_to_string(&dest).unwrap().contains("New stock."));
        assert!(list_user_modified(profile.path(), bundled.path()).is_empty());
    }

    #[test]
    fn sync_respects_opt_out_suppression_external_and_cleans_manifest() {
        let bundled = tempfile::tempdir().unwrap();
        let profile = profile_dir();
        source_skill(bundled.path(), "demo", "Body.");
        source_skill(bundled.path(), "pruned", "Body.");
        source_skill(bundled.path(), "ext", "Body.");
        let external = profile.path().join("vault");
        fs::create_dir_all(external.join("ext")).unwrap();
        fs::write(
            external.join("ext/SKILL.md"),
            "---\nname: ext\ndescription: external\n---\nbody\n",
        )
        .unwrap();
        fs::write(
            profile.path().join("config.yaml"),
            format!("skills:\n  external_dirs:\n    - {}\n", external.display()),
        )
        .unwrap();
        fs::create_dir_all(profile.path().join("skills")).unwrap();
        fs::write(
            profile.path().join("skills/.curator_suppressed"),
            "pruned\n",
        )
        .unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.copied, ["demo"]);
        assert_eq!(summary.suppressed, ["pruned"]);
        assert_eq!(summary.shadowed_by_external, ["ext"]);
        assert!(!profile.path().join("skills/cat/pruned").exists());
        assert!(!profile.path().join("skills/cat/ext").exists());

        fs::write(profile.path().join(".no-bundled-skills"), "opt out\n").unwrap();
        fs::write(
            bundled.path().join("cat/demo/SKILL.md"),
            "---\nname: demo\ndescription: Demo bundled skill.\n---\nChanged.\n",
        )
        .unwrap();
        let opted = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert!(opted.opted_out);
        assert!(opted.updated.is_empty());
        let kept = fs::read_to_string(profile.path().join("skills/cat/demo/SKILL.md")).unwrap();
        assert!(kept.contains("Body."), "kept={kept:?}");
    }
    #[test]
    fn rename_relocates_unmodified_copy_and_leaves_modified_or_hub_owned_alone() {
        let bundled = tempfile::tempdir().unwrap();
        let profile = profile_dir();
        let skills = profile.path().join("skills");
        // Old path copy, unmodified.
        let old_dir = skills.join("oldcat/moved-skill");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(
            old_dir.join("SKILL.md"),
            "---\nname: moved-skill\ndescription: Demo bundled skill.\n---\nOriginal.\n",
        )
        .unwrap();
        let origin_hash = dir_hash(&old_dir);
        fs::create_dir_all(&skills).unwrap();
        write_manifest(
            profile.path(),
            &[("moved-skill".to_owned(), origin_hash.clone())]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let new_src = source_skill(bundled.path(), "moved-skill", "Updated upstream.");
        let _ = new_src;
        // bundled helper creates cat/moved-skill; move to newcat/moved-skill.
        let cat_src = bundled.path().join("cat/moved-skill");
        let newcat_src = bundled.path().join("newcat/moved-skill");
        fs::create_dir_all(newcat_src.parent().unwrap()).unwrap();
        fs::rename(&cat_src, &newcat_src).unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.relocated, ["moved-skill"]);
        assert_eq!(summary.updated, ["moved-skill"]);
        let new_dest = skills.join("newcat/moved-skill");
        assert!(new_dest.join("SKILL.md").is_file());
        assert!(!old_dir.exists());
        assert!(
            fs::read_to_string(new_dest.join("SKILL.md"))
                .unwrap()
                .contains("Updated upstream.")
        );

        // User-modified copy is not relocated.
        let profile2 = profile_dir();
        let skills2 = profile2.path().join("skills");
        let edited = skills2.join("oldcat/moved-skill");
        fs::create_dir_all(&edited).unwrap();
        fs::write(
            edited.join("SKILL.md"),
            "---\nname: moved-skill\n---\nUser edits.\n",
        )
        .unwrap();
        let edited_hash = dir_hash(&skills2.join("oldcat/moved-skill"));
        // Manifest holds the pristine origin hash (different from edited copy).
        let bundled2 = tempfile::tempdir().unwrap();
        let src2 = source_skill(bundled2.path(), "moved-skill", "Stock.");
        let stock_hash = dir_hash(&src2);
        let _ = src2;
        write_manifest(
            profile2.path(),
            &[("moved-skill".to_owned(), stock_hash)]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let new2 = bundled2.path().join("newcat/moved-skill");
        fs::create_dir_all(new2.parent().unwrap()).unwrap();
        fs::rename(bundled2.path().join("cat/moved-skill"), &new2).unwrap();
        let summary2 = sync_skills(profile2.path(), bundled2.path(), true).unwrap();
        assert!(summary2.relocated.is_empty());
        assert!(edited.join("SKILL.md").is_file());
        assert!(
            fs::read_to_string(edited.join("SKILL.md"))
                .unwrap()
                .contains("User edits.")
        );
        let _ = edited_hash;

        // Hub-owned path is never relocated even when content matches origin.
        let profile3 = profile_dir();
        let skills3 = profile3.path().join("skills");
        let hub_dir = skills3.join("oldcat/hub-skill");
        fs::create_dir_all(&hub_dir).unwrap();
        fs::write(
            hub_dir.join("SKILL.md"),
            "---\nname: hub-skill\n---\nHub.\n",
        )
        .unwrap();
        let hub_hash = dir_hash(&hub_dir);
        update_manifest(profile3.path(), "hub-skill", &hub_hash);
        fs::create_dir_all(skills3.join(".hub")).unwrap();
        fs::write(
            skills3.join(".hub/lock.json"),
            json!({"version": 1, "installed": {"hub-skill": {"install_path": "oldcat/hub-skill"}}})
                .to_string(),
        )
        .unwrap();
        let bundled3 = tempfile::tempdir().unwrap();
        source_skill(bundled3.path(), "hub-skill", "Stock hub.");
        let hub_new = bundled3.path().join("newcat/hub-skill");
        fs::create_dir_all(hub_new.parent().unwrap()).unwrap();
        fs::rename(bundled3.path().join("cat/hub-skill"), &hub_new).unwrap();
        let summary3 = sync_skills(profile3.path(), bundled3.path(), true).unwrap();
        assert!(summary3.relocated.is_empty());
        assert!(hub_dir.exists());
    }

    fn update_manifest(profile: &Path, name: &str, hash: &str) {
        let mut manifest = read_manifest(profile);
        manifest.insert(name.to_owned(), hash.to_owned());
        write_manifest(profile, &manifest).unwrap();
    }

    #[test]
    fn sync_seeds_category_descriptions_and_recovers_orphan_backups() {
        let bundled = tempfile::tempdir().unwrap();
        let profile = profile_dir();
        source_skill(bundled.path(), "demo", "Original.");
        std::fs::write(
            bundled.path().join("cat/DESCRIPTION.md"),
            "---\ndescription: Category demo\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(bundled.path().join("autonomous-ai-agents/hermes-agent")).unwrap();
        std::fs::write(
            bundled
                .path()
                .join("autonomous-ai-agents/hermes-agent/SKILL.md"),
            "---\nname: hermes-agent\ndescription: Guide.\n---\nGuide.\n",
        )
        .unwrap();
        std::fs::write(
            bundled.path().join("autonomous-ai-agents/DESCRIPTION.md"),
            "---\ndescription: Agent category\n---\n",
        )
        .unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.copied, ["demo", "hermes-agent"]);
        assert!(profile.path().join("skills/cat/DESCRIPTION.md").is_file());
        assert!(
            profile
                .path()
                .join("skills/autonomous-ai-agents/DESCRIPTION.md")
                .is_file()
        );

        // Opted-out profiles only seed essential skills and their category descriptions.
        let opted = profile_dir();
        std::fs::create_dir_all(opted.path().join("skills")).unwrap();
        std::fs::write(opted.path().join(".no-bundled-skills"), "opt out\n").unwrap();
        let summary = sync_skills(opted.path(), bundled.path(), true).unwrap();
        assert!(summary.opted_out);
        assert!(
            opted
                .path()
                .join("skills/autonomous-ai-agents/hermes-agent/SKILL.md")
                .is_file()
        );
        assert!(
            opted
                .path()
                .join("skills/autonomous-ai-agents/DESCRIPTION.md")
                .is_file()
        );
        assert!(!opted.path().join("skills/cat/DESCRIPTION.md").exists());
        assert!(!opted.path().join("skills/cat/demo").exists());

        // An interrupted update's orphan `.bak` copy is recovered before classification.
        let recovered = profile_dir();
        let orphan_dest = recovered.path().join("skills/cat/demo");
        std::fs::create_dir_all(orphan_dest.parent().unwrap()).unwrap();
        let backup = orphan_dest.with_extension("bak");
        std::fs::create_dir_all(backup.join("references")).unwrap();
        std::fs::write(
            backup.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo bundled skill.\n---\nOriginal.\n",
        )
        .unwrap();
        let origin = dir_hash(&backup);
        std::fs::write(backup.join("references/notes.md"), "user note\n").unwrap();
        write_manifest(
            recovered.path(),
            &[("demo".to_owned(), origin)].into_iter().collect(),
        )
        .unwrap();
        // Upstream ships a changed version; the recovered edited copy is kept as user-modified.
        std::fs::write(
            bundled.path().join("cat/demo/SKILL.md"),
            "---\nname: demo\ndescription: Demo bundled skill.\n---\nNew stock.\n",
        )
        .unwrap();
        let summary = sync_skills(recovered.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.user_modified, ["demo"]);
        assert!(
            std::fs::read_to_string(orphan_dest.join("references/notes.md"))
                .unwrap()
                .contains("user note")
        );
    }

    #[test]
    fn cleanup_keeps_manifest_provenance_while_bundled_copy_remains_active_or_archived() {
        let bundled = tempfile::tempdir().unwrap();
        let profile = profile_dir();
        source_skill(bundled.path(), "demo", "Stock.");
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.copied, ["demo"]);
        // Upstream drops the skill; the active categorized copy still relies on the manifest as
        // its only built-in provenance record, so cleanup must keep the entry.
        fs::remove_dir_all(bundled.path().join("cat/demo")).unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert!(summary.cleaned.is_empty(), "{:?}", summary.cleaned);
        assert!(read_manifest(profile.path()).contains_key("demo"));
        // Archiving keeps provenance too.
        fs::create_dir_all(profile.path().join("skills/.archive")).unwrap();
        fs::rename(
            profile.path().join("skills/cat/demo"),
            profile.path().join("skills/.archive/demo"),
        )
        .unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert!(summary.cleaned.is_empty());
        assert!(read_manifest(profile.path()).contains_key("demo"));
        // Once no active or archived copy remains, the manifest entry is cleaned.
        fs::remove_dir_all(profile.path().join("skills/.archive/demo")).unwrap();
        let summary = sync_skills(profile.path(), bundled.path(), true).unwrap();
        assert_eq!(summary.cleaned, ["demo"]);
        assert!(!read_manifest(profile.path()).contains_key("demo"));
    }

    #[test]
    fn ensure_bundled_skill_defers_to_external_and_refuses_leftover_links() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let bundled = temp.path().join("bundled");
        let source = source_skill(&bundled, "demo", "Stock.");
        let _ = source;
        let external = temp.path().join("external");
        std::fs::create_dir_all(external.join("demo")).unwrap();
        std::fs::write(
            external.join("demo/SKILL.md"),
            "---\nname: demo\ndescription: External.\n---\nBody.\n",
        )
        .unwrap();
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        std::fs::write(
            profile.join("config.yaml"),
            format!("skills:\n  external_dirs:\n    - {}\n", external.display()),
        )
        .unwrap();
        let present = ops::ensure_bundled_skill(&profile, &bundled, "demo");
        assert_eq!(present["action"], "present");
        assert!(present["path"].is_null());

        // A leftover directory containing a symlink (or category symlink) is refused rather
        // than copied through outside the skills tree.
        #[cfg(unix)]
        {
            let outside = temp.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            source_skill(&bundled, "fresh", "Stock.");
            std::fs::create_dir_all(profile.join("skills/cat/fresh")).unwrap();
            std::os::unix::fs::symlink(&outside, profile.join("skills/cat/fresh/link")).unwrap();
            let refused = ops::ensure_bundled_skill(&profile, &bundled, "fresh");
            assert_eq!(refused["ok"], false, "{refused}");
            assert_eq!(refused["action"], "not_restored");
            assert!(refused["message"].as_str().unwrap().contains("symlink"));
        }
    }
}
