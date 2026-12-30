//! Web Access pane routes (`/api/webapp-access/{status,start,stop,restart}`).
//!
//! Bounded port of `hermes_cli/web_routers/webapp_access.py` + `hermes_cli/webapp_access.py`:
//! only the bearer/native dashboard principal may change what this machine exposes (cookie
//! sessions are refused), the write touches only the `webapp:` config block (public URL
//! validation, LAN/specific-address/wildcard host planning), and the gateway restart uses the
//! shared injectable restart launcher. Portal sign-in callback registration and bundle building
//! are no-ops in this build (the embedded UI is already compiled into the binary); the portal
//! client registration remains a documented gap.

use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::path::Path;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{Principal, json_error, scope, state_write_lock};
use hermes_config::document;

const DEFAULT_PORT: i64 = 9120;

fn owner_check(principal: &Principal) -> Result<(), Response> {
    if principal.via_cookie {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Web Access can only be changed from the Hermes app on this computer.",
        ));
    }
    Ok(())
}

fn resolve_profile_scope(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_query(state, query, true)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim()
            .trim_matches(['[', ']'])
            .to_ascii_lowercase()
            .as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(
        host.trim().trim_matches(['[', ']']),
        "0.0.0.0" | "::" | "*" | ""
    )
}

fn is_specific_address(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']);
    !trimmed.is_empty() && !is_wildcard_host(trimmed) && !is_loopback_host(trimmed)
}

fn format_url_host(host: &str) -> Option<String> {
    let trimmed = host.trim();
    let bare = trimmed.trim_matches(['[', ']']);
    if bare.is_empty() {
        return None;
    }
    if bare.parse::<IpAddr>().is_ok() {
        return Some(if bare.contains(':') {
            format!("[{bare}]")
        } else {
            bare.to_owned()
        });
    }
    if bare
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        Some(bare.to_owned())
    } else {
        None
    }
}

fn lan_address() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("10.255.255.255:1").ok()?;
    let address = socket.local_addr().ok()?.ip();
    if address.is_loopback() || address.is_unspecified() {
        return None;
    }
    match address {
        IpAddr::V4(ip) => Some(ip.to_string()),
        IpAddr::V6(ip) => Some(format!("[{ip}]")),
    }
}

fn shown_address(host: &str) -> Option<String> {
    if is_specific_address(host) {
        format_url_host(host)
    } else {
        lan_address()
    }
}

