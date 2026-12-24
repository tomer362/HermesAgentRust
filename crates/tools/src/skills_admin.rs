//! Profile skill administration shared by the CLI and dashboard: custom hub taps, trusted
//! project roots and per-skill enable/disable toggles.
//!
//! Mirrors `tools/skills_hub.py::TapsManager`, `hermes_cli.main_agent_cmds.py` skills trust and
//! `hermes_cli.skills_config.save_disabled_skills`. Writes are atomic and comment-preserving.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use crate::profile_store::{write_config, write_private_json};

const TAP_PATH: &str = "skills/";
const TRUSTED_KEY: &str = "skills.trusted_project_dirs";
const DISABLED_KEY: &str = "skills.disabled";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillTap {
    pub repo: String,
    pub path: String,
}

pub fn taps_path(profile: &Path) -> PathBuf {
    profile.join("skills").join(".hub").join("taps.json")
}

fn load_tap_store(profile: &Path) -> Result<Value> {
    let path = taps_path(profile);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let store: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .with_context(|| format!("parse {}", path.display()))?;
            ensure!(store.is_object(), "taps.json must contain an object");
            Ok(store)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({"taps": []})),
        Err(error) => Err(error).context("read taps.json"),
    }
}

fn tap_entries_mut(store: &mut Value) -> Result<&mut Vec<Value>> {
    let Value::Object(object) = store else {
        bail!("taps.json must contain an object");
    };
    object
        .entry("taps")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("taps.json taps field must be an array"))
}

fn save_tap_store(profile: &Path, store: &Value) -> Result<()> {
    write_private_json(&taps_path(profile), store)
}

