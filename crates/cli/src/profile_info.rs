//! `hermes profile info <name>` — a profile's `distribution.yaml` manifest.
//!
//! Ports `hermes_cli/profile_cmd.py::_profile_info` and
//! `hermes_cli/profile_distribution.py::describe_distribution`: prints the manifest name/version
//! and optional metadata plus declared environment variables. Distribution install/update remain
//! gaps (`profile install` / `profile update` are not part of this port).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::Profiles;

fn text(config: &Value, key: &str) -> Option<String> {
    doc::get_path(config, key)
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Print distribution metadata for one profile.
pub fn info(root: &Path, name: &str) -> Result<()> {
    let profiles = Profiles::at(root.to_owned())?;
    let dir = profiles.meta_dir(name)?;
    let manifest_path = dir.join("distribution.yaml");
    if !manifest_path.is_file() {
        println!("Profile '{name}' is not a distribution (no distribution.yaml).");
        return Ok(());
    }
    let source = fs::read_to_string(&manifest_path)
        .with_context(|| format!("read {}", manifest_path.display()))?;
    let manifest = doc::parse_document(&source)
        .with_context(|| format!("parse {}", manifest_path.display()))?;
    println!();
    println!(
        "Distribution: {}",
        text(&manifest, "name").unwrap_or_else(|| "?".to_owned())
    );
    println!(
        "Version:      {}",
        text(&manifest, "version").unwrap_or_else(|| "?".to_owned())
    );
    for (key, label) in [
        ("description", "Description:  "),
        ("author", "Author:       "),
        ("license", "License:      "),
        ("hermes_requires", "Requires:     Hermes "),
        ("source", "Source:       "),
        ("installed_at", "Installed:    "),
    ] {
        if let Some(value) = text(&manifest, key) {
            println!("{label}{value}");
        }
    }
    if let Some(requirements) = doc::get_path(&manifest, "env_requires")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        && !requirements.is_empty()
    {
        println!();
        println!("Environment variables:");
        for requirement in requirements {
            let Some(name) = requirement.get("name").and_then(Value::as_str) else {
                continue;
            };
            let required = requirement
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut line = format!(
                "  {name} ({})",
                if required { "required" } else { "optional" }
            );
            if let Some(description) = requirement.get("description").and_then(Value::as_str) {
                line.push_str(&format!(" — {description}"));
            }
            println!("{line}");
            if let Some(default) = requirement.get("default") {
                let display = default
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| default.to_string());
                println!("      default: {display}");
            }
        }
    }
    println!();
    Ok(())
}
