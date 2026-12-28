//! Authenticated dashboard credential-vault routes.
//!
//! Bounded HTTP surface over the same encrypted local vault, external login managers and preview
//! fill path as the RPC `vault.*` methods (upstream Desktop uses JSON-RPC; the dashboard mirrors
//! it for browser clients):
//!
//! * `GET /api/vault` — status + metadata-only local/manager items + source rows (no values);
//! * `POST /api/vault/items` / `DELETE /api/vault/items/{id}` — add/remove autofill items;
//! * `POST /api/vault/lock` / `POST /api/vault/unlock` — external manager session lock/unlock
//!   (master password consumed by the manager CLI and never echoed/logged);
//! * `POST /api/vault/local/lock` / `POST /api/vault/local/unlock` — local lock marker;
//! * `GET/PUT /api/vault/sources` — manager status and `vault.<name>.enabled` toggle;
//! * `POST /api/vault/preview/fill` — guarded preview fill via the injected page backend.
//!
//! Errors and audit rows carry metadata only; validation error text is scrubbed of submitted
//! secret values and every response goes through forced redaction for free-form failure text.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use hermes_config::vault::{VaultStore, fill_preview, scrub_secret_from_text};

use super::super::GatewayState;
use super::redact::redact_text;
use super::{audit, json_error, state_write_lock};

const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_ID_LEN: usize = 256;

fn safe_error(status: StatusCode, detail: impl AsRef<str>) -> Response {
    json_error(status, redact_text(detail.as_ref()))
}

fn parse_body(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.len() > MAX_BODY_BYTES {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body is too large",
        ));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(StatusCode::BAD_REQUEST, "Invalid JSON body")),
    }
}

fn parse_optional_body(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    parse_body(body)
}

fn string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn vault_status_json(status: &hermes_config::vault::VaultStatus) -> Value {
    json!({
        "initialized": status.initialized,
        "locked": status.locked,
        "healthy": status.healthy,
        "item_count": status.item_count,
        "key_present": status.key_present,
        "key_mode": status.key_mode,
        "error": status.error.as_deref().map(|error| redact_text(error)),
    })
}

/// `GET /api/vault`.
pub(super) async fn get_vault(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let runtime = state.dashboard.vault_runtime();
    let result = tokio::task::spawn_blocking(move || {
        let store = VaultStore::new(&root);
        let status = store.status();
        let sources = runtime.sources(&root);
        let items = runtime.list_items(&root);
        (status, sources, items)
    })
    .await;
    match result {
        Ok((status, sources, items)) => {
            let status_json = match &status {
                Ok(status) => vault_status_json(status),
                Err(error) => json!({
                    "initialized": false,
                    "locked": false,
                    "healthy": false,
                    "item_count": null,
                    "key_present": false,
                    "key_mode": null,
                    "error": redact_text(&error.to_string()),
                }),
            };
            let mut body = Map::new();
            body.insert("status".to_owned(), status_json);
            body.insert(
                "sources".to_owned(),
                Value::Array(sources.iter().map(|row| row.to_json()).collect()),
            );
            match items {
                Ok(items) => {
                    body.insert(
                        "items".to_owned(),
                        Value::Array(items.iter().map(|item| item.to_json()).collect()),
                    );
                }
                Err(error) => {
                    body.insert("items".to_owned(), Value::Array(Vec::new()));
                    body.insert(
                        "error".to_owned(),
                        Value::String(redact_text(&error.to_string())),
                    );
                }
            }
            Json(Value::Object(body)).into_response()
        }
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault status failed"),
    }
}

