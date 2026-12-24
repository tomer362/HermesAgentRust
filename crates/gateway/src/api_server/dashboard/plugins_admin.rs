//! Authenticated dashboard plugin status routes (`GET /api/dashboard/plugins/hub`,
//! `GET /api/dashboard/plugins/catalog`, `GET /api/dashboard/plugins/rescan`).
//!
//! Bounded port of the plugin discovery half of upstream
//! `hermes_cli/web_routers/dashboard_ui.py` / `hermes_cli/web_server_dashboard.py`: reads the
//! existing native plugin manifest store (`hermes_tools::plugins::manifest`), the profile
//! `plugins.enabled` / `plugins.disabled` selection and the memory-provider status rows, and
//! reports runtime status plus manifest/load-order diagnostics. Remote hub/catalog transport,
//! install/enable/disable/update mutations, dashboard-extension asset serving and Python code
//! loading remain gaps documented in `DASHBOARD_PARITY.md`.

use std::collections::HashSet;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::json_error;
use hermes_config::document;
use hermes_config::memory_provider::{MemoryProviderConfig, provider_statuses};
use hermes_config::profile_config::read_config;
use hermes_tools::plugins::manifest::{
    discover_plugins, enabled_selection, load_order, validate_plugin_dir,
};

const MAX_PLUGIN_ROWS: usize = 128;

type PluginRowsResult = Result<(Vec<Value>, Vec<String>, Vec<String>), String>;

fn plugin_rows(root: &std::path::Path) -> PluginRowsResult {
    let raw = read_config(root).map_err(|error| format!("{error:#}"))?;
    let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let (enabled, disabled) = enabled_selection(&merged);
    let (manifests, discovery_diagnostics) = discover_plugins(root);
    let mut rows = Vec::new();
    for manifest in manifests.iter().take(MAX_PLUGIN_ROWS) {
        let names = manifest.identity_names();
        let is_disabled = names.iter().any(|name| disabled.contains(name));
        let is_enabled = names.iter().any(|name| enabled.contains(name));
        let runtime_status = if is_disabled {
            "disabled"
        } else if is_enabled {
            "enabled"
        } else {
            "inactive"
        };
        let validation = validate_plugin_dir(&manifest.dir);
        let failed_checks: Vec<String> = validation
            .checks
            .iter()
            .filter(|check| !check.ok)
            .map(|check| format!("{}: {}", check.name, check.detail))
            .collect();
        rows.push(json!({
            "name": manifest.name,
            "key": manifest.key,
            "version": manifest.version,
            "description": manifest.description,
            "source": manifest.source,
            "path": manifest.dir.display().to_string(),
            "runtime_status": runtime_status,
            "enabled": runtime_status == "enabled",
            "kind": manifest.kind,
            "manifest_version": manifest.manifest_version,
            "portable": manifest.portable,
            "entrypoint": manifest.entrypoint,
            "provides_tools": manifest.provides_tools,
            "provides_hooks": manifest.provides_hooks,
            "capabilities": manifest.capabilities,
            "requires_env": manifest.requires_env,
            "optional_env": manifest.optional_env,
            "requires_plugins": manifest
                .requires_plugins
                .iter()
                .map(|dependency| json!({
                    "id": dependency.id,
                    "version_range": dependency.version_range,
                }))
                .collect::<Vec<_>>(),
            "validation_ok": validation.ok(),
            "validation_failed_checks": failed_checks,
            "validation_warnings": validation.warnings,
            "user_hidden": false,
        }));
    }
    let (_, order_diagnostics) = load_order(&manifests);
    Ok((rows, discovery_diagnostics, order_diagnostics))
}

fn hidden_plugins(root: &std::path::Path) -> HashSet<String> {
    let Ok(raw) = read_config(root) else {
        return HashSet::new();
    };
    let Ok(merged) = document::merged_config(&raw) else {
        return HashSet::new();
    };
    document::get_path(&merged, "dashboard.hidden_plugins")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn hub_payload(root: &std::path::Path) -> Result<Value, String> {
    let (mut rows, discovery_diagnostics, order_diagnostics) = plugin_rows(root)?;
    let hidden = hidden_plugins(root);
    for row in &mut rows {
        let hidden_match = row
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| hidden.contains(name))
            || row
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| hidden.contains(key));
        row["user_hidden"] = json!(hidden_match);
    }
    let raw = read_config(root).map_err(|error| format!("{error:#}"))?;
    let config = MemoryProviderConfig::parse(&raw);
    let memory_options: Vec<Value> = provider_statuses(root, &config)
        .iter()
        .map(|row| row.to_json())
        .collect();
    Ok(json!({
        "plugins": rows,
        "orphan_dashboard_plugins": [],
        "providers": {
            "memory_provider": config.provider.clone().unwrap_or_default(),
            "memory_options": memory_options,
            "context_engine": "",
            "context_options": [],
        },
        "diagnostics": {
            "discovery": discovery_diagnostics,
            "load_order": order_diagnostics,
        },
        "dashboard_plugins_supported": false,
        "remote_catalog_supported": false,
    }))
}

/// `GET /api/dashboard/plugins/hub`.
pub(super) async fn hub(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    match tokio::task::spawn_blocking(move || hub_payload(&root)).await {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to build plugins hub: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build plugins hub.",
        ),
    }
}

/// `GET /api/dashboard/plugins/rescan`.
pub(super) async fn rescan(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    match tokio::task::spawn_blocking(move || plugin_rows(&root)).await {
        Ok(Ok((rows, discovery_diagnostics, order_diagnostics))) => Json(json!({
            "ok": true,
            "count": rows.len(),
            "diagnostics": {
                "discovery": discovery_diagnostics,
                "load_order": order_diagnostics,
            },
        }))
        .into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to rescan plugins: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to rescan plugins.",
        ),
    }
}

/// `GET /api/dashboard/plugins/catalog` (bounded installed-state view; no remote catalog fetch).
pub(super) async fn catalog(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    match tokio::task::spawn_blocking(move || plugin_rows(&root)).await {
        Ok(Ok((rows, _, _))) => {
            let entries: Vec<Value> = rows
                .iter()
                .map(|row| {
                    json!({
                        "name": row["name"],
                        "key": row["key"],
                        "version": row["version"],
                        "description": row["description"],
                        "source": row["source"],
                        "runtime_status": row["runtime_status"],
                        "installed": true,
                        "update_available": false,
                    })
                })
                .collect();
            Json(json!({
                "entries": entries,
                "removed": [],
                "generated_at": chrono::Utc::now().to_rfc3339(),
                "catalog_available": false,
            }))
            .into_response()
        }
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to build plugins catalog: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build plugins catalog.",
        ),
    }
}

/// Dashboard router fragment for plugin status routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/dashboard/plugins/hub", get(hub))
        .route("/api/dashboard/plugins/rescan", get(rescan))
        .route("/api/dashboard/plugins/catalog", get(catalog))
}
