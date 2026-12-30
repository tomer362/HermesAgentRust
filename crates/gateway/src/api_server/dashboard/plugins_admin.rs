//! Authenticated dashboard plugin routes: agent plugin hub/catalog/rescan, dashboard extension
//! discovery (`/api/dashboard/plugins`), sidebar visibility persistence and static asset serving.
//!
//! Bounded port of the plugin half of upstream `hermes_cli/web_routers/dashboard_ui.py` and
//! `hermes_cli/web_server_dashboard.py`: reads the existing native plugin manifest store
//! (`hermes_tools::plugins::manifest`), the profile `plugins.enabled` / `plugins.disabled`
//! selection and each plugin's `dashboard/manifest.json`, reports runtime status plus
//! manifest/load-order diagnostics, persists `dashboard.hidden_plugins`, and serves the
//! browser-asset allowlist from `/dashboard-plugins/...`, plus the bounded agent-plugin
//! mutations (install local directory, enable/disable config selection, delete, update/update-all
//! and activation through an injectable [`AgentPluginDriver`] seam). Remote git/catalog transport,
//! Python backend loading and `/api/plugins/*` backend routes remain gaps documented in
//! `DASHBOARD_PARITY.md`.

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

/// Injectable agent-plugin mutation seam (install/update/update-all/activate).
pub(super) trait AgentPluginDriver: Send + Sync {
    fn install(
        &self,
        root: &Path,
        identifier: &str,
        catalog_name: Option<&str>,
        reference: Option<&str>,
        force: bool,
        enable: bool,
    ) -> Value;
    fn update(&self, root: &Path, name: &str, accept_capabilities: bool, force: bool) -> Value;
    fn update_all(&self, root: &Path) -> Value;
    fn activate(&self, root: &Path, name: &str) -> (Option<Value>, bool);
}

const MAX_PLUGIN_TREE_ENTRIES: usize = 2000;
const MAX_PLUGIN_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PLUGIN_TREE_BYTES: u64 = 64 * 1024 * 1024;

struct LocalAgentPluginDriver;

fn validate_agent_plugin_name(name: &str) -> Result<String, Response> {
    let trimmed = name.trim().trim_matches('/');
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.chars().count() > 256
        || trimmed.chars().any(char::is_control)
    {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid plugin name."));
    }
    Ok(trimmed.to_owned())
}

