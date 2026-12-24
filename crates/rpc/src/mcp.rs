//! Bounded MCP management RPC surface (`mcp.catalog`, `mcp.servers.*`).
//!
//! Mirrors the catalog listing, safe server summary and session-backed OAuth flow methods
//! from upstream `tui_gateway/methods_tools.py`. Server add/remove/test RPCs remain a
//! documented gap; this slice wires catalog visibility and interactive OAuth polling to
//! desktop/TUI clients over the per-profile RPC server.

use std::collections::BTreeMap;
use std::path::Path;

use hermes_config::credentials::ProfileEnv;
use hermes_tools::mcp::catalog::{catalog_root, list_catalog_in};
use hermes_tools::mcp::{
    HostInteractiveRegistry, OAuthFlowRegistry, TokenStorage, parse_servers_with_profile,
    redact_url,
};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const MCP_REQUEST_ERROR: i32 = 4001;
const MCP_SERVER_NOT_FOUND: i32 = 4064;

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
    let text = hermes_tools::profile_config::read_config(profile_root).unwrap_or_default();
    let config = hermes_config::document::parse_document(&text).unwrap_or(Value::Null);
    hermes_config::document::get_path(&config, "mcp_servers")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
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

fn parse_server_config(
    profile_root: &Path,
    name: &str,
    entry: &Value,
) -> Result<hermes_tools::mcp::ServerConfig, RpcError> {
    let source = format!(
        "mcp_servers:\n  {}: {}\n",
        serde_json::to_string(name)
            .map_err(|error| RpcError::new(MCP_REQUEST_ERROR, error.to_string()))?,
        serde_json::to_string(entry)
            .map_err(|error| RpcError::new(MCP_REQUEST_ERROR, error.to_string()))?
    );
    let env = ProfileEnv::load(profile_root);
    let mut parsed = parse_servers_with_profile(
        Some(profile_root),
        &source,
        &|key| env.resolve(key, |var| std::env::var(var).ok()),
        None,
    )
    .map_err(|error| RpcError::new(MCP_REQUEST_ERROR, error))?;
    parsed.remove(name).ok_or_else(|| {
        RpcError::new(
            MCP_REQUEST_ERROR,
            format!("MCP server '{name}' has an invalid config entry"),
        )
    })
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
    let names: Vec<String> = configured.keys().cloned().collect();
    let mut rows = Vec::new();
    let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
    for name in names {
        sorted.insert(name.clone(), configured[&name].clone());
    }
    for (name, entry) in sorted {
        let storage = TokenStorage::new(&name, Some(profile_root));
        let transport = if entry.get("url").is_some_and(Value::is_string) {
            "http"
        } else if entry.get("command").is_some_and(Value::is_string) {
            "stdio"
        } else {
            "unknown"
        };
        let mut row = json!({
            "name": name,
            "transport": transport,
            "url": entry
                .get("url")
                .and_then(Value::as_str)
                .map(redact_url),
            "command": entry.get("command").and_then(Value::as_str),
            "enabled": entry_enabled(&entry),
            "auth": entry.get("auth").and_then(Value::as_str).unwrap_or("none"),
            "oauth_tokens_present": storage.has_cached_tokens(),
            "quarantined": storage.is_quarantined(),
        });
        if let Some(tools) = entry.get("tools").filter(|value| value.is_object()) {
            row["tools"] = tools.clone();
        }
        rows.push(row);
    }
    Ok(json!({"servers": rows}))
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
