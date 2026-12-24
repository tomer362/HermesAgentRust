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
use hermes_config::model::ModelConfig;
use hermes_providers::fallback;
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

/// The port's support-text redactor, line by line (`hermes_tools::redact`), applied after the
/// exact-secret replacement as upstream's `_redacted` does.
fn redacted(text: &str, secrets: &[&str], max_chars: Option<usize>) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().filter(|secret| secret.len() >= 8) {
        text = text.replace(secret, "***");
    }
    let text = text
        .split('\n')
        .map(|line| hermes_tools::redact::file_line(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    match max_chars {
        Some(limit) => text.chars().take(limit).collect(),
        None => text,
    }
}

/// `" <hint>"` from the provider profile's `missing_credentials_hint`. No profile in the port (or
/// upstream's built-in set) overrides the default `None`, so the suffix is empty.
fn missing_credentials_suffix(_provider: &str) -> String {
    String::new()
}

/// `api_mode` for an entry from its original base URL (`_fallback_api_mode_hint`): an explicit
/// `api_mode`/`transport` wins; otherwise Anthropic wires are detected from the provider or host.
fn api_mode_hint(item: &Value, provider: &str, base_url: &str) -> (bool, String) {
    let explicit = item
        .get("api_mode")
        .or_else(|| item.get("transport"))
        .and_then(Value::as_str)
        .map(|mode| mode.trim().to_lowercase())
        .and_then(|mode| match mode.as_str() {
            "chat_completions" | "openai" | "openai_chat" => Some("chat_completions".to_owned()),
            "codex_responses" | "responses" => Some("codex_responses".to_owned()),
            "anthropic_messages" | "anthropic" => Some("anthropic_messages".to_owned()),
            _ => None,
        });
    if let Some(mode) = explicit {
        return (true, mode);
    }
    let lowered = base_url.trim().trim_end_matches('/').to_lowercase();
    let host_mandated = lowered.contains("api.anthropic.com")
        || lowered.ends_with("/anthropic")
        || lowered.contains("api.kimi.com/coding");
    if provider == "anthropic" || host_mandated {
        return (false, "anthropic_messages".to_owned());
    }
    (false, "chat_completions".to_owned())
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
    let config = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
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

fn primary_entry(config: &Value) -> Option<Value> {
    let model = config.get("model")?.as_object()?;
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let model_id = model
        .get("default")
        .or_else(|| model.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let mut entry = serde_json::Map::new();
    entry.insert("provider".into(), Value::String(provider.to_owned()));
    entry.insert("model".into(), Value::String(model_id.to_owned()));
    for key in ["base_url", "api_mode"] {
        if let Some(value) = model
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            entry.insert(key.into(), Value::String(value.to_owned()));
        }
    }
    Some(Value::Object(entry))
}

/// Upstream `agent.backend_identity.same_deployment`: provider+model must match; base_url
/// distinguishes only when both sides carry an explicit URL. Same-URL shim aliases count as one
/// deployment unless both labels are registered first-class providers.
fn same_deployment(
    left_provider: &str,
    left_model: &str,
    left_base_url: Option<&str>,
    right_provider: &str,
    right_model: &str,
    right_base_url: Option<&str>,
) -> bool {
    let provider = |value: &str| fallback::normalize_fallback_provider(value);
    let model = |value: &str| value.trim().to_lowercase();
    let base = |value: Option<&str>| {
        value
            .map(|url| hermes_config::providers::normalize_route_base_url(url.trim()))
            .unwrap_or_default()
    };
    let a_provider = provider(left_provider);
    let b_provider = provider(right_provider);
    let a_model = model(left_model);
    let b_model = model(right_model);
    let a_base = base(left_base_url);
    let b_base = base(right_base_url);
    let registry =
        |name: &str| !name.is_empty() && hermes_providers::registry::is_known_auth_provider(name);
    if !a_provider.is_empty() && !b_provider.is_empty() && a_provider == b_provider {
        if !a_model.is_empty() && !b_model.is_empty() && a_model != b_model {
            return false;
        }
        return !(!a_base.is_empty() && !b_base.is_empty() && a_base != b_base);
    }
    !a_base.is_empty()
        && a_base == b_base
        && !a_model.is_empty()
        && a_model == b_model
        && !(registry(&a_provider) && registry(&b_provider))
}

/// `hermes fallback add`: launch the model picker and append its selection to the chain.
pub async fn add(root: &Path, refresh: bool) -> Result<()> {
    let mut console = crate::prompt::Console::stdio();
    add_with_console(root, refresh, &mut console).await
}

/// Injectable-stdio variant of [`add`] (scripted stdin tests / future ACP setup adapters).
pub(crate) async fn add_with_console(
    root: &Path,
    refresh: bool,
    console: &mut crate::prompt::Console<'_>,
) -> Result<()> {
    let source = read_config(root)?;
    let config = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
    let model_config = ModelConfig::parse_for_profile(root, &source).unwrap_or_default();
    let current_model = doc::get_path(&config, "model.default")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .or_else(|| {
            doc::get_path(&config, "model")
                .ok()
                .flatten()
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .trim()
        .to_owned();
    let current_provider = doc::get_path(&config, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|provider| !provider.eq_ignore_ascii_case("auto"))
        .unwrap_or("")
        .trim()
        .to_owned();
    console.line(
        "\n  Adding a fallback provider.  The picker below is the same one used by\n  `hermes model` \u{2014} select the provider + model you want as a fallback.\n",
    );
    let settings = crate::model_setup::FlowSettings {
        refresh,
        ask_reasoning: false,
        nous: crate::model_setup::NousLoginOptions::default(),
    };
    let selection = crate::model_cmd::select_interactive(
        root,
        &source,
        &config,
        &model_config,
        &current_model,
        &current_provider,
        &settings,
        console,
    )
    .await?;
    let Some(selection) = selection else {
        console.line("\n  No fallback added.");
        return Ok(());
    };
    if selection.provider.trim().is_empty() || selection.model.trim().is_empty() {
        console.line("\n  No fallback added.");
        return Ok(());
    }
    let mut candidate = serde_json::Map::new();
    candidate.insert(
        "provider".into(),
        Value::String(selection.provider.trim().to_owned()),
    );
    candidate.insert(
        "model".into(),
        Value::String(selection.model.trim().to_owned()),
    );
    if let Some(base_url) = selection
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|base_url| !base_url.is_empty())
    {
        candidate.insert(
            "base_url".into(),
            Value::String(base_url.trim_end_matches('/').to_owned()),
        );
    }
    if let Some(api_mode) = selection
        .api_mode
        .as_deref()
        .map(str::trim)
        .filter(|api_mode| !api_mode.is_empty())
    {
        candidate.insert("api_mode".into(), Value::String(api_mode.to_owned()));
    }
    let candidate = Value::Object(candidate);
    if let Some(primary) = primary_entry(&config) {
        let primary_provider = primary
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        let primary_model = primary.get("model").and_then(Value::as_str).unwrap_or("");
        let primary_base_url = primary.get("base_url").and_then(Value::as_str);
        if same_deployment(
            primary_provider,
            primary_model,
            primary_base_url,
            &selection.provider,
            &selection.model,
            selection.base_url.as_deref(),
        ) {
            console.line(format!(
                "\n  Selected model matches the current primary ({}  (via {})).",
                selection.model, selection.provider
            ));
            console.line("  A provider cannot be a fallback for itself \u{2014} no change.");
            return Ok(());
        }
    }
    // Reload after the picker: provider-specific flows may have saved a custom endpoint or
    // credential, and the chain write must not clobber those writes.
    let fresh_source = read_config(root)?;
    let fresh_config =
        doc::merged_config_for_profile(root, &fresh_source).context("parse profile config")?;
    let existing = fallback::get_fallback_chain(&fresh_config);
    if existing.iter().any(|entry| {
        same_deployment(
            &entry.provider,
            &entry.model,
            entry.base_url.as_deref(),
            &selection.provider,
            &selection.model,
            selection.base_url.as_deref(),
        )
    }) {
        console.line(format!(
            "\n  {}  (via {}) is already in the fallback chain \u{2014} skipped.",
            selection.model, selection.provider
        ));
        return Ok(());
    }
    let mut remaining: Vec<Value> = existing.into_iter().map(|entry| entry.raw).collect();
    remaining.push(candidate);
    write_chain(root, &fresh_source, &remaining)?;
    console.line(format!(
        "\n  Added fallback: {}",
        describe(&Entry {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            base_url: selection.base_url.clone(),
        })
    ));
    console.line(format!(
        "  Chain is now {} long.\n",
        entries_label(remaining.len())
    ));
    console.line("  Run `hermes fallback list` to view, or `hermes fallback remove` to delete.");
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
pub async fn run(root: &Path, json: bool, live: bool) -> Result<bool> {
    let source = read_config(root)?;
    let config = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
    let env = ProfileEnv::load(root);
    let model_config = ModelConfig::parse_for_profile(root, &source).unwrap_or_default();
    let mut results = Vec::new();
    let mut probes: Vec<(usize, String, String, String, String)> = Vec::new();
    let mut ok = true;
    let chain_entries = fallback::get_fallback_chain(&config);
    for entry in &chain_entries {
        let normalized = fallback::normalize_fallback_provider(&entry.provider);
        let profile = route_profile(&normalized);
        let custom_known =
            hermes_providers::custom::find(&model_config.custom_providers, &entry.provider)
                .is_some()
                || normalized == "custom";
        let known = profile.is_some()
            || hermes_providers::registry::is_known_auth_provider(&entry.provider)
            || custom_known;
        let resolved = fallback::resolve_entry_route(root, entry, &env);
        let configured = known;
        let auth_ready = resolved.is_ok();
        let inline = entry
            .raw
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let key_env = entry
            .raw
            .get("key_env")
            .or_else(|| entry.raw.get("api_key_env"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let env_set = |name: &str| {
            env.resolve(name, |name| std::env::var(name).ok())
                .is_some_and(|value| !value.trim().is_empty())
        };
        let auth_source = if resolved.is_err() && !auth_ready {
            ""
        } else if inline.is_some() {
            "explicit"
        } else if key_env.is_some_and(env_set) {
            "key_env"
        } else if profile
            .is_some_and(|profile| !hermes_providers::registry::requires_credential(profile))
        {
            "none"
        } else if let Some(profile) = profile {
            let mut variables = vec![profile.key_env];
            variables.extend(
                hermes_providers::registry::credential_envs(profile)
                    .iter()
                    .copied(),
            );
            if variables.iter().any(|name| env_set(name)) {
                "env"
            } else if resolved.is_ok() {
                "oauth"
            } else {
                ""
            }
        } else if resolved.is_ok() {
            "oauth"
        } else {
            ""
        };
        let (status, error) = if !configured {
            (
                "config",
                redacted(
                    &format!(
                        "Unknown provider '{}'. Check 'hermes model' for available providers, or run 'hermes doctor' to diagnose config issues.",
                        entry.provider.to_lowercase()
                    ),
                    &[],
                    None,
                ),
            )
        } else if !auth_ready {
            let detail = resolved.as_ref().err().cloned().unwrap_or_else(|| {
                format!(
                    "No usable credentials found for {}.{}",
                    entry.provider.to_lowercase(),
                    missing_credentials_suffix(&entry.provider.to_lowercase())
                )
            });
            ("auth", redacted(&detail, &[], None))
        } else {
            ("ready (static)", String::new())
        };
        let ready = configured && auth_ready;
        ok &= ready;
        let (base, resolved_mode, resolved_key) = match &resolved {
            Ok(route) => (
                route.base_url.clone(),
                Some(route.mode.wire_name()),
                Some(route.key.clone()),
            ),
            Err(_) => (
                entry
                    .base_url
                    .clone()
                    .or_else(|| profile.map(|profile| profile.base_url.to_owned()))
                    .unwrap_or_default(),
                None,
                None,
            ),
        };
        let (_, hinted_mode) = api_mode_hint(
            &entry.raw,
            &entry.provider.to_lowercase(),
            entry.base_url.as_deref().unwrap_or_default(),
        );
        let api_mode = resolved_mode
            .map(str::to_owned)
            .unwrap_or_else(|| hinted_mode.clone());
        if ready && !matches!(entry.provider.to_lowercase().as_str(), "auto" | "moa") {
            let key = resolved_key
                .or_else(|| inline.map(str::to_owned))
                .or_else(|| {
                    key_env.and_then(|name| env.resolve(name, |name| std::env::var(name).ok()))
                })
                .or_else(|| {
                    let profile = profile?;
                    std::iter::once(profile.key_env)
                        .chain(
                            hermes_providers::registry::credential_envs(profile)
                                .iter()
                                .copied(),
                        )
                        .find_map(|name| env.resolve(name, |name| std::env::var(name).ok()))
                })
                .map(|key| key.trim().to_owned())
                .unwrap_or_default();
            probes.push((
                results.len(),
                entry.provider.to_lowercase(),
                base.clone(),
                key,
                api_mode.clone(),
            ));
        }
        results.push(serde_json::json!({
            "provider": entry.provider.to_lowercase(),
            "model": entry.model,
            "base_url": if configured { redacted(&base, &[], None) } else { String::new() },
            "api_mode": if configured { api_mode.as_str() } else { "" },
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
    if live {
        for (index, provider, base, key, api_mode) in probes {
            let model = results[index]["model"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let outcome = probe(&provider, &api_mode, &base, &key, &model).await;
            let row = &mut results[index];
            row["latency_ms"] = outcome.latency_ms.map_or(Value::Null, Value::from);
            row["model_returned"] = Value::String(outcome.model_returned);
            if outcome.ready {
                row["inference_ready"] = Value::Bool(true);
                row["status"] = Value::String("ready".to_owned());
            } else {
                ok = false;
                row["ready"] = Value::Bool(false);
                row["inference_ready"] = Value::Bool(false);
                row["error_class"] = Value::String(outcome.error_class.clone());
                row["status"] = Value::String(outcome.error_class);
                row["error"] = Value::String(outcome.error);
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": active_profile_name(root),
                "live": live,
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
                mark(result["inference_ready"].as_bool()),
                result["latency_ms"]
                    .as_u64()
                    .map_or("\u{2014}".to_owned(), |ms| format!("{ms} ms")),
                text("status")
            );
            let error = text("error");
            if !error.is_empty() {
                println!("     {error}");
            }
        }
        println!();
        if !live {
            println!(
                "  Static check only (no inference request sent). Use --live to send one minimal request per entry."
            );
            println!();
        }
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
    let config = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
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
    let config = doc::merged_config_for_profile(root, &source).context("parse profile config")?;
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

const LIVE_PROMPT: &str = "Reply with exactly: OK";
const LIVE_MAX_TOKENS: u64 = 512;
const LIVE_TIMEOUT_SECONDS: u64 = 30;

struct Probe {
    ready: bool,
    latency_ms: Option<u64>,
    model_returned: String,
    error_class: String,
    error: String,
}

/// A dated snapshot of the requested alias, or a `-latest` pointer, answers as that alias
/// (upstream `answered_by_requested_model`); anything else is another model.
pub(crate) fn answered_by_requested_model(requested: &str, returned: &str) -> bool {
    if returned.is_empty() {
        return true;
    }
    let canonical = |id: &str| id.trim().to_lowercase();
    let split = |id: String| match id.split_once(':') {
        Some((name, tag)) => (name.to_owned(), tag.to_owned()),
        None => (id, String::new()),
    };
    let (mut want, want_tag) = split(canonical(requested));
    let (mut got, got_tag) = split(canonical(returned));
    if !got_tag.is_empty() && got_tag != want_tag {
        return false;
    }
    if !want.contains('/') || !got.contains('/') {
        want = want.rsplit('/').next().unwrap_or_default().to_owned();
        got = got.rsplit('/').next().unwrap_or_default().to_owned();
    }
    let Some(suffix) = got.strip_prefix(&want) else {
        return false;
    };
    let digits = |text: &str| text.chars().all(|c| c.is_ascii_digit());
    suffix.is_empty()
        || suffix == "-latest"
        || suffix.strip_prefix('-').is_some_and(|rest| {
            match rest.split('-').collect::<Vec<_>>().as_slice() {
                [single] => matches!(single.len(), 4 | 8) && digits(single),
                [year, month, day] => {
                    year.len() == 4
                        && month.len() == 2
                        && day.len() == 2
                        && [year, month, day].iter().all(|part| digits(part))
                }
                _ => false,
            }
        })
}

fn failure(error_class: &str, error: impl Into<String>, latency_ms: Option<u64>) -> Probe {
    Probe {
        ready: false,
        latency_ms,
        model_returned: String::new(),
        error_class: error_class.to_owned(),
        error: error.into(),
    }
}

/// One minimal request on the entry's own route; the verdict mirrors `check_entry_live`.
async fn probe(_provider: &str, api_mode: &str, base_url: &str, key: &str, model: &str) -> Probe {
    let anthropic = api_mode == "anthropic_messages";
    let base = base_url.trim_end_matches('/');
    let (url, body) = if anthropic {
        (
            format!("{base}/v1/messages"),
            serde_json::json!({
                "model": model, "max_tokens": LIVE_MAX_TOKENS,
                "messages": [{"role": "user", "content": LIVE_PROMPT}],
            }),
        )
    } else {
        (
            format!("{base}/chat/completions"),
            serde_json::json!({
                "model": model, "max_tokens": LIVE_MAX_TOKENS,
                "messages": [{"role": "user", "content": LIVE_PROMPT}],
            }),
        )
    };
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(LIVE_TIMEOUT_SECONDS))
        .build()
    {
        Ok(client) => client,
        Err(error) => return failure("live_unknown", error.to_string(), None),
    };
    let mut request = client.post(&url).json(&body);
    if anthropic {
        request = request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01");
    } else if !key.is_empty() {
        request = request.bearer_auth(key);
    }
    let started = std::time::Instant::now();
    let response = request.send().await;
    let elapsed = || Some(started.elapsed().as_millis() as u64);
    let redact = |text: String| {
        let text = if key.len() >= 8 {
            text.replace(key, "***")
        } else {
            text
        };
        text.chars().take(300).collect::<String>()
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            let class = if error.is_timeout() {
                "live_timeout"
            } else {
                "live_connection"
            };
            return failure(class, redact(error.to_string()), elapsed());
        }
    };
    let status = response.status();
    let latency = elapsed();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let class = match status.as_u16() {
            401 | 403 => "live_auth",
            404 => "live_model_not_found",
            408 => "live_timeout",
            429 => "live_rate_limit",
            500..=599 => "live_server_error",
            _ => "live_format_error",
        };
        return failure(class, redact(format!("HTTP {status}: {text}")), latency);
    }
    let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if let Some(error) = data
        .get("error")
        .filter(|error| error.as_object().is_some_and(|map| !map.is_empty()))
    {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("provider error");
        return failure("live_unknown", redact(message.to_owned()), latency);
    }
    let content = if anthropic {
        data["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| block["text"].as_str().or(block["thinking"].as_str()))
                    .collect::<String>()
            })
            .unwrap_or_default()
    } else {
        let message = &data["choices"][0]["message"];
        [
            &message["content"],
            &message["reasoning_content"],
            &message["reasoning"],
        ]
        .iter()
        .find_map(|value| value.as_str().filter(|text| !text.trim().is_empty()))
        .unwrap_or_default()
        .to_owned()
    };
    if content.trim().is_empty() {
        return failure(
            "live_response",
            "the provider answered without a usable completion",
            latency,
        );
    }
    // Only a provider's own `model` field is evidence; adapter wires echo the request.
    let returned = if anthropic {
        ""
    } else {
        data["model"].as_str().unwrap_or_default()
    };
    if !answered_by_requested_model(model, returned) {
        return Probe {
            ready: false,
            latency_ms: latency,
            model_returned: redact(returned.to_owned()),
            error_class: "model_mismatch".to_owned(),
            error: redact(format!("requested {model:?} but {returned:?} answered")),
        };
    }
    Probe {
        ready: true,
        latency_ms: latency,
        model_returned: redact(returned.to_owned()),
        error_class: String::new(),
        error: String::new(),
    }
}
