//! Dashboard MCP server management and catalog routes (`/api/mcp/servers*`, `/api/mcp/catalog*`).
//!
//! Bounded port of the non-OAuth routes in `hermes_cli/web_routers/mcp.py` and
//! `hermes_cli/mcp_catalog.py`: safe server summaries, create/replace/delete/enabled mutations
//! over the shared `hermes_tools::mcp::manage` profile-config writer, an injectable live-probe
//! seam for `POST /api/mcp/servers/{name}/test` and catalog install tool-selection, and the
//! curated optional-MCP catalog browse/install routes (credentials saved to the profile `.env`,
//! non-secret values inlined into `config.yaml`, manifest tool filters applied). The pinned
//! catalog ships no git-bootstrap entries; such a manifest is refused rather than spawning a
//! background clone. Plugin-provided server conflicts remain a gap recorded in
//! `DASHBOARD_PARITY.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::redact::redact_text;
use super::{json_error, scope, state_write_lock};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document;
use hermes_config::env_file;
use hermes_tools::mcp::catalog::{self, CatalogEntry, DiagnosticKind};
use hermes_tools::mcp::manage::{self, ManageError, ProbeReport};
use hermes_tools::mcp::{TokenStorage, security};

/// Injectable live-probe seam for the dashboard "test server" route and catalog install tool
/// selection. The default performs the real bounded MCP connect/list/disconnect probe.
#[async_trait]
pub(in crate::api_server::dashboard) trait McpProbe:
    Send + Sync
{
    async fn probe(
        &self,
        profile_root: &Path,
        name: &str,
        entry: &Value,
    ) -> Result<ProbeReport, String>;
}

pub(in crate::api_server::dashboard) struct LiveMcpProbe;

#[async_trait]
impl McpProbe for LiveMcpProbe {
    async fn probe(
        &self,
        profile_root: &Path,
        name: &str,
        entry: &Value,
    ) -> Result<ProbeReport, String> {
        manage::probe_configured_server(profile_root, name, entry, None).await
    }
}

fn redact_env(env: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (key, value) in env {
        let masked = match value {
            Value::String(text) if !text.is_empty() => Value::String(document::mask_secret(text)),
            Value::String(_) => Value::String(String::new()),
            other => other.clone(),
        };
        out.insert(key.clone(), masked);
    }
    Value::Object(out)
}

fn server_summary(name: &str, entry: &Value) -> Value {
    let transport = if entry.get("url").is_some_and(Value::is_string) {
        "http"
    } else if entry.get("command").is_some_and(Value::is_string) {
        "stdio"
    } else {
        "unknown"
    };
    let mut auth = entry.get("auth").and_then(Value::as_str).map(str::to_owned);
    if auth.is_none()
        && entry
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(|headers| {
                headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("authorization"))
            })
    {
        auth = Some("header".to_owned());
    }
    let env = entry
        .get("env")
        .and_then(Value::as_object)
        .map(redact_env)
        .unwrap_or_else(|| json!({}));
    json!({
        "name": name,
        "transport": transport,
        "url": entry.get("url").cloned().unwrap_or(Value::Null),
        "command": entry.get("command").cloned().unwrap_or(Value::Null),
        "args": entry.get("args").and_then(Value::as_array).cloned().unwrap_or_default(),
        "env": env,
        "auth": auth,
        "enabled": manage::entry_enabled(entry),
        "tools": entry.get("tools").cloned().unwrap_or(Value::Null),
        "source": "config",
        "plugin": Value::Null,
    })
}

fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn resolved_scope(
    state: &GatewayState,
    payload: Option<&Map<String, Value>>,
    query: Option<&HashMap<String, String>>,
) -> Result<scope::ProfileScope, Response> {
    let requested = payload
        .and_then(|payload| payload.get("profile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .and_then(|query| query.get("profile"))
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    scope::resolve_requested(state, requested.as_deref(), true)
        .map_err(|error| json_error(error.status(), error.detail()))
}

fn map_manage_error(error: ManageError, name: &str) -> Response {
    let status = match error.code {
        manage::MCP_SERVER_CONFLICT => StatusCode::CONFLICT,
        manage::MCP_SERVER_NOT_FOUND => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    let detail = if error.code == manage::MCP_SERVER_CONFLICT {
        format!("Server '{name}' already exists")
    } else if error.message.starts_with("server '") && error.message.contains("rejected") {
        error.message.replacen("server ", "Server ", 1)
    } else {
        error.message
    };
    json_error(status, detail)
}

fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn catalog_entry_json(entry: &CatalogEntry, configured: &Map<String, Value>) -> Value {
    let installed = configured.contains_key(&entry.name);
    let enabled = installed
        && configured
            .get(&entry.name)
            .is_some_and(manage::entry_enabled);
    let required_env: Vec<Value> = entry
        .auth
        .env
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "prompt": spec.prompt,
                "required": spec.required,
            })
        })
        .collect();
    json!({
        "name": entry.name,
        "description": entry.description,
        "connector_slug": entry.connector_slug,
        "source": entry.source,
        "transport": entry.transport.kind.as_str(),
        "auth_type": entry.auth.kind,
        "required_env": required_env,
        "command": entry.transport.command,
        "args": entry.transport.args,
        "url": entry.transport.url,
        "install_url": entry.install.as_ref().map(|install| install.url.clone()),
        "install_ref": entry.install.as_ref().map(|install| install.ref_name.clone()),
        "bootstrap": entry.install.as_ref().map(|install| install.bootstrap.clone()).unwrap_or_default(),
        "default_enabled": entry.tools.default_enabled,
        "post_install": entry.post_install,
        "suggest": entry.suggest.as_ref().map(|suggest| suggest.to_json()),
        "needs_install": entry.install.is_some(),
        "installed": installed,
        "enabled": enabled,
    })
}

fn diagnostic_kind(kind: DiagnosticKind) -> &'static str {
    match kind {
        DiagnosticKind::FutureManifest => "future_manifest",
        DiagnosticKind::Invalid => "invalid",
    }
}

/// `GET /api/mcp/servers?profile=`.
pub(super) async fn list_servers(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match resolved_scope(&state, None, Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || {
        let configured = manage::configured_servers(&root);
        let mut names: Vec<String> = configured.keys().cloned().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|name| {
                configured
                    .get(&name)
                    .map(|entry| server_summary(&name, entry))
            })
            .collect::<Vec<_>>()
    })
    .await;
    match result {
        Ok(servers) => Json(json!({"servers": servers})).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list MCP servers",
        ),
    }
}

/// `POST /api/mcp/servers`.
pub(super) async fn add_server(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolved_scope(&state, Some(&payload), Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Server name is required");
    }
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if url.is_empty() == command.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Provide exactly one of URL (HTTP/SSE) or command (stdio)",
        );
    }
    let auth = payload
        .get("auth")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("none")
        .to_ascii_lowercase();
    let auth = if auth.is_empty() {
        "none".to_owned()
    } else {
        auth
    };
    if !matches!(auth.as_str(), "none" | "header" | "oauth") {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unsupported auth mode: {auth}"),
        );
    }
    let bearer = payload
        .get("bearer_token")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let args = match payload.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut args = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return json_error(StatusCode::BAD_REQUEST, "args must be a list of strings");
                };
                args.push(text.to_owned());
            }
            args
        }
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "args must be a list of strings"),
    };
    let env = match payload.get("env") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => {
            let mut env = Map::new();
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return json_error(StatusCode::BAD_REQUEST, "env must be a mapping of strings");
                };
                env.insert(key.clone(), Value::String(text.to_owned()));
            }
            env
        }
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "env must be a mapping of strings");
        }
    };
    let mut server_config = Map::new();
    if !url.is_empty() {
        if !args.is_empty() {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Arguments are only supported for stdio MCP servers",
            );
        }
        if !env.is_empty() {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Environment variables are only supported for stdio MCP servers",
            );
        }
        if auth == "header" {
            let normalized = bearer.as_deref().map(str::trim).unwrap_or("");
            let normalized = normalized
                .strip_prefix("Bearer ")
                .or_else(|| normalized.strip_prefix("bearer "))
                .unwrap_or(normalized)
                .trim();
            if normalized.is_empty() || normalized.eq_ignore_ascii_case("bearer") {
                return json_error(StatusCode::BAD_REQUEST, "Bearer token is required");
            }
        } else if bearer.is_some() {
            return json_error(
                StatusCode::BAD_REQUEST,
                "Bearer token requires header authentication",
            );
        }
        server_config.insert("url".to_owned(), Value::String(url));
        if auth == "oauth" {
            server_config.insert("auth".to_owned(), Value::String("oauth".to_owned()));
        }
    } else {
        if auth != "none" || bearer.is_some() {
            return json_error(
                StatusCode::BAD_REQUEST,
                "HTTP authentication is not supported for stdio MCP servers",
            );
        }
        server_config.insert("command".to_owned(), Value::String(command));
        if !args.is_empty() {
            server_config.insert(
                "args".to_owned(),
                Value::Array(args.into_iter().map(Value::String).collect()),
            );
        }
        if !env.is_empty() {
            server_config.insert("env".to_owned(), Value::Object(env));
        }
    }
    let value = Value::Object(server_config.clone());
    let issues = security::validate_mcp_server_entry(&name, &value);
    if !issues.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Server '{name}' rejected: {}", issues.join("; ")),
        );
    }
    let root = scope.root;
    let name_for_write = name.clone();
    let bearer_for_write = bearer.clone();
    let config_for_write = value.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ManageError> {
        let _guard = state_write_lock();
        manage::add_server(
            &root,
            &name_for_write,
            None,
            Some(&config_for_write),
            bearer_for_write.as_deref(),
        )?;
        let mut configured = manage::configured_servers(&root);
        Ok(configured
            .remove(&name_for_write)
            .unwrap_or(config_for_write))
    })
    .await;
    match result {
        Ok(Ok(saved)) => Json(server_summary(&name, &saved)).into_response(),
        Ok(Err(error)) => map_manage_error(error, &name),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save MCP server",
        ),
    }
}

