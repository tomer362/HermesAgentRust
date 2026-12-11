//! `hermes fallback` — inspect the fallback provider chain.
//!
//! Ports the read-only slice of upstream `hermes_cli/fallback_cmd.py`: list the normalized
//! `fallback_providers` chain (merging the legacy `fallback_model` key) and check that each entry
//! names a registered provider and has its credential configured. The interactive `add` picker,
//! `check --live` and the runtime fallback chain remain gaps.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_providers::registry::route_profile;
use hermes_tools::profile_config::read_config;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    provider: String,
    model: String,
    base_url: Option<String>,
}

/// Normalize one fallback entry: trim provider/model, collapse the base URL.
fn parse_entry(item: &Value) -> Option<Entry> {
    let provider = item.get("provider")?.as_str()?.trim().to_owned();
    let model = item.get("model")?.as_str()?.trim().to_owned();
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(Entry {
        provider,
        model,
        base_url: item
            .get("base_url")
            .and_then(Value::as_str)
            .map(|value| value.trim().trim_end_matches('/'))
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
    })
}

/// The effective chain: `fallback_providers` then legacy `fallback_model`, deduplicated by route.
/// Each item keeps its extra keys (`api_mode`, inline keys) for rewriting.
fn chain(config: &Value) -> Vec<(Value, Entry)> {
    let mut chain = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in ["fallback_providers", "fallback_model"] {
        let Some(raw) = doc::get_path(config, key).ok().flatten() else {
            continue;
        };
        let items = match raw {
            Value::Array(items) => items.clone(),
            Value::Object(_) => vec![raw.clone()],
            _ => Vec::new(),
        };
        for item in items {
            let Some(entry) = parse_entry(&item) else {
                continue;
            };
            let identity = (
                entry.provider.to_lowercase(),
                entry.model.to_lowercase(),
                entry.base_url.clone().unwrap_or_default().to_lowercase(),
            );
            if !seen.insert(identity) {
                continue;
            }
            let mut normalized = item;
            if let Value::Object(map) = &mut normalized {
                map.insert("provider".to_owned(), Value::String(entry.provider.clone()));
                map.insert("model".to_owned(), Value::String(entry.model.clone()));
                match &entry.base_url {
                    Some(base) => {
                        map.insert("base_url".to_owned(), Value::String(base.clone()));
                    }
                    None => {
                        map.remove("base_url");
                    }
                }
            }
            chain.push((normalized, entry));
        }
    }
    chain
}

fn entries(config: &Value) -> Vec<Entry> {
    chain(config).into_iter().map(|(_, entry)| entry).collect()
}

fn describe(entry: &Entry) -> String {
    let mut text = format!("{}  (via {})", entry.model, entry.provider);
    if let Some(base) = &entry.base_url {
        text.push_str(&format!("  [{base}]"));
    }
    text
}

fn entries_label(count: usize) -> String {
    format!("{count} {}", if count == 1 { "entry" } else { "entries" })
}

/// Profile name inferred from the state directory, as upstream `get_active_profile_name`.
fn active_profile_name(root: &Path) -> String {
    match (root.parent().and_then(Path::file_name), root.file_name()) {
        (Some(parent), Some(name)) if parent == "profiles" => name.to_string_lossy().into_owned(),
        _ => "default".to_owned(),
    }
}

/// `hermes fallback list`: the primary model and the chain (upstream `cmd_fallback_list`).
pub fn list(root: &Path) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let entries = entries(&config);
    if entries.is_empty() {
        println!("\n  No fallback providers configured.\n");
        println!("  Add one with:  hermes fallback add\n");
        return Ok(());
    }
    println!();
    if let Some(primary) = describe_primary(&config) {
        println!("  Primary:   {primary}\n");
    }
    println!("  Fallback chain ({}):", entries_label(entries.len()));
    for (index, entry) in entries.iter().enumerate() {
        println!("    {}. {}", index + 1, describe(entry));
    }
    println!();
    println!("  Tried in order when the primary fails (rate-limit, 5xx, connection errors).");
    println!(
        "  Docs: https://hermes-agent.nousresearch.com/docs/user-guide/features/fallback-providers\n"
    );
    Ok(())
}