fn copy_plugin_tree(source: &Path, target: &Path) -> Result<(), String> {
    let mut entries = 0usize;
    let mut bytes = 0u64;
    fn copy_dir(
        source: &Path,
        target: &Path,
        depth: usize,
        entries: &mut usize,
        bytes: &mut u64,
    ) -> Result<(), String> {
        if depth > 8 {
            return Err("plugin tree is too deep".to_owned());
        }
        fs::create_dir_all(target).map_err(|error| error.to_string())?;
        let read = fs::read_dir(source).map_err(|error| error.to_string())?;
        for entry in read {
            let entry = entry.map_err(|error| error.to_string())?;
            *entries += 1;
            if *entries > MAX_PLUGIN_TREE_ENTRIES {
                return Err("plugin tree has too many entries".to_owned());
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
            if metadata.file_type().is_symlink() {
                return Err("plugin tree contains symlinks".to_owned());
            }
            let destination = target.join(entry.file_name());
            if metadata.is_dir() {
                copy_dir(&path, &destination, depth + 1, entries, bytes)?;
            } else if metadata.is_file() {
                if metadata.len() > MAX_PLUGIN_FILE_BYTES {
                    return Err("plugin contains a file that is too large".to_owned());
                }
                *bytes = bytes.saturating_add(metadata.len());
                if *bytes > MAX_PLUGIN_TREE_BYTES {
                    return Err("plugin tree is too large".to_owned());
                }
                let data = fs::read(&path).map_err(|error| error.to_string())?;
                fs::write(&destination, data).map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }
    copy_dir(source, target, 0, &mut entries, &mut bytes)
}

fn plugin_config_selection(raw: &str) -> (Vec<String>, Vec<String>) {
    let parsed = document::parse_document(raw).unwrap_or_else(|_| json!({}));
    let list = |key: &str| -> Vec<String> {
        match document::get_path(&parsed, key).ok().flatten() {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(Value::String(text)) => text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    };
    (list("plugins.enabled"), list("plugins.disabled"))
}

fn plugin_config_aliases(
    manifest: &hermes_tools::plugins::manifest::PluginManifest,
) -> BTreeSet<String> {
    let mut aliases = manifest.identity_names();
    if let Some(dir_name) = manifest.dir.file_name().and_then(OsStr::to_str)
        && !dir_name.is_empty()
    {
        aliases.insert(dir_name.to_owned());
    }
    aliases
}

fn set_plugin_selection(
    root: &Path,
    manifest: &hermes_tools::plugins::manifest::PluginManifest,
    enable: bool,
) -> Result<bool, Response> {
    let raw = read_config(root)
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?
        .trim_start_matches('\u{feff}')
        .to_owned();
    let (existing_enabled, existing_disabled) = plugin_config_selection(&raw);
    let aliases = plugin_config_aliases(manifest);
    let mut enabled = existing_enabled.clone();
    let mut disabled = existing_disabled.clone();
    if enable {
        if !enabled.iter().any(|item| item == &manifest.key) {
            enabled.push(manifest.key.clone());
        }
        disabled.retain(|item| !aliases.contains(item));
    } else {
        enabled.retain(|item| !aliases.contains(item));
        if !disabled.iter().any(|item| item == &manifest.key) {
            disabled.push(manifest.key.clone());
        }
    }
    let changed = enabled != existing_enabled || disabled != existing_disabled;
    if !changed {
        return Ok(false);
    }
    let mut updated = raw;
    if enabled != existing_enabled {
        updated = document::set_text(
            &updated,
            "plugins.enabled",
            &Value::Array(enabled.into_iter().map(Value::String).collect()),
            true,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update plugin selection: {error:#}"),
            )
        })?;
    }
    if disabled != existing_disabled {
        updated = document::set_text(
            &updated,
            "plugins.disabled",
            &Value::Array(disabled.into_iter().map(Value::String).collect()),
            true,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update plugin selection: {error:#}"),
            )
        })?;
    }
    super::write_profile_config(root, &updated).map_err(|error| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save config: {error}"),
        )
    })?;
    Ok(true)
}

fn forget_plugin_config(root: &Path, aliases: &BTreeSet<String>) -> Result<Value, Response> {
    let raw = read_config(root)
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?
        .trim_start_matches('\u{feff}')
        .to_owned();
    let (existing_enabled, existing_disabled) = plugin_config_selection(&raw);
    let filtered_enabled: Vec<String> = existing_enabled
        .iter()
        .filter(|item| !aliases.contains(item.as_str()))
        .cloned()
        .collect();
    let filtered_disabled: Vec<String> = existing_disabled
        .iter()
        .filter(|item| !aliases.contains(item.as_str()))
        .cloned()
        .collect();
    let mut updated = raw;
    let mut changed = false;
    if filtered_enabled != existing_enabled {
        changed = true;
        updated = document::set_text(
            &updated,
            "plugins.enabled",
            &Value::Array(filtered_enabled.into_iter().map(Value::String).collect()),
            true,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update plugin selection: {error:#}"),
            )
        })?;
    }
    if filtered_disabled != existing_disabled {
        changed = true;
        updated = document::set_text(
            &updated,
            "plugins.disabled",
            &Value::Array(filtered_disabled.into_iter().map(Value::String).collect()),
            true,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update plugin selection: {error:#}"),
            )
        })?;
    }
    let parsed = document::parse_document(&updated).unwrap_or_else(|_| json!({}));
    let mut cleared_memory_provider = false;
    let memory_provider = document::get_path(&parsed, "memory.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if aliases.contains(&memory_provider) {
        updated = document::set_text(
            &updated,
            "memory.provider",
            &Value::String(String::new()),
            false,
        )
        .map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update memory provider: {error:#}"),
            )
        })?;
        cleared_memory_provider = true;
        changed = true;
    }
    let entries = document::get_path(&parsed, "plugins.entries")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned();
    if let Some(entries) = entries
        && entries.keys().any(|key| aliases.contains(key))
    {
        changed = true;
        let mut kept = entries;
        kept.retain(|key, _| !aliases.contains(key));
        updated = document::set_text(&updated, "plugins.entries", &Value::Object(kept), true)
            .map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to update plugin grants: {error:#}"),
                )
            })?;
    }
    if changed {
        super::write_profile_config(root, &updated).map_err(|error| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save config: {error}"),
            )
        })?;
    }
    let mut out = Map::new();
    if cleared_memory_provider {
        out.insert("cleared_memory_provider".to_owned(), Value::Bool(true));
    }
    Ok(Value::Object(out))
}

