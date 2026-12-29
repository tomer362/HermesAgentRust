//! First-run shared-metrics consent (`GET`/`PUT /api/shared-metrics/consent`).
//!
//! Bounded port of `hermes_cli/observability/shared_metrics_consent.py` and
//! `hermes_cli/web_routers/shared_metrics.py`: reads/writes the profile's raw
//! `telemetry.shared_metrics.{enabled,send,offer_version}` keys through the comment-preserving
//! config editor, with the legacy "No thanks" re-ask rule (`offer_version` 2) and the managed
//! install read-only marker the Webapp renders the offer against.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, read_config, scope, state_write_lock};
use hermes_config::document;
use hermes_config::managed;

const OFFER_VERSION: i64 = 2;

fn offers_section(config: &Value) -> Option<&serde_json::Map<String, Value>> {
    config
        .get("telemetry")
        .and_then(Value::as_object)
        .and_then(|telemetry| telemetry.get("shared_metrics"))
        .and_then(Value::as_object)
}

/// `{enabled, send, decided, reask}` from the raw (unmerged) config mapping.
pub(super) fn consent_state(config: &Value) -> Value {
    let section = offers_section(config);
    let enabled = section
        .and_then(|section| section.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let answered = section
        .is_some_and(|section| section.contains_key("enabled") || section.contains_key("send"));
    let offer_version = section
        .and_then(|section| section.get("offer_version"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        });
    let reask = answered && !enabled && offer_version != Some(OFFER_VERSION);
    let send = enabled
        && section
            .and_then(|section| section.get("send"))
            .and_then(Value::as_bool)
            == Some(true);
    json!({
        "enabled": enabled,
        "send": send,
        "decided": answered && !reask,
        "reask": reask,
    })
}

fn read_consent(root: &std::path::Path) -> Result<Value, String> {
    let raw = read_config(root).map_err(|error| format!("{error:#}"))?;
    let config = if raw.trim().is_empty() {
        json!({})
    } else {
        document::parse_document(&raw).map_err(|error| format!("{error:#}"))?
    };
    let mut state = consent_state(&config);
    state["managed"] = json!(managed::is_managed_install(&scope::state_root(root)));
    Ok(state)
}

fn apply_answer(raw: &str, enabled: bool, send: bool) -> Result<String, String> {
    let send = enabled && send;
    let mut updated = document::set_text(
        raw,
        "telemetry.shared_metrics.enabled",
        &Value::Bool(enabled),
        false,
    )
    .map_err(|error| format!("{error:#}"))?;
    updated = document::set_text(
        &updated,
        "telemetry.shared_metrics.send",
        &Value::Bool(send),
        false,
    )
    .map_err(|error| format!("{error:#}"))?;
    updated = document::set_text(
        &updated,
        "telemetry.shared_metrics.offer_version",
        &json!(OFFER_VERSION),
        false,
    )
    .map_err(|error| format!("{error:#}"))?;
    Ok(updated)
}

fn write_consent(
    root: &std::path::Path,
    enabled: bool,
    send: bool,
) -> Result<Value, (StatusCode, String)> {
    if managed::is_managed_install(&scope::state_root(root)) {
        // Upstream refuses the write (managed install) and the route answers the unchanged state.
        return read_consent(root).map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error));
    }
    let _guard = state_write_lock();
    let raw = read_config(root).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {error:#}"),
        )
    })?;
    let updated = apply_answer(&raw, enabled, send).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to update config: {error}"),
        )
    })?;
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save config: {error:#}"),
        )
    })?;
    read_consent(root).map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))
}

/// `GET /api/shared-metrics/consent?profile=`.
pub(super) async fn get_consent(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || read_consent(&root)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read shared metrics consent",
        ),
    }
}

/// `PUT /api/shared-metrics/consent?profile=`.
pub(super) async fn put_consent(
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
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'enabled' field",
        );
    };
    let send = match payload.get("send") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "send must be a boolean"),
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || write_consent(&root, enabled, send)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save shared metrics consent",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new().route(
        "/api/shared-metrics/consent",
        get(get_consent).put(put_consent),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_state_matches_offer_version_rules() {
        let undecided = consent_state(&json!({}));
        assert_eq!(undecided["decided"], json!(false));
        assert_eq!(undecided["reask"], json!(false));

        let old_no = consent_state(&json!({
            "telemetry": {"shared_metrics": {"enabled": false, "send": false}}
        }));
        assert_eq!(old_no["decided"], json!(false));
        assert_eq!(old_no["reask"], json!(true));

        let new_no = consent_state(&json!({
            "telemetry": {"shared_metrics": {"enabled": false, "send": false, "offer_version": 2}}
        }));
        assert_eq!(new_no["decided"], json!(true));
        assert_eq!(new_no["reask"], json!(false));

        let collect_only = consent_state(&json!({
            "telemetry": {"shared_metrics": {"enabled": true, "send": false}}
        }));
        assert_eq!(collect_only["enabled"], json!(true));
        assert_eq!(collect_only["send"], json!(false));
        assert_eq!(collect_only["decided"], json!(true));
    }

    #[test]
    fn answer_writes_both_keys_and_offer_version_preserving_comments() {
        let raw = "# top\nmodel:\n  default: test\n";
        let updated = apply_answer(raw, false, true).unwrap();
        assert!(updated.contains("# top"), "{updated}");
        let parsed = document::parse_document(&updated).unwrap();
        assert_eq!(
            document::get_path(&parsed, "telemetry.shared_metrics.enabled").unwrap(),
            Some(&json!(false))
        );
        assert_eq!(
            document::get_path(&parsed, "telemetry.shared_metrics.send").unwrap(),
            Some(&json!(false))
        );
        assert_eq!(
            document::get_path(&parsed, "telemetry.shared_metrics.offer_version").unwrap(),
            Some(&json!(2))
        );
    }
}
