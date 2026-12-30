//! Authenticated dashboard plugin routes: agent plugin hub/catalog/rescan, dashboard extension
//! discovery (`/api/dashboard/plugins`), sidebar visibility persistence and static asset serving.
//!
//! Bounded port of the plugin half of upstream `hermes_cli/web_routers/dashboard_ui.py` and
//! `hermes_cli/web_server_dashboard.py`: reads the existing native plugin manifest store
//! (`hermes_tools::plugins::manifest`), the profile `plugins.enabled` / `plugins.disabled`
//! selection and each plugin's `dashboard/manifest.json`, reports runtime status plus
//! manifest/load-order diagnostics, persists `dashboard.hidden_plugins`, and serves the
//! browser-asset allowlist from `/dashboard-plugins/...`. Remote catalog transport, install/
//! enable/disable/update mutations, Python backend loading and `/api/plugins/*` backend routes
//! remain gaps documented in `DASHBOARD_PARITY.md`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, read_config, scope, state_write_lock};
use hermes_config::document;
use hermes_config::memory_provider::{
    MemoryProviderConfig, is_core_memory_provider, is_valid_provider_name, provider_status,
    provider_statuses,
};
use hermes_tools::plugins::manifest::{
    discover_plugins, enabled_selection, is_skipped_plugin_dir, load_order, validate_plugin_dir,
};

const MAX_PLUGIN_ROWS: usize = 128;
const MAX_DASHBOARD_PLUGIN_MANIFEST_BYTES: u64 = 512 * 1024;
const MAX_PLUGIN_ASSET_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PLUGIN_NAME_CHARS: usize = 128;
const PLUGIN_ASSET_CONTENT_TYPES: [(&str, &str); 17] = [
    (".js", "application/javascript"),
    (".mjs", "application/javascript"),
    (".css", "text/css"),
    (".json", "application/json"),
    (".html", "text/html"),
    (".svg", "image/svg+xml"),
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".ico", "image/x-icon"),
    (".woff2", "font/woff2"),
    (".woff", "font/woff"),
    (".ttf", "font/ttf"),
    (".otf", "font/otf"),
    (".map", "application/json"),
];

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

// ---------------------------------------------------------------------------
// Dashboard extension plugin discovery (dashboard/manifest.json)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DashboardPlugin {
    name: String,
    label: String,
    description: String,
    icon: String,
    version: String,
    tab: Value,
    slots: Vec<String>,
    entry: String,
    css: Option<String>,
    has_api: bool,
    source: String,
    /// The plugin's `dashboard/` directory (the static asset root).
    dir: PathBuf,
    /// Every spelling the plugin answers to in `plugins.enabled`/`plugins.disabled`.
    spellings: HashSet<String>,
}

impl DashboardPlugin {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "label": self.label,
            "description": self.description,
            "icon": self.icon,
            "version": self.version,
            "tab": self.tab,
            "slots": self.slots,
            "entry": self.entry,
            "css": self.css,
            "has_api": self.has_api,
            "source": self.source,
        })
    }
}

fn truthy_env(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn plugin_search_dirs(profile_root: &Path) -> Vec<(PathBuf, String)> {
    let mut roots = vec![(profile_root.join("plugins"), "user".to_owned())];
    let state_root = scope::state_root(profile_root);
    let root_plugins = state_root.join("plugins");
    if state_root != profile_root && root_plugins != roots[0].0 {
        roots.push((root_plugins, "user".to_owned()));
    }
    if truthy_env("HERMES_ENABLE_PROJECT_PLUGINS") {
        let project = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".hermes")
            .join("plugins");
        if !roots.iter().any(|(root, _)| *root == project) {
            roots.push((project, "project".to_owned()));
        }
    }
    roots
}

