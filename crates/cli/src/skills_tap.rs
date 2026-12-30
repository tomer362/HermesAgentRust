//! `hermes skills tap list|add|remove` — the profile's custom GitHub skill sources.
//!
//! Ports `tools/skills_hub.py::TapsManager`: `skills/.hub/taps.json` holds
//! `{"taps": [{"repo": ..., "path": ...}]}`. The store operations live in
//! `hermes_tools::skills_admin` and are shared with the dashboard routes and remote router
//! (`HubSettings`/`router_from_env`).

use std::path::Path;

use anyhow::Result;

/// List configured taps.
pub fn list(root: &Path) -> Result<()> {
    let taps = hermes_tools::skills_admin::list_taps(root)?;
    if taps.is_empty() {
        println!("No custom taps configured. Using default sources only.\n");
        return Ok(());
    }
    println!("Configured Taps\n");
    println!("  {:<32} Path", "Repo");
    for tap in taps {
        println!("  {:<32} {}", tap.repo, tap.path);
    }
    Ok(())
}

/// Add a GitHub repo tap with the default `skills/` path (upstream `TapsManager.add`).
pub fn add(root: &Path, repo: &str) -> Result<()> {
    if repo.is_empty() {
        println!("Error: Repo required. Usage: hermes skills tap add owner/repo\n");
        return Ok(());
    }
    if hermes_tools::skills_admin::add_tap(root, repo, None)? {
        println!("Added tap: {repo}\n");
    } else {
        println!("Tap already exists: {repo}\n");
    }
    Ok(())
}

/// Remove a tap by repo name.
pub fn remove(root: &Path, repo: &str) -> Result<()> {
    if repo.is_empty() {
        println!("Error: Repo required. Usage: hermes skills tap remove owner/repo\n");
        return Ok(());
    }
    if hermes_tools::skills_admin::remove_tap(root, repo)? {
        println!("Removed tap: {repo}\n");
    } else {
        println!("Error: Tap not found: {repo}\n");
    }
    Ok(())
}
