//! `hermes model` — show the selected default model and the registered provider catalog.
//!
//! Ports the read-only slice of upstream `hermes model`: current `model.default`/`model.provider`
//! plus the built-in provider registry. The interactive picker, live catalogs, `--refresh`,
//! Nous login and model switching remain gaps.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_tools::profile_config::read_config;
use serde_json::Value;

pub fn run(root: &Path, refresh: bool) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let model = doc::get_path(&config, "model.default")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .or_else(|| {
            doc::get_path(&config, "model")
                .ok()
                .flatten()
                .and_then(Value::as_str)
        })
        .filter(|model| !model.trim().is_empty())
        .unwrap_or("(not set)");
    let provider = doc::get_path(&config, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or("(auto)");
    println!("Current model:    {model}");
    println!("Current provider: {provider}");
    println!();
    println!("Registered providers:");
    for profile in hermes_providers::profiles::ALL {
        let aliases = if profile.aliases.is_empty() {
            String::new()
        } else {
            format!("  aliases: {}", profile.aliases.join(", "))
        };
        println!("  {}{aliases}  [{}]", profile.name, profile.base_url);
    }
    if refresh {
        println!();
        println!("Live model-catalog refresh and the interactive picker are not ported yet.");
    }
    Ok(())
}