fn safe_plugin_api_relpath(api: Option<&str>, dashboard_dir: &Path) -> bool {
    let Some(api) = api.map(str::trim).filter(|api| !api.is_empty()) else {
        return false;
    };
    let candidate = Path::new(api);
    if candidate.is_absolute()
        || candidate.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return false;
    }
    let joined = dashboard_dir.join(candidate);
    let base = fs::canonicalize(dashboard_dir).unwrap_or_else(|_| dashboard_dir.to_path_buf());
    let parent = joined
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok());
    parent.is_some_and(|parent| parent.starts_with(&base))
}

fn plugin_yaml_names(plugin_dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let dir_name = plugin_dir
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_owned();
    if !dir_name.is_empty() {
        names.push(dir_name);
    }
    for filename in ["plugin.yaml", "plugin.yml", "plugin.json"] {
        let path = plugin_dir.join(filename);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_DASHBOARD_PLUGIN_MANIFEST_BYTES {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let text = text.trim_start_matches('\u{feff}');
        let parsed = if filename.ends_with(".json") {
            serde_json::from_str::<Value>(text).ok()
        } else {
            document::parse_document(text).ok()
        };
        if let Some(name) = parsed
            .as_ref()
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            names.push(name.to_owned());
        }
    }
    names
}

fn discover_dashboard_plugins(profile_root: &Path) -> Vec<DashboardPlugin> {
    let mut seen = HashSet::new();
    let mut plugins = Vec::new();
    for (root, source) in plugin_search_dirs(profile_root) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        children.sort();
        for child in children.into_iter().take(MAX_PLUGIN_ROWS) {
            let Some(dir_name) = child.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            if is_skipped_plugin_dir(dir_name) {
                continue;
            }
            let manifest_path = child.join("dashboard").join("manifest.json");
            let Ok(metadata) = fs::symlink_metadata(&manifest_path) else {
                continue;
            };
            if !metadata.file_type().is_file()
                || metadata.len() > MAX_DASHBOARD_PLUGIN_MANIFEST_BYTES
            {
                continue;
            }
            let Ok(text) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let text = text.trim_start_matches('\u{feff}');
            let Ok(Value::Object(data)) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let name = data
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(dir_name)
                .to_owned();
            if name.chars().count() > MAX_PLUGIN_NAME_CHARS
                || name.chars().any(char::is_control)
                || !seen.insert(name.clone())
            {
                continue;
            }
            let dashboard_dir = child.join("dashboard");
            let raw_tab = data.get("tab").and_then(Value::as_object);
            let mut tab = Map::new();
            tab.insert(
                "path".to_owned(),
                json!(
                    raw_tab
                        .and_then(|tab| tab.get("path"))
                        .and_then(Value::as_str)
                        .unwrap_or(&format!("/{name}"))
                ),
            );
            tab.insert(
                "position".to_owned(),
                json!(
                    raw_tab
                        .and_then(|tab| tab.get("position"))
                        .and_then(Value::as_str)
                        .unwrap_or("end")
                ),
            );
            if let Some(override_path) = raw_tab
                .and_then(|tab| tab.get("override"))
                .and_then(Value::as_str)
                .filter(|path| path.starts_with('/'))
            {
                tab.insert("override".to_owned(), json!(override_path));
            }
            if raw_tab
                .and_then(|tab| tab.get("hidden"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                tab.insert("hidden".to_owned(), json!(true));
            }
            let slots: Vec<String> = data
                .get("slots")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|slot| !slot.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let api = data.get("api").and_then(Value::as_str);
            let mut spellings: HashSet<String> = plugin_yaml_names(&child).into_iter().collect();
            spellings.insert(name.clone());
            plugins.push(DashboardPlugin {
                name,
                label: data
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                description: data
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                icon: data
                    .get("icon")
                    .and_then(Value::as_str)
                    .unwrap_or("Puzzle")
                    .to_owned(),
                version: data
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("0.0.0")
                    .to_owned(),
                tab: Value::Object(tab),
                slots,
                entry: data
                    .get("entry")
                    .and_then(Value::as_str)
                    .unwrap_or("dist/index.js")
                    .to_owned(),
                css: data.get("css").and_then(Value::as_str).map(str::to_owned),
                has_api: safe_plugin_api_relpath(api, &dashboard_dir),
                source: source.clone(),
                dir: dashboard_dir,
                spellings,
            });
        }
    }
    plugins
}

