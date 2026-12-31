//! Remaining bounded profile detail routes for the dashboard surface:
//! `GET /api/profiles/{name}/setup-command`, `PUT /api/profiles/{name}/model` and a bounded
//! `POST /api/profiles/{name}/describe-auto` (automatic LLM description generation is not
//! available in this build and reports `{ok: false, reason}` like an upstream generation failure).
//!
//! Ports the corresponding handlers in upstream `hermes_cli/web_routers/profiles.py`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{audit, json_error, scope, state_write_lock};
use hermes_config::profile_meta::{MetaUpdate, read_meta, write_meta};
use hermes_config::profile_provision;
use hermes_config::profiles::Profiles;

/// Result of an open-terminal launcher attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum ProfileTerminalOutcome {
    #[allow(dead_code)]
    Started(Option<u32>),
    Unsupported(String),
    #[allow(dead_code)]
    Failed(String),
}

/// Injectable launcher seam for `POST /api/profiles/{name}/open-terminal`.
pub(in crate::api_server::dashboard) trait ProfileTerminalLauncher:
    Send + Sync
{
    fn open(&self, profile_name: &str, command: &str) -> ProfileTerminalOutcome;
}

pub(in crate::api_server::dashboard) struct UnavailableProfileTerminalLauncher;

impl ProfileTerminalLauncher for UnavailableProfileTerminalLauncher {
    fn open(&self, _profile_name: &str, _command: &str) -> ProfileTerminalOutcome {
        ProfileTerminalOutcome::Unsupported(
            "Opening a terminal from the dashboard is not available in this build.".to_owned(),
        )
    }
}

pub(in crate::api_server::dashboard) fn default_profile_terminal_launcher()
-> std::sync::Arc<dyn ProfileTerminalLauncher> {
    std::sync::Arc::new(UnavailableProfileTerminalLauncher)
}

/// Outcome of an automatic profile-description generation attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum ProfileDescribeOutcome {
    #[allow(dead_code)]
    Described(String),
    Failed(String),
}

/// Injectable profile description generator seam for `POST /api/profiles/{name}/describe-auto`.
/// The default build has no auxiliary LLM client and fails with the bounded message below;
/// hosts/tests can inject a deterministic describer.
pub(in crate::api_server::dashboard) trait ProfileDescriber:
    Send + Sync
{
    fn describe(
        &self,
        profile_name: &str,
        profile_dir: &std::path::Path,
        overwrite: bool,
    ) -> ProfileDescribeOutcome;
}

pub(in crate::api_server::dashboard) struct UnavailableProfileDescriber;

impl ProfileDescriber for UnavailableProfileDescriber {
    fn describe(
        &self,
        _profile_name: &str,
        _profile_dir: &std::path::Path,
        _overwrite: bool,
    ) -> ProfileDescribeOutcome {
        ProfileDescribeOutcome::Failed(
            "Automatic profile description generation requires an auxiliary LLM round trip, which is not available in this dashboard build."
                .to_owned(),
        )
    }
}

pub(in crate::api_server::dashboard) fn default_profile_describer()
-> std::sync::Arc<dyn ProfileDescriber> {
    std::sync::Arc::new(UnavailableProfileDescriber)
}

fn state_root(profile_root: &std::path::Path) -> std::path::PathBuf {
    scope::state_root(profile_root)
}

fn resolve_profile(
    state: &GatewayState,
    raw_name: &str,
) -> Result<(String, std::path::PathBuf), Response> {
    let profiles = Profiles::at(state_root(&state.profile_root))
        .map_err(|error| json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
    let name = hermes_config::profiles::normalize_name(raw_name)
        .map_err(|error| json_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    let dir = profiles.meta_dir(&name).map_err(|_| {
        json_error(
            StatusCode::NOT_FOUND,
            format!("Profile '{name}' does not exist."),
        )
    })?;
    Ok((name, dir))
}

fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| match value {
            Value::Object(object) => Some(object),
            _ => None,
        })
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"))
}

/// `GET /api/profiles/{name}/setup-command`.
pub(super) async fn get_profile_setup_command(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
) -> Response {
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let profiles = Profiles::at(state_root(&root))
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let name = hermes_config::profiles::normalize_name(&raw_name)
            .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
        profiles.meta_dir(&name).map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                format!("Profile '{name}' does not exist."),
            )
        })?;
        let command = if name == "default" {
            "hermes setup".to_owned()
        } else {
            format!("{name} setup")
        };
        Ok::<Value, (StatusCode, String)>(json!({"command": command}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resolve profile setup command",
        ),
    }
}