fn resolve_agent_plugin(
    root: &Path,
    name: &str,
) -> Option<hermes_tools::plugins::manifest::PluginManifest> {
    let (manifests, _) = discover_plugins(root);
    if let Some(manifest) = manifests
        .iter()
        .find(|manifest| manifest.key == name || manifest.name == name)
    {
        return Some(manifest.clone());
    }
    if let Some(manifest) = manifests
        .iter()
        .find(|manifest| manifest.dir.file_name().and_then(|dir| dir.to_str()) == Some(name))
    {
        return Some(manifest.clone());
    }
    let mut leaves: Vec<_> = manifests
        .iter()
        .filter(|manifest| manifest.key.rsplit('/').next() == Some(name))
        .cloned()
        .collect();
    (leaves.len() == 1).then(|| leaves.remove(0))
}

fn activation_summary(manifest: &hermes_tools::plugins::manifest::PluginManifest) -> Value {
    json!({
        "name": manifest.name,
        "key": manifest.key,
        "source": manifest.source,
        "version": manifest.version,
        "live_now": {"mcp_servers": [], "skills": []},
        "deferred": {
            "tools": manifest.provides_tools,
            "prompt": [],
        },
    })
}

impl AgentPluginDriver for LocalAgentPluginDriver {
    fn install(
        &self,
        root: &Path,
        identifier: &str,
        catalog_name: Option<&str>,
        reference: Option<&str>,
        force: bool,
        enable: bool,
    ) -> Value {
        if catalog_name.is_some() {
            return json!({
                "ok": false,
                "error": "Catalog plugin installation is not available without an injected plugin installer."
            });
        }
        if reference.is_some_and(|value| !value.trim().is_empty()) {
            return json!({
                "ok": false,
                "error": "Pinned refs require an injected git plugin installer."
            });
        }
        let source_path = PathBuf::from(expand_user_path(identifier.trim()));
        if !source_path.is_dir() {
            return json!({
                "ok": false,
                "error": "Remote plugin installation is not available without an injected plugin installer; provide a local plugin directory."
            });
        }
        let Ok(source) = fs::canonicalize(&source_path) else {
            return json!({"ok": false, "error": "Install failed: invalid source directory."});
        };
        let validation = validate_plugin_dir(&source);
        if !validation.ok() {
            let failed: Vec<String> = validation
                .checks
                .iter()
                .filter(|check| !check.ok)
                .map(|check| format!("{}: {}", check.name, check.detail))
                .collect();
            return json!({
                "ok": false,
                "error": format!("Install failed: {}", failed.join("; "))
            });
        }
        let dir_name = source
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_owned();
        if dir_name.is_empty()
            || dir_name.starts_with('.')
            || dir_name.contains('/')
            || dir_name.contains('\\')
            || dir_name.chars().any(char::is_control)
        {
            return json!({"ok": false, "error": "Install failed: invalid plugin directory name."});
        }
        let plugins_dir = root.join("plugins");
        if let Err(error) = fs::create_dir_all(&plugins_dir) {
            return json!({"ok": false, "error": format!("Install failed: {error}")});
        }
        let target = plugins_dir.join(&dir_name);
        if target.exists() {
            if !force {
                return json!({
                    "ok": false,
                    "error": format!("Plugin '{dir_name}' is already installed; pass force to replace it.")
                });
            }
            let removed = if fs::symlink_metadata(&target)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                fs::remove_file(&target)
            } else {
                fs::remove_dir_all(&target)
            };
            if let Err(error) = removed {
                return json!({"ok": false, "error": format!("Install failed: {error}")});
            }
        }
        let staging = plugins_dir.join(format!(
            ".{dir_name}.install-{}",
            uuid::Uuid::new_v4().simple()
        ));
        if let Err(error) = copy_plugin_tree(&source, &staging) {
            let _ = fs::remove_dir_all(&staging);
            return json!({"ok": false, "error": format!("Install failed: {error}")});
        }
        if let Err(error) = fs::rename(&staging, &target) {
            let _ = fs::remove_dir_all(&staging);
            return json!({"ok": false, "error": format!("Install failed: {error}")});
        }
        let installed = resolve_agent_plugin(root, &dir_name);
        let Some(manifest) = installed else {
            return json!({
                "ok": false,
                "error": "Install failed: installed directory has no readable plugin manifest."
            });
        };
        let mut activation = Value::Null;
        let mut enabled = enable;
        if enable {
            match set_plugin_selection(root, &manifest, true) {
                Ok(_) => {
                    let (summary, _failed) = self.activate(root, &manifest.key);
                    activation = summary.unwrap_or(Value::Null);
                }
                Err(_) => {
                    enabled = false;
                }
            }
        }
        let missing_env: Vec<String> = manifest
            .requires_env
            .iter()
            .filter(|name| std::env::var_os(name).is_none())
            .cloned()
            .collect();
        json!({
            "ok": true,
            "plugin_name": manifest.name,
            "warnings": [],
            "python_dependencies": [],
            "missing_env": missing_env,
            "enabled": enabled,
            "gateway_reloaded": false,
            "activation": activation,
            "restart_required": false,
            "known_issues": [],
        })
    }

    fn update(&self, _root: &Path, _name: &str, _accept_capabilities: bool, _force: bool) -> Value {
        json!({
            "ok": false,
            "error": "Plugin updates are not available without an injected plugin updater."
        })
    }

    fn update_all(&self, _root: &Path) -> Value {
        json!({"results": [], "skipped": [], "current": 0})
    }

    fn activate(&self, root: &Path, name: &str) -> (Option<Value>, bool) {
        let Some(manifest) = resolve_agent_plugin(root, name) else {
            return (None, false);
        };
        let validation = validate_plugin_dir(&manifest.dir);
        if !validation.ok() {
            return (None, true);
        }
        let raw = read_config(root).unwrap_or_default();
        let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
        let (enabled, disabled) = enabled_selection(&merged);
        let names = manifest.identity_names();
        let is_disabled = names.iter().any(|name| disabled.contains(name));
        let is_enabled = names.iter().any(|name| enabled.contains(name));
        if is_disabled {
            return (None, false);
        }
        if manifest.source == "user" && !is_enabled {
            return (None, false);
        }
        (Some(activation_summary(&manifest)), false)
    }
}

