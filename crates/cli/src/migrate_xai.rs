//! `hermes migrate xai` — rewrite xAI models retired on May 15, 2026
//! (`hermes_cli/xai_retirement.py::find_retired_xai_refs`/`apply_migration`).
//!
//! Scans the merged config's model slots (`principal.model`, `model.default`, `model`,
//! `auxiliary.<slot>.model`, `delegation.model`, `tts.xai.model`, `plugins.image_gen.xai.model`),
//! reports them, and with `--apply` rewrites `config.yaml` in place after a backup. Non-reasoning
//! variants also set `reasoning_effort: none` on the slot's parent mapping.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hermes_config::document as doc;
use serde_json::Value;

use crate::profiles::read_config;

const MIGRATION_GUIDE_URL: &str = "https://docs.x.ai/developers/migration/may-15-retirement";
const RETIREMENT_DATE: &str = "May 15, 2026";

const RETIRED_MODELS: [(&str, &str, Option<&str>); 8] = [
    ("grok-4-0709", "grok-4.3", None),
    ("grok-4-fast-reasoning", "grok-4.3", None),
    ("grok-4-fast-non-reasoning", "grok-4.3", Some("none")),
    ("grok-4-1-fast-reasoning", "grok-4.3", None),
    ("grok-4-1-fast-non-reasoning", "grok-4.3", Some("none")),
    ("grok-code-fast-1", "grok-4.3", None),
    ("grok-3", "grok-4.3", None),
    ("grok-imagine-image-pro", "grok-imagine-image-quality", None),
];

#[derive(Clone, Debug)]
struct Issue {
    path: String,
    current: String,
    replacement: String,
    reasoning_effort: Option<String>,
}

fn normalize(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    for prefix in ["x-ai/", "xai/"] {
        if let Some(stripped) = lower.strip_prefix(prefix) {
            return stripped.to_owned();
        }
    }
    lower
}

fn retired(model: &str) -> Option<(&'static str, Option<&'static str>)> {
    if !normalize(model).starts_with("grok-") {
        return None;
    }
    RETIRED_MODELS
        .iter()
        .find(|(retired, _, _)| *retired == normalize(model))
        .map(|(_, replacement, effort)| (*replacement, *effort))
}

fn scan(config: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut check = |path: String, model: Option<&str>| {
        let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
            return;
        };
        if let Some((replacement, effort)) = retired(model) {
            issues.push(Issue {
                path,
                current: model.to_owned(),
                replacement: replacement.to_owned(),
                reasoning_effort: effort.map(str::to_owned),
            });
        }
    };
    for path in ["principal.model", "model.default", "model"] {
        check(
            path.to_owned(),
            doc::get_path(config, path)
                .ok()
                .flatten()
                .and_then(Value::as_str),
        );
    }
    if let Some(auxiliary) = doc::get_path(config, "auxiliary")
        .ok()
        .flatten()
        .and_then(Value::as_object)
    {
        for (slot, value) in auxiliary {
            if let Some(model) = value.get("model").and_then(Value::as_str) {
                check(format!("auxiliary.{slot}.model"), Some(model));
            }
        }
    }
    for path in [
        "delegation.model",
        "tts.xai.model",
        "plugins.image_gen.xai.model",
    ] {
        check(
            path.to_owned(),
            doc::get_path(config, path)
                .ok()
                .flatten()
                .and_then(Value::as_str),
        );
    }
    issues
}

fn backup_path(root: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    root.join("backups/config")
        .join(format!("config-{stamp}.yaml"))
}

pub(crate) fn run(root: &Path, apply: bool, no_backup: bool) -> Result<()> {
    let raw = read_config(root)?;
    let user = doc::parse_document(&raw)?;
    let merged = doc::merged_config(&raw)?;
    let issues = scan(&merged);
    println!();
    println!("\u{25c6} xAI Model Retirement Migration ({RETIREMENT_DATE})");
    println!();
    if issues.is_empty() {
        println!("  \u{2713} No retired xAI models in config \u{2014} nothing to migrate.");
        return Ok(());
    }
    println!("  Found {} retired xAI model reference(s):", issues.len());
    println!();
    for issue in &issues {
        let effort = issue
            .reasoning_effort
            .as_deref()
            .map(|effort| format!(" (set reasoning_effort: \"{effort}\")"))
            .unwrap_or_default();
        println!(
            "    \u{26a0} {}: '{}' \u{2192} use '{}'{effort}",
            issue.path, issue.current, issue.replacement
        );
    }
    println!();
    println!("    \u{2192} Migration guide: {MIGRATION_GUIDE_URL}");
    println!();
    let config_file = root.join("config.yaml");
    if !apply {
        println!("Dry-run mode \u{2014} no changes written.");
        println!(
            "Re-run with `hermes migrate xai --apply` to rewrite {} in-place (backup created automatically).",
            config_file.display()
        );
        return Ok(());
    }
    let mut updated = raw.clone();
    let mut resolved = 0usize;
    for issue in &issues {
        let present = doc::get_path(&user, &issue.path).ok().flatten().is_some();
        if !present {
            continue;
        }
        updated = doc::set_text(
            &updated,
            &issue.path,
            &Value::String(issue.replacement.clone()),
            false,
        )
        .with_context(|| format!("rewrite {}", issue.path))?;
        if let Some(effort) = &issue.reasoning_effort {
            let parent = issue.path.rsplit_once('.').map(|(parent, _)| parent);
            if let Some(parent) = parent {
                updated = doc::set_text(
                    &updated,
                    &format!("{parent}.reasoning_effort"),
                    &Value::String(effort.clone()),
                    false,
                )
                .with_context(|| format!("set {parent}.reasoning_effort"))?;
            }
        }
        resolved += 1;
    }
    if resolved == 0 {
        println!("  \u{26a0} No changes written.");
        return Ok(());
    }
    let backup = if no_backup {
        None
    } else {
        let path = backup_path(root);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&config_file, &path).context("back up config.yaml")?;
        Some(path)
    };
    fs::write(&config_file, updated).context("write config.yaml")?;
    if let Some(path) = backup {
        println!("  \u{2713} Backup: {}", path.display());
    }
    println!(
        "  \u{2713} Updated {resolved} slot(s) in {}",
        config_file.display()
    );
    println!();
    println!("Run `hermes doctor` to confirm no retired xAI models remain.");
    Ok(())
}
