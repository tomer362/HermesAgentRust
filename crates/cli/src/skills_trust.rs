//! `hermes skills trust|untrust [path]` — manage `skills.trusted_project_dirs`.
//!
//! Ports `hermes_cli/main_agent_cmds.py::_cmd_skills_trust`: trust a project root so its
//! repo-local skills load, or revoke it. With no path, the nearest ancestor holding `.git` is
//! used. Project-skill loading itself remains a gap in the runtime.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The project root to act on; `None` after printing upstream's message (the command exits 0).
fn project_root(explicit: Option<&str>) -> Result<Option<PathBuf>> {
    if let Some(path) = explicit.filter(|path| !path.is_empty()) {
        let root = expand_home(path);
        let resolved = fs::canonicalize(&root).unwrap_or(root);
        if !resolved.is_dir() {
            println!("Not a directory: {}", resolved.display());
            return Ok(None);
        }
        return Ok(Some(resolved));
    }
    let mut current =
        fs::canonicalize(std::env::current_dir().context("read the current directory")?)
            .context("resolve the current directory")?;
    let home = std::env::var_os("HOME").and_then(|home| fs::canonicalize(home).ok());
    for _ in 0..64 {
        if current.join(".git").exists() {
            // A dotfiles checkout at home would make every session project-scoped.
            if home.as_deref() != Some(current.as_path()) {
                return Ok(Some(current));
            }
            break;
        }
        if !current.pop() {
            break;
        }
    }
    println!(
        "Not inside a git checkout. Run from a project directory or pass the project root path explicitly."
    );
    Ok(None)
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        if path == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = path.strip_prefix("~/") {
            return Path::new(&home).join(rest);
        }
    }
    PathBuf::from(path)
}

fn count_project_skills(root: &Path) -> usize {
    let mut count = 0;
    for base in [".hermes/skills", ".agents/skills"] {
        let dir = root.join(base);
        if dir.is_dir() {
            count += walk_skill_md(&dir);
        }
    }
    count
}

fn walk_skill_md(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                walk_skill_md(&path)
            } else if path.file_name().is_some_and(|name| name == "SKILL.md") {
                1
            } else {
                0
            }
        })
        .sum()
}

/// Trust a project root, appending it to `skills.trusted_project_dirs`.
pub fn trust(profile: &Path, explicit: Option<&str>) -> Result<()> {
    let Some(root) = project_root(explicit)? else {
        return Ok(());
    };
    if hermes_tools::skills_admin::trust_project_dir(profile, &root)? {
        println!("Trusted: {}", root.display());
    } else {
        println!("Already trusted: {}", root.display());
    }
    let count = count_project_skills(&root);
    if count > 0 {
        println!(
            "{count} project skill(s) will load in sessions started inside this repo (they take precedence over same-named profile skills)."
        );
    } else {
        println!(
            "No project skills found yet \u{2014} add them under {} or {}.",
            Path::new(".hermes").join("skills").display(),
            Path::new(".agents").join("skills").display()
        );
    }
    Ok(())
}

/// Revoke trust for a project root.
pub fn untrust(profile: &Path, explicit: Option<&str>) -> Result<()> {
    let Some(root) = project_root(explicit)? else {
        return Ok(());
    };
    if hermes_tools::skills_admin::untrust_project_dir(profile, &root)? {
        println!("Untrusted: {}", root.display());
        println!("Project skills from this repo will no longer load.");
    } else {
        println!("{} was not trusted.", root.display());
    }
    Ok(())
}