/// All configured custom taps in file order.
pub fn list_taps(profile: &Path) -> Result<Vec<SkillTap>> {
    let store = load_tap_store(profile)?;
    let taps = store
        .get("taps")
        .and_then(Value::as_array)
        .map(|taps| {
            taps.iter()
                .filter(|tap| tap.is_object())
                .filter_map(|tap| {
                    let repo = tap.get("repo").and_then(Value::as_str)?.trim().to_owned();
                    if repo.is_empty() {
                        return None;
                    }
                    let path = tap
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|path| !path.is_empty())
                        .unwrap_or(TAP_PATH)
                        .to_owned();
                    Some(SkillTap { repo, path })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(taps)
}

fn validate_tap_repo(repo: &str) -> Result<()> {
    ensure!(!repo.is_empty(), "repo is required");
    ensure!(repo.len() <= 256, "tap repo is too long");
    ensure!(
        !repo.chars().any(|ch| ch.is_control() || ch.is_whitespace()),
        "invalid tap repo {repo:?}"
    );
    ensure!(
        !repo.starts_with('/') && !repo.split('/').any(|part| part == ".."),
        "invalid tap repo {repo:?}"
    );
    Ok(())
}

fn validate_tap_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty(), "tap path is required");
    ensure!(path.len() <= 256, "tap path is too long");
    ensure!(
        !path.chars().any(|ch| ch.is_control() || ch.is_whitespace()),
        "invalid tap path {path:?}"
    );
    ensure!(
        !path.starts_with('/') && !path.split('/').any(|part| part == ".."),
        "invalid tap path {path:?}"
    );
    Ok(())
}

/// Add a custom tap; `false` when the repo is already configured.
pub fn add_tap(profile: &Path, repo: &str, path: Option<&str>) -> Result<bool> {
    let repo = repo.trim();
    validate_tap_repo(repo)?;
    let path = path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(TAP_PATH);
    validate_tap_path(path)?;
    let mut store = load_tap_store(profile)?;
    let taps = tap_entries_mut(&mut store)?;
    if taps
        .iter()
        .any(|tap| tap.get("repo").and_then(Value::as_str) == Some(repo))
    {
        return Ok(false);
    }
    taps.push(json!({"repo": repo, "path": path}));
    save_tap_store(profile, &store)?;
    Ok(true)
}

/// Remove a custom tap by repo name; `false` when it was not configured.
pub fn remove_tap(profile: &Path, repo: &str) -> Result<bool> {
    let repo = repo.trim();
    if repo.is_empty() {
        bail!("repo is required");
    }
    let mut store = load_tap_store(profile)?;
    let taps = tap_entries_mut(&mut store)?;
    let before = taps.len();
    taps.retain(|tap| tap.get("repo").and_then(Value::as_str) != Some(repo));
    if taps.len() == before {
        return Ok(false);
    }
    save_tap_store(profile, &store)?;
    Ok(true)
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

fn same_path(entry: &str, root: &Path) -> bool {
    let entry = expand_home(entry);
    fs::canonicalize(&entry).unwrap_or(entry) == root
}

fn config_string_list(text: &str, key: &str) -> Vec<String> {
    hermes_config::document::parse_document(text)
        .ok()
        .and_then(|config| {
            hermes_config::document::get_path(&config, key)
                .ok()
                .flatten()
                .cloned()
        })
        .map(|value| match value {
            Value::Array(entries) => entries
                .into_iter()
                .filter_map(|entry| match entry {
                    Value::String(text) => Some(text),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .collect(),
            Value::String(text) => vec![text],
            _ => Vec::new(),
        })
        .unwrap_or_default()
}

/// Configured trusted project roots (`skills.trusted_project_dirs`).
pub fn trusted_project_dirs(profile: &Path) -> Result<Vec<String>> {
    let text = crate::profile_config::read_config(profile)?;
    Ok(config_string_list(&text, TRUSTED_KEY))
}

/// Trust a project root; `false` when already trusted. The path is stored canonically.
pub fn trust_project_dir(profile: &Path, root: &Path) -> Result<bool> {
    let text = crate::profile_config::read_config(profile)?;
    let mut trusted = config_string_list(&text, TRUSTED_KEY);
    if trusted.iter().any(|entry| same_path(entry, root)) {
        return Ok(false);
    }
    trusted.push(root.display().to_string());
    let updated = hermes_config::document::set_text(&text, TRUSTED_KEY, &json!(trusted), false)
        .with_context(|| format!("write {TRUSTED_KEY}"))?;
    write_config(profile, &updated)?;
    Ok(true)
}

/// Revoke trust for a project root; `false` when it was not trusted.
pub fn untrust_project_dir(profile: &Path, root: &Path) -> Result<bool> {
    let text = crate::profile_config::read_config(profile)?;
    let trusted = config_string_list(&text, TRUSTED_KEY);
    let kept: Vec<String> = trusted
        .iter()
        .filter(|entry| !same_path(entry, root))
        .cloned()
        .collect();
    if kept.len() == trusted.len() {
        return Ok(false);
    }
    let updated = hermes_config::document::set_text(&text, TRUSTED_KEY, &json!(kept), false)
        .with_context(|| format!("write {TRUSTED_KEY}"))?;
    write_config(profile, &updated)?;
    Ok(true)
}

fn valid_platform(platform: &str) -> bool {
    !platform.is_empty()
        && platform.len() <= 64
        && platform
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

/// Enable or disable a skill globally (`platform = None`) or for one platform. Essential skills
/// (`hermes-agent`) cannot be disabled. Returns the updated disabled-name list.
pub fn set_skill_enabled(
    profile: &Path,
    name: &str,
    enabled: bool,
    platform: Option<&str>,
) -> Result<Vec<String>> {
    let name = name.trim();
    ensure!(!name.is_empty(), "name is required");
    if !enabled {
        ensure!(
            name != "hermes-agent",
            "Skill 'hermes-agent' is essential to Hermes and cannot be disabled."
        );
    }
    let key = match platform
        .map(str::trim)
        .filter(|platform| !platform.is_empty())
    {
        Some(platform) => {
            ensure!(valid_platform(platform), "invalid platform {platform:?}");
            format!("skills.platform_disabled.{platform}")
        }
        None => DISABLED_KEY.to_owned(),
    };
    let text = crate::profile_config::read_config(profile)?;
    let mut disabled = config_string_list(&text, &key);
    disabled.retain(|entry| entry.trim() != name);
    if !enabled {
        disabled.push(name.to_owned());
    }
    disabled.sort();
    disabled.dedup();
    let updated = hermes_config::document::set_text(&text, &key, &json!(disabled), false)
        .with_context(|| format!("write {key}"))?;
    write_config(profile, &updated)?;
    Ok(disabled)
}
