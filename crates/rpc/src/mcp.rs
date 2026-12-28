//! Bounded MCP management RPC surface (`mcp.catalog`, `mcp.servers.*`).
//!
//! Mirrors the catalog listing, safe server summary, session-backed OAuth flow methods and
//! per-profile server lifecycle RPCs (`add`/`set_api_key`/`test`/`remove`/`status`) from
//! upstream `tui_gateway/methods_tools.py`. Lifecycle writes/validation live in
//! `hermes_tools::mcp::manage` so CLI/dashboard/RPC surfaces share one implementation.

use std::path::Path;

use hermes_tools::mcp::catalog::{catalog_root, list_catalog_in};
use hermes_tools::mcp::manage;
use hermes_tools::mcp::{HostInteractiveRegistry, OAuthFlowRegistry, TokenStorage, sanitize_error};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const MCP_REQUEST_ERROR: i32 = 4001;
const MCP_CONFIG_ERROR: i32 = manage::MCP_CONFIG_ERROR;
const MCP_SERVER_NOT_FOUND: i32 = manage::MCP_SERVER_NOT_FOUND;

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn configured_servers(profile_root: &Path) -> Map<String, Value> {
    manage::configured_servers(profile_root)
}

fn entry_enabled(entry: &Value) -> bool {
    manage::entry_enabled(entry)
}

fn parse_server_config(
    profile_root: &Path,
    name: &str,
    entry: &Value,
) -> Result<hermes_tools::mcp::ServerConfig, RpcError> {
    manage::parse_entry_config(profile_root, name, entry, None)
        .map_err(|error| RpcError::new(MCP_REQUEST_ERROR, error))
}

fn map_manage(error: manage::ManageError) -> RpcError {
    RpcError::new(error.code, error.message)
}

pub(crate) fn catalog(
    profile_root: &Path,
    _params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let configured = configured_servers(profile_root);
    let (entries, diagnostics) = match catalog_root() {
        Some(root) => list_catalog_in(&root),
        None => (Vec::new(), Vec::new()),
    };
    let servers: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            let existing = configured.get(&entry.name);
            json!({
                "name": entry.name,
                "description": entry.description,
                "source": entry.source,
                "connector_slug": entry.connector_slug,
                "installed": existing.is_some(),
                "enabled": existing.is_some_and(entry_enabled),
                "requires": entry.required_env_keys(),
                "transport": entry.transport.kind.as_str(),
                "auth": entry.auth.kind,
                "suggest": entry.suggest.as_ref().map(|suggest| suggest.to_json()),
            })
        })
        .collect();
    let diagnostics: Vec<Value> = diagnostics
        .into_iter()
        .map(|diagnostic| {
            json!({
                "entry": diagnostic.entry,
                "kind": match diagnostic.kind {
                    hermes_tools::mcp::DiagnosticKind::FutureManifest => "future_manifest",
                    hermes_tools::mcp::DiagnosticKind::Invalid => "invalid",
                },
                "message": diagnostic.message,
            })
        })
        .collect();
    Ok(json!({"servers": servers, "diagnostics": diagnostics}))
}

pub(crate) fn servers_list(
    profile_root: &Path,
    _params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let configured = configured_servers(profile_root);
    let mut entries: Vec<(String, Value)> = configured.into_iter().collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut rows = Vec::with_capacity(entries.len());
    for (name, entry) in entries {
        rows.push(manage::summarize_server(profile_root, &name, &entry));
    }
    Ok(json!({"servers": rows}))
}

/// `mcp.servers.add` — add a server from `config`, a catalog id, or a built-in preset.
pub(crate) fn servers_add(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(MCP_CONFIG_ERROR, "name required"));
    }
    let preset = params
        .get("preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let config = params.get("config");
    let bearer_token = params
        .get("bearer_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let summary = manage::add_server(profile_root, &name, preset, config, bearer_token)
        .map_err(map_manage)?;
    Ok(json!({"ok": true, "name": name, "server": summary}))
}

/// `mcp.servers.set_api_key` — secret to profile `.env`, `${ENV}` reference in config.
pub(crate) fn servers_set_api_key(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(MCP_CONFIG_ERROR, "name required"));
    }
    let Some(value) = params
        .get("value")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Err(RpcError::new(MCP_CONFIG_ERROR, "value required"));
    };
    let env_var = params
        .get("env_var")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let summary = manage::set_api_key(profile_root, &name, value, env_var).map_err(map_manage)?;
    let env_var = env_var
        .map(str::to_owned)
        .unwrap_or_else(|| hermes_tools::mcp::catalog::env_key_for_server(&name));
    Ok(json!({"ok": true, "name": name, "env_var": env_var, "server": summary}))
}

/// `mcp.servers.remove` — remove one entry; 4064 when absent.
pub(crate) fn servers_remove(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(MCP_CONFIG_ERROR, "name required"));
    }
    if !manage::remove_server(profile_root, &name).map_err(map_manage)? {
        return Err(RpcError::new(
            manage::MCP_SERVER_NOT_FOUND,
            format!("server '{name}' not found"),
        ));
    }
    Ok(json!({"ok": true, "removed": true}))
}

/// `mcp.servers.status` — cached runtime state for every configured server; never connects.
pub(crate) fn servers_status(
    profile_root: &Path,
    _params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    Ok(manage::status_for_profile(profile_root))
}

