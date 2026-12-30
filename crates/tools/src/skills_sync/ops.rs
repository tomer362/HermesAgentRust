//! Bundled-skill maintenance ops: pristine removal, built-in restore and install dispatch.
//!
//! Ports `tools/skills_sync_bundled_ops.py` operations used by `hermes skills opt-out --remove`
//! and by `skills install <built-in>`: remove manifest-tracked unmodified copies, restore a
//! bundled skill without overwriting user files, and recognize a bundled skill identifier so a
//! built-in is never re-fetched/rescanned as community content.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path};

use serde_json::{Value, json};

use super::{TRANSIENT_DIRS, dir_hash, discover_bundled, read_manifest, write_manifest};
use crate::skill_usage;

fn safe_relative(source: &Path, bundled_dir: &Path) -> Option<std::path::PathBuf> {
    let relative = source.strip_prefix(bundled_dir).ok()?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(relative.to_path_buf())
}

/// Delete bundled skills that are manifest-tracked, still in the bundled source and
/// byte-identical to the origin hash; everything else lands in `skipped`. Removed skills lose
/// their manifest entry so a later opt-in re-seed treats them as new.
/// Returns `{ok, removed, skipped:[{name,reason}], dry_run, message}`.
pub fn remove_pristine_bundled_skills(profile: &Path, bundled_dir: &Path, dry_run: bool) -> Value {
    let mut manifest = read_manifest(profile);
    let bundled: BTreeMap<String, std::path::PathBuf> =
        discover_bundled(bundled_dir).into_iter().collect();
    let skills_dir = profile.join("skills");
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut changed = false;
    for (name, origin_hash) in manifest.clone() {
        let Some(source) = bundled.get(&name) else {
            skipped.push(json!({"name": name, "reason": "no bundled source (removed upstream)"}));
            continue;
        };
        let Some(relative) = safe_relative(source, bundled_dir) else {
            skipped.push(json!({"name": name, "reason": "unsafe bundled path"}));
            continue;
        };
        let dest = skills_dir.join(relative);
        if !dest.exists() {
            if !dry_run {
                manifest.remove(&name);
                changed = true;
            }
            continue;
        }
        let skills_dir = profile.join("skills");
        let skills_root = fs::canonicalize(&skills_dir).unwrap_or_else(|_| skills_dir.clone());
        let dest_resolved = fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
        if dest_resolved == skills_root || !dest_resolved.starts_with(&skills_root) {
            skipped.push(json!({"name": name, "reason": "unsafe target path (kept)"}));
            continue;
        }
        if fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_symlink()) {
            skipped.push(json!({"name": name, "reason": "user-modified (kept)"}));
            continue;
        }
        if dir_hash(&dest) != origin_hash {
            skipped.push(json!({"name": name, "reason": "user-modified (kept)"}));
            continue;
        }
        if !dry_run {
            if let Err(error) = fs::remove_dir_all(&dest) {
                skipped.push(json!({"name": name, "reason": format!("delete failed: {error}")}));
                continue;
            }
            manifest.remove(&name);
            changed = true;
        }
        removed.push(name);
    }
    if changed {
        let _ = write_manifest(profile, &manifest);
    }
    let verb = if dry_run { "Would remove" } else { "Removed" };
    json!({
        "ok": true,
        "removed": removed,
        "skipped": skipped,
        "dry_run": dry_run,
        "message": format!("{verb} {} pristine bundled skill(s); kept {}.", removed.len(), skipped.len()),
    })
}

/// Bundled skill name an install identifier means, else `None`: a bare bundled name, or this
/// repo's own copy of one (`NousResearch/hermes-agent/skills/<cat>/<name>`, or its skills-sh
/// mirror). Fetched from GitHub that copy would be scanned as community content and refused.
pub fn bundled_skill_for_install(bundled_dir: &Path, identifier: &str) -> Option<String> {
    let ident = identifier.trim().trim_matches('/');
    let lowered = ident.to_ascii_lowercase();
    const OWN_REPO_PREFIXES: [&str; 2] = [
        "nousresearch/hermes-agent/skills/",
        "skills-sh/nousresearch/hermes-agent/",
    ];
    if ident.contains('/')
        && !OWN_REPO_PREFIXES
            .iter()
            .any(|prefix| lowered.starts_with(prefix))
    {
        return None;
    }
    let name = ident.rsplit('/').next()?.to_owned();
    discover_bundled(bundled_dir)
        .into_iter()
        .any(|(found, _)| found == name)
        .then_some(name)
}

fn remove_suppressed(profile: &Path, name: &str) {
    let path = skill_usage::suppressed_path(profile);
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let kept: Vec<&str> = text.lines().filter(|line| line.trim() != name).collect();
    let mut rendered = kept.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    let _ = fs::write(path, rendered);
}

fn directory_contains_symlink(directory: &Path) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_symlink() {
            return true;
        }
        if metadata.is_dir() && directory_contains_symlink(&path) {
            return true;
        }
    }
    false
}

