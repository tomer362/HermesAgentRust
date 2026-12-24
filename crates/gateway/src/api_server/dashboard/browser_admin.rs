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

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_tools::browser;
use hermes_tools::browser::overrides::DEFAULT_BROWSER_CDP_URL;
use hermes_tools::computer_use::driver::SystemDriverRunner;
use hermes_tools::computer_use::permissions::{computer_use_status, permission_capabilities};
use serde_json::{Value, json};

use super::super::GatewayState;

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
