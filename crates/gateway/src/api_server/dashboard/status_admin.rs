//! Dashboard curator controls and host-identity status routes.
//!
//! Bounded port of the curator half and `/api/host/identity` from
//! `hermes_cli/web_routers/status.py`: `GET /api/curator` reads the profile-scoped curator state
//! and config thresholds, `PUT /api/curator/paused` persists the paused flag in
//! `<profile>/skills/.curator_state`, `POST /api/curator/run` runs one bounded curator review
//! inline (recording `curator-run` in the dashboard action store so its status can be tailed via
//! `/api/actions/curator-run/status`), and `GET /api/host/identity` answers the listener pid/role
//! shape. Learning graph/mutations, portal/cloud agents, idle-proof/retirement fences and SSH
//! ownership remain gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, scope};
use hermes_tools::curator::{self, CuratorRunOptions};

fn curator_payload(root: &std::path::Path) -> Value {
    let state = curator::load_state(root);
    let last_run_at = state.get("last_run_at").cloned().unwrap_or(Value::Null);
    json!({
        "enabled": curator::is_enabled(root),
        "paused": curator::is_paused(root),
        "interval_hours": curator::interval_hours(root),
        "last_run_at": last_run_at,
        "min_idle_hours": curator::min_idle_hours(root),
        "stale_after_days": curator::stale_after_days(root),
        "archive_after_days": curator::archive_after_days(root),
    })
}

/// `GET /api/curator?profile=`.
pub(super) async fn get_curator(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || curator_payload(&root)).await;
    match result {
        Ok(body) => Json(body).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read curator status",
        ),
    }
}

/// `PUT /api/curator/paused?profile=`.
pub(super) async fn set_curator_paused(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(paused) = payload.get("paused").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'paused' field",
        );
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> bool {
        let _guard = super::state_write_lock();
        let mut state = curator::load_state(&root);
        if let Some(object) = state.as_object_mut() {
            object.insert("paused".to_owned(), Value::Bool(paused));
        }
        curator::save_state(&root, &state)
    })
    .await;
    match result {
        Ok(true) => Json(json!({"ok": true, "paused": paused})).into_response(),
        Ok(false) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save curator state",
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update curator state",
        ),
    }
}

/// `POST /api/curator/run?profile=`.
pub(super) async fn run_curator(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    state.dashboard.actions().begin("curator-run");
    let result = tokio::task::spawn_blocking(move || {
        let _guard = super::state_write_lock();
        curator::run_curator_review(&root, &CuratorRunOptions::default(), None)
    })
    .await;
    match result {
        Ok(run) => {
            let mut lines = vec![run.final_summary.clone()];
            if let Some(report_dir) = &run.report_dir {
                lines.push(format!("report: {}", report_dir.display()));
            }
            state.dashboard.actions().finish("curator-run", 0, &lines);
            Json(json!({
                "ok": true,
                "name": "curator-run",
                "pid": null,
                "summary": run.final_summary,
                "auto_transitions": Value::Object(run.auto_transitions),
            }))
            .into_response()
        }
        Err(_) => {
            state
                .dashboard
                .actions()
                .finish("curator-run", 1, &["curator run failed".to_owned()]);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to run curator")
        }
    }
}

/// `GET /api/host/identity`.
pub(super) async fn host_identity() -> Json<Value> {
    Json(json!({
        "ok": true,
        "protocolVersion": 1,
        "pid": std::process::id(),
        "role": "serve",
        "servesSpa": true,
    }))
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/api/curator", get(get_curator))
        .route("/api/curator/paused", put(set_curator_paused))
        .route("/api/curator/run", post(run_curator))
        .route("/api/host/identity", get(host_identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curator_payload_reflects_config_and_paused_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("config.yaml"),
            "curator:\n  enabled: false\n  interval_hours: 12\n  min_idle_hours: 1.5\n  stale_after_days: 7\n  archive_after_days: 21\n",
        )
        .unwrap();
        let payload = curator_payload(root);
        assert_eq!(payload["enabled"], json!(false));
        assert_eq!(payload["paused"], json!(false));
        assert_eq!(payload["interval_hours"], json!(12));
        assert_eq!(payload["min_idle_hours"], json!(1.5));
        assert_eq!(payload["stale_after_days"], json!(7));
        assert_eq!(payload["archive_after_days"], json!(21));
        assert_eq!(payload["last_run_at"], Value::Null);

        let mut state = curator::load_state(root);
        state["paused"] = json!(true);
        assert!(curator::save_state(root, &state));
        assert_eq!(curator_payload(root)["paused"], json!(true));
    }
}