pub(super) fn default_agent_plugin_driver() -> std::sync::Arc<dyn AgentPluginDriver> {
    std::sync::Arc::new(LocalAgentPluginDriver)
}

fn expand_user_path(raw: &str) -> String {
    if raw == "~" {
        return std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| PathBuf::from(home).to_string_lossy().into_owned())
            .unwrap_or_else(|| raw.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home)
            .join(rest)
            .to_string_lossy()
            .into_owned();
    }
    raw.to_owned()
}

fn plugin_action_result(result: Value, fallback_error: &str) -> Response {
    if result.get("consent_required").and_then(Value::as_bool) == Some(true)
        || result.get("scan_blocked").and_then(Value::as_bool) == Some(true)
    {
        return Json(result).into_response();
    }
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        let detail = result
            .get("error")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(fallback_error)
            .to_owned();
        return json_error(StatusCode::BAD_REQUEST, detail);
    }
    Json(result).into_response()
}

/// `POST /api/dashboard/agent-plugins/install`.
pub(super) async fn install_agent_plugin(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let payload = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(payload)) => payload,
        _ => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    let identifier = payload
        .get("identifier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let catalog_name = payload
        .get("catalog_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let reference = payload
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if identifier.is_empty() && catalog_name.is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Provide an identifier or a catalog_name.",
        );
    }
    let force = payload
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enable = payload
        .get("enable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let root = state.profile_root.clone();
    let driver = state.dashboard.agent_plugin_driver();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        driver.install(
            &root,
            &identifier,
            catalog_name.as_deref(),
            reference.as_deref(),
            force,
            enable,
        )
    })
    .await;
    match result {
        Ok(mut result) => {
            if let Value::Object(object) = &mut result {
                object.remove("after_install_path");
            }
            plugin_action_result(result, "Install failed.")
        }
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Install failed."),
    }
}

