//! Gateway lifecycle and drain-control routes (`/api/gateway/start`, `/api/gateway/stop`,
//! `/api/gateway/restart`, `/api/gateway/drain`).
//!
//! Bounded port of `hermes_cli/web_routers/ops.py` (start/stop) and `actions.py`
//! (restart, drain): profile scoping via the shared dashboard scope resolver, an injectable
//! launcher seam for the CLI lifecycle verbs (tests inject a fake; the production launcher
//! spawns the current executable detached and returns its pid), and atomic `.drain_request.json`
//! marker writes/removals shared with the gateway's existing drain watcher. The CLI child keeps
//! ownership of the live-session / multiplexer refusal checks; this dashboard route never kills
//! processes itself.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::redact::redact_bounded_line;
use super::{audit, json_error, scope};
use crate::continuity::{clear_drain_request, drain_requested, write_drain_request};

/// Result of one lifecycle verb spawn attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) struct GatewayActionOutcome {
    pub started: bool,
    pub pid: Option<u32>,
    pub error: Option<String>,
    pub refusal: Option<String>,
    pub busy: bool,
}

/// Injectable launcher seam for `gateway start` / `gateway stop`.
pub(in crate::api_server::dashboard) trait GatewayActionLauncher:
    Send + Sync
{
    fn run(&self, profile: Option<&str>, action: &str, interrupt: bool) -> GatewayActionOutcome;
}

#[cfg(test)]
pub(in crate::api_server::dashboard) struct DisabledGatewayActionLauncher;

#[cfg(test)]
impl GatewayActionLauncher for DisabledGatewayActionLauncher {
    fn run(&self, _profile: Option<&str>, action: &str, _interrupt: bool) -> GatewayActionOutcome {
        GatewayActionOutcome {
            started: false,
            pid: None,
            error: Some(format!(
                "gateway {action} is unavailable from this dashboard host without an injected launcher"
            )),
            refusal: None,
            busy: false,
        }
    }
}

#[cfg(not(test))]
pub(in crate::api_server::dashboard) struct ProcessGatewayActionLauncher;

#[cfg(not(test))]
impl GatewayActionLauncher for ProcessGatewayActionLauncher {
    fn run(&self, profile: Option<&str>, action: &str, interrupt: bool) -> GatewayActionOutcome {
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                return GatewayActionOutcome {
                    started: false,
                    pid: None,
                    error: Some(format!("resolve hermes executable: {error}")),
                    refusal: None,
                    busy: false,
                };
            }
        };
        let mut command = std::process::Command::new(executable);
        if let Some(profile) = profile.map(str::trim).filter(|name| !name.is_empty())
            && profile != "default"
        {
            command.arg("--profile").arg(profile);
        }
        command
            .arg("gateway")
            .arg(action)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if interrupt && matches!(action, "stop" | "restart") {
            command.arg("--interrupt");
        }
        match command.spawn() {
            Ok(child) => GatewayActionOutcome {
                started: true,
                pid: Some(child.id()),
                error: None,
                refusal: None,
                busy: false,
            },
            Err(error) => GatewayActionOutcome {
                started: false,
                pid: None,
                error: Some(format!("spawn gateway {action}: {error}")),
                refusal: None,
                busy: false,
            },
        }
    }
}

pub(in crate::api_server::dashboard) fn default_gateway_action_launcher()
-> std::sync::Arc<dyn GatewayActionLauncher> {
    #[cfg(test)]
    {
        std::sync::Arc::new(DisabledGatewayActionLauncher)
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(ProcessGatewayActionLauncher)
    }
}

fn resolve_profile(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<(String, Option<String>), Response> {
    let resolved = scope::resolve_query(state, query, true)?;
    let explicit = query
        .get("profile")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("current"))
        .map(|_| resolved.name.clone());
    Ok((resolved.name, explicit))
}

