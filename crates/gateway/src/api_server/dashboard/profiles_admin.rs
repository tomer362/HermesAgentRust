//! Dashboard profile administration routes.
//!
//! Bounded port of upstream `hermes_cli/web_routers/profiles.py` profile management using the
//! existing `hermes_config::profiles` / `profile_create` / `profile_remove` APIs:
//!
//! * `GET /api/profiles` — profile rows (model/provider, env presence, skill count, metadata);
//! * `POST /api/profiles` — fresh create or `--clone` / `--clone-all` from a source profile;
//! * `GET/POST /api/profiles/active` — sticky active profile read/switch (does not retarget the
//!   running listener);
//! * `DELETE /api/profiles/{name}` — simulated preview (`?dry_run=1` / `{"dry_run":true}`) vs
//!   destructive delete guarded against `default` and the profile currently served by this
//!   dashboard.
//!
//! Import/export, rename, SOUL/description/model editing and live multiplexer hot-serving remain
//! explicit gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, state_write_lock};
use hermes_config::document;
use hermes_config::profile_create::CreateOptions;
use hermes_config::profile_meta::read_meta;
use hermes_config::profile_remove::{gateway_running, stop_gateway};
use hermes_config::profiles::{Profiles, normalize_name};

fn state_root(profile_root: &Path) -> PathBuf {
    let Some(parent) = profile_root.parent() else {
        return profile_root.to_path_buf();
    };
    if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        parent
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    } else if profile_root.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        profile_root.to_path_buf()
    } else {
        profile_root.to_path_buf()
    }
}

fn current_profile(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .or_else(|| super::super::selected_profile_name(&state.profile_root))
        .unwrap_or_else(|| "default".to_owned())
}

fn read_model(dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(source) = hermes_config::profile_config::read_config(dir) else {
        return (None, None);
    };
    let Ok(config) = document::parse_document(&source) else {
        return (None, None);
    };
    let field = |key: &str| {
        config
            .get("model")
            .and_then(|model| model.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    match config.get("model") {
        Some(Value::String(model)) if !model.trim().is_empty() => {
            (Some(model.trim().to_owned()), None)
        }
        Some(Value::Object(_)) => (
            field("default").or_else(|| field("model")),
            field("provider"),
        ),
        _ => (None, None),
    }
}

fn count_skills(dir: &Path, depth: usize) -> usize {
    if depth > 16 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            count += count_skills(&entry.path(), depth + 1);
        } else if file_type.is_file() && entry.file_name() == std::ffi::OsStr::new("SKILL.md") {
            count += 1;
        }
    }
    count
}

fn profile_row(profiles: &Profiles, name: &str, active: &str) -> Option<Value> {
    let dir = profiles.show_details(name).ok()?.path;
    let meta = read_meta(&dir);
    let (model, provider) = read_model(&dir);
    let has_env = std::fs::symlink_metadata(dir.join(".env"))
        .is_ok_and(|metadata| metadata.file_type().is_file());
    Some(json!({
        "name": name,
        "path": dir.display().to_string(),
        "is_default": name == "default",
        "model": model,
        "provider": provider,
        "has_env": has_env,
        "skill_count": count_skills(&dir.join("skills"), 0),
        "gateway_running": gateway_running(&dir),
        "description": meta.description,
        "description_auto": meta.description_auto,
        "display_name": meta.display_name,
        "active": name == active,
    }))
}

/// `GET /api/profiles`.
pub(super) async fn list_profiles(State(state): State<GatewayState>) -> Response {
    let root = state_root(&state.profile_root);
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let profiles = Profiles::at(root).map_err(|error| format!("{error:#}"))?;
        let listed = profiles.list(None).map_err(|error| format!("{error:#}"))?;
        let active = profiles
            .active_name()
            .unwrap_or_else(|_| "default".to_owned());
        Ok(listed
            .into_iter()
            .filter_map(|(name, _)| profile_row(&profiles, &name, &active))
            .collect())
    })
    .await;
    match result {
        Ok(Ok(rows)) => Json(json!({"profiles": rows})).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to list profiles: {message}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to list profiles"),
    }
}

