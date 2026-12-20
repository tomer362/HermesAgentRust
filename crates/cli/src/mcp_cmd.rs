//! `hermes mcp add|remove` — edit the profile's `mcp_servers:` config block.
//!
//! Ports upstream `hermes_cli/mcp_config.py::cmd_mcp_add/cmd_mcp_remove` without the network
//! half: the suspicious-config validation, overwrite confirmation, `--env` parsing and the
//! header-auth token flow (the secret goes to the profile `.env`, config.yaml keeps a
//! `Bearer ${MCP_<NAME>_API_KEY}` reference) are upstream's. The live connection probe, tool
//! discovery/selection, OAuth and presets need an MCP client this port does not have yet.

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use serde_json::{Value, json};

fn info(text: &str) {
    println!("  {text}");
}
fn success(text: &str) {
    println!("  \u{2713} {text}");
}
fn warning(text: &str) {
    println!("  \u{26a0} {text}");
}
fn error(text: &str) {
    println!("  \u{2717} {text}");
}

/// Upstream `_confirm`: EOF or an empty answer takes the default.
fn confirm(question: &str, default: bool) -> bool {
    print!("  {question} [{}]: ", if default { "Y/n" } else { "y/N" });
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    match std::io::stdin().lock().read_line(&mut answer) {
        Ok(0) | Err(_) => {
            println!();
            default
        }
        Ok(_) => match answer.trim().to_lowercase().as_str() {
            "" => default,
            other => matches!(other, "y" | "yes"),
        },
    }
}

fn servers(root: &Path) -> Result<serde_json::Map<String, Value>> {
    let text = crate::profiles::read_config(root)?;
    let config = doc::parse_document(&text).context("parse profile config")?;
    Ok(doc::get_path(&config, "mcp_servers")?
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default())
}

fn env_key_for_server(name: &str) -> String {
    let suffix: String = name
        .to_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("MCP_{}_API_KEY", suffix.trim_matches('_'))
}

fn strip_bearer_prefix(token: &str) -> String {
    let stripped = token.trim();
    if stripped.len() >= 7 && stripped[..7].eq_ignore_ascii_case("bearer ") {
        stripped[7..].trim().to_owned()
    } else {
        stripped.to_owned()
    }
}

fn parse_env_assignments(
    raw: &[String],
) -> std::result::Result<serde_json::Map<String, Value>, String> {
    let mut parsed = serde_json::Map::new();
    for item in raw {
        let text = item.trim();
        if text.is_empty() {
            continue;
        }
        let Some((key, value)) = text.split_once('=') else {
            return Err(format!("Invalid --env value '{text}' (expected KEY=VALUE)"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!(
                "Invalid --env value '{text}' (missing variable name)"
            ));
        }
        let mut chars = key.chars();
        let valid = chars
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !valid {
            return Err(format!("Invalid --env variable name '{key}'"));
        }
        parsed.insert(key.to_owned(), json!(value));
    }
    Ok(parsed)
}

/// Upstream `_validate_or_warn`: every issue is a warning; true when the entry is clean.
fn validate_or_warn(name: &str, entry: &Value) -> bool {
    let issues = crate::mcp_security::validate_mcp_server_entry(name, entry);
    for issue in &issues {
        warning(issue);
    }
    if !issues.is_empty() {
        warning(&format!(
            "Server '{name}' was NOT saved due to suspicious configuration."
        ));
    }
    issues.is_empty()
}

fn save_server(root: &Path, name: &str, entry: &Value) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    let updated = doc::set_text(&text, &format!("mcp_servers.{name}"), entry, false)
        .context("write the MCP server entry")?;
    crate::config_cmd::write_config(root, &updated)
}