/// One-line description of the primary model (upstream `_describe_primary`).
fn describe_primary(config: &Value) -> Option<String> {
    match doc::get_path(config, "model").ok().flatten()? {
        Value::Object(map) => {
            let text = |key: &str| {
                map.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            let provider = text("provider").unwrap_or("?");
            let model = text("default").or_else(|| text("model")).unwrap_or("?");
            Some(format!("{model}  (via {provider})"))
        }
        Value::String(name) => Some(name.trim().to_owned()).filter(|name| !name.is_empty()),
        _ => None,
    }
}

/// `hermes fallback check`: static readiness of every entry; false when any entry is not ready.
pub fn run(root: &Path, json: bool) -> Result<bool> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let env = ProfileEnv::load(root);
    let mut results = Vec::new();
    let mut ok = true;
    for (item, entry) in chain(&config).iter() {
        let profile = route_profile(&entry.provider);
        let inline = item
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let key_env = item
            .get("key_env")
            .or_else(|| item.get("api_key_env"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let env_set = |name: &str| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        };
        let (auth_ready, auth_source) = if profile.is_none() {
            (false, "")
        } else if inline.is_some() {
            (true, "explicit")
        } else if key_env.is_some_and(env_set) {
            (true, "key_env")
        } else if let Some(profile) = profile {
            if !hermes_providers::registry::requires_credential(profile) {
                (true, "none")
            } else {
                let mut variables = vec![profile.key_env];
                variables.extend(
                    hermes_providers::registry::credential_envs(profile)
                        .iter()
                        .copied(),
                );
                if variables.iter().any(|name| env_set(name)) {
                    (true, "env")
                } else {
                    (false, "")
                }
            }
        } else {
            (false, "")
        };
        let configured = profile.is_some();
        let (status, error) = if !configured {
            (
                "config",
                format!(
                    "Unknown provider '{}'. Check 'hermes model' for available providers, or run 'hermes doctor' to diagnose config issues.",
                    entry.provider.to_lowercase()
                ),
            )
        } else if !auth_ready {
            (
                "auth",
                format!(
                    "No usable credentials found for {}.",
                    entry.provider.to_lowercase()
                ),
            )
        } else {
            ("ready (static)", String::new())
        };
        let ready = configured && auth_ready;
        ok &= ready;
        results.push(serde_json::json!({
            "provider": entry.provider.to_lowercase(),
            "model": entry.model,
            "base_url": entry.base_url.clone().unwrap_or_default(),
            "api_mode": "",
            "auth_source": auth_source,
            "configured": configured,
            "auth_ready": auth_ready,
            "inference_ready": Value::Null,
            "latency_ms": Value::Null,
            "model_returned": "",
            "error_class": if ready { "" } else { status },
            "error": error,
            "ready": ready,
            "status": status,
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": active_profile_name(root),
                "live": false,
                "ready": ok,
                "checked_at": chrono::Utc::now().to_rfc3339(),
                "results": results,
            }))?
        );
    } else if results.is_empty() {
        println!("\n  No fallback providers configured. Add one with: hermes fallback add\n");
    } else {
        println!();
        println!(
            "  {:<3}{:<44}{:<8}{:<8}{:<8}{:<10}Status",
            "#", "Provider / model", "Config", "Auth", "Live", "Latency"
        );
        for (index, result) in results.iter().enumerate() {
            let text = |key: &str| result[key].as_str().unwrap_or_default().to_owned();
            let mark = |value: Option<bool>| match value {
                None => "\u{2014}",
                Some(true) => "ok",
                Some(false) => "FAIL",
            };
            let label = format!("{} / {}", text("provider"), text("model"));
            let configured = result["configured"].as_bool().unwrap_or(false);
            let auth = configured.then(|| result["auth_ready"].as_bool().unwrap_or(false));
            println!(
                "  {:<3}{:<44}{:<8}{:<8}{:<8}{:<10}{}",
                index + 1,
                label.chars().take(43).collect::<String>(),
                mark(Some(configured)),
                mark(auth),
                mark(None),
                "\u{2014}",
                text("status")
            );
            let error = text("error");
            if !error.is_empty() {
                println!("     {error}");
            }
        }
        println!();
        println!(
            "  Static check only (no inference request sent). Use --live to send one minimal request per entry."
        );
        println!();
    }
    Ok(ok)
}

