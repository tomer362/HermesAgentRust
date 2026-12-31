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
use hermes_config::credentials::ProfileEnv;
use hermes_config::document;
use hermes_config::env_file;
use hermes_config::toolsets::toolset_allowed_for_platform;
use hermes_tools::registry::{TOOLSETS, Toolset};
use hermes_tools::toolset_scope::DisabledToolsets;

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
    let names: Vec<String> = match platform {
        "cli" | "api_server" => DEFAULT_TOOLSETS
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        _ => TOOLSETS
            .iter()
            .map(|toolset| toolset.name().to_owned())
            .collect(),
    };
    hermes_config::toolsets::filter_allowed_toolsets(names, platform)
}

fn expand_toolsets(platform: &str, current: &[String]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    let mut meta_seen = false;
    for name in current {
        if hermes_config::toolsets::is_platform_meta_toolset(platform, name) {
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
            if toolset_allowed_for_platform(&name, platform)
                && !expanded.iter().any(|entry| entry == &name)
            {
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
    if let Some(allowed) = hermes_config::toolsets::toolset_platform_restrictions(&name)
        && !toolset_allowed_for_platform(&name, &platform)
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Toolset '{name}' is not available on platform '{platform}' (only: {})",
                allowed.join(", ")
            ),
        );
    }
    if Toolset::from_name(&name).is_none() {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown toolset: {name}"));
    }
    let root = state.profile_root.clone();
    let toolset = name.clone();
    let platform_for_write = platform.clone();
    let result = tokio::task::spawn_blocking(
        move || -> Result<Option<&'static str>, (StatusCode, String)> {
            let _guard = state_write_lock();
            let raw = read_config(&root)
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
            let current = hermes_config::toolsets::platform_toolsets(&raw, &platform_for_write)
                .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?
                .unwrap_or_else(|| default_toolsets(&platform_for_write));
            let mut toolsets = expand_toolsets(&platform_for_write, &current);
            let was_enabled = toolsets.iter().any(|entry| entry == &toolset);
            toolsets.retain(|entry| entry != &toolset);
            if enabled {
                toolsets.push(toolset.clone());
            }
            toolsets =
                hermes_config::toolsets::filter_allowed_toolsets(toolsets, &platform_for_write);
            let value = Value::Array(toolsets.into_iter().map(Value::String).collect());
            let mut updated = document::set_text(
                &raw,
                &format!("platform_toolsets.{platform_for_write}"),
                &value,
                false,
            )
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
            if enabled && !was_enabled {
                let disabled = DisabledToolsets::load(&updated);
                let remaining = disabled.remaining_after_enable(std::slice::from_ref(&toolset));
                if remaining != disabled.entries() {
                    let value = Value::Array(remaining.into_iter().map(Value::String).collect());
                    updated =
                        document::set_text(&updated, "agent.disabled_toolsets", &value, false)
                            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
                }
            }
            let mut known: Vec<String> = TOOLSETS
                .iter()
                .map(|toolset| toolset.name().to_owned())
                .collect();
            known.sort();
            updated = document::set_text(
                &updated,
                &format!("known_builtin_toolsets.{platform_for_write}"),
                &Value::Array(known.into_iter().map(Value::String).collect()),
                false,
            )
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
            hermes_tools::profile_store::write_config(&root, &updated)
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;

            // Install-on-enable: run the same check/hint hook `hermes tools` runs for a provider
            // whose registered install predicate is unsatisfied (today: cua_driver).
            let mut started = None;
            if enabled
                && let Some(key) = hermes_tools::post_setup::pending_install_key(&root, &toolset)
            {
                let lookup = |name: &str| std::env::var(name).ok();
                let mut sink = Vec::new();
                let mut ctx = hermes_tools::post_setup::PostSetupContext {
                    profile: &root,
                    env: &lookup,
                    out: &mut sink,
                };
                if hermes_tools::post_setup::run_post_setup(&mut ctx, key).is_ok() {
                    started = Some(key);
                }
            }
            Ok(started)
        },
    )
    .await;
    match result {
        Ok(Ok(post_setup_started)) => Json(json!({
            "ok": true,
            "name": name,
            "platform": platform,
            "enabled": enabled,
            "post_setup_started": post_setup_started,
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

// ---------------------------------------------------------------------------
// Toolset provider/config/model/env/post-setup routes
// ---------------------------------------------------------------------------

fn parse_object(body: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn known_toolset(name: &str) -> bool {
    Toolset::from_name(name).is_some()
}

fn resolve_target_scope(
    state: &GatewayState,
    query: &std::collections::HashMap<String, String>,
    body: Option<&serde_json::Map<String, Value>>,
) -> Result<super::scope::ProfileScope, Response> {
    let requested = body
        .and_then(|body| body.get("profile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .get("profile")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    super::scope::resolve_requested(state, requested.as_deref(), true)
        .map_err(|error| json_error(error.status(), error.detail()))
}

fn env_is_set(root: &std::path::Path, key: &str) -> bool {
    ProfileEnv::load(root)
        .resolve(key, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn toolset_config_payload(root: &std::path::Path, name: &str) -> Result<Value, Response> {
    if !known_toolset(name) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown toolset: {name}"),
        ));
    }
    let category = hermes_tools::post_setup::category(name);
    let mut providers = Vec::new();
    let mut active_provider = None;
    if let Some(category) = category {
        for provider in category.providers {
            let env_vars: Vec<Value> = provider
                .env
                .iter()
                .map(|prompt| {
                    json!({
                        "key": prompt.key,
                        "prompt": prompt.label,
                        "url": prompt.url,
                        "default": null,
                        "is_set": env_is_set(root, prompt.key),
                    })
                })
                .collect();
            let is_active = hermes_tools::post_setup::provider_active(root, provider);
            if is_active && active_provider.is_none() {
                active_provider = Some(provider.name.to_owned());
            }
            let env_ready = hermes_tools::post_setup::provider_env_ready(root, provider, &|key| {
                std::env::var(key).ok()
            });
            let status = if !provider.env.is_empty() {
                if env_ready { "ready" } else { "needs_keys" }
            } else if provider.post_setup == Some("cua_driver") {
                if hermes_tools::post_setup::cua_driver_installed(root, &|key| {
                    std::env::var(key).ok()
                }) {
                    "ready"
                } else {
                    "needs_setup"
                }
            } else if provider.post_setup.is_some() {
                if is_active { "ready" } else { "needs_setup" }
            } else {
                "ready"
            };
            providers.push(json!({
                "name": provider.name,
                "badge": provider.badge,
                "tag": provider.tag,
                "env_vars": env_vars,
                "post_setup": provider.post_setup,
                "requires_nous_auth": false,
                "managed_nous_feature": null,
                "is_active": is_active,
                "status": status,
            }));
        }
    }
    Ok(json!({
        "name": name,
        "has_category": category.is_some(),
        "providers": providers,
        "active_provider": active_provider,
    }))
}

/// `GET /api/tools/toolsets/{name}/config?profile=`.
pub(super) async fn get_toolset_config(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let scope = match resolve_target_scope(&state, &query, None) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let name_for_read = name.clone();
    let result =
        tokio::task::spawn_blocking(move || toolset_config_payload(&root, &name_for_read)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(response)) => response,
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read toolset config",
        ),
    }
}

/// `PUT /api/tools/toolsets/{name}/provider`.
pub(super) async fn select_toolset_provider(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolve_target_scope(&state, &query, Some(&payload)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    if !known_toolset(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown toolset: {name}"));
    }
    let Some(provider) = payload.get("provider").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "provider is required");
    };
    let capability = match payload.get("capability") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "capability must be a string"),
    };
    if let Some(capability) = capability.as_deref() {
        if name != "web" {
            return json_error(
                StatusCode::BAD_REQUEST,
                "capability selection is only supported for the web toolset",
            );
        }
        if !matches!(capability, "search" | "extract") {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Unknown capability: '{capability}' (expected 'search' or 'extract')"),
            );
        }
    }
    let Some(category) = hermes_tools::post_setup::category(&name) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown provider '{provider}' for toolset '{name}'"),
        );
    };
    let Some(row) = category.providers.iter().find(|row| row.name == provider) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown provider '{provider}' for toolset '{name}'"),
        );
    };
    let writes: Vec<(String, String)> = if let Some(capability) = capability.clone() {
        let Some(backend) = row
            .config
            .iter()
            .find(|(path, _)| *path == "web.backend")
            .map(|(_, expected)| (*expected).to_owned())
        else {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Provider '{provider}' has no web backend key"),
            );
        };
        vec![(format!("web.{capability}_backend"), backend)]
    } else {
        row.config
            .iter()
            .map(|(path, expected)| ((*path).to_owned(), (*expected).to_owned()))
            .collect()
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _guard = state_write_lock();
        let mut raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        for (path, value) in &writes {
            if hermes_config::managed::is_key_managed(path) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Cannot update '{path}': it is managed by your administrator ({}).",
                        hermes_config::managed::managed_source("config.yaml")
                    ),
                ));
            }
            raw = document::set_text(&raw, path, &Value::String(value.clone()), false)
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        }
        hermes_tools::profile_store::write_config(&root, &raw)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            let mut response = json!({"ok": true, "name": name, "provider": provider});
            if let Some(capability) = capability {
                response["capability"] = json!(capability);
            }
            Json(response).into_response()
        }
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save toolset provider",
        ),
    }
}

