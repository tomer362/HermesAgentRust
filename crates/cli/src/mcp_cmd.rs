//! `hermes mcp add|remove|test|configure` — manage the profile's `mcp_servers:` config block.
//!
//! Ports upstream `hermes_cli/mcp_config.py` on top of the Rust MCP client: suspicious-config
//! validation (stdio shell/exfil + remote URL/header/transport), overwrite confirmation,
//! `--env` parsing, header-auth token flow (secret in profile `.env`, config keeps a
//! `Bearer ${MCP_<NAME>_API_KEY}` reference), live connection probe, tool discovery and
//! enable-all / select / cancel tool selection, save-anyway-disabled on probe failure, and
//! `mcp test` exit codes (0 connected, 1 failed, 3 unknown). Interactive browser OAuth login,
//! curses checklists and presets remain recorded gaps.

use std::io::{BufRead, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_tools::mcp::{
    ListedTool, McpClient, ServerConfig, TokenStorage, parse_servers_with_profile, sanitize_error,
};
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

/// Read one trimmed line; `None` on EOF/error.
fn prompt_line(prompt: &str) -> Option<String> {
    print!("  {prompt}: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    match std::io::stdin().lock().read_line(&mut answer) {
        Ok(0) | Err(_) => {
            println!();
            None
        }
        Ok(_) => Some(answer.trim().to_owned()),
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

fn redact_probe_text(text: &str) -> String {
    sanitize_error(text)
}

/// Fail-closed CLI display for a credential-shaped MCP header: a value that is only `${ENV}`
/// references (optionally with an auth scheme) may be shown; anything else is replaced with `***`.
fn redact_header_display(value: &str) -> String {
    let mut leftover = value.to_owned();
    while let Some(start) = leftover.find("${") {
        let Some(end) = leftover[start + 2..].find('}') else {
            break;
        };
        leftover.replace_range(start..start + 2 + end + 1, "");
    }
    let trimmed = leftover.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for scheme in ["bearer ", "basic ", "token ", "digest "] {
        if lower.starts_with(scheme) {
            leftover = trimmed[scheme.len()..].to_owned();
            break;
        }
    }
    if leftover
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, ';' | ',' | '\t'))
        .is_empty()
    {
        value.to_owned()
    } else {
        "***".to_owned()
    }
}

fn probe_config(
    root: &Path,
    name: &str,
    entry: &Value,
    connect_timeout: Option<f64>,
) -> std::result::Result<ServerConfig, String> {
    let mut rendered_entry = entry.clone();
    if let Some(timeout) = connect_timeout {
        rendered_entry["connect_timeout"] = json!(timeout);
    }
    let env = ProfileEnv::load(root);
    let source = format!(
        "mcp_servers:\n  {}: {}\n",
        serde_json::to_string(name).map_err(|error| error.to_string())?,
        serde_json::to_string(&rendered_entry).map_err(|error| error.to_string())?
    );
    let mut parsed = parse_servers_with_profile(
        Some(root),
        &source,
        &|key| env.resolve(key, |var| std::env::var(var).ok()),
        None,
    )?;
    let mut config = parsed
        .remove(name)
        .ok_or_else(|| format!("MCP server '{name}' has an invalid config entry"))?;
    config.hermes_home = Some(root.to_path_buf());
    Ok(config)
}

/// Connect, initialize and list tools against one config entry on a dedicated runtime thread
/// (the CLI runs inside a current-thread tokio runtime, so nested `block_on` needs its own thread).
fn probe_server(
    root: &Path,
    name: &str,
    entry: &Value,
    connect_timeout: Option<f64>,
) -> std::result::Result<Vec<ListedTool>, String> {
    let config = probe_config(root, name, entry, connect_timeout)?;
    let name = name.to_owned();
    let thread_name = name.clone();
    std::thread::Builder::new()
        .name("hermes-mcp-probe".to_owned())
        .spawn(move || -> std::result::Result<Vec<ListedTool>, String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not start probe runtime: {error}"))?;
            runtime.block_on(async move {
                let total = config.connect_timeout.saturating_mul(2)
                    + Duration::from_secs(5);
                let run = async {
                    let mut client = McpClient::connect(&name, &config)
                        .await
                        .map_err(|error| error.to_string())?;
                    let listing = client.list_tools().await.map_err(|error| error.to_string());
                    client.shutdown().await;
                    listing
                };
                match tokio::time::timeout(total, run).await {
                    Ok(result) => result,
                    Err(_) => Err(format!(
                        "Connecting to MCP server '{thread_name}' timed out after {:.0}s (bounded by connect_timeout)",
                        total.as_secs_f64()
                    )),
                }
            })
        })
        .map_err(|error| format!("could not spawn probe thread: {error}"))?
        .join()
        .map_err(|_| "MCP probe thread panicked".to_owned())?
}

fn print_tools(tools: &[ListedTool], width: usize, desc_max: usize) {
    for tool in tools {
        let description = tool.description.replace('\n', " ");
        let short: String = if description.chars().count() > desc_max {
            let mut truncated: String = description
                .chars()
                .take(desc_max.saturating_sub(3))
                .collect();
            truncated.push_str("...");
            truncated
        } else {
            description
        };
        println!("    {:<width$} {short}", tool.name, width = width);
    }
}

