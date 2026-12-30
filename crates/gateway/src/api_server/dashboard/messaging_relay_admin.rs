//! Team Gateway account-linking routes (`/api/messaging/relay/*`).
//!
//! Bounded port of `hermes_cli/web_routers/messaging_relay.py`: codes are minted by the running
//! gateway via its `relay-link` control-socket verb. This port injects that control seam
//! (`RelayControl`); the default implementation reports `gateway_not_answering` (503) like a
//! stopped/older gateway, while tests can inject a deterministic fake.

use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;

const NOT_READY: [&str; 3] = [
    "relay_not_provisioned",
    "connector_unreachable",
    "connector_unavailable",
];

#[derive(Clone, Debug)]
pub(super) struct RelayControlError {
    pub(super) code: String,
    pub(super) message: String,
}

pub(super) trait RelayControl: Send + Sync {
    fn call(&self, profile_root: &Path, params: Value) -> Result<Value, RelayControlError>;
}

pub(super) struct UnavailableRelayControl;

impl RelayControl for UnavailableRelayControl {
    fn call(&self, _profile_root: &Path, _params: Value) -> Result<Value, RelayControlError> {
        Err(RelayControlError {
            code: "gateway_not_answering".to_owned(),
            message: "The gateway did not answer. Make sure it is running and up to date: it holds the Team Gateway connection.".to_owned(),
        })
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_relay_control(
        &self,
        control: Arc<dyn RelayControl>,
    ) {
        *self
            .relay_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = control;
    }
}

fn relay_control(state: &GatewayState) -> Arc<dyn RelayControl> {
    state
        .dashboard
        .relay_control
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn error_response(error: RelayControlError) -> Response {
    let status = if error.code == "gateway_not_answering" {
        StatusCode::SERVICE_UNAVAILABLE
    } else if NOT_READY.contains(&error.code.as_str()) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::CONFLICT
    };
    (
        status,
        Json(json!({"detail": {"code": error.code, "message": error.message}})),
    )
        .into_response()
}

async fn call_relay(state: GatewayState, params: Value) -> Response {
    let root = state.profile_root.clone();
    let control = relay_control(&state);
    let result = tokio::task::spawn_blocking(move || control.call(&root, params)).await;
    match result {
        Ok(Ok(mut answer)) => {
            if let Some(object) = answer.as_object_mut() {
                object.remove("ok");
            }
            Json(answer).into_response()
        }
        Ok(Err(error)) => error_response(error),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": {
                "code": "gateway_not_answering",
                "message": "The gateway did not answer while handling the relay link request.",
            }})),
        )
            .into_response(),
    }
}

/// `GET /api/messaging/relay`.
pub(super) async fn get_relay_links(State(state): State<GatewayState>) -> Response {
    call_relay(state, json!({"action": "status"})).await
}

/// `POST /api/messaging/relay/{platform}/link`.
pub(super) async fn request_relay_link(
    State(state): State<GatewayState>,
    AxumPath(platform): AxumPath<String>,
) -> Response {
    let platform = platform.trim().to_ascii_lowercase();
    if platform.is_empty() {
        return super::json_error(StatusCode::BAD_REQUEST, "platform is required");
    }
    call_relay(state, json!({"action": "request", "platform": platform})).await
}

/// `GET /api/messaging/relay/link/{code}`.
pub(super) async fn get_relay_link_state(
    State(state): State<GatewayState>,
    AxumPath(code): AxumPath<String>,
) -> Response {
    let code = code.trim().to_owned();
    if code.is_empty() {
        return super::json_error(StatusCode::BAD_REQUEST, "code is required");
    }
    call_relay(state, json!({"action": "state", "code": code})).await
}

/// `DELETE /api/messaging/relay/{platform}/accounts/{platform_user_id}`.
pub(super) async fn unlink_relay_account(
    State(state): State<GatewayState>,
    AxumPath((platform, platform_user_id)): AxumPath<(String, String)>,
) -> Response {
    let platform = platform.trim().to_ascii_lowercase();
    let platform_user_id = platform_user_id.trim().to_owned();
    if platform.is_empty() || platform_user_id.is_empty() {
        return super::json_error(
            StatusCode::BAD_REQUEST,
            "platform and platform_user_id are required",
        );
    }
    call_relay(
        state,
        json!({
            "action": "unlink",
            "platform": platform,
            "platform_user_id": platform_user_id,
        }),
    )
    .await
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/api/messaging/relay", get(get_relay_links))
        .route(
            "/api/messaging/relay/{platform}/link",
            post(request_relay_link),
        )
        .route(
            "/api/messaging/relay/link/{code}",
            get(get_relay_link_state),
        )
        .route(
            "/api/messaging/relay/{platform}/accounts/{platform_user_id}",
            delete(unlink_relay_account),
        )
}