fn plugin_consent_withheld(
    plugin: &DashboardPlugin,
    enabled: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
) -> bool {
    if plugin
        .spellings
        .iter()
        .any(|spelling| disabled.contains(spelling))
    {
        return true;
    }
    if plugin.source == "user"
        && !plugin
            .spellings
            .iter()
            .any(|spelling| enabled.contains(spelling))
    {
        return true;
    }
    false
}

fn enabled_sets(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let raw = read_config(root).unwrap_or_default();
    let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    enabled_selection(&merged)
}

fn accepted_dashboard_plugins(
    root: &Path,
    include_hidden: bool,
) -> (Vec<DashboardPlugin>, BTreeSet<String>, BTreeSet<String>) {
    let (enabled, disabled) = enabled_sets(root);
    let hidden = hidden_plugins(root);
    let plugins = discover_dashboard_plugins(root)
        .into_iter()
        .filter(|plugin| !plugin_consent_withheld(plugin, &enabled, &disabled))
        .filter(|plugin| include_hidden || !hidden.contains(&plugin.name))
        .collect();
    (plugins, enabled, disabled)
}

/// `GET /api/dashboard/plugins` — discovered dashboard extensions visible in this profile.
pub(super) async fn dashboard_plugins(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || {
        let (plugins, _, _) = accepted_dashboard_plugins(&root, false);
        plugins
            .iter()
            .map(DashboardPlugin::to_json)
            .collect::<Vec<_>>()
    })
    .await;
    match result {
        Ok(rows) => Json(Value::Array(rows)).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list dashboard plugins",
        ),
    }
}

/// `POST /api/dashboard/plugins/{name}/visibility` — persist `dashboard.hidden_plugins`.
pub(super) async fn set_plugin_visibility(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let name = name.trim().trim_matches('/').to_owned();
    if name.is_empty()
        || name.contains("..")
        || name.contains('\\')
        || name.chars().count() > MAX_PLUGIN_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return json_error(StatusCode::BAD_REQUEST, "Invalid plugin name");
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(hidden) = payload.get("hidden").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'hidden' field",
        );
    };
    let root = scope.root;
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?;
        let parsed = if raw.trim().is_empty() {
            json!({})
        } else {
            document::parse_document(&raw).map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to parse config: {error:#}"),
                )
            })?
        };
        let mut list: Vec<String> = document::get_path(&parsed, "dashboard.hidden_plugins")
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if hidden {
            if !list.iter().any(|item| item == &name_for_write) {
                list.push(name_for_write.clone());
            }
        } else {
            list.retain(|item| item != &name_for_write);
        }
        let value = Value::Array(list.into_iter().map(Value::String).collect());
        let updated = document::set_text(&raw, "dashboard.hidden_plugins", &value, true).map_err(
            |error| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Failed to update dashboard.hidden_plugins: {error:#}"),
                )
            },
        )?;
        hermes_tools::profile_store::write_config(&root, &updated).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save config: {error:#}"),
            )
        })?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "name": name, "hidden": hidden})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save plugin visibility",
        ),
    }
}

fn plugin_asset_content_type(path: &Path) -> Option<&'static str> {
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))?;
    PLUGIN_ASSET_CONTENT_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == extension)
        .map(|(_, content_type)| *content_type)
}