/// `POST /api/vault/items`.
pub(super) async fn add_item(State(state): State<GatewayState>, body: Bytes) -> Response {
    let map = match parse_body(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let secret = match map.get("secret") {
        Some(Value::Object(secret)) if !secret.is_empty() => Value::Object(secret.clone()),
        _ => return json_error(StatusCode::BAD_REQUEST, "secret payload is required"),
    };
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let label = map
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let origin = map.get("origin").and_then(Value::as_str).map(str::to_owned);
    let root = state.profile_root.clone();
    let audit_root = state.profile_root.clone();
    let kind_audit = kind.clone();
    let result = tokio::task::spawn_blocking(move || {
        VaultStore::new(&root).add_item(&kind, &label, &secret, origin.as_deref())
    })
    .await;
    match result {
        Ok(Ok(meta)) => {
            audit::log(
                &audit_root,
                "vault_add",
                &[
                    ("kind", json!(kind_audit)),
                    ("id", json!(meta.id)),
                    ("result", json!("success")),
                ],
            );
            Json(json!({"id": meta.id})).into_response()
        }
        Ok(Err(error)) => {
            let message = scrub_secret_from_text(
                &error.to_string(),
                &json!({
                    "secret": map.get("secret").cloned().unwrap_or(Value::Null)
                }),
            );
            safe_error(StatusCode::BAD_REQUEST, message)
        }
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault write failed"),
    }
}

/// `DELETE /api/vault/items/{id}`.
pub(super) async fn remove_item(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    let id = id.trim().to_owned();
    if id.is_empty() || id.len() > MAX_ID_LEN {
        return json_error(StatusCode::BAD_REQUEST, "id is required");
    }
    let root = state.profile_root.clone();
    let audit_root = state.profile_root.clone();
    let id_for_audit = id.clone();
    let result = tokio::task::spawn_blocking(move || VaultStore::new(&root).remove_item(&id)).await;
    match result {
        Ok(Ok(removed)) => {
            audit::log(
                &audit_root,
                "vault_remove",
                &[("id", json!(id_for_audit)), ("removed", json!(removed))],
            );
            Json(json!({"removed": removed})).into_response()
        }
        Ok(Err(error)) => safe_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault remove failed"),
    }
}

/// `POST /api/vault/lock` — forget one/all external manager session tokens.
pub(super) async fn lock_vault(State(state): State<GatewayState>, body: Bytes) -> Response {
    let map = match parse_optional_body(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let name = string_field(&map, "name");
    let runtime = state.dashboard.vault_runtime();
    runtime.lock(&state.profile_root, name.as_deref());
    audit::log(
        &state.profile_root,
        "vault_lock",
        &[("name", json!(name)), ("result", json!("locked"))],
    );
    Json(json!({"locked": true})).into_response()
}

/// `POST /api/vault/unlock` — unlock an external manager with its master password.
pub(super) async fn unlock_manager(State(state): State<GatewayState>, body: Bytes) -> Response {
    let map = match parse_body(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let name = string_field(&map, "name").unwrap_or_default();
    let password = map
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if password.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "master password is required");
    }
    let root = state.profile_root.clone();
    let runtime = state.dashboard.vault_runtime();
    let unlock_name = name.clone();
    let unlock_password = password.clone();
    let result =
        tokio::task::spawn_blocking(move || runtime.unlock(&root, &unlock_name, &unlock_password))
            .await;
    match result {
        Ok(Ok(())) => {
            audit::log(
                &state.profile_root,
                "vault_unlock",
                &[("name", json!(name)), ("result", json!("unlocked"))],
            );
            Json(json!({"name": name, "unlocked": true})).into_response()
        }
        Ok(Err(error)) => {
            let scrubbed = error.replace(&password, "[REDACTED]");
            audit::log(
                &state.profile_root,
                "vault_unlock",
                &[("name", json!(name)), ("result", json!("failed"))],
            );
            safe_error(StatusCode::BAD_REQUEST, scrubbed)
        }
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault unlock failed"),
    }
}

/// `POST /api/vault/local/lock` — create the local vault lock marker.
pub(super) async fn lock_local(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let audit_root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || VaultStore::new(&root).lock()).await;
    match result {
        Ok(Ok(())) => {
            audit::log(
                &audit_root,
                "vault_local_lock",
                &[("result", json!("locked"))],
            );
            Json(json!({"locked": true})).into_response()
        }
        Ok(Err(error)) => safe_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault lock failed"),
    }
}

