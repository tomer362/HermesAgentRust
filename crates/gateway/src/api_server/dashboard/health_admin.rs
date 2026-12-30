//! Dashboard idle-proof and retirement-fence routes (`GET /api/health/idle`,
//! `POST /api/health/retirement`).
//!
//! Bounded port of the lifecycle routes in `hermes_cli/web_routers/status.py`,
//! `hermes_cli/web_server_idle_proof.py` and `hermes_cli/backend_retirement.py`. This dashboard
//! listener is mounted on the gateway's API server (upstream's `gateway_runner` shape), so the
//! default controller answers the upstream gateway-owned refusal and never takes the retirement
//! fence. Standalone controllers can be injected through `DashboardState` for tests and embedders;
//! [`RetirementFence`] implements the 30-second prepare permit / commit / cancel semantics.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::json_error;

#[allow(dead_code)]
const FENCE_TTL_SECONDS: f64 = 30.0;
const GATEWAY_OWNS_LIFECYCLE: &str = "gateway_owns_lifecycle";

#[allow(dead_code)]
fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[allow(dead_code)]
fn random_token() -> String {
    let mut out = String::with_capacity(64);
    while out.len() < 64 {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(64);
    out
}

/// Injectable lifecycle seam. Defaults to the gateway-listener behavior: never idle, retirement
/// refused, fence never taken.
pub(in crate::api_server::dashboard) trait LifecycleController:
    Send + Sync
{
    fn gateway_owned(&self) -> bool {
        true
    }

    fn idle_proof(&self) -> Value {
        json!({"idle": null, "reason": GATEWAY_OWNS_LIFECYCLE})
    }

    fn prepare(&self) -> Value {
        json!({"ok": false, "idle": false, "reason": GATEWAY_OWNS_LIFECYCLE})
    }

    fn commit(&self, _token: &str) -> Value {
        json!({"ok": false})
    }

    fn cancel(&self, _token: &str) -> Value {
        json!({"ok": false})
    }
}

pub(in crate::api_server::dashboard) struct GatewayLifecycleController;

impl LifecycleController for GatewayLifecycleController {}

pub(in crate::api_server::dashboard) fn default_lifecycle_controller()
-> std::sync::Arc<dyn LifecycleController> {
    std::sync::Arc::new(GatewayLifecycleController)
}

#[allow(dead_code)]
#[derive(Default)]
struct FenceInner {
    token: Option<String>,
    expires_at: f64,
    committed: bool,
}

/// Exclusive 30-second retirement prepare permit; commit closes admission permanently.
/// Mirrors upstream `RetirementFence` without the admission counter (this port's work is not
/// gated through the fence).
#[allow(dead_code)]
pub(in crate::api_server::dashboard) struct RetirementFence {
    inner: Mutex<FenceInner>,
}

impl Default for RetirementFence {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl RetirementFence {
    pub(in crate::api_server::dashboard) fn new() -> Self {
        Self {
            inner: Mutex::new(FenceInner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FenceInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn expire(inner: &mut FenceInner) {
        if !inner.committed && inner.token.is_some() && now_secs() >= inner.expires_at {
            inner.token = None;
        }
    }

    /// Prepare a permit from an idle verdict (`Some(true)` = idle, `Some(false)` = busy,
    /// `None` = indeterminate). A committed permit returns its existing token again.
    pub(in crate::api_server::dashboard) fn prepare(&self, idle: Option<bool>) -> Value {
        let mut inner = self.lock();
        Self::expire(&mut inner);
        if inner.committed {
            return json!({"ok": true, "idle": true, "token": inner.token});
        }
        if inner.token.is_some() {
            return json!({"ok": false, "idle": false});
        }
        if idle != Some(true) {
            return json!({"ok": false, "idle": idle});
        }
        let token = random_token();
        inner.token = Some(token.clone());
        inner.expires_at = now_secs() + FENCE_TTL_SECONDS;
        json!({"ok": true, "idle": true, "token": token})
    }

    pub(in crate::api_server::dashboard) fn commit(&self, token: &str) -> Value {
        let mut inner = self.lock();
        Self::expire(&mut inner);
        if token.is_empty() || inner.token.as_deref() != Some(token) {
            return json!({"ok": false});
        }
        inner.committed = true;
        json!({"ok": true})
    }

    pub(in crate::api_server::dashboard) fn cancel(&self, token: &str) -> Value {
        let mut inner = self.lock();
        Self::expire(&mut inner);
        if token.is_empty() || inner.token.as_deref() != Some(token) || inner.committed {
            return json!({"ok": false});
        }
        inner.token = None;
        json!({"ok": true})
    }

    pub(in crate::api_server::dashboard) fn is_committed(&self) -> bool {
        self.lock().committed
    }
}

/// `GET /api/health/idle`.
pub(super) async fn health_idle(State(state): State<GatewayState>) -> Response {
    let controller = state.dashboard.lifecycle_controller();
    if controller.gateway_owned() {
        return Json(json!({
            "ok": true,
            "idle": false,
            "reason": GATEWAY_OWNS_LIFECYCLE,
        }))
        .into_response();
    }
    let proof = controller.idle_proof();
    let mut payload = Map::new();
    payload.insert("ok".to_owned(), json!(true));
    if let Value::Object(object) = proof {
        for (key, value) in object {
            payload.insert(key, value);
        }
    } else {
        payload.insert("idle".to_owned(), Value::Null);
        payload.insert("reason".to_owned(), json!("idle_proof_unavailable"));
    }
    Json(Value::Object(payload)).into_response()
}

/// `POST /api/health/retirement`.
pub(super) async fn health_retirement(State(state): State<GatewayState>, body: Bytes) -> Response {
    let controller = state.dashboard.lifecycle_controller();
    if controller.gateway_owned() {
        return Json(json!({
            "ok": false,
            "idle": false,
            "reason": GATEWAY_OWNS_LIFECYCLE,
        }))
        .into_response();
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "JSON body required");
    };
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    match action {
        "prepare" => Json(controller.prepare()).into_response(),
        "commit" | "cancel" => {
            let token = payload
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|token| !token.is_empty());
            let Some(token) = token else {
                return json_error(StatusCode::BAD_REQUEST, "token required");
            };
            let verdict = if action == "commit" {
                controller.commit(token)
            } else {
                controller.cancel(token)
            };
            Json(verdict).into_response()
        }
        _ => json_error(
            StatusCode::BAD_REQUEST,
            "action must be prepare, commit, or cancel",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/health/idle", get(health_idle))
        .route("/api/health/retirement", post(health_retirement))
}