async fn serve_plugin_asset(
    state: GatewayState,
    profile: Option<String>,
    plugin_name: String,
    file_path: String,
) -> Response {
    let requested = profile.as_deref();
    let scope = match scope::resolve_requested(&state, requested, true) {
        Ok(scope) => scope,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "Plugin not found"),
    };
    let plugin_name = plugin_name.trim().to_owned();
    if plugin_name.is_empty()
        || plugin_name.contains('/')
        || plugin_name.contains('\\')
        || plugin_name.contains("..")
        || plugin_name.chars().any(char::is_control)
    {
        return json_error(StatusCode::NOT_FOUND, "Plugin not found");
    }
    if file_path.contains('\0')
        || Path::new(&file_path).components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return json_error(StatusCode::FORBIDDEN, "Path traversal blocked");
    }
    let root = scope.root;
    let lookup_name = plugin_name.clone();
    let plugin_dir = tokio::task::spawn_blocking(move || {
        let (plugins, _, _) = accepted_dashboard_plugins(&root, true);
        plugins
            .into_iter()
            .find(|plugin| plugin.name == lookup_name)
            .map(|plugin| plugin.dir)
    })
    .await;
    let Ok(Some(base)) = plugin_dir else {
        return json_error(StatusCode::NOT_FOUND, "Plugin not found");
    };
    let base_canonical = match fs::canonicalize(&base) {
        Ok(path) => path,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "File not found"),
    };
    let target = base_canonical.join(&file_path);
    let target_canonical = match fs::canonicalize(&target) {
        Ok(path) => path,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "File not found"),
    };
    if !target_canonical.starts_with(&base_canonical) {
        return json_error(StatusCode::FORBIDDEN, "Path traversal blocked");
    }
    let Some(content_type) = plugin_asset_content_type(&target_canonical) else {
        return json_error(StatusCode::NOT_FOUND, "File not found");
    };
    let Ok(metadata) = fs::symlink_metadata(&target_canonical) else {
        return json_error(StatusCode::NOT_FOUND, "File not found");
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_PLUGIN_ASSET_BYTES {
        return json_error(StatusCode::NOT_FOUND, "File not found");
    }
    let target_for_read = target_canonical.clone();
    let Ok(Ok(bytes)) = tokio::task::spawn_blocking(move || fs::read(&target_for_read)).await
    else {
        return json_error(StatusCode::NOT_FOUND, "File not found");
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to serve asset"))
}

/// `GET /dashboard-plugins/@{profile}/{plugin_name}/{*file_path}`.
pub(super) async fn plugin_asset_profile(
    State(state): State<GatewayState>,
    AxumPath((profile, plugin_name, file_path)): AxumPath<(String, String, String)>,
) -> Response {
    serve_plugin_asset(state, Some(profile), plugin_name, file_path).await
}

/// `GET /dashboard-plugins/{plugin_name}/{*file_path}`.
pub(super) async fn plugin_asset(
    State(state): State<GatewayState>,
    AxumPath((plugin_name, file_path)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    serve_plugin_asset(state, query.get("profile").cloned(), plugin_name, file_path).await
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
    let agent_names: HashSet<String> = rows
        .iter()
        .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let (dashboard_plugins, _, _) = accepted_dashboard_plugins(root, true);
    let orphan_dashboard: Vec<Value> = dashboard_plugins
        .iter()
        .filter(|plugin| !agent_names.contains(&plugin.name))
        .map(DashboardPlugin::to_json)
        .collect();
    Ok(json!({
        "plugins": rows,
        "orphan_dashboard_plugins": orphan_dashboard,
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
        "dashboard_plugins_supported": true,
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
    match tokio::task::spawn_blocking(move || {
        let rows = plugin_rows(&root)?;
        let dashboard_count = discover_dashboard_plugins(&root).len();
        Ok::<_, String>((rows, dashboard_count))
    })
    .await
    {
        Ok(Ok(((rows, discovery_diagnostics, order_diagnostics), dashboard_count))) => {
            Json(json!({
                "ok": true,
                "count": rows.len(),
                "dashboard_count": dashboard_count,
                "diagnostics": {
                    "discovery": discovery_diagnostics,
                    "load_order": order_diagnostics,
                },
            }))
            .into_response()
        }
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

fn check_hours_value(hours: f64) -> Value {
    if hours.fract() == 0.0 {
        json!(hours as i64)
    } else {
        json!(hours)
    }
}

fn plugin_auto_update_payload(root: &Path) -> Value {
    let raw = read_config(root).unwrap_or_default();
    let config = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let auto_apply = document::get_path(&config, "plugins.auto_apply")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hours = document::get_path(&config, "plugins.auto_update_check_hours")
        .ok()
        .flatten()
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .filter(|value: &f64| value.is_finite())
        .map(|value| value.max(0.0))
        .unwrap_or(24.0);
    json!({
        "auto_apply": auto_apply,
        "check_hours": check_hours_value(hours),
    })
}

/// `GET /api/dashboard/plugins/auto-update`.
pub(super) async fn get_plugins_auto_update(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root;
    let result = tokio::task::spawn_blocking(move || plugin_auto_update_payload(&root)).await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read plugin auto-update state",
        ),
    }
}

/// `PUT /api/dashboard/plugins/auto-update`.
pub(super) async fn put_plugins_auto_update(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(enabled) = object.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'enabled' field",
        );
    };
    let root = resolved.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        if hermes_config::managed::managed_system_for(&root).is_some()
            || hermes_config::managed::managed_system_for(&scope::state_root(&root)).is_some()
        {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "This Hermes install's configuration is managed by a package manager; set plugins.auto_apply there.",
            ));
        }
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?;
        let raw = raw.trim_start_matches('\u{feff}').to_owned();
        let updated = document::set_text(
            &raw,
            "plugins.auto_apply",
            &Value::Bool(enabled),
            false,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update plugin auto-update: {error:#}"),
            )
        })?;
        super::write_profile_config(&root, &updated).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to write config: {error}"),
            )
        })?;
        if enabled {
            let marker = root.join("plugin-update-checks").join("last-run");
            if marker.is_file() {
                let _ = fs::remove_file(&marker);
            }
        }
        Ok(plugin_auto_update_payload(&root))
    })
    .await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update plugin auto-update",
        ),
    }
}

