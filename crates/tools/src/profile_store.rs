//! Small shared helpers for tools that persist profile state.
//!
//! Mirrors the atomic, comment-preserving profile config writes used by the CLI
//! (`hermes_cli/config.py::save_config`): the existing file must be a regular file, new content
//! is staged in the profile directory and atomically replaces `config.yaml`.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::profile_config;

/// Read-modify-write the profile's `config.yaml` through a closure over its text.
pub fn edit_config(
    profile: &Path,
    edit: impl FnOnce(&str) -> Result<String>,
) -> Result<String> {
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