fn parse_interrupt(query: &HashMap<String, String>) -> bool {
    query
        .get("interrupt")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn lifecycle_response(
    state: &GatewayState,
    action: &str,
    profile_name: &str,
    profile_arg: Option<&str>,
    outcome: GatewayActionOutcome,
) -> Response {
    let name = format!("gateway-{action}");
    if outcome.started {
        audit::log(
            &state.profile_root,
            "gateway_control",
            &[
                ("action", json!(action)),
                ("profile", json!(profile_name)),
                ("profile_arg", json!(profile_arg)),
                ("pid", json!(outcome.pid)),
            ],
        );
        let mut payload = json!({
            "ok": true,
            "pid": outcome.pid,
            "name": name,
        });
        if outcome.busy {
            payload["already_running"] = json!(true);
        }
        return Json(payload).into_response();
    }
    if let Some(refusal) = outcome.refusal {
        return json_error(StatusCode::CONFLICT, refusal);
    }
    if outcome.busy {
        return json_error(
            StatusCode::CONFLICT,
            format!("Gateway {action} is already in progress"),
        );
    }
    let prefix = match action {
        "start" => "Failed to start gateway",
        "stop" => "Failed to stop gateway",
        _ => "Failed to restart gateway",
    };
    let detail = match outcome.error.filter(|error| !error.trim().is_empty()) {
        Some(error) => format!("{prefix}: {}", redact_bounded_line(&error, 300)),
        None => prefix.to_owned(),
    };
    json_error(StatusCode::INTERNAL_SERVER_ERROR, detail)
}

/// `POST /api/gateway/start`.
pub(super) async fn start_gateway(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (profile_name, profile_arg) = match resolve_profile(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let outcome =
        state
            .dashboard
            .gateway_action_launcher()
            .run(profile_arg.as_deref(), "start", false);
    lifecycle_response(
        &state,
        "start",
        &profile_name,
        profile_arg.as_deref(),
        outcome,
    )
}

/// `POST /api/gateway/stop`.
pub(super) async fn stop_gateway(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (profile_name, profile_arg) = match resolve_profile(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let interrupt = parse_interrupt(&query);
    let outcome =
        state
            .dashboard
            .gateway_action_launcher()
            .run(profile_arg.as_deref(), "stop", interrupt);
    lifecycle_response(
        &state,
        "stop",
        &profile_name,
        profile_arg.as_deref(),
        outcome,
    )
}

/// `POST /api/gateway/restart` — forced restart through the shared restart launcher seam.
pub(super) async fn restart_gateway(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (profile_name, profile_arg) = match resolve_profile(&state, &query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let launcher = state.dashboard.gateway_restart_launcher();
    let outcome = launcher.restart(profile_arg.as_deref());
    let mapped = GatewayActionOutcome {
        started: outcome.started,
        pid: outcome.pid,
        error: outcome.error,
        refusal: None,
        busy: outcome.busy,
    };
    lifecycle_response(
        &state,
        "restart",
        &profile_name,
        profile_arg.as_deref(),
        mapped,
    )
}

/// `POST /api/gateway/drain` — begin or cancel an external drain via `.drain_request.json`.
pub(super) async fn gateway_drain(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let payload = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}))
    };
    let object = payload.as_object();
    let action = object
        .and_then(|object| object.get("action"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("drain")
        .to_ascii_lowercase();
    let root = resolved.root.clone();
    if action == "cancel" {
        let result = tokio::task::spawn_blocking(move || clear_drain_request(&root)).await;
        let existed = result.unwrap_or(false);
        audit::log(
            &state.profile_root,
            "gateway_drain",
            &[
                ("action", json!("cancel")),
                ("profile", json!(resolved.name)),
                ("was_draining", json!(existed)),
            ],
        );
        return Json(json!({
            "ok": true,
            "action": "cancel",
            "was_draining": existed,
        }))
        .into_response();
    }
    if action != "drain" {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown drain action {action:?}; expected 'drain' or 'cancel'"),
        );
    }
    let suppress = object
        .and_then(|object| object.get("suppress_notification"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let principal = query
        .get("principal")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "dashboard".to_owned());
    let principal_for_write = principal.clone();
    let root_for_write = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        write_drain_request(&root_for_write, &principal_for_write, suppress)
    })
    .await;
    match result {
        Ok(Ok(written)) => {
            let draining = drain_requested(&resolved.root);
            let requested_at = written.get("requested_at").cloned().unwrap_or(Value::Null);
            audit::log(
                &state.profile_root,
                "gateway_drain",
                &[
                    ("action", json!("drain")),
                    ("profile", json!(resolved.name)),
                    ("principal", json!(principal)),
                    ("suppress_notification", json!(suppress)),
                    ("draining", json!(draining)),
                ],
            );
            Json(json!({
                "ok": true,
                "action": "drain",
                "requested_at": requested_at,
                "draining": draining,
                "suppress_notification": suppress,
            }))
            .into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Failed to write drain request: {}",
                redact_bounded_line(&error.to_string(), 300)
            ),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to write drain request",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::post;
    axum::Router::new()
        .route("/api/gateway/start", post(start_gateway))
        .route("/api/gateway/stop", post(stop_gateway))
        .route("/api/gateway/restart", post(restart_gateway))
        .route("/api/gateway/drain", post(gateway_drain))
}