fn parse_object(body: &[u8]) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `POST /api/profiles`.
pub(super) async fn create_profile(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let name = match normalize_name(raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    if name == "default" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Cannot create a profile named 'default' — it is the built-in profile.",
        );
    }
    let explicit_source = object
        .get("clone_from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(str::to_owned);
    let clone_all = object
        .get("clone_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_from_default = object
        .get("clone_from_default")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_skills = object
        .get("no_skills")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dry_run = object
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || query
            .get("dry_run")
            .or_else(|| query.get("simulate"))
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    let source_name = if let Some(source) = explicit_source {
        Some(source)
    } else if clone_all || clone_from_default {
        Some("default".to_owned())
    } else {
        None
    };
    if no_skills && source_name.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "--no-skills is mutually exclusive with --clone / --clone-from / --clone-all (cloning explicitly copies skills from the source profile).",
        );
    }
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let source_for_write = source_name.clone();
    let description_for_write = description.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let source = match source_for_write.as_deref() {
            Some(source) => {
                let details = profiles.show_details(source).map_err(|error| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("Source profile does not exist: {error:#}"),
                    )
                })?;
                if !details.path.is_dir() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Source profile does not exist at {}",
                            details.path.display()
                        ),
                    ));
                }
                Some(details.path)
            }
            None => None,
        };
        let target = if name_for_write == "default" {
            profiles.state_root().to_path_buf()
        } else {
            profiles.state_root().join("profiles").join(&name_for_write)
        };
        if dry_run {
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("A profile named '{name_for_write}' already exists."),
                ));
            }
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "name": name_for_write,
                "path": target.display().to_string(),
                "clone_from": source_name,
                "clone_all": source.is_some() && clone_all,
                "no_skills": no_skills,
            }));
        }
        let _guard = state_write_lock();
        let options = CreateOptions {
            clone_from: source,
            clone_all,
            no_skills,
            description: description_for_write,
        };
        let path = profiles
            .create_with(&name_for_write, &options)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        Ok(json!({
            "ok": true,
            "name": name_for_write,
            "path": path.display().to_string(),
            "clone_from": source_name,
            "clone_all": clone_all,
            "no_skills": no_skills,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create profile",
        ),
    }
}

fn profiles_for_state_root(profile_root: &Path) -> Result<Profiles, (StatusCode, String)> {
    Profiles::at(state_root(profile_root))
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))
}

/// `GET /api/profiles/active`.
pub(super) async fn get_active_profile(State(state): State<GatewayState>) -> Response {
    let root = state_root(&state.profile_root);
    let current = current_profile(&state);
    let result = tokio::task::spawn_blocking(move || -> String {
        Profiles::at(root)
            .ok()
            .and_then(|profiles| profiles.active_name().ok())
            .unwrap_or_else(|| "default".to_owned())
    })
    .await;
    match result {
        Ok(active) => Json(json!({"active": active, "current": current})).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read active profile",
        ),
    }
}

/// `POST /api/profiles/active`.
pub(super) async fn set_active_profile(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let name = match normalize_name(raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let _guard = state_write_lock();
        profiles.set_active(&name_for_write).map_err(|error| {
            let message = format!("{error:#}");
            if message.contains("unavailable") || message.contains("does not exist") {
                (
                    StatusCode::NOT_FOUND,
                    format!("Profile '{name_for_write}' does not exist."),
                )
            } else {
                (StatusCode::BAD_REQUEST, message)
            }
        })
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "active": name})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to switch active profile",
        ),
    }
}

/// `DELETE /api/profiles/{name}`.
pub(super) async fn delete_profile(
    State(state): State<GatewayState>,
    AxumPath(raw_name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let name = match normalize_name(&raw_name) {
        Ok(name) => name,
        Err(error) => return json_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    if name == "default" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Cannot delete the default profile.",
        );
    }
    let current = current_profile(&state);
    if name == current.to_ascii_lowercase() {
        return json_error(
            StatusCode::CONFLICT,
            format!("Cannot delete profile '{name}': this dashboard is serving it."),
        );
    }
    let body_dry_run = parse_object(&body)
        .and_then(|object| object.get("dry_run").and_then(Value::as_bool))
        .unwrap_or(false);
    let dry_run = body_dry_run
        || query
            .get("dry_run")
            .or_else(|| query.get("simulate"))
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    let root = state.profile_root.clone();
    let name_for_delete = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let profiles = profiles_for_state_root(&root)?;
        let (canon, dir) = profiles.delete_target(&name_for_delete).map_err(|error| {
            let message = format!("{error:#}");
            let status =
                if message.contains("No profile named") || message.contains("does not exist") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                };
            (status, message)
        })?;
        let running = gateway_running(&dir);
        if dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "name": canon,
                "path": dir.display().to_string(),
                "gateway_running": running,
                "would_delete": true,
            }));
        }
        let _guard = state_write_lock();
        let stopped = if running {
            Some(format!("{:?}", stop_gateway(&dir)))
        } else {
            None
        };
        let retargeted = profiles.retarget_active(&canon, "default");
        profiles
            .remove_dir(&dir)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        Ok(json!({
            "ok": true,
            "name": canon,
            "path": dir.display().to_string(),
            "deleted": true,
            "retargeted_active": retargeted,
            "gateway_stopped": stopped,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete profile",
        ),
    }
}