/// `PUT /api/mcp/servers` (whole-map replace).
pub(super) async fn replace_servers(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolved_scope(&state, Some(&payload), Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let servers = match payload.get("servers") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "servers must be a mapping of server configs",
            );
        }
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<(), ManageError> {
        let _guard = state_write_lock();
        manage::replace_servers(&root, &servers)
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(error)) => json_error(StatusCode::BAD_REQUEST, error.message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to replace MCP servers",
        ),
    }
}

/// `DELETE /api/mcp/servers/{name}`.
pub(super) async fn remove_server(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match resolved_scope(&state, None, Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<bool, ManageError> {
        let _guard = state_write_lock();
        manage::remove_server(&root, &name_for_write)
    })
    .await;
    match result {
        Ok(Ok(true)) => Json(json!({"ok": true})).into_response(),
        Ok(Ok(false)) => json_error(StatusCode::NOT_FOUND, format!("Server '{name}' not found")),
        Ok(Err(error)) => map_manage_error(error, &name),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to remove MCP server",
        ),
    }
}

/// `PUT /api/mcp/servers/{name}/enabled`.
pub(super) async fn set_enabled(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolved_scope(&state, Some(&payload), Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'enabled' field",
        );
    };
    let root = scope.root;
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ManageError> {
        let _guard = state_write_lock();
        manage::set_enabled(&root, &name_for_write, enabled)
    })
    .await;
    match result {
        Ok(Ok(_)) => Json(json!({"ok": true, "name": name, "enabled": enabled})).into_response(),
        Ok(Err(error)) => map_manage_error(error, &name),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update MCP server",
        ),
    }
}

fn probe_response(report: ProbeReport) -> Value {
    json!({
        "ok": true,
        "tools": report.dashboard_tool_rows(),
        "prompts": report.prompts.len(),
        "resources": report.resources.len(),
    })
}

/// `POST /api/mcp/servers/{name}/test`.
pub(super) async fn test_server(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match resolved_scope(&state, None, Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let configured = manage::configured_servers(&root);
    let Some(entry) = configured.get(&name).cloned() else {
        return json_error(StatusCode::NOT_FOUND, format!("Server '{name}' not found"));
    };
    if entry.get("auth").and_then(Value::as_str) == Some("oauth")
        && !TokenStorage::new(&name, Some(&root)).has_cached_tokens()
    {
        return Json(json!({
            "ok": false,
            "error": "OAuth authentication required — no token found.",
            "tools": [],
        }))
        .into_response();
    }
    let probe = state.dashboard.mcp_probe();
    match probe.probe(&root, &name, &entry).await {
        Ok(report) => Json(probe_response(report)).into_response(),
        Err(error) => Json(json!({
            "ok": false,
            "error": redact_text(&error),
            "tools": [],
        }))
        .into_response(),
    }
}

/// `GET /api/mcp/catalog?profile=`.
pub(super) async fn list_catalog_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match resolved_scope(&state, None, Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> (Vec<Value>, Vec<Value>) {
        let entries = catalog::list_catalog();
        let diagnostics = catalog::catalog_diagnostics();
        let configured = manage::configured_servers(&root);
        let rows = entries
            .iter()
            .map(|entry| catalog_entry_json(entry, &configured))
            .collect();
        let diag = diagnostics
            .iter()
            .map(|diagnostic| {
                json!({
                    "name": diagnostic.entry,
                    "kind": diagnostic_kind(diagnostic.kind),
                    "message": diagnostic.message,
                })
            })
            .collect();
        (rows, diag)
    })
    .await;
    match result {
        Ok((entries, diagnostics)) => {
            Json(json!({"entries": entries, "diagnostics": diagnostics})).into_response()
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list MCP catalog",
        ),
    }
}