/// `PUT /api/dashboard/plugin-providers`.
pub(super) async fn put_plugin_providers(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let resolved = match scope::resolve_query(&state, &query, true) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let memory_provider = match object.get("memory_provider") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "memory_provider must be a string");
        }
    };
    let context_engine = match object.get("context_engine") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return json_error(StatusCode::BAD_REQUEST, "context_engine must be a string");
        }
    };
    if memory_provider.is_none() && context_engine.is_none() {
        return Json(json!({"ok": true})).into_response();
    }
    let root = resolved.root;
    let result = tokio::task::spawn_blocking(move || -> Result<(), Response> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?;
        let mut updated = raw.trim_start_matches('\u{feff}').to_owned();
        if let Some(requested) = memory_provider {
            let provider = if is_core_memory_provider(Some(&requested)) {
                String::new()
            } else {
                requested.trim().to_owned()
            };
            if !provider.is_empty() {
                if !(is_valid_provider_name(&provider) && !provider.contains('.')) {
                    return Err(json_error(
                        StatusCode::NOT_FOUND,
                        format!("Unknown memory provider: {provider}"),
                    ));
                }
                let config = MemoryProviderConfig::parse(&updated);
                let Some(row) = provider_status(&root, &config, &provider) else {
                    return Err(json_error(
                        StatusCode::NOT_FOUND,
                        format!("Unknown memory provider: {provider}"),
                    ));
                };
                if row.status != "ready" {
                    let status = row.status.replace('_', " ");
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Memory provider '{provider}' is not ready ({status}). Configure it in the dashboard first."
                        ),
                    ));
                }
            }
            updated = document::set_text(
                &updated,
                "memory.provider",
                &Value::String(provider),
                false,
            )
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to update memory provider: {error:#}"),
                )
            })?;
        }
        if let Some(engine) = context_engine {
            updated = document::set_text(
                &updated,
                "context.engine",
                &Value::String(engine),
                false,
            )
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to update context engine: {error:#}"),
                )
            })?;
        }
        super::write_profile_config(&root, &updated).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to write config: {error}"),
            )
        })?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update plugin providers",
        ),
    }
}