fn probe_failure_next_step(name: &str, message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("credentials rejected")
        || lower.contains("authentication failed")
        || lower.contains("http 401")
        || lower.contains("http 403")
    {
        return format!(
            "The server rejected the sign-in. Check its headers/OAuth token, then run: hermes mcp test {name}"
        );
    }
    if lower.contains("missing executable") {
        return format!(
            "Install that command, or set mcp_servers.{name}.command in config.yaml to its full path."
        );
    }
    format!(
        "Check the server is running and the URL/command in its config, then run: hermes mcp test {name}"
    )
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
        let storage = TokenStorage::new(name, Some(root));
        if storage.has_cached_tokens() {
            entry["auth"] = json!("oauth");
            success("OAuth configured (tokens will be refreshed on connect)");
            return Ok(true);
        }
        warning(&format!(
            "OAuth error: no cached OAuth token at {} and interactive browser login is not ported",
            storage.tokens_path().display()
        ));
        info("This server may not support OAuth.");
        if !confirm("Continue without authentication?", true) {
            info("Cancelled.");
            return Ok(false);
        }
        return Ok(true);
    }
    info(&format!(
        "Connecting to {}",
        hermes_tools::mcp::redact_url(url)
    ));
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

/// Ask enable-all / select / cancel; returns `(enabled_count, total)` or None when cancelled.
fn choose_tools(name: &str, tools: &[ListedTool], entry: &mut Value) -> Option<(usize, usize)> {
    println!();
    success(&format!(
        "Connected! Found {} tool(s) from '{name}':",
        tools.len()
    ));
    println!();
    print_tools(tools, 40, 60);
    println!();
    let choice = prompt_line(&format!("Enable all {} tools? [Y/n/select]", tools.len()))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(choice.as_str(), "n" | "no") {
        info("Cancelled \u{2014} server not saved.");
        return None;
    }
    if !matches!(choice.as_str(), "s" | "select") {
        return Some((tools.len(), tools.len()));
    }
    let raw = prompt_line(&format!(
        "Select tools by number (1-{}, comma-separated)",
        tools.len()
    ))
    .unwrap_or_default();
    let mut chosen = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let index = if let Ok(number) = token.parse::<usize>() {
            number.checked_sub(1).filter(|index| *index < tools.len())
        } else {
            tools.iter().position(|tool| tool.name == token)
        };
        if let Some(index) = index
            && !chosen.contains(&tools[index].name)
        {
            chosen.push(tools[index].name.clone());
        }
    }
    if chosen.is_empty() {
        info("No tools selected \u{2014} server not saved.");
        return None;
    }
    entry["tools"] = json!({"include": chosen});
    Some((chosen.len(), tools.len()))
}

