//! Dashboard webhook subscription endpoints (`/api/webhooks`, `/api/webhooks/enable`,
//! `/api/webhooks/{name}`, `/api/webhooks/{name}/enabled`), ported from upstream
//! `hermes_cli/web_routers/ops.py` over the same JSON store the CLI and gateway hot-reload.
//! Secrets are redacted on read and surfaced exactly once on create; a re-POST preserves an
//! existing route's signature pin unless an explicit scheme is sent.

use std::path::PathBuf;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::scope;
use super::{json_error, state_write_lock};
use crate::webhook::subscriptions::{self, ReplaceError};

/// Result of the best-effort post-enable gateway restart seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) struct GatewayRestartOutcome {
    pub started: bool,
    pub pid: Option<u32>,
    pub action: String,
    pub error: Option<String>,
    pub busy: bool,
}

/// Injectable gateway restart launcher used by `POST /api/webhooks/enable`. The save stays
/// authoritative: a failure is reported as `needs_restart` with `restart_error` instead of
/// failing the enable request.
pub(in crate::api_server::dashboard) trait GatewayRestartLauncher: Send + Sync {
    fn restart(&self, profile: Option<&str>) -> GatewayRestartOutcome;
}

#[cfg(test)]
pub(in crate::api_server::dashboard) struct DisabledGatewayRestart;

#[cfg(test)]
impl GatewayRestartLauncher for DisabledGatewayRestart {
    fn restart(&self, _profile: Option<&str>) -> GatewayRestartOutcome {
        GatewayRestartOutcome {
            started: false,
            pid: None,
            action: "gateway-restart".to_owned(),
            error: Some(
                "automatic gateway restart is unavailable from this dashboard host; restart the gateway manually"
                    .to_owned(),
            ),
            busy: false,
        }
    }
}

#[cfg(not(test))]
pub(in crate::api_server::dashboard) struct ProcessGatewayRestart;

#[cfg(not(test))]
impl GatewayRestartLauncher for ProcessGatewayRestart {
    fn restart(&self, profile: Option<&str>) -> GatewayRestartOutcome {
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                return GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some(format!("resolve hermes executable: {error}")),
                    busy: false,
                };
            }
        };
        let mut command = std::process::Command::new(executable);
        if let Some(profile) = profile.map(str::trim).filter(|name| !name.is_empty()) {
            if profile != "default" {
                command.arg("--profile").arg(profile);
            }
        }
        command
            .arg("gateway")
            .arg("restart")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match command.spawn() {
            Ok(child) => GatewayRestartOutcome {
                started: true,
                pid: Some(child.id()),
                action: "gateway-restart".to_owned(),
                error: None,
                busy: false,
            },
            Err(error) => GatewayRestartOutcome {
                started: false,
                pid: None,
                action: "gateway-restart".to_owned(),
                error: Some(format!("spawn gateway restart: {error}")),
                busy: false,
            },
        }
    }
}

pub(in crate::api_server::dashboard) fn default_gateway_restart_launcher()
-> std::sync::Arc<dyn GatewayRestartLauncher> {
    #[cfg(test)]
    {
        std::sync::Arc::new(DisabledGatewayRestart)
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(ProcessGatewayRestart)
    }
}

fn resolve_root(state: &GatewayState, profile: Option<&str>) -> Result<PathBuf, Response> {
    let requested = profile.map(str::trim).filter(|value| !value.is_empty());
    match scope::resolve_requested(state, requested, true) {
        Ok(scope) => Ok(scope.root),
        Err(error) => Err(json_error(error.status(), error.detail())),
    }
}

fn normalize_name(raw: &str) -> String {
    subscriptions::normalize_route_name(raw)
}

/// `GET /api/webhooks`.
pub(super) async fn list_webhooks(State(state): State<GatewayState>, uri: Uri) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let base = subscriptions::base_url(&root);
        let enabled = subscriptions::is_enabled(&root);
        let items: Vec<Value> = subscriptions::load_subscriptions(&root)
            .iter()
            .map(|(name, route)| subscriptions::route_summary(name, route, &base))
            .collect();
        json!({"enabled": enabled, "base_url": base, "subscriptions": items})
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read webhooks"),
    }
}

/// `POST /api/webhooks/enable`.
pub(super) async fn enable_webhooks(State(state): State<GatewayState>, uri: Uri) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::enable_platform(&root)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            let requested_profile = profile
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| state.profile_name.clone());
            let launcher = state.dashboard.gateway_restart_launcher();
            let outcome = launcher.restart(requested_profile.as_deref());
            let mut payload = json!({
                "ok": true,
                "platform": "webhook",
                "enabled": true,
                "needs_restart": !outcome.started,
                "restart_started": outcome.started,
                "restart_action": outcome.action,
            });
            if let Some(pid) = outcome.pid {
                payload["restart_pid"] = json!(pid);
            }
            if let Some(error) = outcome.error {
                payload["restart_error"] = json!(error);
            }
            if outcome.busy {
                payload["restart_busy"] = json!(true);
            }
            Json(payload).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to enable webhook platform: {error:#}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to enable webhook platform",
        ),
    }
}

fn string_vec(body: &Map<String, Value>, key: &str) -> Result<Vec<String>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("{key} must be a list of strings"),
                    ));
                };
                out.push(text.trim().to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a list of strings"),
        )),
    }
}

fn optional_string(body: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a string"),
        )),
    }
}