fn validate_public_url(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("The public URL must be an https:// address other devices use.".to_owned());
    }
    if value.chars().any(|ch| matches!(ch, '?' | '#' | '@')) {
        return Err("The public URL cannot carry credentials, a query or a fragment.".to_owned());
    }
    let parsed = reqwest::Url::parse(value)
        .map_err(|_| "The public URL must be an https:// address other devices use.".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("The public URL must be an https:// address other devices use.".to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Err("The public URL must be an https:// address other devices use.".to_owned());
    };
    if is_loopback_host(host) {
        return Err("The public URL must be an https:// address other devices use.".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("The public URL cannot carry credentials, a query or a fragment.".to_owned());
    }
    Ok(value.trim_end_matches('/').to_owned())
}

struct WebappConfig {
    enabled: bool,
    host: String,
    port: i64,
    public_url: String,
    raw_public_url: String,
}

fn webapp_config(root: &Path) -> WebappConfig {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let config = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let block = config.get("webapp").and_then(Value::as_object);
    let enabled = block
        .and_then(|block| block.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let host = block
        .and_then(|block| block.get("host"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let port = block
        .and_then(|block| block.get("port"))
        .and_then(Value::as_i64)
        .filter(|value| (1..=65535).contains(value))
        .unwrap_or(DEFAULT_PORT);
    let raw_public_url = block
        .and_then(|block| block.get("public_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let public_url = if raw_public_url.is_empty() {
        String::new()
    } else {
        validate_public_url(&raw_public_url).unwrap_or_default()
    };
    WebappConfig {
        enabled,
        host,
        port,
        public_url,
        raw_public_url,
    }
}

fn webapp_mode(config: &WebappConfig) -> Option<&'static str> {
    if !config.enabled {
        return None;
    }
    if !config.public_url.is_empty() {
        return Some("public");
    }
    if is_wildcard_host(&config.host) || is_specific_address(&config.host) {
        return Some("lan");
    }
    Some("local")
}

fn nous_signed_in(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("auth.json")) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let provider = parsed
        .get("providers")
        .and_then(|providers| providers.get("nous"))
        .and_then(Value::as_object);
    let Some(provider) = provider else {
        return false;
    };
    let has_token = provider
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || provider
            .get("agent_key")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
    let free_tier = provider
        .get("free_tier")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || provider.get("account_tier").and_then(Value::as_str) == Some("free");
    has_token && !free_tier
}

fn access_status(root: &Path) -> Value {
    let config = webapp_config(root);
    json!({
        "enabled": config.enabled,
        "mode": webapp_mode(&config),
        "port": config.port,
        "gateway": {"state": "stopped", "url": null, "reason": null},
        "lan_address": shown_address(&config.host),
        "public_url": config.public_url,
        "nous_signed_in": nous_signed_in(root),
    })
}

fn write_webapp_block(
    root: &Path,
    enabled: bool,
    host: Option<&str>,
    public_url: Option<&str>,
) -> Result<(), String> {
    let _guard = state_write_lock();
    let raw =
        hermes_config::profile_config::read_config(root).map_err(|error| format!("{error:#}"))?;
    let raw = raw.trim_start_matches('\u{feff}').to_owned();
    let mut updated = if raw.trim().is_empty() {
        "{}".to_owned()
    } else {
        raw
    };
    updated = document::set_text(&updated, "webapp.enabled", &json!(enabled), false)
        .map_err(|error| format!("{error:#}"))?;
    if let Some(host) = host {
        updated = document::set_text(&updated, "webapp.host", &json!(host), false)
            .map_err(|error| format!("{error:#}"))?;
    }
    if let Some(public_url) = public_url {
        if public_url.is_empty() {
            if let Some(next) = document::unset_text(&updated, "webapp.public_url")
                .map_err(|error| format!("{error:#}"))?
            {
                updated = next;
            }
        } else {
            updated = document::set_text(&updated, "webapp.public_url", &json!(public_url), false)
                .map_err(|error| format!("{error:#}"))?;
        }
    }
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| format!("{error:#}"))
}

fn merge_restart(state: &GatewayState, profile_name: &str, mut payload: Value) -> Value {
    let launcher = state.dashboard.gateway_restart_launcher();
    let outcome = launcher.restart(Some(profile_name));
    if let Some(object) = payload.as_object_mut() {
        object.insert("restart_started".to_owned(), json!(outcome.started));
        object.insert("restart_action".to_owned(), json!(outcome.action));
        if outcome.started {
            object.insert(
                "restart_pid".to_owned(),
                outcome.pid.map_or(Value::Null, |pid| json!(pid)),
            );
        } else {
            object.insert("restart_pid".to_owned(), Value::Null);
        }
        if let Some(error) = outcome.error {
            object.insert("restart_error".to_owned(), json!(error));
        }
        if outcome.busy {
            object.insert("restart_busy".to_owned(), json!(true));
        }
        object.insert("needs_restart".to_owned(), json!(!outcome.started));
    }
    payload
}

/// `GET /api/webapp-access/status`.
pub(super) async fn webapp_access_status(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = owner_check(&principal) {
        return response;
    }
    let resolved = match resolve_profile_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut payload = access_status(&root);
        if let Some(object) = payload.as_object_mut() {
            object.insert("restart_failure".to_owned(), Value::Null);
            object.insert("start_progress".to_owned(), Value::Null);
        }
        payload
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read Web Access status",
        ),
    }
}