/// `PUT /api/tools/toolsets/{name}/env`.
pub(super) async fn save_toolset_env(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolve_target_scope(&state, &query, Some(&payload)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    if !known_toolset(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown toolset: {name}"));
    }
    let env = match payload.get("env") {
        Some(Value::Object(map)) => map.clone(),
        _ => return json_error(StatusCode::BAD_REQUEST, "env must be a mapping of strings"),
    };
    let mut values = Vec::with_capacity(env.len());
    for (key, value) in &env {
        let Some(text) = value.as_str() else {
            return json_error(StatusCode::BAD_REQUEST, "env values must be strings");
        };
        values.push((key.clone(), text.to_owned()));
    }
    let root = scope.root;
    let name_for_check = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let category = hermes_tools::post_setup::category(&name_for_check);
        let mut allowed: Vec<String> = category
            .map(|category| {
                category
                    .providers
                    .iter()
                    .flat_map(|provider| provider.env.iter().map(|prompt| prompt.key.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        allowed.sort();
        allowed.dedup();
        let mut unknown: Vec<String> = values
            .iter()
            .map(|(key, _)| key.clone())
            .filter(|key| !allowed.contains(key))
            .collect();
        unknown.sort();
        if !unknown.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown env var(s) for toolset {name_for_check}: {}",
                    unknown.join(", ")
                ),
            ));
        }
        let mut saved = Vec::new();
        let mut skipped = Vec::new();
        for (key, value) in &values {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                skipped.push(key.clone());
                continue;
            }
            env_file::set_env_value(&root, key, trimmed)
                .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
            saved.push(key.clone());
        }
        let mut is_set = serde_json::Map::new();
        for key in &allowed {
            is_set.insert(key.clone(), json!(env_is_set(&root, key)));
        }
        Ok(json!({
            "ok": true,
            "name": name_for_check,
            "saved": saved,
            "skipped": skipped,
            "is_set": Value::Object(is_set),
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save toolset env",
        ),
    }
}

fn no_models(name: &str) -> Value {
    json!({
        "name": name,
        "has_models": false,
        "models": [],
        "current": null,
        "default": null,
    })
}

fn model_catalog_section(name: &str) -> Option<&'static str> {
    match name {
        "image_gen" => Some("image_gen"),
        "video_gen" => Some("video_gen"),
        _ => None,
    }
}