/// `POST /api/dashboard/agent-plugins/update-all`.
pub(super) async fn update_all_agent_plugins(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    let driver = state.dashboard.agent_plugin_driver();
    match tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        driver.update_all(&root)
    })
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update plugins.",
        ),
    }
}

/// Wildcard handler for `/api/dashboard/agent-plugins/{*rest}` (`.../enable|disable|update`).
pub(super) async fn agent_plugin_wildcard_action(
    State(state): State<GatewayState>,
    AxumPath(rest): AxumPath<String>,
    body: Bytes,
) -> Response {
    let trimmed = rest.trim_matches('/');
    let Some((name, action)) = trimmed.rsplit_once('/') else {
        return json_error(StatusCode::NOT_FOUND, "Not Found");
    };
    if !matches!(action, "enable" | "disable" | "update") {
        return json_error(StatusCode::NOT_FOUND, "Not Found");
    }
    let name = match validate_agent_plugin_name(name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    match action {
        "enable" | "disable" => {
            let enabled = action == "enable";
            let root = state.profile_root.clone();
            let driver = state.dashboard.agent_plugin_driver();
            let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
                let _guard = state_write_lock();
                let Some(manifest) = resolve_agent_plugin(&root, &name) else {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        format!("Plugin '{name}' is not installed or bundled."),
                    ));
                };
                let changed = set_plugin_selection(&root, &manifest, enabled)?;
                if changed && enabled {
                    let (activation, _failed) = driver.activate(&root, &manifest.key);
                    return Ok(json!({
                        "ok": true,
                        "name": manifest.key,
                        "unchanged": false,
                        "gateway_reloaded": false,
                        "activation": activation,
                        "restart_required": false,
                    }));
                }
                if changed {
                    return Ok(json!({
                        "ok": true,
                        "name": manifest.key,
                        "unchanged": false,
                        "restart_required": true,
                    }));
                }
                Ok(json!({
                    "ok": true,
                    "name": manifest.key,
                    "unchanged": true,
                    "restart_required": false,
                }))
            })
            .await;
            match result {
                Ok(Ok(payload)) => Json(payload).into_response(),
                Ok(Err(response)) => response,
                Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Plugin action failed."),
            }
        }
        "update" => {
            let parsed = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}));
            let accept = parsed
                .get("accept_capabilities")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let force = parsed
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let root = state.profile_root.clone();
            let driver = state.dashboard.agent_plugin_driver();
            let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
                let _guard = state_write_lock();
                let Some(manifest) = resolve_agent_plugin(&root, &name) else {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Plugin '{name}' was not found under {}.",
                            root.join("plugins").display()
                        ),
                    ));
                };
                if manifest.source != "user" {
                    return Err(json_error(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Plugin '{name}' was not found under {}.",
                            root.join("plugins").display()
                        ),
                    ));
                }
                Ok(driver.update(&root, &name, accept, force))
            })
            .await;
            match result {
                Ok(Ok(value)) => plugin_action_result(value, "Update failed."),
                Ok(Err(response)) => response,
                Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed."),
            }
        }
        _ => json_error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