/// Dashboard router fragment for plugin status, visibility and asset routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/api/dashboard/plugins/hub", get(hub))
        .route("/api/dashboard/plugins/rescan", get(rescan))
        .route("/api/dashboard/plugins/catalog", get(catalog))
        .route(
            "/api/dashboard/plugins/auto-update",
            get(get_plugins_auto_update).put(put_plugins_auto_update),
        )
        .route("/api/dashboard/plugin-providers", put(put_plugin_providers))
        .route(
            "/api/dashboard/plugins/{name}/visibility",
            post(set_plugin_visibility),
        )
        .route(
            "/dashboard-plugins/@{profile}/{plugin_name}/{*file_path}",
            get(plugin_asset_profile),
        )
        .route(
            "/dashboard-plugins/{plugin_name}/{*file_path}",
            get(plugin_asset),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_plugin(root: &Path, dir: &str, manifest: &str, files: &[(&str, &str)]) {
        let dashboard = root.join("plugins").join(dir).join("dashboard");
        fs::create_dir_all(dashboard.join("dist")).unwrap();
        fs::write(dashboard.join("manifest.json"), manifest).unwrap();
        for (name, body) in files {
            let path = dashboard.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, body).unwrap();
        }
    }

    #[test]
    fn discovers_consents_and_hides_dashboard_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles/tester");
        fs::create_dir_all(&root).unwrap();
        install_plugin(
            &root,
            "demo",
            r#"{"name":"demo","label":"Demo","entry":"dist/index.js","api":"plugin_api.py"}"#,
            &[
                ("dist/index.js", "export {}"),
                ("plugin_api.py", "raise SystemExit"),
            ],
        );
        install_plugin(
            &root,
            "hidden",
            r#"{"name":"hidden"}"#,
            &[("dist/index.js", "export {}")],
        );
        fs::write(
            root.join("config.yaml"),
            "plugins:\n  enabled: [demo, hidden]\ndashboard:\n  hidden_plugins: [hidden]\n",
        )
        .unwrap();
        let (plugins, _, _) = accepted_dashboard_plugins(&root, false);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "demo");
        assert!(plugins[0].has_api);
        assert_eq!(plugins[0].to_json()["label"], json!("Demo"));
        let (all, _, _) = accepted_dashboard_plugins(&root, true);
        assert_eq!(all.len(), 2);

        // Disabled or unenabled user plugins are withheld from listing and assets.
        fs::write(root.join("config.yaml"), "plugins:\n  enabled: [demo]\n").unwrap();
        let (plugins, _, _) = accepted_dashboard_plugins(&root, true);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "demo");
        assert!(!safe_plugin_api_relpath(
            Some("../evil.py"),
            &plugins[0].dir
        ));
        assert!(!safe_plugin_api_relpath(
            Some("/tmp/evil.py"),
            &plugins[0].dir
        ));
    }

    #[test]
    fn asset_allowlist_rejects_python_and_allows_browser_assets() {
        assert_eq!(
            plugin_asset_content_type(Path::new("dist/index.js")),
            Some("application/javascript")
        );
        assert_eq!(
            plugin_asset_content_type(Path::new("manifest.json")),
            Some("application/json")
        );
        assert_eq!(plugin_asset_content_type(Path::new("plugin_api.py")), None);
        assert_eq!(
            plugin_asset_content_type(Path::new("style.CSS")),
            Some("text/css")
        );
    }
}