fn apply_catalog_tool_filter(
    entry: &CatalogEntry,
    server_config: &mut Map<String, Value>,
    prior_include: Option<Vec<String>>,
    prior_exclude: Option<Vec<String>>,
    probe: Option<&ProbeReport>,
) {
    if entry.tools.default_excluded.is_some() && prior_include.is_none() {
        let excluded = prior_exclude
            .or_else(|| entry.tools.default_excluded.clone())
            .unwrap_or_default();
        server_config.insert("tools".to_owned(), json!({"exclude": excluded}));
        return;
    }
    match probe {
        Some(report) => {
            let tool_names: HashSet<&str> =
                report.tools.iter().map(|tool| tool.name.as_str()).collect();
            if report.tools.is_empty() {
                if let Some(prior) = prior_include {
                    server_config.insert("tools".to_owned(), json!({"include": prior}));
                }
                return;
            }
            let preferred = prior_include.or_else(|| entry.tools.default_enabled.clone());
            if let Some(preferred) = preferred {
                let included: Vec<String> = preferred
                    .into_iter()
                    .filter(|name| tool_names.contains(name.as_str()))
                    .collect();
                server_config.insert("tools".to_owned(), json!({"include": included}));
            }
        }
        None => {
            if let Some(prior) = prior_include {
                server_config.insert("tools".to_owned(), json!({"include": prior}));
            } else if let Some(prior) = prior_exclude {
                server_config.insert("tools".to_owned(), json!({"exclude": prior}));
            } else if let Some(default) = entry.tools.default_enabled.clone()
                && !default.is_empty()
            {
                server_config.insert("tools".to_owned(), json!({"include": default}));
            }
        }
    }
}