/// Replace the chain in config.yaml with `remaining` and drop the legacy key (upstream `_write_chain`).
fn write_chain(root: &Path, source: &str, remaining: &[Value]) -> Result<()> {
    let mut updated = doc::set_text(
        source,
        "fallback_providers",
        &Value::Array(remaining.to_vec()),
        false,
    )
    .context("write the fallback chain")?;
    if let Some(next) = doc::unset_text(&updated, "fallback_model")? {
        updated = next;
    }
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, updated.as_bytes())?;
    temporary
        .persist(root.join("config.yaml"))
        .context("write config.yaml")?;
    Ok(())
}

/// Remove all fallback entries after confirmation (upstream `cmd_fallback_clear`).
pub fn clear(root: &Path, yes: bool) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let chain = entries(&config);
    if chain.is_empty() {
        println!("\n  No fallback providers configured \u{2014} nothing to clear.\n");
        return Ok(());
    }
    println!();
    println!("  Current fallback chain ({}):", entries_label(chain.len()));
    for (index, entry) in chain.iter().enumerate() {
        println!("    {}. {}", index + 1, describe(entry));
    }
    println!();
    if !yes {
        use std::io::Write;
        print!("  Clear all entries? [y/N]: ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        match std::io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => {
                println!("\n  Cancelled.");
                return Ok(());
            }
            Ok(_) => {}
        }
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("  Cancelled \u{2014} no change.");
            return Ok(());
        }
    }
    write_chain(root, &source, &[])?;
    println!("\n  Fallback chain cleared.\n");
    Ok(())
}

/// Pick one fallback entry from a numbered menu and remove it, folding any legacy entry into
/// `fallback_providers`. Mirrors upstream's curses menu's text fallback (Enter keeps default 1).
pub fn remove(root: &Path) -> Result<()> {
    use std::io::Write;

    let source = read_config(root)?;
    let config = doc::merged_config(&source).context("parse profile config")?;
    let mut chain = chain(&config);
    if chain.is_empty() {
        println!("  No fallback providers configured \u{2014} nothing to remove.");
        return Ok(());
    }

    println!();
    println!("  Select a fallback to remove:");
    println!("  Select by number, Enter to confirm.");
    println!();
    for (index, (_, entry)) in chain.iter().enumerate() {
        println!("  (\u{25cb}) {:>2}. {}", index + 1, describe(entry));
    }
    println!("  (\u{25cb}) {:>2}. Cancel", chain.len() + 1);
    println!();
    print!("  Choice [default 1]: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    match std::io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => {
            println!("\n  Cancelled \u{2014} no change.");
            return Ok(());
        }
        Ok(_) => {}
    }
    let trimmed = answer.trim();
    let mut choice = 0;
    if !trimmed.is_empty() {
        let Ok(number) = trimmed.parse::<usize>() else {
            println!("\n  Cancelled \u{2014} no change.");
            return Ok(());
        };
        if number == chain.len() + 1 {
            println!("\n  Cancelled \u{2014} no change.");
            return Ok(());
        }
        if number >= 1 && number <= chain.len() {
            choice = number - 1;
        }
    }

    let (_, removed) = chain.remove(choice);
    let remaining = chain.into_iter().map(|(item, _)| item).collect::<Vec<_>>();
    write_chain(root, &source, &remaining)?;

    println!("\n  Removed fallback: {}", describe(&removed));
    if remaining.is_empty() {
        println!("  Fallback chain is now empty.\n");
    } else {
        println!("  Chain is now {} long.\n", entries_label(remaining.len()));
    }
    Ok(())
}