/// `mcp.servers.test` — connect, list tools/resources/prompts, disconnect. Failures are a
/// normal `{ok:false,...}` result (not an RPC error), matching upstream.
pub(crate) async fn servers_test(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(MCP_CONFIG_ERROR, "name required"));
    }
    let configured = configured_servers(profile_root);
    let Some(entry) = configured.get(&name) else {
        return Err(RpcError::new(
            manage::MCP_SERVER_NOT_FOUND,
            format!("server '{name}' not found"),
        ));
    };
    let needs_oauth_token = entry.get("auth").and_then(Value::as_str) == Some("oauth");
    let storage = TokenStorage::new(&name, Some(profile_root));
    let tokens_present = if needs_oauth_token {
        Some(storage.has_cached_tokens())
    } else {
        None
    };
    let failure = |error: String, tokens: Option<bool>| {
        let mut value = json!({
            "ok": false,
            "error": sanitize_error(&error),
            "tools": [],
            "oauth_needed": needs_oauth_token,
        });
        if let Some(tokens) = tokens {
            value["oauth_tokens_present"] = json!(tokens);
        } else {
            value["oauth_tokens_present"] = Value::Null;
        }
        value
    };
    let report = match manage::probe_configured_server(profile_root, &name, entry, None).await {
        Ok(report) => report,
        Err(error) => return Ok(failure(error, tokens_present)),
    };
    if needs_oauth_token && tokens_present != Some(true) {
        return Ok(failure(
            "OAuth authentication required — no token found.".to_owned(),
            Some(false),
        ));
    }
    Ok(json!({
        "ok": true,
        "tools": report.tool_rows(),
        "prompts": report.prompts.len(),
        "resources": report.resources.len(),
        "oauth_needed": needs_oauth_token,
        "oauth_tokens_present": if needs_oauth_token { json!(true) } else { Value::Null },
    }))
}

pub(crate) async fn oauth_start(
    profile_root: &Path,
    flows: &OAuthFlowRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let name = param_string(params, "name");
    if name.is_empty() {
        return Err(RpcError::new(MCP_REQUEST_ERROR, "name is required"));
    }
    let client_redirect_uri = params
        .get("client_redirect_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let configured = configured_servers(profile_root);
    let Some(entry) = configured.get(&name) else {
        return Err(RpcError::new(
            MCP_SERVER_NOT_FOUND,
            format!("server '{name}' not found"),
        ));
    };
    let Some(url) = entry
        .get("url")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Err(RpcError::new(
            MCP_REQUEST_ERROR,
            "stdio servers authenticate via env keys, not OAuth",
        ));
    };
    let has_headers = entry
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| !headers.is_empty());
    if has_headers && entry.get("auth").and_then(Value::as_str) != Some("oauth") {
        return Err(RpcError::new(
            MCP_REQUEST_ERROR,
            "this server uses header/API-key auth, not OAuth",
        ));
    }
    let config = parse_server_config(profile_root, &name, entry)?;
    let started = flows
        .start_flow(profile_root, &name, url, &config.oauth, client_redirect_uri)
        .await
        .map_err(|error| RpcError::new(MCP_REQUEST_ERROR, error))?;
    let mut value = started.to_json();
    value["ok"] = json!(true);
    Ok(value)
}

fn require_session_params(params: &Map<String, Value>) -> Result<(String, String), RpcError> {
    let name = param_string(params, "name");
    let session_id = param_string(params, "session_id");
    if name.is_empty() || session_id.is_empty() {
        return Err(RpcError::new(
            MCP_REQUEST_ERROR,
            "name and session_id are required",
        ));
    }
    Ok((name, session_id))
}

pub(crate) fn oauth_poll(
    profile_root: &Path,
    flows: &OAuthFlowRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let (name, session_id) = require_session_params(params)?;
    let mut value = flows.poll_flow(profile_root, &name, &session_id);
    value["ok"] = json!(true);
    Ok(value)
}

pub(crate) fn oauth_cancel(
    profile_root: &Path,
    flows: &OAuthFlowRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let (name, session_id) = require_session_params(params)?;
    Ok(flows.cancel_flow(profile_root, &name, &session_id))
}

pub(crate) fn oauth_callback(
    profile_root: &Path,
    flows: &OAuthFlowRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let (name, session_id) = require_session_params(params)?;
    let field = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    Ok(flows.deliver_callback_flow(
        profile_root,
        &name,
        &session_id,
        field("code"),
        field("state"),
        field("error"),
        field("iss"),
    ))
}

pub(crate) fn interactive_pending(
    host: &HostInteractiveRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let server = param_string(params, "server");
    let requests: Vec<Value> = host
        .pending()
        .into_iter()
        .filter(|request| {
            server.is_empty()
                || request.get("server").and_then(Value::as_str) == Some(server.as_str())
        })
        .collect();
    Ok(json!({"requests": requests, "count": requests.len()}))
}

pub(crate) fn interactive_respond(
    host: &HostInteractiveRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = param_string(params, "id");
    if id.is_empty() {
        return Err(RpcError::new(MCP_REQUEST_ERROR, "id is required"));
    }
    let Some(result) = params.get("result").filter(|value| value.is_object()) else {
        return Err(RpcError::new(
            MCP_REQUEST_ERROR,
            "result must be a JSON object",
        ));
    };
    host.respond(&id, result)
        .map_err(|message| RpcError::new(MCP_REQUEST_ERROR, message))?;
    Ok(json!({"ok": true, "id": id}))
}

pub(crate) fn interactive_cancel(
    host: &HostInteractiveRegistry,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = param_string(params, "id");
    if id.is_empty() {
        return Err(RpcError::new(MCP_REQUEST_ERROR, "id is required"));
    }
    let cancelled = host.cancel(&id);
    Ok(json!({"ok": true, "id": id, "cancelled": cancelled}))
}
