//! `hermes mcp add|remove|test|configure` — manage the profile's `mcp_servers:` config block.
//!
//! Ports upstream `hermes_cli/mcp_config.py` on top of the Rust MCP client: suspicious-config
//! validation (stdio shell/exfil + remote URL/header/transport), overwrite confirmation,
//! `--env` parsing, header-auth token flow (secret in profile `.env`, config keeps a
//! `Bearer ${MCP_<NAME>_API_KEY}` reference), live connection probe, tool discovery and
//! enable-all / select / cancel tool selection, save-anyway-disabled on probe failure, and
//! `mcp test` exit codes (0 connected, 1 failed, 3 unknown), interactive OAuth
//! `login`/`reauth`/`logout` (browser PKCE loopback or RFC 8628 device flow, persistent
//! token refresh/reauth/quarantine), `--preset`/`presets`/`catalog`/`install` manifest
//! presets and catalog entries, and `add --auth oauth` running the interactive login.
//! Curses checklists and upstream's dashboard HTTP callback routes remain recorded gaps.

use std::collections::BTreeSet;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_tools::mcp::catalog::{
    build_server_config, builtin_presets, catalog_root, default_tools_filter, env_key_for_server,
    find_preset, get_entry, inline_env_value, list_catalog_in,
};
use hermes_tools::mcp::catalog_install::{SystemCatalogInstallSeam, git_install_entry};
use hermes_tools::mcp::{
    AuthorizationPrompt, CimdDocument, CimdDocumentPublisher, DevicePrompt, FileCimdPublisher,
    ListedTool, LoginFlow, OAuthConfig, PasteCallbackFn, ProbeOptions, ProbeReport, ServerConfig,
    TokenStorage, load_checkout_default_document, load_profile_document,
    login_authorization_code_with_paste, login_device, parse_entry_config,
    probe_server_with_options, profile_cimd_path, publish_profile_document, redact_url,
    sanitize_error,
};
use serde_json::{Value, json};

fn refuse_run_elsewhere(root: &Path) -> Result<()> {
    if let Some(entry) = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(root) {
        eprintln!("{}", entry.message());
        return Err(anyhow::anyhow!(entry.message()));
    }
    Ok(())
}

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
    let issues = hermes_tools::mcp::security::validate_mcp_server_entry(name, entry);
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
    parse_entry_config(root, name, entry, connect_timeout)
}

/// Connect, initialize and list tools/resources/prompts against one config entry on a dedicated
/// runtime thread (the CLI runs inside a current-thread tokio runtime, so nested `block_on`
/// needs its own thread).
fn probe_server(
    root: &Path,
    name: &str,
    entry: &Value,
    connect_timeout: Option<f64>,
) -> std::result::Result<ProbeReport, String> {
    probe_server_with_mode(root, name, entry, connect_timeout, false)
}