/// `POST /api/vault/local/unlock` — verify the local key and remove the lock marker.
pub(super) async fn unlock_local(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let audit_root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || VaultStore::new(&root).unlock()).await;
    match result {
        Ok(Ok(())) => {
            audit::log(
                &audit_root,
                "vault_local_unlock",
                &[("result", json!("unlocked"))],
            );
            Json(json!({"unlocked": true})).into_response()
        }
        Ok(Err(error)) => safe_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => safe_error(StatusCode::INTERNAL_SERVER_ERROR, "Vault unlock failed"),
    }
}

/// `GET /api/vault/sources`.
pub(super) async fn get_sources(State(state): State<GatewayState>) -> Response {
    let runtime = state.dashboard.vault_runtime();
    let rows = runtime.sources(&state.profile_root);
    Json(json!({
        "sources": rows.iter().map(|row| row.to_json()).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// `PUT /api/vault/sources` — `{name, enabled}` toggles `vault.<name>.enabled`.
pub(super) async fn set_source(State(state): State<GatewayState>, body: Bytes) -> Response {
    let map = match parse_body(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let name = match string_field(&map, "name") {
        Some(name) => name,
        None => return json_error(StatusCode::BAD_REQUEST, "name is required"),
    };
    let Some(enabled) = map.get("enabled").and_then(Value::as_bool) else {
        return json_error(StatusCode::BAD_REQUEST, "enabled must be a boolean");
    };
    let root = state.profile_root.clone();
    let runtime = state.dashboard.vault_runtime();
    let audit_root = state.profile_root.clone();
    let audit_name = name.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        runtime.set_source_enabled(&root, &name, enabled)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            audit::log(
                &audit_root,
                "vault_source_set",
                &[("name", json!(audit_name)), ("enabled", json!(enabled))],
            );
            Json(json!({"name": audit_name, "enabled": enabled})).into_response()
        }
        Ok(Err(error)) => safe_error(StatusCode::BAD_REQUEST, error),
        Err(_) => safe_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Vault source update failed",
        ),
    }
}

/// `POST /api/vault/preview/fill`.
pub(super) async fn preview_fill(State(state): State<GatewayState>, body: Bytes) -> Response {
    let map = match parse_body(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let Some(handle) = string_field(&map, "handle") else {
        return json_error(StatusCode::BAD_REQUEST, "handle and target are required");
    };
    let Some(target) = string_field(&map, "target") else {
        return json_error(StatusCode::BAD_REQUEST, "handle and target are required");
    };
    let root = state.profile_root.clone();
    let runtime = state.dashboard.vault_runtime();
    let preview = state.dashboard.vault_preview();
    let audit_root = state.profile_root.clone();
    let handle_for_audit = handle.clone();
    let result = tokio::task::spawn_blocking(move || {
        fill_preview(runtime.as_ref(), &root, &handle, &target, preview.as_ref())
    })
    .await;
    match result {
        Ok(Ok(outcome)) => {
            audit::log(
                &audit_root,
                "vault_preview_fill",
                &[
                    ("handle", json!(handle_for_audit)),
                    ("success", json!(outcome.success)),
                    ("error_type", json!(outcome.error_type)),
                    ("origin", json!(outcome.origin)),
                ],
            );
            Json(outcome.to_json()).into_response()
        }
        Ok(Err(error)) => safe_error(StatusCode::BAD_REQUEST, error),
        Err(_) => safe_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Vault preview fill failed",
        ),
    }
}

/// Router fragment mounted under the authenticated dashboard gate.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/api/vault", get(get_vault))
        .route("/api/vault/items", post(add_item))
        .route("/api/vault/items/{id}", delete(remove_item))
        .route("/api/vault/lock", post(lock_vault))
        .route("/api/vault/unlock", post(unlock_manager))
        .route("/api/vault/local/lock", post(lock_local))
        .route("/api/vault/local/unlock", post(unlock_local))
        .route("/api/vault/sources", get(get_sources).put(set_source))
        .route("/api/vault/preview/fill", post(preview_fill))
}