fn finish_probe_failure(name: &str, message: &str, entry: &mut Value, root: &Path) -> Result<()> {
    error(&format!(
        "Failed to connect: {}",
        redact_probe_text(message)
    ));
    info(&probe_failure_next_step(name, message));
    if confirm("Save config anyway (you can test later)?", false) {
        entry["enabled"] = json!(false);
        if validate_or_warn(name, entry) {
            save_server(root, name, entry)?;
            success(&format!("Saved '{name}' to config (disabled)"));
            info(&format!("Fix the issue, then: hermes mcp test {name}"));
        }
    }
    Ok(())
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
    transport: Option<&str>,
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
    if transport.is_some() && url.is_none() {
        error("--transport is only supported for HTTP/SSE MCP servers (--url)");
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
        let mut entry = json!({"url": url});
        if let Some(transport) = transport {
            entry["transport"] = json!(transport);
        }
        entry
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
    println!();
    println!("  Connecting to '{name}'...");
    match probe_server(root, name, &entry, connect_timeout) {
        Err(message) => finish_probe_failure(name, &message, &mut entry, root)?,
        Ok(tools) if tools.is_empty() => {
            warning("Server connected but reported no tools.");
            if confirm("Save config anyway?", true) {
                entry["enabled"] = json!(true);
                if validate_or_warn(name, &entry) {
                    save_server(root, name, &entry)?;
                    success(&format!("Saved '{name}' to {}/config.yaml", root.display()));
                }
            }
        }
        Ok(tools) => {
            let Some((count, total)) = choose_tools(name, &tools, &mut entry) else {
                return Ok(());
            };
            entry["enabled"] = json!(true);
            if !validate_or_warn(name, &entry) {
                return Ok(());
            }
            save_server(root, name, &entry)?;
            println!();
            success(&format!(
                "Saved '{name}' to {}/config.yaml ({count}/{total} tools enabled)",
                root.display()
            ));
            info("Start a new session to use these tools, or reload MCP in open sessions.");
        }
    }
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
    let storage = TokenStorage::new(name, Some(root));
    let had_tokens = storage.has_cached_tokens();
    storage.remove(false);
    success(&format!("Removed '{name}' from config"));
    if had_tokens {
        success("Cleaned up OAuth tokens");
    }
    Ok(())
}

/// `hermes mcp test <name>` — exit code 0 connected, 1 failed, 3 unknown server.
pub fn test(root: &Path, name: &str) -> Result<i32> {
    let configured = servers(root)?;
    let Some(entry) = configured.get(name) else {
        error(&format!("Server '{name}' not found in config."));
        if !configured.is_empty() {
            info(&format!(
                "Available: {}",
                configured.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        return Ok(3);
    };
    println!();
    println!("  Testing '{name}'...");
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        info(&format!(
            "Transport: HTTP \u{2192} {}",
            hermes_tools::mcp::redact_url(url)
        ));
    } else {
        info(&format!(
            "Transport: stdio \u{2192} {}",
            entry.get("command").and_then(Value::as_str).unwrap_or("?")
        ));
    }
    if entry.get("auth").and_then(Value::as_str) == Some("oauth") {
        info("Auth: OAuth 2.0");
    } else if let Some(headers) = entry.get("headers").and_then(Value::as_object)
        && !headers.is_empty()
    {
        for key in headers.keys() {
            let lower = key.to_ascii_lowercase();
            if lower.contains("key") || lower.contains("auth") {
                let value = headers.get(key).and_then(Value::as_str).unwrap_or("");
                println!("    {key}: {}", redact_header_display(value));
            }
        }
    } else {
        info("Auth: none");
    }
    let started = Instant::now();
    match probe_server(root, name, entry, None) {
        Err(message) => {
            error(&format!(
                "Connection failed ({:.1}s): {}",
                started.elapsed().as_secs_f64(),
                redact_probe_text(&message)
            ));
            info(&probe_failure_next_step(name, &message));
            Ok(1)
        }
        Ok(tools) => {
            success(&format!(
                "Connected ({:.0}ms)",
                started.elapsed().as_secs_f64() * 1000.0
            ));
            success(&format!("Tools discovered: {}", tools.len()));
            if !tools.is_empty() {
                println!();
                print_tools(&tools, 36, 55);
            }
            println!();
            Ok(0)
        }
    }
}

/// Simple non-curses `hermes mcp configure <name>`: re-probe and edit tools.include.
pub fn configure(root: &Path, name: &str) -> Result<()> {
    let configured = servers(root)?;
    let Some(entry) = configured.get(name).cloned() else {
        error(&format!("Server '{name}' not found in config."));
        if !configured.is_empty() {
            info(&format!(
                "Available: {}",
                configured.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        return Ok(());
    };
    println!();
    println!("  Connecting to '{name}' to discover tools...");
    let tools = match probe_server(root, name, &entry, None) {
        Ok(tools) if !tools.is_empty() => tools,
        Ok(_) => {
            warning("Server reports no tools.");
            return Ok(());
        }
        Err(message) => {
            error(&format!(
                "Failed to connect: {}",
                redact_probe_text(&message)
            ));
            return Ok(());
        }
    };
    let existing_include = entry
        .get("tools")
        .and_then(|tools| tools.get("include"))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>());
    let selected_count = match &existing_include {
        Some(include) => tools
            .iter()
            .filter(|tool| include.iter().any(|name| *name == tool.name))
            .count(),
        None => tools.len(),
    };
    info(&format!(
        "Currently {selected_count}/{} tools enabled for '{name}'.",
        tools.len()
    ));
    println!();
    print_tools(&tools, 36, 55);
    let Some(raw) = prompt_line(&format!(
        "Select tools by number (1-{}, comma-separated, 'all' for all)",
        tools.len()
    )) else {
        info("No changes made.");
        return Ok(());
    };
    if raw.eq_ignore_ascii_case("all") {
        let mut updated = entry.clone();
        if let Some(object) = updated.as_object_mut() {
            object.remove("tools");
        }
        save_server(root, name, &updated)?;
        success(&format!(
            "Updated config: {0}/{0} tools enabled",
            tools.len()
        ));
        return Ok(());
    }
    let mut chosen = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let index = if let Ok(number) = token.parse::<usize>() {
            number.checked_sub(1).filter(|index| *index < tools.len())
        } else {
            tools.iter().position(|tool| tool.name == token)
        };
        if let Some(index) = index
            && !chosen.contains(&tools[index].name)
        {
            chosen.push(tools[index].name.clone());
        }
    }
    if chosen.is_empty() {
        error("No valid tools selected.");
        return Ok(());
    }
    let mut updated = entry;
    if chosen.len() == tools.len() {
        if let Some(object) = updated.as_object_mut() {
            object.remove("tools");
        }
    } else {
        updated["tools"] = json!({"include": chosen});
    }
    save_server(root, name, &updated)?;
    success(&format!(
        "Updated config: {}/{} tools enabled",
        if chosen.len() == tools.len() {
            tools.len()
        } else {
            chosen.len()
        },
        tools.len()
    ));
    info("Run /reload mcp for changes to take effect.");
    Ok(())
}