fn provider_known_for_profile(profile_dir: &std::path::Path, provider: &str) -> bool {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "auto" | "custom" | "local" | "moa"
    ) {
        return true;
    }
    let normalized = hermes_providers::catalog::normalize_provider(trimmed);
    if hermes_providers::registry::profile(trimmed).is_some()
        || hermes_providers::registry::route_profile(trimmed).is_some()
        || hermes_providers::registry::profile(&normalized).is_some()
        || hermes_providers::registry::route_profile(&normalized).is_some()
        || hermes_providers::registry::is_known_auth_provider(trimmed)
    {
        return true;
    }
    let builtin = hermes_providers::registry::is_builtin_name(
        &hermes_config::providers::normalize_name(trimmed),
    );
    let Ok(raw) = hermes_config::profile_config::read_config(profile_dir) else {
        return false;
    };
    let Ok(config) = hermes_config::model::ModelConfig::parse(&raw) else {
        return false;
    };
    config.custom_providers.find(trimmed, builtin).is_some()
}

/// `PUT /api/profiles/{name}/model`.
pub(super) async fn update_profile_model(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let object = match parse_object(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if provider.is_empty() || model.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "provider and model are required");
    }
    let (name, dir) = match resolve_profile(&state, &raw_name) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let provider_for_write = provider.clone();
    let model_for_write = model.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        if !provider_known_for_profile(&dir, &provider_for_write) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Unknown provider '{provider_for_write}'."),
            ));
        }
        let _guard = state_write_lock();
        profile_provision::write_profile_model(&dir, &provider_for_write, &model_for_write)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))
    })
    .await;
    match result {
        Ok(Ok(())) => {
            super::audit::log(
                &state.profile_root,
                "profile_model_update",
                &[
                    ("profile", json!(name)),
                    ("provider", json!(provider)),
                    ("model", json!(model)),
                ],
            );
            Json(json!({
                "ok": true,
                "provider": provider,
                "model": model,
            }))
            .into_response()
        }
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update profile model",
        ),
    }
}

/// `POST /api/profiles/{name}/describe-auto`.
///
/// Resolution answers the upstream 400/404. A user-authored (non-auto) description is preserved
/// unless `overwrite` is true; a successful describer outcome persists `description` +
/// `description_auto: true` through the comment-preserving profile meta writer, while failures
/// answer `ok: false` with a reason and leave existing metadata untouched.
pub(super) async fn describe_profile_auto(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let object = match parse_object(&body) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let overwrite = match object.get("overwrite") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "overwrite must be a boolean"),
    };
    let (name, dir) = match resolve_profile(&state, &raw_name) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let describer = state.dashboard.profile_describer();
    let name_for_task = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Value {
        let existing = read_meta(&dir);
        if !existing.description.is_empty() && !existing.description_auto && !overwrite {
            return json!({
                "ok": false,
                "reason": "profile already has a user-authored description (use --overwrite to replace)",
                "description": "",
                "description_auto": false,
            });
        }
        match describer.describe(&name_for_task, &dir, overwrite) {
            ProfileDescribeOutcome::Described(raw) => {
                let description: String = raw.trim().chars().take(280).collect();
                if description.is_empty() {
                    return json!({
                        "ok": false,
                        "reason": "LLM returned an empty response",
                        "description": "",
                        "description_auto": false,
                    });
                }
                let _guard = state_write_lock();
                if let Err(error) = write_meta(
                    &dir,
                    &MetaUpdate {
                        description: Some(&description),
                        description_auto: Some(true),
                        ..MetaUpdate::default()
                    },
                ) {
                    return json!({
                        "ok": false,
                        "reason": format!("failed to write profile.yaml: {error:#}"),
                        "description": "",
                        "description_auto": false,
                    });
                }
                json!({
                    "ok": true,
                    "reason": "described",
                    "description": description,
                    "description_auto": true,
                })
            }
            ProfileDescribeOutcome::Failed(reason) => json!({
                "ok": false,
                "reason": reason,
                "description": "",
                "description_auto": false,
            }),
        }
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to describe profile",
        ),
    }
}

/// `POST /api/profiles/{name}/open-terminal`.
pub(super) async fn open_profile_terminal(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
) -> Response {
    let (name, _dir) = match resolve_profile(&state, &raw_name) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let command = if name == "default" {
        "hermes setup".to_owned()
    } else {
        format!("{name} setup")
    };
    let outcome = state
        .dashboard
        .profile_terminal_launcher()
        .open(&name, &command);
    match outcome {
        ProfileTerminalOutcome::Started(pid) => {
            audit::log(
                &state.profile_root,
                "profile_open_terminal",
                &[
                    ("profile", json!(name)),
                    ("command", json!(command)),
                    ("pid", json!(pid)),
                ],
            );
            Json(json!({"ok": true, "command": command})).into_response()
        }
        ProfileTerminalOutcome::Unsupported(message) => {
            json_error(StatusCode::NOT_IMPLEMENTED, message)
        }
        ProfileTerminalOutcome::Failed(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to open terminal: {error}"),
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route(
            "/api/profiles/{name}/setup-command",
            get(get_profile_setup_command),
        )
        .route(
            "/api/profiles/{name}/open-terminal",
            post(open_profile_terminal),
        )
        .route("/api/profiles/{name}/model", put(update_profile_model))
        .route(
            "/api/profiles/{name}/describe-auto",
            post(describe_profile_auto),
        )
}
