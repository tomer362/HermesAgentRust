//! `hermes skills tap list|add|remove` — the profile's custom GitHub skill sources.
//!
//! Ports `tools/skills_hub.py::TapsManager`: `skills/.hub/taps.json` holds
//! `{"taps": [{"repo": ..., "path": ...}]}`. Hub browsing/installing remain gaps.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

fn taps_path(root: &Path) -> PathBuf {
    root.join("skills").join(".hub").join("taps.json")
}

fn load(root: &Path) -> Result<Value> {
    let path = taps_path(root);
    match fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({"taps": []})),
        Err(error) => Err(error).context("read taps.json"),
    }
}

fn save(root: &Path, store: &Value) -> Result<()> {
    let hub = root.join("skills").join(".hub");
    fs::create_dir_all(&hub).context("create skills hub directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(&hub)?;
    serde_json::to_writer_pretty(&mut temporary, store)?;
    temporary.as_file_mut().write_all(b"\n")?;
    temporary
        .persist(taps_path(root))
        .context("write taps.json")?;
    Ok(())
}

fn taps_mut(store: &mut Value) -> Result<&mut Vec<Value>> {
    let Value::Object(object) = store else {
        bail!("taps.json must contain an object");
    };
    object
        .entry("taps")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("taps.json taps field must be an array"))
}

fn repo_of(tap: &Value) -> Option<&str> {
    tap.get("repo").and_then(Value::as_str)
}

/// List configured taps.
pub fn list(root: &Path) -> Result<()> {
    let store = load(root)?;
    let taps = store
        .get("taps")
        .and_then(Value::as_array)
        .map(|taps| {
            taps.iter()
                .filter(|tap| tap.is_object())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if taps.is_empty() {
        println!("No custom taps configured. Using default sources only.\n");
        return Ok(());
    }
    println!("Configured Taps\n");
    println!("  {:<32} Path", "Repo");
    for tap in taps {
        let repo = tap.get("repo").and_then(Value::as_str).unwrap_or("unknown");
        let path = tap.get("path").and_then(Value::as_str).unwrap_or("skills/");
        println!("  {repo:<32} {path}");
    }
    Ok(())
}

/// Add a GitHub repo tap with the default `skills/` path (upstream `TapsManager.add`).
pub fn add(root: &Path, repo: &str) -> Result<()> {
    if repo.is_empty() {
        println!("Error: Repo required. Usage: hermes skills tap add owner/repo\n");
        return Ok(());
    }
    let mut store = load(root)?;
    let taps = taps_mut(&mut store)?;
    if taps.iter().any(|tap| repo_of(tap) == Some(repo)) {
        println!("Tap already exists: {repo}\n");
        return Ok(());
    }
    taps.push(json!({"repo": repo, "path": "skills/"}));
    save(root, &store)?;
    println!("Added tap: {repo}\n");
    Ok(())
}

/// Remove a tap by repo name.
pub fn remove(root: &Path, repo: &str) -> Result<()> {
    if repo.is_empty() {
        println!("Error: Repo required. Usage: hermes skills tap remove owner/repo\n");
        return Ok(());
    }
    let mut store = load(root)?;
    let taps = taps_mut(&mut store)?;
    let before = taps.len();
    taps.retain(|tap| repo_of(tap) != Some(repo));
    if taps.len() == before {
        println!("Error: Tap not found: {repo}\n");
        return Ok(());
    }
    save(root, &store)?;
    println!("Removed tap: {repo}\n");
    Ok(())
}
