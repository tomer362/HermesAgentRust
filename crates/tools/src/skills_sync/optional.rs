//! Official optional-skill provenance backfill and restore (`tools/skills_sync_optional.py`).
//!
//! Optional skills ship in the repo's `optional-skills/` tree and are installed through the
//! Skills Hub. `backfill` marks already-present byte-identical copies as hub-installed official
//! provenance; `restore` backs up matching active copies and copies stock source into its
//! canonical path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::{TRANSIENT_DIRS, copy_dir, dir_hash, frontmatter_name};

/// Optional skills root: explicit environment override, else a repo-local `optional-skills/`
/// directory when present.
pub fn optional_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_SKILLS_HUB_OPTIONAL_SKILLS")
        .or_else(|| std::env::var_os("HERMES_OPTIONAL_SKILLS"))
    {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let fallback = PathBuf::from("optional-skills");
    fallback.is_dir().then_some(fallback)
}

/// Every safe optional skill as `(folder_name, install_path, source_dir)`.
pub fn iter_optional_skills(optional_dir: &Path) -> Vec<(String, String, PathBuf)> {
    let mut found = Vec::new();
    if !optional_dir.is_dir() {
        return found;
    }
    let mut stack = vec![(optional_dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        if dir.join("SKILL.md").is_file() {
            let folder = dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("skill")
                .to_owned();
            if let Ok(relative) = dir.strip_prefix(optional_dir) {
                let parts: Vec<String> = relative
                    .components()
                    .filter_map(|component| match component {
                        Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    found.push((folder, parts.join("/"), dir));
                }
            }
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
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

fn skill_index(optional_dir: &Path) -> BTreeMap<String, (String, String, PathBuf)> {
    let mut index = BTreeMap::new();
    for (folder, install_path, src) in iter_optional_skills(optional_dir) {
        let declared = frontmatter_name(&src.join("SKILL.md")).unwrap_or_else(|| folder.clone());
        let value = (folder.clone(), install_path.clone(), src);
        index.insert(folder, value.clone());
        index.insert(declared, value);
    }
    index
}

fn files_for_backfill(directory: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![(directory.to_path_buf(), String::new())];
    while let Some((current, prefix)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if kind.is_dir() {
                if !TRANSIENT_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push((path, rel));
                }
            } else if kind.is_file() {
                files.push(rel);
            }
        }
    }
    files.sort();
    files
}

fn active_skill_dirs(profile: &Path) -> Vec<(String, PathBuf)> {
    let skills_dir = crate::skill_usage::skills_dir(profile);
    let mut found = Vec::new();
    let mut stack = vec![(skills_dir.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        if skill_md.is_file() {
            if let Ok(relative) = dir.strip_prefix(&skills_dir) {
                let rel = relative.to_string_lossy().replace('\\', "/");
                let folder = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_owned();
                if !rel.starts_with(".archive") && !rel.starts_with(".hub") && !folder.is_empty() {
                    found.push((folder, dir.clone()));
                }
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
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
    found
}

fn safe_install_path(install_path: &str) -> bool {
    !install_path.is_empty()
        && !install_path.starts_with('/')
        && !install_path
            .split('/')
            .any(|part| part == ".." || part.is_empty())
}

/// Backfill hub-lock provenance for active official optional skills that are byte-identical to
/// their repo source; modified/local skills are left alone.
pub fn backfill_official_provenance(profile: &Path, optional_dir: &Path) -> Vec<String> {
    let entries = iter_optional_skills(optional_dir);
    let installed = crate::skills_hub::list_installed(profile);
    let mut existing_names: BTreeSet<String> = installed
        .iter()
        .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut existing_paths: BTreeSet<String> = installed
        .iter()
        .filter_map(|row| {
            row.get("install_path")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let skills_dir = crate::skill_usage::skills_dir(profile);
    let active = active_skill_dirs(profile);
    let mut backfilled = Vec::new();
    let mut index_by_folder: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (folder, dir) in &active {
        index_by_folder
            .entry(folder.clone())
            .or_default()
            .push(dir.clone());
    }
    for (folder, install_path, src) in entries {
        if existing_names.contains(&folder) || existing_paths.contains(&install_path) {
            continue;
        }
        let mut dest = skills_dir.join(&install_path);
        let mut install_path = install_path;
        if !dest.is_dir() {
            let relocated = index_by_folder
                .get(&folder)
                .filter(|paths| paths.len() == 1)
                .and_then(|paths| paths.first().cloned());
            let Some(found) = relocated else {
                continue;
            };
            let Ok(relative) = found.strip_prefix(&skills_dir) else {
                continue;
            };
            let rel = relative.to_string_lossy().replace('\\', "/");
            if !safe_install_path(&rel) || existing_paths.contains(&rel) {
                continue;
            }
            dest = found;
            install_path = rel;
        }
        if dir_hash(&dest) != dir_hash(&src) {
            continue;
        }
        let hash = crate::skills_guard::content_hash(&dest);
        let files = files_for_backfill(&dest);
        if crate::skills_hub::record_install(
            profile,
            &folder,
            "official",
            &format!("official/{install_path}"),
            "builtin",
            "backfilled",
            &hash,
            &install_path,
            &files,
            Some(json!({"backfilled_from": "optional-skills"})),
        )
        .is_ok()
        {
            existing_names.insert(folder.clone());
            existing_paths.insert(install_path);
            backfilled.push(folder);
        }
    }
    backfilled
}

fn move_to_backup(profile: &Path, path: &Path, backup_root: &Path) -> Option<String> {
    let skills_dir = crate::skill_usage::skills_dir(profile);
    let rel = path.strip_prefix(&skills_dir).ok()?;
    let mut target = backup_root.join(rel);
    let mut suffix = 0;
    while target.exists() {
        suffix += 1;
        let name = target
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let parent = target.parent().map(Path::to_path_buf).unwrap_or_default();
        target = parent.join(format!("{name}-{suffix}"));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    fs::rename(path, &target).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// Backfill or restore official optional skills from repo source. `restore=false` only
/// backfills exact-match provenance; `restore=true` also backs up matching active copies and
/// copies the official source into its canonical path.
pub fn restore_official_optional_skill(
    profile: &Path,
    optional_dir: &Path,
    name: &str,
    restore: bool,
) -> Value {
    let index = skill_index(optional_dir);
    if index.is_empty() {
        return json!({"ok": false, "message": "No official optional skills directory found.",
            "restored": [], "backfilled": [], "backed_up": [], "backup_dir": ""});
    }
    let all = name == "all" || name == "*";
    let targets: Vec<(String, String, PathBuf)> = if all {
        let mut unique: BTreeMap<String, (String, String, PathBuf)> = BTreeMap::new();
        for (_, (folder, install_path, src)) in &index {
            unique
                .entry(install_path.clone())
                .or_insert_with(|| (folder.clone(), install_path.clone(), src.clone()));
        }
        let mut values: Vec<_> = unique.into_values().collect();
        values.sort_by(|a, b| a.1.cmp(&b.1));
        values
    } else if let Some(found) = index.get(name) {
        vec![found.clone()]
    } else {
        return json!({"ok": false, "message": format!("Official optional skill not found: {name}"),
            "restored": [], "backfilled": [], "backed_up": [], "backup_dir": ""});
    };
    let skills_dir = crate::skill_usage::skills_dir(profile);
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_root = skills_dir
        .join(".restore-backups")
        .join(format!("official-optional-{timestamp}"));
    let mut restored = Vec::new();
    let mut backed_up = Vec::new();
    if restore {
        let active = active_skill_dirs(profile);
        for (folder, install_path, src) in &targets {
            if !safe_install_path(install_path) {
                continue;
            }
            let dest = skills_dir.join(install_path);
            let declared =
                frontmatter_name(&src.join("SKILL.md")).unwrap_or_else(|| folder.clone());
            for (active_folder, active_dir) in &active {
                if active_dir == &dest {
                    continue;
                }
                let active_name = frontmatter_name(&active_dir.join("SKILL.md"))
                    .unwrap_or_else(|| active_folder.clone());
                if active_folder == folder || active_name == declared {
                    if let Some(rel) = move_to_backup(profile, active_dir, &backup_root) {
                        backed_up.push(rel);
                    }
                }
            }
            let canonical_ok = dest.exists() && dir_hash(&dest) == dir_hash(src);
            if dest.exists() && !canonical_ok {
                if let Some(rel) = move_to_backup(profile, &dest, &backup_root) {
                    backed_up.push(rel);
                }
            }
            if !dest.exists() {
                match copy_dir(src, &dest) {
                    Ok(()) => restored.push(folder.clone()),
                    Err(error) => {
                        return json!({"ok": false,
                            "message": format!("Could not restore official optional skill {folder}: {error}"),
                            "restored": restored, "backfilled": [],
                            "backed_up": backed_up,
                            "backup_dir": if backed_up.is_empty() { String::new() } else { backup_root.display().to_string() }});
                    }
                }
            }
        }
    }
    let backfilled = backfill_official_provenance(profile, optional_dir);
    json!({
        "ok": true,
        "message": "Official optional skill repair complete.",
        "restored": restored,
        "backfilled": backfilled,
        "backed_up": backed_up,
        "backup_dir": if backed_up.is_empty() { String::new() } else { backup_root.display().to_string() },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_optional(root: &Path, rel: &str, name: &str) -> PathBuf {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: optional {name}\n---\n# {name}\nBody.\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn backfill_marks_byte_identical_copies_and_skips_modified() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let optional = temporary.path().join("optional-skills");
        let source = write_optional(&optional, "finance/model", "model");
        let target = profile.join("skills/finance/model");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        crate::skills_sync::copy_dir(&source, &target).unwrap();
        // A modified copy is left alone.
        let other = write_optional(&optional, "finance/other", "other");
        let other_target = profile.join("skills/finance/other");
        crate::skills_sync::copy_dir(&other, &other_target).unwrap();
        fs::write(
            other_target.join("SKILL.md"),
            "---\nname: other\n---\nEdited.\n",
        )
        .unwrap();

        let backfilled = backfill_official_provenance(&profile, &optional);
        assert_eq!(backfilled, ["model"]);
        let installed = crate::skills_hub::list_installed(&profile);
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0]["source"], "official");
        assert_eq!(installed[0]["trust_level"], "builtin");
        assert_eq!(installed[0]["scan_verdict"], "backfilled");
        assert_eq!(installed[0]["identifier"], "official/finance/model");
        // Idempotent.
        assert!(backfill_official_provenance(&profile, &optional).is_empty());
    }

    #[test]
    fn restore_backs_up_modified_active_copy_and_copies_stock() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let optional = temporary.path().join("optional-skills");
        let source = write_optional(&optional, "finance/model", "model");
        let dest = profile.join("skills/finance/model");
        fs::create_dir_all(&dest).unwrap();
        fs::write(
            dest.join("SKILL.md"),
            "---\nname: model\n---\nEdited copy.\n",
        )
        .unwrap();
        let result = restore_official_optional_skill(&profile, &optional, "model", true);
        assert_eq!(result["ok"], true);
        assert_eq!(result["restored"], json!(["model"]));
        assert!(!result["backed_up"].as_array().unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(dest.join("SKILL.md")).unwrap(),
            fs::read_to_string(source.join("SKILL.md")).unwrap()
        );
        let backup_dir = result["backup_dir"].as_str().unwrap();
        assert!(Path::new(backup_dir).is_dir());
        // Backfilled provenance now points at the active copy.
        let backfilled = result["backfilled"].as_array().unwrap();
        assert_eq!(backfilled, &vec![json!("model")]);
    }

    #[test]
    fn optional_dir_scan_ignores_nested_support_skills() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("optional-skills");
        let real = write_optional(&root, "research/real", "real");
        let nested = real.join("references/archived");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("SKILL.md"), "---\nname: archived\n---\n").unwrap();
        let entries = iter_optional_skills(&root);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "real");
        assert_eq!(entries[0].1, "research/real");
    }
}
