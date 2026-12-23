//! Dashboard tool/toolset administration routes.
//!
//! Bounded port of `PUT /api/tools/toolsets/{name}` and `PUT /api/tools/terminal/backend` from
//! upstream `hermes_cli/web_routers/tools.py`: toolset toggles write the platform-scoped
//! `platform_toolsets.<platform>` list through the comment-preserving config editor, and the
//! terminal backend picker persists `terminal.backend`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, read_config, state_write_lock};
use hermes_config::document;
use hermes_tools::registry::{TOOLSETS, Toolset};

const DEFAULT_TOOLSETS: [&str; 6] = [
    "todo",
    "clarify",
    "memory",
    "skills",
    "cronjob",
    "delegation",
];
const TERMINAL_BACKENDS: [&str; 5] = ["local", "docker", "ssh", "modal", "daytona"];

fn valid_platform(platform: &str) -> bool {
    !platform.is_empty()
        && platform.len() <= 64
        && platform
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

fn default_toolsets(platform: &str) -> Vec<String> {
    match platform {
        "cli" | "api_server" => DEFAULT_TOOLSETS
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        _ => TOOLSETS
            .iter()
            .map(|toolset| toolset.name().to_owned())
            .collect(),
    }
}

fn is_platform_meta(platform: &str, name: &str) -> bool {
    matches!(name, "hermes" | "hermes-cli")
        || name == format!("hermes-{}", platform.replace('_', "-"))
}

fn expand_toolsets(platform: &str, current: &[String]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    let mut meta_seen = false;
    for name in current {
        if is_platform_meta(platform, name) {
            meta_seen = true;
            continue;
        }
        if !expanded.iter().any(|entry| entry == name) {
            expanded.push(name.clone());
        }
    }
    if meta_seen {
        for toolset in TOOLSETS {
            let name = toolset.name().to_owned();
            if !expanded.iter().any(|entry| entry == &name) {
                expanded.push(name);
            }
        }
    }
    expanded
}

/// `PUT /api/tools/toolsets/{name}`.
pub(super) async fn toggle_toolset(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'enabled' field",
        );
    };
    if Toolset::from_name(&name).is_none() {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown toolset: {name}"));
    }
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|platform| !platform.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .get("platform")
                .map(|platform| platform.trim().to_owned())
        })
        .unwrap_or_else(|| "api_server".to_owned());
    if !valid_platform(&platform) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid platform name: {platform:?}"),
        );
    }
    let root = state.profile_root.clone();
    let toolset = name.clone();
    let platform_for_write = platform.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let current = hermes_config::toolsets::platform_toolsets(&raw, &platform_for_write)
            .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?
            .unwrap_or_else(|| default_toolsets(&platform_for_write));
        let mut toolsets = expand_toolsets(&platform_for_write, &current);
        toolsets.retain(|entry| entry != &toolset);
        if enabled {
            toolsets.push(toolset.clone());
        }
        let value = Value::Array(toolsets.into_iter().map(Value::String).collect());
        let updated = document::set_text(
            &raw,
            &format!("platform_toolsets.{platform_for_write}"),
            &value,
            false,
        )
        .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        hermes_tools::profile_store::write_config(&root, &updated)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({
            "ok": true,
            "name": name,
            "platform": platform,
            "enabled": enabled,
            "post_setup_started": Value::Null,
        }))
        .into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update toolset",
        ),
    }
}

/// `PUT /api/tools/terminal/backend`.
pub(super) async fn select_terminal_backend(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let backend = payload
        .get("backend")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !TERMINAL_BACKENDS.contains(&backend.as_str()) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Unknown terminal backend: {backend:?}. Use one of: {}",
                TERMINAL_BACKENDS.join(", ")
            ),
        );
    }
    let root = state.profile_root.clone();
    let backend_for_write = backend.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| format!("{error:#}"))?;
        let updated = document::set_text(
            &raw,
            "terminal.backend",
            &Value::String(backend_for_write),
            false,
        )
        .map_err(|error| format!("{error:#}"))?;
        hermes_tools::profile_store::write_config(&root, &updated)
            .map_err(|error| format!("{error:#}"))
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "backend": backend})).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::BAD_REQUEST,
            format!("Failed to save terminal backend: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save terminal backend",
        ),
    }
}