fn copy_missing(src: &Path, dest: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(src).map_err(|error| error.to_string())?;
    if metadata.is_symlink() {
        return Err(format!(
            "bundled skill contains a symlink: {}",
            src.display()
        ));
    }
    if metadata.is_dir() {
        if dest.exists() {
            let dest_meta = fs::symlink_metadata(dest).map_err(|error| error.to_string())?;
            if dest_meta.is_symlink() || !dest_meta.is_dir() {
                return Err(format!(
                    "install target is not a directory: {}",
                    dest.display()
                ));
            }
        } else {
            fs::create_dir_all(dest).map_err(|error| error.to_string())?;
        }
        for entry in fs::read_dir(src)
            .map_err(|error| error.to_string())?
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if TRANSIENT_DIRS.contains(&name.as_str()) {
                continue;
            }
            copy_missing(&entry.path(), &dest.join(&name))?;
        }
    } else if metadata.is_file() {
        if dest.exists() {
            let dest_meta = fs::symlink_metadata(dest).map_err(|error| error.to_string())?;
            if dest_meta.is_symlink() || !dest_meta.is_file() {
                return Err(format!("refusing to overwrite {}", dest.display()));
            }
            return Ok(());
        }
        fs::copy(src, dest).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Make bundled `name` active: `{ok, action, path, message}` with action `present` (an active
/// copy, user edits included, is left alone), `restored` (copied from the bundled source and
/// re-tracked), or `hub_shadowed` (a hub install owns the name and is never overwritten).
pub fn ensure_bundled_skill(profile: &Path, bundled_dir: &Path, name: &str) -> Value {
    let bundled: BTreeMap<String, std::path::PathBuf> =
        discover_bundled(bundled_dir).into_iter().collect();
    let Some(source) = bundled.get(name) else {
        return json!({"ok": false, "action": "not_found", "path": Value::Null,
            "message": format!("'{name}' is not a bundled skill.")});
    };
    if skill_usage::is_hub_installed(profile, name) {
        return json!({
            "ok": true,
            "action": "hub_shadowed",
            "path": Value::Null,
            "message": format!(
                "'{name}' is a built-in skill, but a skill installed from the hub uses the same name and shadows it. To get the built-in back: `hermes skills uninstall {name}`, then `hermes skills install {name}`."
            ),
        });
    }
    if let Some(dir) = skill_usage::find_local_skill_dir(profile, name) {
        return json!({
            "ok": true,
            "action": "present",
            "path": dir.display().to_string(),
            "message": "",
        });
    }
    if super::is_external_skill_name(profile, name) {
        return json!({
            "ok": true,
            "action": "present",
            "path": Value::Null,
            "message": "",
        });
    }
    let Some(relative) = safe_relative(source, bundled_dir) else {
        return json!({"ok": false, "action": "not_restored", "path": Value::Null,
            "message": "unsafe bundled path"});
    };
    let dest = profile.join("skills").join(&relative);
    let skills_dir = profile.join("skills");
    let mut ancestor = dest.parent();
    while let Some(parent) = ancestor {
        if parent == skills_dir {
            break;
        }
        if let Ok(metadata) = fs::symlink_metadata(parent)
            && metadata.is_symlink()
        {
            return json!({
                "ok": false,
                "action": "not_restored",
                "path": dest.display().to_string(),
                "message": format!("Could not copy the built-in skill '{name}' to {}: the leftover directory contains a symlink or junction", dest.display()),
            });
        }
        ancestor = parent.parent();
    }
    if dest.exists() && directory_contains_symlink(&dest) {
        return json!({
            "ok": false,
            "action": "not_restored",
            "path": dest.display().to_string(),
            "message": format!("Could not copy the built-in skill '{name}' to {}: the leftover directory contains a symlink or junction", dest.display()),
        });
    }
    if let Ok(metadata) = fs::symlink_metadata(dest.join("SKILL.md"))
        && (!metadata.is_file() || metadata.is_symlink())
    {
        return json!({
            "ok": false,
            "action": "not_restored",
            "path": dest.display().to_string(),
            "message": format!("Could not copy the built-in skill '{name}' to {}: the directory holds a different SKILL.md", dest.display()),
        });
    }
    if let Err(error) = copy_missing(source, &dest) {
        return json!({
            "ok": false,
            "action": "not_restored",
            "path": dest.display().to_string(),
            "message": format!("Could not copy the built-in skill '{name}' to {}: {error}", dest.display()),
        });
    }
    let mut manifest = read_manifest(profile);
    manifest.insert(name.to_owned(), dir_hash(source));
    let _ = write_manifest(profile, &manifest);
    remove_suppressed(profile, name);
    skill_usage::set_state(profile, name, skill_usage::STATE_ACTIVE);
    json!({
        "ok": true,
        "action": "restored",
        "path": dest.display().to_string(),
        "message": "",
    })
}