/// OAuth or Bearer-token setup for an HTTP server; false when the user cancelled.
fn configure_http_auth(
    root: &Path,
    name: &str,
    url: &str,
    auth: Option<&str>,
    entry: &mut Value,
) -> Result<bool> {
    println!();
    if auth == Some("oauth") {
        info(&format!("Starting OAuth flow for '{name}'..."));
        warning("OAuth error: the OAuth flow is not ported");
        info("This server may not support OAuth.");
        if !confirm("Continue without authentication?", true) {
            info("Cancelled.");
            return Ok(false);
        }
        return Ok(true);
    }
    info(&format!("Connecting to {url}"));
    let needs_auth = confirm("Does this server require authentication?", true);
    if needs_auth && matches!(auth, Some("header") | None) {
        let key = env_key_for_server(name);
        let env = hermes_config::credentials::ProfileEnv::load(root);
        let headers = json!({"Authorization": format!("Bearer ${{{key}}}")});
        if env
            .resolve(&key, |var| std::env::var(var).ok())
            .is_some_and(|value| !value.is_empty())
        {
            success(&format!("{key}: already configured"));
            entry["headers"] = headers;
        } else {
            print!("  API key / Bearer token: ");
            let _ = std::io::stdout().flush();
            let mut token = String::new();
            let _ = std::io::stdin().lock().read_line(&mut token);
            let token = strip_bearer_prefix(&token);
            if !token.is_empty() {
                if token.eq_ignore_ascii_case("bearer") {
                    error("Bearer token is required");
                    return Ok(false);
                }
                crate::config_cmd::set_env_value(root, &key, &token)?;
                entry["headers"] = headers;
                success(&format!("Saved to {}/.env as {key}", root.display()));
            }
        }
    }
    Ok(true)
}

/// Add or replace one server entry.
#[allow(clippy::too_many_arguments)]
pub fn add(
    root: &Path,
    name: &str,
    url: Option<&str>,
    command: Option<&str>,
    args: &[String],
    env: &[String],
    auth: Option<&str>,
    connect_timeout: Option<f64>,
) -> Result<()> {
    let args = args.strip_prefix(&["--".to_owned()]).unwrap_or(args);
    let explicit_env = match parse_env_assignments(env) {
        Ok(parsed) => parsed,
        Err(message) => {
            error(&message);
            return Ok(());
        }
    };
    if url.is_some() && !explicit_env.is_empty() {
        error("--env is only supported for stdio MCP servers (--command or stdio presets)");
        return Ok(());
    }
    if url.is_none() && command.is_none() {
        error("Must specify --url <endpoint> or --command <cmd>");
        info("Examples:");
        info("  hermes mcp add ink --url \"https://mcp.ml.ink/mcp\"");
        info("  hermes mcp add github --command npx --args @modelcontextprotocol/server-github");
        return Ok(());
    }
    if !servers(root)?.contains_key(name) {
        // fresh install
    } else if !confirm(
        &format!("Server '{name}' already exists. Overwrite?"),
        false,
    ) {
        info("Cancelled.");
        return Ok(());
    }

    let mut entry = if let Some(url) = url {
        json!({"url": url})
    } else {
        let mut entry = json!({"command": command.unwrap_or_default()});
        if !args.is_empty() {
            entry["args"] = json!(args);
        }
        if !explicit_env.is_empty() {
            entry["env"] = Value::Object(explicit_env);
        }
        entry
    };
    if let Some(timeout) = connect_timeout {
        entry["connect_timeout"] = json!(timeout);
    }
    if !validate_or_warn(name, &entry) {
        return Ok(());
    }
    if let Some(url) = url
        && !configure_http_auth(root, name, url, auth, &mut entry)?
    {
        return Ok(());
    }
    // The live probe and tool selection are not ported; the entry is saved enabled, as after a
    // successful probe that enables every tool.
    entry["enabled"] = json!(true);
    if !validate_or_warn(name, &entry) {
        return Ok(());
    }
    save_server(root, name, &entry)?;
    println!();
    success(&format!("Saved '{name}' to {}/config.yaml", root.display()));
    info("Connection probing and tool discovery are not ported; run `hermes mcp list` to review.");
    Ok(())
}

/// Remove one server entry by exact name, asking for confirmation like upstream.
pub fn remove(root: &Path, name: &str) -> Result<()> {
    let configured = servers(root)?;
    if !configured.contains_key(name) {
        error(&format!("Server '{name}' not found in config."));
        if !configured.is_empty() {
            info(&format!(
                "Available servers: {}",
                configured.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        return Ok(());
    }
    if !confirm(&format!("Remove server '{name}'?"), true) {
        info("Cancelled.");
        return Ok(());
    }
    let text = crate::profiles::read_config(root)?;
    let updated = if configured.len() == 1 {
        doc::unset_text(&text, "mcp_servers")
    } else {
        doc::unset_text(&text, &format!("mcp_servers.{name}"))
    }
    .context("remove the MCP server entry")?
    .context("MCP server entry was not found")?;
    crate::config_cmd::write_config(root, &updated)?;
    success(&format!("Removed '{name}' from config"));
    Ok(())
}
