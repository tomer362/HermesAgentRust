//! Dashboard browser/computer-use routes.
//!
//! Bounded port of the live `/browser connect` gateway surface (`browser.manage` in upstream)
//! plus `GET /api/tools/computer-use/status` (`hermes_cli/web_routers/tools.py`):
//! - `GET  /api/tools/browser/status`
//! - `POST /api/tools/browser/connect` `{ "url": "..." }` (optional, defaults to 9222)
//! - `POST /api/tools/browser/disconnect`
//! - `GET  /api/tools/computer-use/status`
//!
//! The live override is profile-scoped (served listener profile) and takes precedence over
//! `BROWSER_CDP_URL` / `browser.cdp_url` for subsequent browser tool calls in this process.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_tools::browser;
use hermes_tools::browser::overrides::DEFAULT_BROWSER_CDP_URL;
use hermes_tools::computer_use::driver::SystemDriverRunner;
use hermes_tools::computer_use::permissions::{computer_use_status, permission_capabilities};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::redact::redact_bounded_line;
use super::{audit, json_error, scope};

fn browser_status(state: &GatewayState) -> Value {
    browser::status_snapshot(&state.profile_root)
}

pub(super) async fn browser_status_route(State(state): State<GatewayState>) -> Json<Value> {
    Json(browser_status(&state))
}

pub(super) async fn browser_connect(State(state): State<GatewayState>, body: Bytes) -> Response {
    let url = if body.is_empty() {
        DEFAULT_BROWSER_CDP_URL.to_owned()
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .unwrap_or(DEFAULT_BROWSER_CDP_URL)
                .to_owned(),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"connected": false, "error": "Invalid JSON in request body"})),
                )
                    .into_response();
            }
        }
    };
    match browser::connect_live_endpoint(&state.profile_root, &url).await {
        Ok(endpoint) => Json(json!({
            "connected": true,
            "url": endpoint,
            "status": browser_status(&state),
        }))
        .into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "connected": false,
                "error": error,
                "status": browser_status(&state),
            })),
        )
            .into_response(),
    }
}

pub(super) async fn browser_disconnect(State(state): State<GatewayState>) -> Json<Value> {
    browser::disconnect_live_endpoint(&state.profile_root);
    Json(json!({
        "connected": false,
        "status": browser_status(&state),
    }))
}

pub(super) async fn computer_use_status_route(State(state): State<GatewayState>) -> Json<Value> {
    let runner = SystemDriverRunner;
    let status = computer_use_status(&state.profile_root, &runner, None);
    let source = hermes_tools::profile_config::read_config(&state.profile_root).unwrap_or_default();
    let settings = hermes_config::browser::ComputerUseSettings::parse(&source).unwrap_or_default();
    let capabilities = permission_capabilities(&state.profile_root, &settings);
    Json(json!({
        "status": status,
        "permission_capabilities": capabilities,
    }))
}

/// Result of a computer-use permission grant launcher attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) struct ComputerUseGrantOutcome {
    pub started: bool,
    pub pid: Option<u32>,
    pub error: Option<String>,
}

/// Injectable launcher seam for `POST /api/tools/computer-use/permissions/grant`.
pub(in crate::api_server::dashboard) trait ComputerUseGrantLauncher:
    Send + Sync
{
    fn request(&self, profile: Option<&str>) -> ComputerUseGrantOutcome;
}

#[cfg(test)]
pub(in crate::api_server::dashboard) struct DisabledComputerUseGrant;

#[cfg(test)]
impl ComputerUseGrantLauncher for DisabledComputerUseGrant {
    fn request(&self, _profile: Option<&str>) -> ComputerUseGrantOutcome {
        ComputerUseGrantOutcome {
            started: false,
            pid: None,
            error: Some(
                "computer-use permission grant launcher is unavailable from this dashboard host without an injected seam"
                    .to_owned(),
            ),
        }
    }
}

#[cfg(not(test))]
pub(in crate::api_server::dashboard) struct ProcessComputerUseGrant;

#[cfg(not(test))]
impl ComputerUseGrantLauncher for ProcessComputerUseGrant {
    fn request(&self, profile: Option<&str>) -> ComputerUseGrantOutcome {
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                return ComputerUseGrantOutcome {
                    started: false,
                    pid: None,
                    error: Some(format!("resolve hermes executable: {error}")),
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
            .arg("computer-use")
            .arg("permissions")
            .arg("grant")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match command.spawn() {
            Ok(child) => ComputerUseGrantOutcome {
                started: true,
                pid: Some(child.id()),
                error: None,
            },
            Err(error) => ComputerUseGrantOutcome {
                started: false,
                pid: None,
                error: Some(format!("spawn computer-use permissions grant: {error}")),
            },
        }
    }
}

pub(in crate::api_server::dashboard) fn default_computer_use_grant_launcher()
-> std::sync::Arc<dyn ComputerUseGrantLauncher> {
    #[cfg(test)]
    {
        std::sync::Arc::new(DisabledComputerUseGrant)
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(ProcessComputerUseGrant)
    }
}

/// `POST /api/tools/computer-use/permissions/grant`.
pub(super) async fn grant_computer_use_permissions(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !cfg!(target_os = "macos") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Computer Use permission grants are a macOS concept.",
        );
    }
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let profile_arg = query
        .get("profile")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("current"))
        .map(|_| resolved.name.clone());
    let outcome = state
        .dashboard
        .computer_use_grant_launcher()
        .request(profile_arg.as_deref());
    if outcome.started {
        audit::log(
            &state.profile_root,
            "computer_use_permission_grant",
            &[
                ("profile", json!(resolved.name)),
                ("profile_arg", json!(profile_arg)),
                ("pid", json!(outcome.pid)),
            ],
        );
        return Json(json!({
            "ok": true,
            "pid": outcome.pid,
            "name": "computer-use-grant",
            "profile": resolved.name,
        }))
        .into_response();
    }
    let detail = match outcome.error.filter(|error| !error.trim().is_empty()) {
        Some(error) => format!(
            "Failed to request permissions: {}",
            redact_bounded_line(&error, 300)
        ),
        None => "Failed to request permissions".to_owned(),
    };
    json_error(StatusCode::INTERNAL_SERVER_ERROR, detail)
}