fn dashboard_signature(
    requested: Option<&Value>,
    expected: Option<&Value>,
) -> Result<Option<Value>, (StatusCode, String)> {
    match requested {
        None | Some(Value::Null) => match expected {
            None => Ok(Some(Value::String("generic".to_owned()))),
            Some(stored) => Ok(stored.get("signature").cloned()),
        },
        Some(Value::String(text))
            if matches!(text.as_str(), "generic" | "github" | "gitlab" | "linear") =>
        {
            Ok(Some(Value::String(text.clone())))
        }
        Some(_) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "signature must be one of generic, github, gitlab, linear".to_owned(),
        )),
    }
}

/// `POST /api/webhooks` (create or replace a subscription).
pub(super) async fn create_webhook(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = payload.get("name").and_then(Value::as_str) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    };
    let name = normalize_name(raw_name);
    if !subscriptions::valid_route_name(&name) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Invalid name. Use lowercase alphanumeric with hyphens/underscores.",
        );
    }
    let deliver = match optional_string(&payload, "deliver") {
        Ok(value) => value
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "log".to_owned()),
        Err(response) => return response,
    };
    let deliver_only = payload
        .get("deliver_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if deliver_only && deliver == "log" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Direct delivery requires a real target (telegram, discord, \u{2026}), not 'log'.",
        );
    }
    let events = match string_vec(&payload, "events") {
        Ok(items) => items,
        Err(response) => return response,
    };
    let skills = match string_vec(&payload, "skills") {
        Ok(items) => items,
        Err(response) => return response,
    };
    let description = match optional_string(&payload, "description") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let prompt = match optional_string(&payload, "prompt") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let script = match optional_string(&payload, "script") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let deliver_chat_id = match optional_string(&payload, "deliver_chat_id") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let secret = match optional_string(&payload, "secret") {
        Ok(value) => value.filter(|value| !value.is_empty()),
        Err(response) => return response,
    };
    let requested_signature = payload.get("signature").cloned();

    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        if !subscriptions::is_enabled(&root) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Webhook platform is not enabled. Enable it from the Webhooks page first."
                    .to_owned(),
            ));
        }
        let expected = subscriptions::load_subscriptions(&root).get(&name).cloned();
        let signature = dashboard_signature(requested_signature.as_ref(), expected.as_ref())?;
        let secret = secret.unwrap_or_else(subscriptions::generate_secret);
        // The dashboard builds events/skills/prompt/description/script above; reassemble route.
        let mut route = Map::new();
        route.insert(
            "description".to_owned(),
            Value::String(if description.is_empty() {
                format!("Dashboard-created subscription: {name}")
            } else {
                description
            }),
        );
        route.insert(
            "events".to_owned(),
            Value::Array(events.into_iter().map(Value::String).collect()),
        );
        route.insert("secret".to_owned(), Value::String(secret.clone()));
        route.insert("prompt".to_owned(), Value::String(prompt));
        route.insert(
            "skills".to_owned(),
            Value::Array(skills.into_iter().map(Value::String).collect()),
        );
        route.insert("deliver".to_owned(), Value::String(deliver));
        route.insert(
            "created_at".to_owned(),
            Value::String(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        );
        if let Some(signature) = signature {
            route.insert("signature".to_owned(), signature);
        }
        if !script.trim().is_empty() {
            route.insert("script".to_owned(), Value::String(script.trim().to_owned()));
        }
        if deliver_only {
            route.insert("deliver_only".to_owned(), Value::Bool(true));
        }
        if !deliver_chat_id.is_empty() {
            route.insert(
                "deliver_extra".to_owned(),
                json!({"chat_id": deliver_chat_id}),
            );
        }
        let published =
            subscriptions::replace_subscription(&root, &name, Value::Object(route), expected)
                .map_err(|error| match error {
                    ReplaceError::Conflict(message) => (StatusCode::CONFLICT, message),
                    ReplaceError::Io(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
                })?;
        let base = subscriptions::base_url(&root);
        let mut summary = subscriptions::route_summary(&name, &published, &base);
        if let Some(object) = summary.as_object_mut() {
            object.insert("secret".to_owned(), Value::String(secret));
        }
        Ok::<Value, (StatusCode, String)>(summary)
    })
    .await;
    match result {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save webhook subscription",
        ),
    }
}

/// `DELETE /api/webhooks/{name}`.
pub(super) async fn delete_webhook(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    uri: Uri,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let key = normalize_name(&name);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::mutate_subscriptions(&root, |subs| {
            if subs.remove(&key).is_none() {
                return Err(format!("No subscription named '{key}'"));
            }
            Ok(())
        })
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(detail)) => {
            let status = if detail.starts_with("No subscription named") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            json_error(status, detail)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete webhook subscription",
        ),
    }
}

/// `PUT /api/webhooks/{name}/enabled`.
pub(super) async fn set_webhook_enabled(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "enabled must be a boolean",
        );
    };
    let key = normalize_name(&name);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::mutate_subscriptions(&root, |subs| {
            let Some(route) = subs.get_mut(&key) else {
                return Err(format!("No subscription named '{key}'"));
            };
            let Some(object) = route.as_object_mut() else {
                return Err(format!("No subscription named '{key}'"));
            };
            object.insert("enabled".to_owned(), Value::Bool(enabled));
            Ok(key.clone())
        })
    })
    .await;
    match result {
        Ok(Ok(key)) => Json(json!({"ok": true, "name": key, "enabled": enabled})).into_response(),
        Ok(Err(detail)) => {
            let status = if detail.starts_with("No subscription named") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            json_error(status, detail)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update webhook subscription",
        ),
    }
}