/// `DELETE /api/dashboard/agent-plugins/{*rest}` — remove a user-installed plugin tree.
pub(super) async fn delete_agent_plugin(
    State(state): State<GatewayState>,
    AxumPath(rest): AxumPath<String>,
) -> Response {
    let name = match validate_agent_plugin_name(&rest) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let _guard = state_write_lock();
        let Some(manifest) = resolve_agent_plugin(&root, &name) else {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "Plugin '{name}' was not found under {}.",
                    root.join("plugins").display()
                ),
            ));
        };
        if manifest.source == "bundled" {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "Bundled plugins cannot be removed from the dashboard.",
            ));
        }
        let plugins_dir = root.join("plugins");
        let plugins_canonical =
            fs::canonicalize(&plugins_dir).unwrap_or_else(|_| plugins_dir.clone());
        let target = manifest.dir.clone();
        let symlink =
            fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.file_type().is_symlink());
        if symlink {
            fs::remove_file(&target).map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not remove plugin '{name}': {error}"),
                )
            })?;
        } else {
            let canonical = fs::canonicalize(&target).map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not remove plugin '{name}': {error}"),
                )
            })?;
            if canonical == plugins_canonical || !canonical.starts_with(&plugins_canonical) {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Plugin '{name}' was not found under {}.",
                        plugins_dir.display()
                    ),
                ));
            }
            fs::remove_dir_all(&canonical).map_err(|error| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not remove plugin '{name}': {error}"),
                )
            })?;
        }
        let aliases = plugin_config_aliases(&manifest);
        let mut payload = match forget_plugin_config(&root, &aliases)? {
            Value::Object(object) => object,
            _ => Map::new(),
        };
        payload.insert("ok".to_owned(), Value::Bool(true));
        payload.insert("name".to_owned(), Value::String(name));
        Ok(Value::Object(payload))
    })
    .await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Remove failed."),
    }
}

/// `POST /api/dashboard/agent-plugins/activate` — bounded activation summary for a local profile home.
pub(super) async fn activate_agent_plugin(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({}));
    let raw_name = parsed.get("name").and_then(Value::as_str).unwrap_or("");
    let name = match validate_agent_plugin_name(raw_name) {
        Ok(name) => name,
        Err(response) => return response,
    };
    let raw_home = parsed.get("home").and_then(Value::as_str).unwrap_or("");
    let expanded = expand_user_path(raw_home.trim());
    let Ok(home) = fs::canonicalize(PathBuf::from(&expanded)) else {
        return json_error(StatusCode::BAD_REQUEST, "Not a Hermes profile home.");
    };
    let mut known_homes: Vec<PathBuf> = scope::profile_homes(&state)
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    let state_root = scope::state_root(&state.profile_root);
    known_homes.push(state.profile_root.clone());
    known_homes.push(state_root.join("profiles").join("default"));
    known_homes.push(state_root.clone());
    let Some(target_home) = known_homes
        .iter()
        .filter_map(|path| fs::canonicalize(path).ok())
        .find(|path| path == &home)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Not a Hermes profile home.");
    };
    let driver = state.dashboard.agent_plugin_driver();
    let result = tokio::task::spawn_blocking(move || driver.activate(&target_home, &name)).await;
    match result {
        Ok((activation, failed)) => {
            if activation.is_none() && failed {
                Json(json!({"ok": false, "error": "Plugin did not load in the backend"}))
                    .into_response()
            } else {
                Json(json!({"ok": true, "activation": activation})).into_response()
            }
        }
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Activation failed."),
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
            "/api/dashboard/agent-plugins/install",
            post(install_agent_plugin),
        )
        .route(
            "/api/dashboard/agent-plugins/update-all",
            post(update_all_agent_plugins),
        )
        .route(
            "/api/dashboard/agent-plugins/activate",
            post(activate_agent_plugin),
        )
        .route(
            "/api/dashboard/agent-plugins/{*rest}",
            post(agent_plugin_wildcard_action).delete(delete_agent_plugin),
        )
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
