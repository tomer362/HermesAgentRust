//! Dashboard DM pairing administration routes (`GET /api/pairing`,
//! `POST /api/pairing/{approve,revoke,clear-pending}`), backed by the shared
//! `crate::pairing::PairingStore` with explicit profile scoping.
//!
//! Bounded port of upstream `hermes_cli/web_routers/ops.py` pairing routes: pending request ids
//! and one-time codes resolve against the selected profile's `platforms/pairing/` store, code
//! lockout maps to 429, and mutations record audited principal/outcome metadata (never codes).

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{Principal, audit, json_error, scope};
use crate::pairing::PairingStore;

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn non_empty(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn open_store(root: &std::path::Path, name: &str) -> Result<PairingStore, Response> {
    PairingStore::open(root, Some(name)).map_err(|error| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not open pairing store: {error}"),
        )
    })
}

/// `GET /api/pairing`.
pub(super) async fn list_pairing(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let name = resolved.name.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store = open_store(&root, &name)?;
        let pending = store.list_pending(None).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not list pending pairing requests: {error}"),
            )
        })?;
        let approved = store.list_approved(None);
        let pending_rows: Vec<Value> = pending
            .into_iter()
            .map(|request| {
                json!({
                    "platform": request.platform,
                    "request_id": request.request_id,
                    "user_id": request.user_id,
                    "user_name": request.user_name,
                    "age_minutes": request.age_minutes,
                })
            })
            .collect();
        let approved_rows: Vec<Value> = approved
            .into_iter()
            .map(|user| {
                json!({
                    "platform": user.platform,
                    "user_id": user.user_id,
                    "user_name": user.user_name,
                })
            })
            .collect();
        Ok::<Value, Response>(json!({"pending": pending_rows, "approved": approved_rows}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not list pairing data",
        ),
    }
}

/// `POST /api/pairing/approve`.
pub(super) async fn approve_pairing(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested_profile = non_empty(&object, "profile");
    let resolved = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(resolved) => resolved,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let platform = object
        .get("platform")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let request_id = non_empty(&object, "request_id");
    let code = non_empty(&object, "code");
    let target = request_id
        .clone()
        .or_else(|| code.clone())
        .unwrap_or_default();
    if platform.is_empty() || target.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "platform and request_id or code are required",
        );
    }
    let by_request_id = request_id.is_some() || PairingStore::looks_like_request_id(&target);
    let root = resolved.root.clone();
    let name = resolved.name.clone();
    let platform_for_work = platform.clone();
    let outcome = tokio::task::spawn_blocking(
        move || -> Result<(Option<(String, String)>, bool), Response> {
            let store = open_store(&root, &name)?;
            let result = if by_request_id {
                store.approve_request(&platform_for_work, &target)
            } else {
                store.approve_code(&platform_for_work, &target.to_ascii_uppercase())
            }
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not update pairing store: {error}"),
                )
            })?;
            let locked = !by_request_id && store.is_locked_out(&platform_for_work);
            Ok((
                result.map(|approval| (approval.user_id, approval.user_name)),
                locked,
            ))
        },
    )
    .await;
    let (approval, locked) = match outcome {
        Ok(Ok(value)) => value,
        Ok(Err(response)) => return response,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not approve pairing request",
            );
        }
    };
    match approval {
        Some((user_id, user_name)) => {
            audit::log(
                &state.profile_root,
                "pairing_approve",
                &[
                    ("user_id", json!(principal.identity.user_id)),
                    ("profile", json!(resolved.name)),
                    ("platform", json!(platform)),
                    ("approved_user_id", json!(user_id)),
                ],
            );
            Json(json!({
                "ok": true,
                "user": {"user_id": user_id, "user_name": user_name},
            }))
            .into_response()
        }
        None if locked => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Platform '{platform}' is locked out after too many failed approvals."),
        ),
        None => json_error(
            StatusCode::NOT_FOUND,
            format!("Pairing request or code not found or expired for platform '{platform}'."),
        ),
    }
}

/// `POST /api/pairing/revoke`.
pub(super) async fn revoke_pairing(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested_profile = non_empty(&object, "profile");
    let resolved = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(resolved) => resolved,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let platform = object
        .get("platform")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let user_id = non_empty(&object, "user_id");
    let Some(user_id) = user_id else {
        return json_error(StatusCode::BAD_REQUEST, "platform and user_id are required");
    };
    if platform.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "platform and user_id are required");
    }
    let root = resolved.root.clone();
    let name = resolved.name.clone();
    let platform_for_work = platform.clone();
    let user_for_work = user_id.clone();
    let revoked = tokio::task::spawn_blocking(move || {
        let store = open_store(&root, &name)?;
        store
            .revoke(&platform_for_work, &user_for_work)
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not update pairing store: {error}"),
                )
            })
    })
    .await;
    match revoked {
        Ok(Ok(true)) => {
            audit::log(
                &state.profile_root,
                "pairing_revoke",
                &[
                    ("user_id", json!(principal.identity.user_id)),
                    ("profile", json!(resolved.name)),
                    ("platform", json!(platform)),
                    ("revoked_user_id", json!(user_id)),
                ],
            );
            Json(json!({"ok": true})).into_response()
        }
        Ok(Ok(false)) => json_error(
            StatusCode::NOT_FOUND,
            format!("User {user_id} not found in approved list for {platform}."),
        ),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not revoke pairing user",
        ),
    }
}

/// `POST /api/pairing/clear-pending`.
pub(super) async fn clear_pending_pairing(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let name = resolved.name.clone();
    let cleared = tokio::task::spawn_blocking(move || {
        let store = open_store(&root, &name)?;
        store.clear_pending(None).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not clear pending pairing requests: {error}"),
            )
        })
    })
    .await;
    match cleared {
        Ok(Ok(count)) => {
            audit::log(
                &state.profile_root,
                "pairing_clear_pending",
                &[
                    ("user_id", json!(principal.identity.user_id)),
                    ("profile", json!(resolved.name)),
                    ("cleared", json!(count)),
                ],
            );
            Json(json!({"ok": true, "cleared": count})).into_response()
        }
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not clear pending pairing requests",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/pairing", get(list_pairing))
        .route("/api/pairing/approve", post(approve_pairing))
        .route("/api/pairing/revoke", post(revoke_pairing))
        .route("/api/pairing/clear-pending", post(clear_pending_pairing))
}