/// Map a resolved provider picker row to the built-in catalog plugin id that backs it.
fn catalog_plugin_for_row(
    name: &str,
    row: &hermes_tools::post_setup::ProviderRow,
) -> Option<String> {
    let expected = match name {
        "image_gen" => "image_gen.provider",
        "video_gen" => "video_gen.provider",
        _ => return None,
    };
    row.config
        .iter()
        .find(|(path, _)| *path == expected)
        .map(|(_, value)| (*value).to_owned())
}

fn resolve_catalog_row(
    root: &std::path::Path,
    name: &str,
    requested_provider: Option<&str>,
) -> Option<(hermes_tools::post_setup::ProviderRow, String)> {
    let category = hermes_tools::post_setup::category(name)?;
    let row = match requested_provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(provider) => category
            .providers
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case(provider))
            .copied()?,
        None => category
            .providers
            .iter()
            .find(|row| hermes_tools::post_setup::provider_active(root, row))
            .copied()?,
    };
    let plugin = catalog_plugin_for_row(name, &row)?;
    Some((row, plugin))
}

fn config_section_string(root: &std::path::Path, section: &str, key: &str) -> Option<String> {
    let raw = read_config(root).ok()?;
    let config = document::parse_document(&raw).ok()?;
    document::get_path(&config, &format!("{section}.{key}"))
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn toolset_models_payload(
    root: &std::path::Path,
    name: &str,
    requested_provider: Option<&str>,
) -> Value {
    let Some(section) = model_catalog_section(name) else {
        return no_models(name);
    };
    let Some((row, plugin)) = resolve_catalog_row(root, name, requested_provider) else {
        return no_models(name);
    };
    let Some((models, default_model)) =
        hermes_tools::media_model_catalog::model_catalog(name, &plugin)
    else {
        return no_models(name);
    };
    let current = config_section_string(root, section, "model").filter(|current| {
        models
            .iter()
            .any(|row| row.get("id").and_then(Value::as_str) == Some(current.as_str()))
    });
    let current = current.or_else(|| {
        models
            .iter()
            .any(|row| row.get("id").and_then(Value::as_str) == Some(default_model.as_str()))
            .then(|| default_model.clone())
    });
    json!({
        "name": name,
        "has_models": !models.is_empty(),
        "provider": row.name,
        "plugin": plugin,
        "models": models,
        "current": current,
        "default": default_model,
    })
}

/// `GET /api/tools/toolsets/{name}/models?provider=&profile=`.
pub(super) async fn get_toolset_models(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let scope = match resolve_target_scope(&state, &query, None) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let requested_provider = query.get("provider").map(String::as_str);
    let name_for_task = name.clone();
    let provider_for_task = requested_provider.map(str::to_owned);
    let result = tokio::task::spawn_blocking(move || {
        toolset_models_payload(&root, &name_for_task, provider_for_task.as_deref())
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read toolset models",
        ),
    }
}

/// `PUT /api/tools/toolsets/{name}/model`.
pub(super) async fn select_toolset_model(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolve_target_scope(&state, &query, Some(&payload)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(section) = model_catalog_section(&name) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Toolset has no model catalog: {name}"),
        );
    };
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if model.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "model is required");
    }
    let requested_provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let root = scope.root;
    let name_for_task = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let Some((row, plugin)) =
            resolve_catalog_row(&root, &name_for_task, requested_provider.as_deref())
        else {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("No model-capable backend is active for {name_for_task}"),
            ));
        };
        let Some((models, _default)) =
            hermes_tools::media_model_catalog::model_catalog(&name_for_task, &plugin)
        else {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("No model-capable backend is active for {name_for_task}"),
            ));
        };
        if !models
            .iter()
            .any(|row| row.get("id").and_then(Value::as_str) == Some(model.as_str()))
        {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Unknown model '{model}' for backend '{plugin}'"),
            ));
        }
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let updated = document::set_text(
            &raw,
            &format!("{section}.model"),
            &Value::String(model.clone()),
            false,
        )
        .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        hermes_tools::profile_store::write_config(&root, &updated)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        Ok(json!({
            "ok": true,
            "name": name_for_task,
            "provider": row.name,
            "plugin": plugin,
            "model": model,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save toolset model",
        ),
    }
}