fn install_catalog_entry(
    root: &Path,
    entry: &CatalogEntry,
    supplied_env: &Map<String, Value>,
    enable: bool,
    probe: Option<&ProbeReport>,
) -> Result<(), String> {
    let configured = manage::configured_servers(root);
    let existing = configured.get(&entry.name);
    let prior_tools = existing
        .and_then(|value| value.get("tools"))
        .and_then(Value::as_object);
    let prior_include = string_list(prior_tools.and_then(|tools| tools.get("include")));
    let prior_exclude = string_list(prior_tools.and_then(|tools| tools.get("exclude")));

    let profile_env = ProfileEnv::load(root);
    let mut values = BTreeMap::new();
    for spec in &entry.auth.env {
        let supplied = supplied_env
            .get(&spec.name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let existing_value = if spec.secret {
            profile_env
                .resolve(&spec.name, |name| std::env::var(name).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        } else {
            None
        };
        let value = supplied
            .or(existing_value)
            .or_else(|| (!spec.default.trim().is_empty()).then(|| spec.default.trim().to_owned()));
        match value {
            Some(value) => {
                values.insert(spec.name.clone(), value);
            }
            None if spec.required => {
                return Err(format!(
                    "{} is required but no value was provided",
                    spec.name
                ));
            }
            None => {}
        }
    }

    let mut server_config =
        match catalog::build_server_config(entry, None).map_err(|error| error.to_string())? {
            Value::Object(map) => map,
            _ => return Err("catalog entry did not build a config block".to_owned()),
        };
    for spec in &entry.auth.env {
        if !spec.secret
            && let Some(value) = values.get(&spec.name)
        {
            let mut rendered = Value::Object(server_config);
            catalog::inline_env_value(&mut rendered, &spec.name, value);
            server_config = match rendered {
                Value::Object(map) => map,
                _ => unreachable!(),
            };
        }
    }
    server_config.insert("enabled".to_owned(), Value::Bool(enable));
    apply_catalog_tool_filter(
        entry,
        &mut server_config,
        prior_include,
        prior_exclude,
        probe,
    );
    let entry_value = Value::Object(server_config);
    let issues = security::validate_mcp_server_entry(&entry.name, &entry_value);
    if !issues.is_empty() {
        return Err(format!(
            "catalog entry '{}' rejected: suspicious command/args configuration",
            entry.name
        ));
    }
    let escaped = entry.name.replace('.', "\\.");
    let key = format!("mcp_servers.{escaped}");
    hermes_tools::profile_store::edit_config(root, |source| {
        document::set_text(source, &key, &entry_value, false)
    })
    .map_err(|error| format!("failed to save MCP server '{}': {error:#}", entry.name))?;
    Ok(())
}

/// `POST /api/mcp/catalog/install`.
pub(super) async fn install_catalog_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolved_scope(&state, Some(&payload), Some(&query)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let Some(entry) = catalog::get_entry(&name) else {
        return json_error(StatusCode::NOT_FOUND, format!("No catalog entry '{name}'"));
    };
    let supplied_env = match payload.get("env") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => {
            let mut env = Map::new();
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return json_error(StatusCode::BAD_REQUEST, "env must be a mapping of strings");
                };
                env.insert(key.clone(), Value::String(text.to_owned()));
            }
            env
        }
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "env must be a mapping of strings");
        }
    };
    let enable = match payload.get("enable") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "enable must be a boolean"),
    };
    let declared: HashSet<&str> = entry
        .auth
        .env
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    let mut undeclared: Vec<&str> = supplied_env
        .keys()
        .map(String::as_str)
        .filter(|key| !declared.contains(key))
        .collect();
    undeclared.sort();
    if !undeclared.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Catalog entry '{name}' does not declare environment variable(s): {}",
                undeclared.join(", ")
            ),
        );
    }
    for key in supplied_env.keys() {
        if let Err(error) = env_file::validate_env_key(key) {
            return json_error(StatusCode::BAD_REQUEST, error.to_string());
        }
    }
    if entry.install.is_some() {
        return json_error(
            StatusCode::NOT_IMPLEMENTED,
            "Git-bootstrap MCP catalog entries are not supported in this build",
        );
    }
    let root = scope.root;
    // Secrets persist to the profile .env before the config entry is written; non-secret values
    // are inlined into config.yaml by the install helper.
    if !supplied_env.is_empty() {
        let root_for_env = root.clone();
        let entry_for_env = entry.clone();
        let env_for_write = supplied_env.clone();
        let write = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let _guard = state_write_lock();
            for spec in &entry_for_env.auth.env {
                if !spec.secret {
                    continue;
                }
                if let Some(value) = env_for_write
                    .get(&spec.name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    env_file::set_env_value(&root_for_env, &spec.name, value)
                        .map_err(|error| format!("{error:#}"))?;
                }
            }
            Ok(())
        })
        .await;
        match write {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Failed to save credential: {error}"),
                );
            }
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to save credential",
                );
            }
        }
    }
    // Resolve the server config once for the probe seam (no secret values are in the config).
    let probe_entry = catalog::build_server_config(&entry, None).unwrap_or(Value::Null);
    let probe_report = if entry.tools.default_excluded.is_some() {
        None
    } else {
        let probe = state.dashboard.mcp_probe();
        probe.probe(&root, &entry.name, &probe_entry).await.ok()
    };
    let root_for_install = root.clone();
    let entry_for_install = entry.clone();
    let env_for_install = supplied_env;
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _guard = state_write_lock();
        install_catalog_entry(
            &root_for_install,
            &entry_for_install,
            &env_for_install,
            enable,
            probe_report.as_ref(),
        )
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "name": name, "background": false})).into_response(),
        Ok(Err(error)) => json_error(StatusCode::BAD_REQUEST, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to install MCP catalog entry",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post, put};
    axum::Router::new()
        .route(
            "/api/mcp/servers",
            get(list_servers).post(add_server).put(replace_servers),
        )
        .route("/api/mcp/servers/{name}", delete(remove_server))
        .route("/api/mcp/servers/{name}/enabled", put(set_enabled))
        .route("/api/mcp/servers/{name}/test", post(test_server))
        .route("/api/mcp/catalog", get(list_catalog_route))
        .route("/api/mcp/catalog/install", post(install_catalog_route))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_redacts_secret_env_and_detects_header_auth() {
        let entry = json!({
            "url": "https://mcp.example.test/mcp",
            "headers": {"Authorization": "Bearer ${MCP_DEMO_API_KEY}"},
            "env": {"PUBLIC_FLAG": "yes", "DEMO_API_KEY": "sk-secret-value-123456"},
            "enabled": false,
        });
        let summary = server_summary("demo", &entry);
        assert_eq!(summary["transport"], json!("http"));
        assert_eq!(summary["auth"], json!("header"));
        assert_eq!(summary["enabled"], json!(false));
        assert_eq!(summary["env"]["PUBLIC_FLAG"], json!("***"));
        assert!(!summary.to_string().contains("sk-secret-value-123456"));
        assert!(!summary.to_string().contains("yes"));
        assert_eq!(summary["source"], json!("config"));
    }

    #[test]
    fn catalog_entry_json_reports_install_and_enabled_state() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_dir = dir.path().join("demo");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("manifest.yaml"),
            "manifest_version: 1\nname: demo\ndescription: Demo server\nsource: official\ntransport:\n  type: http\n  url: https://mcp.example.test/auth\nauth:\n  type: api_key\n  env:\n    - name: MCP_DEMO_API_KEY\n      prompt: API key\n",
        )
        .unwrap();
        let entry = catalog::parse_manifest(&manifest_dir.join("manifest.yaml")).unwrap();
        let mut configured = Map::new();
        configured.insert(
            "demo".to_owned(),
            json!({"url": "https://mcp.example.test/auth", "enabled": false}),
        );
        let row = catalog_entry_json(&entry, &configured);
        assert_eq!(row["name"], json!("demo"));
        assert_eq!(row["transport"], json!("http"));
        assert_eq!(row["auth_type"], json!("api_key"));
        assert_eq!(row["required_env"][0]["name"], json!("MCP_DEMO_API_KEY"));
        assert_eq!(row["installed"], json!(true));
        assert_eq!(row["enabled"], json!(false));
        assert_eq!(row["needs_install"], json!(false));
    }

    #[test]
    fn catalog_install_applies_filters_inline_env_and_secret_refs() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_dir = dir.path().join("demo");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("manifest.yaml"),
            "manifest_version: 1\nname: demo\ndescription: Demo server\nsource: official\ntransport:\n  type: http\n  url: https://mcp.example.test/${REGION}\nauth:\n  type: api_key\n  env:\n    - name: MCP_DEMO_API_KEY\n      prompt: Key\n      secret: true\n    - name: REGION\n      prompt: Region\n      secret: false\n      default: us\ntools:\n  default_enabled: [search]\n",
        )
        .unwrap();
        let entry = catalog::parse_manifest(&manifest_dir.join("manifest.yaml")).unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let mut supplied = Map::new();
        supplied.insert("REGION".to_owned(), json!("eu"));
        supplied.insert("MCP_DEMO_API_KEY".to_owned(), json!("sk-test-value"));
        let report = ProbeReport {
            tools: vec![
                hermes_tools::mcp::ListedTool {
                    name: "search".to_owned(),
                    description: "Search".to_owned(),
                    input_schema: None,
                    read_only_hint: false,
                    annotations: None,
                },
                hermes_tools::mcp::ListedTool {
                    name: "fetch".to_owned(),
                    description: "Fetch".to_owned(),
                    input_schema: None,
                    read_only_hint: false,
                    annotations: None,
                },
            ],
            ..Default::default()
        };
        install_catalog_entry(&root, &entry, &supplied, true, Some(&report)).unwrap();
        let configured = manage::configured_servers(&root);
        let saved = &configured["demo"];
        assert_eq!(saved["url"], json!("https://mcp.example.test/eu"));
        assert_eq!(saved["enabled"], json!(true));
        assert_eq!(saved["tools"], json!({"include": ["search"]}));
        assert_eq!(
            saved["headers"]["Authorization"],
            json!("Bearer ${MCP_DEMO_API_KEY}")
        );
        let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
        assert!(!raw.contains("sk-"), "{raw}");
    }
}