/// `POST /api/webapp-access/start`.
pub(super) async fn start_webapp_access(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Err(response) = owner_check(&principal) {
        return response;
    }
    let object: Map<String, Value> = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(object)) => object,
        _ => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    let mode = object
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(mode.as_str(), "lan" | "public") {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown access mode {mode:?}."),
        );
    }
    let resolved = match resolve_profile_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let public_url_input = object
        .get("public_url")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let plan =
        tokio::task::spawn_blocking(move || -> Result<(String, String, String), Response> {
            if !nous_signed_in(&root) {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Sign in to your Nous account under Providers first.",
                ));
            }
            let config = webapp_config(&root);
            let port = config.port;
            let (host, pinned) = if mode == "lan" {
                let host = if is_specific_address(&config.host) {
                    config.host.clone()
                } else {
                    "0.0.0.0".to_owned()
                };
                if shown_address(&host).is_none() {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        "This machine has no network address other devices can reach.",
                    ));
                }
                (host, String::new())
            } else {
                let raw = public_url_input.as_deref().unwrap_or("");
                let url = validate_public_url(raw)
                    .map_err(|message| json_error(StatusCode::BAD_REQUEST, message))?;
                ("127.0.0.1".to_owned(), url)
            };
            let _ = port;
            let callback = if mode == "lan" {
                let address = shown_address(&host).unwrap_or_default();
                format!("http://{address}:{port}/auth/callback")
            } else {
                format!("{pinned}/auth/callback")
            };
            if let Err(message) = write_webapp_block(&root, true, Some(&host), Some(&pinned)) {
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save Web Access config: {message}"),
                ));
            }
            let mut status = access_status(&root);
            if let Some(map) = status.as_object_mut() {
                map.insert("callback".to_owned(), json!(callback));
            }
            Ok((host, pinned, status.to_string()))
        })
        .await;
    match plan {
        Ok(Ok((_host, _pinned, status_json))) => {
            let mut payload: Value =
                serde_json::from_str(&status_json).unwrap_or_else(|_| json!({}));
            if let Some(map) = payload.as_object_mut() {
                map.insert("start_progress".to_owned(), Value::Null);
                map.remove("callback");
            }
            let payload = merge_restart(&state, &profile_name, payload);
            Json(payload).into_response()
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to start Web Access",
        ),
    }
}

/// `POST /api/webapp-access/stop`.
pub(super) async fn stop_webapp_access(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = owner_check(&principal) {
        return response;
    }
    let resolved = match resolve_profile_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let current = webapp_config(&root);
        let pinned = if current.raw_public_url.is_empty() {
            String::new()
        } else {
            current.public_url.clone()
        };
        if !pinned.is_empty() {
            write_webapp_block(&root, false, Some(&current.host), Some(&pinned))
        } else {
            write_webapp_block(&root, false, Some(&current.host), None)
        }
        .map_err(|message| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save Web Access config: {message}"),
            )
        })?;
        Ok(access_status(&root))
    })
    .await;
    match result {
        Ok(Ok(payload)) => {
            let payload = merge_restart(&state, &profile_name, payload);
            Json(payload).into_response()
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to stop Web Access",
        ),
    }
}

/// `POST /api/webapp-access/restart`.
pub(super) async fn restart_webapp_access(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = owner_check(&principal) {
        return response;
    }
    let resolved = match resolve_profile_scope(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let profile_name = resolved.name.clone();
    let payload = tokio::task::spawn_blocking(move || access_status(&root))
        .await
        .unwrap_or_else(|_| json!({}));
    let payload = merge_restart(&state, &profile_name, payload);
    Json(payload).into_response()
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/webapp-access/status", get(webapp_access_status))
        .route("/api/webapp-access/start", post(start_webapp_access))
        .route("/api/webapp-access/stop", post(stop_webapp_access))
        .route("/api/webapp-access/restart", post(restart_webapp_access))
}