/// `POST /api/tools/toolsets/{name}/post-setup`.
pub(super) async fn run_toolset_post_setup(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match resolve_target_scope(&state, &query, Some(&payload)) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    if !known_toolset(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("Unknown toolset: {name}"));
    }
    let Some(key) = payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
    else {
        return json_error(StatusCode::BAD_REQUEST, "key is required");
    };
    if !hermes_tools::post_setup::is_valid_post_setup_key(&key) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Unknown post-setup key: {key}"),
        );
    }
    let root = scope.root;
    let key_for_run = key.clone();
    state.dashboard.actions().begin("tools-post-setup");
    let result = tokio::task::spawn_blocking(move || {
        let lookup = |name: &str| std::env::var(name).ok();
        let mut out = Vec::new();
        let mut ctx = hermes_tools::post_setup::PostSetupContext {
            profile: &root,
            env: &lookup,
            out: &mut out,
        };
        let outcome = hermes_tools::post_setup::run_post_setup(&mut ctx, &key_for_run);
        (outcome, out)
    })
    .await;
    match result {
        Ok((outcome, output)) => {
            let text = String::from_utf8_lossy(&output).into_owned();
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            let (label, exit_code) = match outcome {
                Ok(hermes_tools::post_setup::PostSetupOutcome::Ready) => ("ready", 0),
                Ok(hermes_tools::post_setup::PostSetupOutcome::NeedsSetup) => ("needs_setup", 0),
                Ok(hermes_tools::post_setup::PostSetupOutcome::Unavailable) => ("unavailable", 0),
                Err(_) => ("error", 1),
            };
            state
                .dashboard
                .actions()
                .finish("tools-post-setup", exit_code, &lines);
            if exit_code != 0 {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("Unknown post-setup key: {key}"),
                );
            }
            Json(json!({
                "ok": true,
                "name": "tools-post-setup",
                "pid": null,
                "key": key,
                "outcome": label,
                "output": lines,
            }))
            .into_response()
        }
        Err(_) => {
            state.dashboard.actions().finish(
                "tools-post-setup",
                1,
                &["post-setup failed".to_owned()],
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to run post-setup",
            )
        }
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/api/tools/toolsets/{name}/config", get(get_toolset_config))
        .route("/api/tools/toolsets/{name}/models", get(get_toolset_models))
        .route(
            "/api/tools/toolsets/{name}/model",
            put(select_toolset_model),
        )
        .route(
            "/api/tools/toolsets/{name}/provider",
            put(select_toolset_provider),
        )
        .route("/api/tools/toolsets/{name}/env", put(save_toolset_env))
        .route(
            "/api/tools/toolsets/{name}/post-setup",
            post(run_toolset_post_setup),
        )
}