/// Probe with an explicit login-mode flag (post-login probes verify a token landed).
fn probe_server_with_mode(
    root: &Path,
    name: &str,
    entry: &Value,
    connect_timeout: Option<f64>,
    login_mode: bool,
) -> std::result::Result<ProbeReport, String> {
    let config = probe_config(root, name, entry, connect_timeout)?;
    let name = name.to_owned();
    std::thread::Builder::new()
        .name("hermes-mcp-probe".to_owned())
        .spawn(move || -> std::result::Result<ProbeReport, String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("could not start probe runtime: {error}"))?;
            runtime.block_on(async move {
                let options = if login_mode {
                    ProbeOptions::login()
                } else {
                    ProbeOptions::normal()
                };
                probe_server_with_options(&name, &config, options)
                    .await
                    .map_err(|failure| failure.message)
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

fn print_probe_details(report: &ProbeReport) {
    if report.resources_checked {
        success(&format!("Resources discovered: {}", report.resources.len()));
        for resource in report.resources.iter().take(10) {
            let label = if resource.name.is_empty() {
                resource.uri.clone()
            } else {
                format!("{}  {}", resource.uri, resource.name)
            };
            println!("    {}", label.replace(['\n', '\r'], " "));
        }
        if report.resources.len() > 10 {
            info(&format!(
                "... and {} more resource(s)",
                report.resources.len() - 10
            ));
        }
    }
    if report.prompts_checked {
        success(&format!("Prompts discovered: {}", report.prompts.len()));
        for prompt in report.prompts.iter().take(10) {
            let description = prompt
                .description
                .clone()
                .unwrap_or_default()
                .replace(['\n', '\r'], " ");
            println!("    {:<36} {description}", prompt.name);
        }
        if report.prompts.len() > 10 {
            info(&format!(
                "... and {} more prompt(s)",
                report.prompts.len() - 10
            ));
        }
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
pub async fn add(
    root: &Path,
    name: &str,
    url: Option<&str>,
    command: Option<&str>,
    args: &[String],
    env: &[String],
    auth: Option<&str>,
    connect_timeout: Option<f64>,
    transport: Option<&str>,
    preset: Option<&str>,
) -> Result<()> {
    refuse_run_elsewhere(root)?;
    let preset_entry = match preset {
        Some(preset_name) => match find_preset(preset_name) {
            Some(preset) => Some(preset),
            None => {
                error(&format!("Unknown MCP preset: {preset_name}"));
                info(&format!(
                    "Available presets: {}",
                    builtin_presets()
                        .iter()
                        .map(|preset| preset.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                return Ok(());
            }
        },
        None => None,
    };
    let args = args.strip_prefix(&["--".to_owned()]).unwrap_or(args);
    let mut url_owned = url.map(str::to_owned);
    let mut command_owned = command.map(str::to_owned);
    let mut args_owned = args.to_vec();
    if let Some(preset) = &preset_entry
        && url_owned.is_none()
        && command_owned.is_none()
    {
        url_owned = preset.url.clone();
        command_owned = preset.command.clone();
        args_owned = preset.args.clone();
    }
    let url = url_owned.as_deref();
    let command = command_owned.as_deref();
    let args = args_owned.as_slice();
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
        info("  hermes mcp add codex --preset codex");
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
    if let Some(url) = url {
        if auth == Some("oauth") {
            if TokenStorage::new(name, Some(root)).has_cached_tokens() {
                entry["auth"] = json!("oauth");
                success("OAuth configured (tokens will be refreshed on connect)");
            } else {
                info(&format!("Starting OAuth flow for '{name}'..."));
                entry["auth"] = json!("oauth");
                if !login_one(root, name, &entry, None, false).await? {
                    return Ok(());
                }
            }
        } else if !configure_http_auth(root, name, url, auth, &mut entry)? {
            return Ok(());
        }
    }
    println!();
    println!("  Connecting to '{name}'...");
    match probe_server(root, name, &entry, connect_timeout) {
        Err(message) => finish_probe_failure(name, &message, &mut entry, root)?,
        Ok(report) if report.tools.is_empty() => {
            warning("Server connected but reported no tools.");
            if confirm("Save config anyway?", true) {
                entry["enabled"] = json!(true);
                if validate_or_warn(name, &entry) {
                    save_server(root, name, &entry)?;
                    success(&format!("Saved '{name}' to {}/config.yaml", root.display()));
                }
            }
        }
        Ok(report) => {
            let tools = report.tools;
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
    refuse_run_elsewhere(root)?;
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
        Ok(report) => {
            success(&format!(
                "Connected ({:.0}ms)",
                started.elapsed().as_secs_f64() * 1000.0
            ));
            success(&format!("Tools discovered: {}", report.tools.len()));
            if !report.tools.is_empty() {
                println!();
                print_tools(&report.tools, 36, 55);
            }
            print_probe_details(&report);
            println!();
            Ok(0)
        }
    }
}

/// Simple non-curses `hermes mcp configure <name>`: re-probe and edit tools.include.
pub fn configure(root: &Path, name: &str) -> Result<()> {
    refuse_run_elsewhere(root)?;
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
        Ok(report) if !report.tools.is_empty() => report.tools,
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
    let (existing_include, existing_exclude) =
        crate::mcp_tool_filters::tool_filters(entry.get("tools"));
    let tool_names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    let pre_selected = crate::mcp_tool_filters::preselected_indices(
        &tool_names,
        existing_include.as_deref(),
        &existing_exclude,
    );
    let selected_count = pre_selected.len();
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
    let mut chosen_indices = BTreeSet::new();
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
        if let Some(index) = index {
            chosen_indices.insert(index);
        }
    }
    if chosen_indices.is_empty() {
        error("No valid tools selected.");
        return Ok(());
    }
    let chosen: Vec<String> = chosen_indices
        .iter()
        .filter_map(|index| tools.get(*index).map(|tool| tool.name.clone()))
        .collect();
    let mut updated = entry;
    let warning = crate::mcp_tool_filters::apply_selection(
        &mut updated,
        name,
        &tool_names,
        &chosen_indices,
        existing_include.as_deref(),
        &existing_exclude,
    );
    if let Some(warning) = warning {
        warning_text(&warning);
    }
    save_server(root, name, &updated)?;
    success(&format!(
        "Updated config: {}/{} tools enabled",
        chosen.len(),
        tools.len()
    ));
    info("Run /reload mcp for changes to take effect.");
    Ok(())
}

fn warning_text(text: &str) {
    warning(text.trim_start());
}

/// List Nous-approved optional MCP catalog manifests (`HERMES_OPTIONAL_MCPS` or checkout dir).
pub fn catalog(root: &Path, json: bool) -> Result<()> {
    let (entries, diagnostics) = match catalog_root() {
        Some(catalog_dir) => list_catalog_in(&catalog_dir),
        None => (Vec::new(), Vec::new()),
    };
    let configured = servers(root)?;
    if json {
        let rows: Vec<Value> = entries
            .iter()
            .map(|entry| {
                let existing = configured.get(&entry.name);
                json!({
                    "name": entry.name,
                    "description": entry.description,
                    "source": entry.source,
                    "transport": entry.transport.kind.as_str(),
                    "auth": entry.auth.kind,
                    "requires": entry.required_env_keys(),
                    "installed": existing.is_some(),
                    "enabled": existing.is_some_and(entry_enabled),
                    "connector_slug": entry.connector_slug,
                    "suggest": entry.suggest.as_ref().map(|suggest| suggest.to_json()),
                })
            })
            .collect();
        println!("{}", serde_json::to_string(&rows)?);
        for diagnostic in &diagnostics {
            eprintln!("warning: {}: {}", diagnostic.entry, diagnostic.message);
        }
        return Ok(());
    }
    for diagnostic in &diagnostics {
        warning(&diagnostic.message);
    }
    if entries.is_empty() {
        println!("No MCP catalog entries found.");
        info("Set HERMES_OPTIONAL_MCPS to a directory of manifest.yaml entries to use a catalog.");
        return Ok(());
    }
    println!("MCP Catalog:");
    for entry in entries {
        let status = match configured.get(&entry.name) {
            None => "available",
            Some(entry_value) if entry_enabled(entry_value) => "installed",
            Some(_) => "installed, disabled",
        };
        let requires = entry.required_env_keys();
        let requires = if requires.is_empty() {
            String::new()
        } else {
            format!("  requires: {}", requires.join(", "))
        };
        println!(
            "  {}  {}  {}  {}  [{status}]{requires}",
            entry.name,
            entry.transport.kind.as_str(),
            entry.auth.kind,
            entry.description
        );
    }
    info("Install with: hermes mcp install <name>");
    Ok(())
}

/// Show or publish the OAuth Client ID Metadata Document for self-hosted CIMD deployments.
/// Without arguments this reports the effective hosted document (a profile-published document
/// wins over the built-in default). `--publish` writes the document matching explicit
/// `--client-id`, `--checkout`, the profile's configured `oauth.client_metadata_url`, or the
/// default URL into `<profile>/oauth/client-metadata.json`; `--output` writes a custom path.
pub fn cimd(
    root: &Path,
    json: bool,
    publish: bool,
    client_id: Option<&str>,
    output: Option<&Path>,
    checkout: Option<&Path>,
) -> Result<()> {
    let configured = servers(root)?;
    let configured_client_id = configured.values().find_map(|entry| {
        entry
            .get("oauth")
            .and_then(|oauth| oauth.get("client_metadata_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    });
    let generated = |url: &str| -> Result<CimdDocument> {
        let oauth = OAuthConfig {
            client_metadata_url: Some(url.to_owned()),
            ..OAuthConfig::default()
        };
        CimdDocument::for_self_hosted(url.trim(), &oauth)
            .map_err(|error| anyhow::anyhow!("invalid CIMD document: {error}"))
    };
    let mut source = "saved";
    let document = if let Some(url) = client_id {
        source = "client_id";
        generated(url)?
    } else if let Some(checkout_root) = checkout {
        source = "checkout";
        load_checkout_default_document(checkout_root)
            .map_err(|error| anyhow::anyhow!("could not load checkout CIMD document: {error}"))?
    } else if publish || output.is_some() {
        if let Some(url) = configured_client_id.as_deref() {
            source = "config";
            generated(url)?
        } else if let Some(saved) = load_profile_document(root) {
            saved
        } else {
            source = "default";
            CimdDocument::hermes_default()
        }
    } else if let Some(saved) = load_profile_document(root) {
        saved
    } else {
        source = "default";
        CimdDocument::hermes_default()
    };
    document
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid CIMD document: {error}"))?;
    let profile_path = profile_cimd_path(root);
    let written = if let Some(output_path) = output {
        Some(
            FileCimdPublisher::new(output_path)
                .publish(&document)
                .map_err(|error| anyhow::anyhow!("could not publish CIMD document: {error}"))?,
        )
    } else if publish {
        Some(
            publish_profile_document(root, &document)
                .map_err(|error| anyhow::anyhow!("could not publish CIMD document: {error}"))?,
        )
    } else {
        None
    };
    if json {
        let mut payload = json!({
            "document": document.to_json(),
            "source": source,
            "profile_path": profile_path.to_string_lossy(),
            "saved": load_profile_document(root).is_some(),
        });
        if let Some(receipt) = &written {
            payload["published"] = json!(true);
            payload["location"] = json!(receipt.location);
            payload["bytes"] = json!(receipt.bytes);
        } else {
            payload["published"] = json!(false);
        }
        println!("{}", serde_json::to_string(&payload)?);
        return Ok(());
    }
    println!("  Client ID: {}", document.client_id);
    println!(
        "  Redirect URIs: {} pinned loopback callback(s)",
        document.redirect_uris.len()
    );
    if let Some(receipt) = written {
        success(&format!(
            "Published CIMD document to {} ({} bytes)",
            receipt.location, receipt.bytes
        ));
    } else if load_profile_document(root).is_some() {
        info(&format!(
            "Saved document: {} (source: {source})",
            profile_path.display()
        ));
    } else {
        info("No saved self-hosted document; built-in default applies.");
        info(&format!(
            "Publish with: hermes mcp cimd --publish ({})",
            profile_path.display()
        ));
    }
    Ok(())
}

/// List built-in CLI presets accepted by `hermes mcp add --preset <name>`.
pub fn presets(json: bool) -> Result<()> {
    let presets = builtin_presets();
    if json {
        println!("{}", serde_json::to_string(&presets)?);
        return Ok(());
    }
    println!("MCP Presets:");
    for preset in presets {
        let command = if let Some(url) = &preset.url {
            url.clone()
        } else {
            let mut parts = vec![preset.command.unwrap_or_default()];
            parts.extend(preset.args);
            parts.join(" ")
        };
        println!("  {}  {}  — {}", preset.name, command, preset.description);
    }
    Ok(())
}

/// Interactive tool checklist after a catalog install probe (`_apply_tool_selection`): probe
/// failure/empty keeps the prior filter or manifest default; a saved selection writes
/// `tools.include` (all enabled clears the filter, none writes `include: []`). The injectable
/// reader/writer keeps the flow deterministic in tests; production only calls it on a TTY.
fn catalog_install_checklist(
    entry: &hermes_tools::mcp::catalog::CatalogEntry,
    config: &mut Value,
    existing_tools: Option<&Value>,
    probed: std::result::Result<Vec<ListedTool>, String>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) {
    let configure_hint = format!("`hermes mcp configure {}`", entry.name);
    let prior_include =
        existing_tools.and_then(|tools| crate::mcp_tool_filters::tool_filters(Some(tools)).0);
    let tools = match probed {
        Err(message) => {
            let message =
                hermes_tools::redact::redact_sensitive_text(&sanitize_error(&message), true);
            let _ = writeln!(
                output,
                "  \u{26a0} Couldn't probe server: {message}. Keeping the configured tool filter; run {configure_hint} after the server is reachable to refine."
            );
            return;
        }
        Ok(tools) if tools.is_empty() => {
            let _ = writeln!(output, "  \u{26a0} Server reported no tools.");
            if prior_include.is_none()
                && let Some(object) = config.as_object_mut()
            {
                object.remove("tools");
            }
            return;
        }
        Ok(tools) => tools,
    };
    let tool_names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    let mut chosen = crate::mcp_tool_filters::catalog_pre_selection(
        &tool_names,
        prior_include.as_deref(),
        entry.tools.default_enabled.as_deref(),
    );
    let _ = writeln!(
        output,
        "  Found {} tool(s). Pre-checked: {}.",
        tools.len(),
        chosen.len()
    );
    loop {
        let _ = writeln!(
            output,
            "Select tools for '{}' (numbers toggle, 's' to save, 'b' to keep current):",
            entry.name
        );
        for (index, tool) in tools.iter().enumerate() {
            let mark = if chosen.contains(&index) { "x" } else { " " };
            let description = tool.description.replace(['\n', '\r'], " ");
            let short: String = if description.chars().count() > 70 {
                format!("{}...", description.chars().take(67).collect::<String>())
            } else {
                description
            };
            let label = if short.trim().is_empty() {
                tool.name.clone()
            } else {
                format!("{}  ({})", tool.name, short.trim())
            };
            let _ = writeln!(output, "  {}. [{mark}] {label}", index + 1);
        }
        let _ = write!(output, "Choice: ");
        let _ = output.flush();
        let mut line = String::new();
        let read = input.read_line(&mut line).unwrap_or(0);
        if read == 0 {
            break;
        }
        let answer = crate::prompt::sanitize_pasted(&line).trim().to_owned();
        match answer.to_ascii_lowercase().as_str() {
            "b" | "back" => break,
            "s" | "save" => {
                let all =
                    crate::mcp_tool_filters::apply_catalog_selection(config, &tool_names, &chosen);
                if chosen.is_empty() {
                    let _ = writeln!(
                        output,
                        "  No tools selected. Run {configure_hint} to change."
                    );
                } else if all {
                    let _ = writeln!(
                        output,
                        "  \u{2713} All {} tools enabled (no filter \u{2014} new tools the server adds later will be auto-enabled).",
                        tools.len()
                    );
                } else {
                    let _ = writeln!(
                        output,
                        "  \u{2713} {}/{} tools enabled.",
                        chosen.len(),
                        tools.len()
                    );
                }
                return;
            }
            _ => {}
        }
        let tokens: Vec<&str> = answer
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|token| !token.is_empty())
            .collect();
        let mut indices = Vec::new();
        let mut valid = !tokens.is_empty();
        for token in tokens {
            match token.parse::<usize>() {
                Ok(number) if (1..=tools.len()).contains(&number) => {
                    indices.push(number - 1);
                }
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            let _ = writeln!(
                output,
                "  Invalid selection '{answer}'. Enter number(s) 1-{}, 's' to save, or 'b' to keep current.",
                tools.len()
            );
            continue;
        }
        for index in indices {
            if chosen.contains(&index) {
                chosen.remove(&index);
                let _ = writeln!(output, "  disabled {}", tool_names[index]);
            } else {
                chosen.insert(index);
                let _ = writeln!(output, "  enabled {}", tool_names[index]);
            }
        }
    }
}

/// Install one manifest-backed catalog entry into `mcp_servers` without probing or spawning.
pub fn install(root: &Path, identifier: &str, env: &[String]) -> Result<i32> {
    refuse_run_elsewhere(root)?;
    let provided = match parse_env_assignments(env) {
        Ok(parsed) => parsed,
        Err(message) => {
            error(&message);
            return Ok(1);
        }
    };
    let Some(entry) = get_entry(identifier) else {
        error(&format!("Unknown MCP catalog entry: {identifier}"));
        info("Run `hermes mcp catalog` to list available entries.");
        return Ok(1);
    };
    let install_dir = if entry.install.is_some() {
        match git_install_entry(root, &entry, &SystemCatalogInstallSeam) {
            Ok(directory) => Some(directory),
            Err(failure) => {
                error(&failure.message);
                return Ok(1);
            }
        }
    } else {
        None
    };
    let profile_env = ProfileEnv::load(root);
    let configured = servers(root)?;
    let existing = configured.get(&entry.name).cloned();
    let mut values: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut missing = Vec::new();
    for spec in &entry.auth.env {
        let from_args = provided
            .get(&spec.name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let value = from_args
            .clone()
            .or_else(|| {
                profile_env
                    .resolve(&spec.name, |var| std::env::var(var).ok())
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| (!spec.default.is_empty()).then(|| spec.default.clone()));
        if let Some(value) = value {
            if spec.secret && from_args.is_some() {
                crate::config_cmd::set_env_value(root, &spec.name, &value)?;
            }
            values.insert(spec.name.clone(), value);
        } else if spec.required {
            missing.push(spec.name.clone());
        }
    }
    if !missing.is_empty() {
        error(&format!(
            "Missing required environment variable(s) for '{}': {}",
            entry.name,
            missing.join(", ")
        ));
        info(
            "Provide them with --env KEY=VALUE or add them to the profile .env, then re-run `hermes mcp install`.",
        );
        return Ok(1);
    }
    let mut config = match build_server_config(&entry, install_dir.as_deref()) {
        Ok(config) => config,
        Err(err) => {
            error(&format!("Invalid catalog entry '{}': {err}", entry.name));
            return Ok(1);
        }
    };
    for spec in &entry.auth.env {
        if !spec.secret
            && let Some(value) = values.get(&spec.name)
        {
            inline_env_value(&mut config, &spec.name, value);
        }
    }
    config["enabled"] = json!(true);
    if let Some(existing) = &existing
        && let Some(tools) = existing.get("tools")
    {
        config["tools"] = tools.clone();
    } else if let Some(filter) = default_tools_filter(&entry) {
        config["tools"] = filter;
    }
    if std::io::stdin().is_terminal() && entry.tools.default_excluded.is_none() {
        let probed = probe_server(root, &entry.name, &config, None)
            .map(|report| report.tools)
            .map_err(|error| redact_probe_text(&error));
        let mut input = std::io::stdin().lock();
        let mut output = std::io::stdout().lock();
        catalog_install_checklist(
            &entry,
            &mut config,
            existing.as_ref().and_then(|entry| entry.get("tools")),
            probed,
            &mut input,
            &mut output,
        );
    }
    if !validate_or_warn(&entry.name, &config) {
        return Ok(1);
    }
    save_server(root, &entry.name, &config)?;
    println!();
    success(&format!(
        "Installed '{}' to {}/config.yaml",
        entry.name,
        root.display()
    ));
    if entry.auth.kind == "oauth" {
        if let Some(provider) = &entry.auth.provider {
            info(&format!(
                "This MCP uses {provider} OAuth; run `hermes auth {provider}` if you have not authenticated."
            ));
        } else {
            info(&format!(
                "Run `hermes mcp login {}` to authorize this server.",
                entry.name
            ));
        }
    }
    if !entry.post_install.trim().is_empty() {
        for line in entry.post_install.lines() {
            info(line);
        }
    }
    Ok(0)
}

fn entry_enabled(entry: &Value) -> bool {
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let disabled = entry
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    enabled && !disabled
}

fn has_any_oauth_state(storage: &TokenStorage) -> bool {
    storage.has_cached_tokens()
        || storage.client_info_path().exists()
        || storage.metadata_path().exists()
        || storage.quarantine_path().exists()
}

fn can_open_browser() -> bool {
    if std::env::var_os("HERMES_MCP_NO_BROWSER").is_some() {
        return false;
    }
    if std::env::var_os("SSH_CLIENT").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return false;
    }
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn open_browser(url: &str) {
    if !can_open_browser() {
        return;
    }
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(target_os = "windows") {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    let _ = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn browser_prompt() -> hermes_tools::mcp::AuthorizationPromptFn {
    std::sync::Arc::new(|prompt: &AuthorizationPrompt| {
        println!();
        info("MCP OAuth: authorization required.");
        info("Open this URL in your browser:");
        println!();
        println!("    {}", redact_url(&prompt.authorization_url));
        println!();
        info(&format!("Callback listener: {}", prompt.redirect_uri));
        if !can_open_browser() {
            info(
                "Headless/remote session: after authorizing, paste the full redirect URL here and press Enter.",
            );
        }
        open_browser(&prompt.authorization_url);
        Ok(())
    })
}

fn stdin_paste_callback() -> PasteCallbackFn {
    std::sync::Arc::new(|_prompt: &AuthorizationPrompt| {
        Box::pin(async {
            use tokio::io::AsyncBufReadExt;
            let mut reader = tokio::io::BufReader::new(tokio::io::stdin()).lines();
            match reader.next_line().await {
                Ok(Some(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(trimmed.to_owned()))
                    }
                }
                _ => Ok(None),
            }
        })
    })
}

fn device_prompt() -> hermes_tools::mcp::DevicePromptFn {
    std::sync::Arc::new(|prompt: &DevicePrompt| {
        println!();
        info(&format!(
            "MCP OAuth: open {} on any device.",
            redact_url(
                prompt
                    .verification_uri_complete
                    .as_deref()
                    .unwrap_or(&prompt.verification_uri)
            )
        ));
        info(&format!("Code: {}", prompt.user_code));
        info("Waiting for approval...");
    })
}

/// Shared login/reauth implementation for one configured server.
async fn login_one(
    root: &Path,
    name: &str,
    entry: &Value,
    flow_override: Option<&str>,
    require_existing_token_state: bool,
) -> Result<bool> {
    let Some(entry_object) = entry.as_object() else {
        error(&format!("Server '{name}' has an invalid config entry"));
        return Ok(false);
    };
    let Some(url) = entry
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.trim().is_empty())
    else {
        error(&format!(
            "Server '{name}' has no URL — not an OAuth-capable server"
        ));
        return Ok(false);
    };
    let mut server_entry = entry.clone();
    let configured_auth = server_entry.get("auth").and_then(Value::as_str);
    let mut adopt_oauth = false;
    if configured_auth != Some("oauth") {
        let has_headers = server_entry
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(|headers| !headers.is_empty());
        if configured_auth.is_some() || has_headers {
            error(&format!(
                "Server '{name}' is not configured for OAuth (auth={})",
                configured_auth.unwrap_or("header")
            ));
            info("Use `hermes mcp remove` + `hermes mcp add` to reconfigure auth.");
            return Ok(false);
        }
        adopt_oauth = true;
        server_entry["auth"] = json!("oauth");
        info(&format!(
            "Server '{name}' has no auth configured — setting up OAuth for it."
        ));
    }
    let _ = entry_object;
    let mut config = match probe_config(root, name, &server_entry, None) {
        Ok(config) => config,
        Err(message) => {
            error(&format!(
                "Authentication failed: {}",
                redact_probe_text(&message)
            ));
            return Ok(false);
        }
    };
    config.auth = Some("oauth".to_owned());
    let flow = match LoginFlow::parse(flow_override.or(config.oauth.flow.as_deref())) {
        Ok(flow) => flow,
        Err(message) => {
            error(&message);
            return Ok(false);
        }
    };
    let storage = TokenStorage::new(name, Some(root));
    let had_previous_state = storage.has_cached_tokens();
    let _ = require_existing_token_state;
    let snapshot = storage.snapshot();
    if flow == LoginFlow::Browser {
        // Browser reauth always requests fresh consent; keep metadata so a re-login can still
        // announce the discovered authorization endpoint if discovery is temporarily unavailable.
        storage.remove(true);
    }
    println!();
    info(&format!("Starting OAuth flow for '{name}'..."));
    let outcome = match flow {
        LoginFlow::Browser => {
            login_authorization_code_with_paste(
                name,
                url,
                &config.oauth,
                &storage,
                Some(browser_prompt()),
                Some(stdin_paste_callback()),
            )
            .await
        }
        LoginFlow::Device => {
            login_device(name, url, &config.oauth, &storage, Some(device_prompt())).await
        }
    };
    if let Err(message) = outcome {
        if flow == LoginFlow::Browser {
            storage.restore(&snapshot, false);
        }
        let sanitized = sanitize_error(&message);
        let message =
            hermes_tools::mcp::humanize_oauth_error(name, url, &sanitized).unwrap_or(sanitized);
        error(&format!("Authentication failed: {message}"));
        if had_previous_state {
            info("Previous OAuth state was preserved.");
        }
        return Ok(false);
    }
    if !storage.has_cached_tokens() {
        warning(
            "Server responded, but no OAuth token was obtained — authentication did not complete.",
        );
        return Ok(false);
    }
    let tool_count = match probe_server_with_mode(root, name, &server_entry, None, true) {
        Ok(report) => Some(report.tools.len()),
        Err(_) => None,
    };
    match tool_count {
        Some(count) => success(&format!("Authenticated — {count} tool(s) available")),
        None => success("Authenticated"),
    }
    if adopt_oauth && validate_or_warn(name, &server_entry) {
        save_server(root, name, &server_entry)?;
        success(&format!(
            "Saved auth: oauth for '{name}' in {}/config.yaml",
            root.display()
        ));
    }
    Ok(true)
}

/// `hermes mcp login <name> [--flow browser|device]`.
pub async fn login(root: &Path, name: &str, flow: Option<&str>) -> Result<i32> {
    refuse_run_elsewhere(root)?;
    let configured = servers(root)?;
    let Some(entry) = configured.get(name) else {
        error(&format!("Server '{name}' not found in config."));
        if !configured.is_empty() {
            info(&format!(
                "Available servers: {}",
                configured.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        return Ok(1);
    };
    Ok(if login_one(root, name, entry, flow, false).await? {
        0
    } else {
        1
    })
}

/// `hermes mcp reauth <name> | --all`.
pub async fn reauth(root: &Path, name: Option<&str>, all: bool, flow: Option<&str>) -> Result<i32> {
    refuse_run_elsewhere(root)?;
    let configured = servers(root)?;
    if all {
        let oauth_servers: Vec<(String, Value)> = configured
            .iter()
            .filter(|(_, entry)| {
                entry.get("auth").and_then(Value::as_str) == Some("oauth")
                    && entry
                        .get("url")
                        .and_then(Value::as_str)
                        .is_some_and(|url| !url.trim().is_empty())
            })
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        if oauth_servers.is_empty() {
            info("No OAuth-based MCP servers found in config.");
            return Ok(0);
        }
        println!();
        info(&format!(
            "Re-authenticating {} OAuth server(s) one at a time...",
            oauth_servers.len()
        ));
        let mut succeeded = 0usize;
        for (server_name, entry) in &oauth_servers {
            println!();
            info(&format!("── {server_name} ──"));
            if login_one(root, server_name, entry, flow, true).await? {
                succeeded += 1;
            }
        }
        println!();
        success(&format!(
            "Re-authenticated {succeeded}/{} server(s)",
            oauth_servers.len()
        ));
        return Ok(if succeeded == oauth_servers.len() {
            0
        } else {
            1
        });
    }
    let Some(name) = name.filter(|value| !value.trim().is_empty()) else {
        error("Specify a server name, or use --all to re-auth every OAuth server.");
        info("Usage: hermes mcp reauth <name>   |   hermes mcp reauth --all");
        return Ok(1);
    };
    let Some(entry) = configured.get(name) else {
        error(&format!("Server '{name}' not found in config."));
        return Ok(1);
    };
    Ok(if login_one(root, name, entry, flow, true).await? {
        0
    } else {
        1
    })
}

/// `hermes mcp logout <name> | --all`.
pub fn logout(root: &Path, name: Option<&str>, all: bool) -> Result<i32> {
    let configured = servers(root)?;
    if all {
        let names: Vec<String> = configured
            .iter()
            .filter(|(_, entry)| {
                entry.get("auth").and_then(Value::as_str) == Some("oauth")
                    || entry.get("url").is_some()
            })
            .map(|(name, _)| name.clone())
            .collect();
        let mut removed = 0usize;
        for server_name in names {
            let storage = TokenStorage::new(&server_name, Some(root));
            let had_tokens = has_any_oauth_state(&storage);
            storage.remove(false);
            if had_tokens {
                removed += 1;
                success(&format!("Removed OAuth tokens/client for '{server_name}'"));
            }
        }
        if removed == 0 {
            info("No stored OAuth state found for configured servers.");
        } else {
            success(&format!("Cleaned up OAuth state for {removed} server(s)"));
        }
        return Ok(0);
    }
    let Some(name) = name.filter(|value| !value.trim().is_empty()) else {
        error("Specify a server name, or use --all to log out every OAuth server.");
        info("Usage: hermes mcp logout <name>   |   hermes mcp logout --all");
        return Ok(1);
    };
    if !configured.contains_key(name) {
        warning(&format!(
            "Server '{name}' is not in config; clearing any cached OAuth state anyway."
        ));
    }
    let storage = TokenStorage::new(name, Some(root));
    let had_state = has_any_oauth_state(&storage);
    storage.remove(false);
    if had_state {
        success(&format!("Removed OAuth tokens/client for '{name}'"));
    } else {
        info(&format!("No stored OAuth state for '{name}'"));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_tools::mcp::catalog::{AuthSpec, ToolsSpec, TransportKind, TransportSpec};
    use std::io::Cursor;
    use std::path::PathBuf;

    fn entry(default_enabled: Option<Vec<&str>>) -> hermes_tools::mcp::catalog::CatalogEntry {
        hermes_tools::mcp::catalog::CatalogEntry {
            name: "demo".to_owned(),
            description: "Demo".to_owned(),
            source: "https://example.test".to_owned(),
            transport: TransportSpec {
                kind: TransportKind::Stdio,
                command: Some("python".to_owned()),
                args: Vec::new(),
                url: None,
                version: None,
                env: std::collections::BTreeMap::new(),
            },
            auth: AuthSpec {
                kind: "none".to_owned(),
                env: Vec::new(),
                provider: None,
                scopes: Vec::new(),
                env_var: None,
                oauth: std::collections::BTreeMap::new(),
            },
            connector_slug: None,
            tools: ToolsSpec {
                default_enabled: default_enabled
                    .map(|items| items.into_iter().map(str::to_owned).collect()),
                default_excluded: None,
            },
            install: None,
            post_install: String::new(),
            suggest: None,
            manifest_path: PathBuf::new(),
        }
    }

    fn tools(names: &[&str]) -> Vec<ListedTool> {
        names
            .iter()
            .map(|name| ListedTool {
                name: (*name).to_owned(),
                description: format!("{name} tool"),
                input_schema: None,
                read_only_hint: false,
                annotations: None,
            })
            .collect()
    }

    #[test]
    fn catalog_install_checklist_toggles_saves_and_clears_filters() {
        let catalog_entry = entry(None);
        let mut config = json!({"command": "python"});
        let mut input = Cursor::new(b"2\ns\n".as_slice());
        let mut output = Vec::new();
        catalog_install_checklist(
            &catalog_entry,
            &mut config,
            None,
            Ok(tools(&["one", "two", "three"])),
            &mut input,
            &mut output,
        );
        assert_eq!(config["tools"]["include"], json!(["one", "three"]));
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Found 3 tool(s). Pre-checked: 3."), "{text}");
        assert!(text.contains("\u{2713} 2/3 tools enabled."), "{text}");

        let mut config = json!({"command": "python"});
        let mut input = Cursor::new(b"1\n2\n3\ns\n".as_slice());
        let mut output = Vec::new();
        catalog_install_checklist(
            &catalog_entry,
            &mut config,
            None,
            Ok(tools(&["one", "two", "three"])),
            &mut input,
            &mut output,
        );
        assert_eq!(config["tools"]["include"], json!([]));
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("No tools selected"),
            "{config}"
        );

        let catalog_entry = entry(Some(vec!["two"]));
        let mut config = json!({"command": "python", "tools": {"include": ["two"]}});
        let mut input = Cursor::new(b"b\n".as_slice());
        let mut output = Vec::new();
        catalog_install_checklist(
            &catalog_entry,
            &mut config,
            Some(&json!({"include": ["two"]})),
            Ok(tools(&["one", "two"])),
            &mut input,
            &mut output,
        );
        assert_eq!(config["tools"], json!({"include": ["two"]}));
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Pre-checked: 1."), "{text}");
    }

    #[test]
    fn catalog_install_checklist_probe_failure_keeps_prior_filter_and_redacts() {
        let catalog_entry = entry(Some(vec!["one"]));
        let mut config = json!({"command": "python", "tools": {"include": ["one"]}});
        let mut input = Cursor::new(b"".as_slice());
        let mut output = Vec::new();
        catalog_install_checklist(
            &catalog_entry,
            &mut config,
            Some(&json!({"include": ["one"]})),
            Err("connect failed Authorization: Bearer sk-mcp-secret-value".to_owned()),
            &mut input,
            &mut output,
        );
        assert_eq!(config["tools"], json!({"include": ["one"]}));
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("Couldn't probe server"), "{text}");
        assert!(text.contains("hermes mcp configure demo"), "{text}");
        assert!(!text.contains("sk-mcp-secret-value"), "{text}");

        let mut config = json!({"command": "python"});
        let mut input = Cursor::new(b"".as_slice());
        let mut output = Vec::new();
        catalog_install_checklist(
            &catalog_entry,
            &mut config,
            None,
            Ok(Vec::new()),
            &mut input,
            &mut output,
        );
        assert!(config.get("tools").is_none(), "{config}");
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Server reported no tools"),
            "{config}"
        );
    }
}
