//! Small shared helpers for tools that persist profile state.
//!
//! Mirrors the atomic, comment-preserving profile config writes used by the CLI
//! (`hermes_cli/config.py::save_config`): the existing file must be a regular file, new content
//! is staged in the profile directory and atomically replaces `config.yaml`.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};

use crate::profile_config;

/// Read-modify-write the profile's `config.yaml` through a closure over its text.
pub fn edit_config(profile: &Path, edit: impl FnOnce(&str) -> Result<String>) -> Result<String> {
    let current = profile_config::read_config(profile).context("read profile config")?;
    let updated = edit(&current)?;
    write_config(profile, &updated)?;
    Ok(updated)
}

/// Atomically replace `profile/config.yaml` with `content`.
pub fn write_config(profile: &Path, content: &str) -> Result<()> {
    fs::create_dir_all(profile).context("create profile directory")?;
    let path = profile.join(profile_config::CONFIG_MARKER);
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.file_type().is_file(),
            "profile config must be a regular file"
        );
    }
    let mut staged = tempfile::NamedTempFile::new_in(profile).context("stage profile config")?;
    staged
        .write_all(content.as_bytes())
        .context("write profile config")?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .context("replace profile config")?;
    Ok(())
}

/// Write a JSON state file atomically (0600 on Unix for credential-adjacent state).
pub fn write_private_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("state file has no parent directory"))?;
    fs::create_dir_all(parent).context("create state directory")?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).context("stage state file")?;
    serde_json::to_writer_pretty(&mut staged, value).context("serialize state file")?;
    staged.write_all(b"\n").context("write state file")?;
    staged
        .persist(path)
        .map_err(|error| error.error)
        .context("replace state file")?;
    Ok(())
}

/// Whether the profile's SQLite session store exists and holds `session_id`.
pub fn session_metadata_exists(profile: &Path, session_id: &str) -> bool {
    if !profile.join("sessions.sqlite3").is_file() {
        return false;
    }
    hermes_sqlite::session_metadata_exists(profile, session_id).unwrap_or(false)
}

/// Read one top-level key from a session's `model_config` JSON object through the tool-facing
/// session metadata store. `None` when the store/row/key is absent.
pub fn read_session_model_config_value(
    profile: &Path,
    session_id: &str,
    key: &str,
) -> Option<Value> {
    if !profile.join("sessions.sqlite3").is_file() {
        return None;
    }
    let config = hermes_sqlite::session_model_config(profile, session_id)
        .ok()
        .flatten()?;
    config.get(key).cloned()
}

/// Merge one top-level key into a session's `model_config` JSON object. Returns `Ok(false)` when
/// no SQLite session row exists (the caller may fall back to its legacy per-file store).
pub fn write_session_model_config_value(
    profile: &Path,
    session_id: &str,
    key: &str,
    value: &Value,
) -> Result<bool> {
    if !session_metadata_exists(profile, session_id) {
        return Ok(false);
    }
    let mut patch = Map::new();
    patch.insert(key.to_owned(), value.clone());
    hermes_sqlite::merge_session_model_config(profile, session_id, &patch)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(true)
}

/// Session ids whose `model_config` JSON object carries `key`, newest first.
pub fn session_ids_with_model_config_key(profile: &Path, key: &str) -> Vec<String> {
    if !profile.join("sessions.sqlite3").is_file() {
        return Vec::new();
    }
    hermes_sqlite::session_ids_with_model_config_key(profile, key).unwrap_or_default()
}

/// The live compression tip of `session_id` (`get_compression_tip`), or `session_id` itself
/// when the SQLite store or a continuation row is absent.
pub fn resolve_session_tip(profile: &Path, session_id: &str) -> String {
    if !profile.join("sessions.sqlite3").is_file() {
        return session_id.to_owned();
    }
    hermes_sqlite::compression_tip(profile, session_id).unwrap_or_else(|_| session_id.to_owned())
}
