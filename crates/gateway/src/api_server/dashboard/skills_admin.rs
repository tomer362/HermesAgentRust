//! Dashboard skills administration routes.
//!
//! Bounded port of upstream `hermes_cli/web_routers/skills.py` CRUD plus the CLI trust/tap
//! management surfaces:
//!
//! * `GET /api/skills` (catalog in `mod.rs`) and `GET /api/skills/content`;
//! * `POST /api/skills`, `PUT /api/skills/content`, `DELETE /api/skills/{name}` through the
//!   existing `skill_manage` writer/guard seam (authenticated dashboard writes bypass only the
//!   interactive write-approval staging gate);
//! * `PUT /api/skills/toggle` for global or platform-scoped disable lists;
//! * `GET/PUT/DELETE /api/skills/trust` for `skills.trusted_project_dirs`;
//! * `GET/POST/DELETE /api/skills/taps` for `skills/.hub/taps.json`.

use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, query_value, state_write_lock};
use hermes_tools::skill_manage::SkillManage;
use hermes_tools::skills_admin as admin;
use hermes_tools::skills_list::dashboard_skill_content;

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn non_empty_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    string_field(object, key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn apply_skill_write(root: PathBuf, payload: Value) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        SkillManage::apply_user(&root, &payload)
    })
    .await;
    let raw = match result {
        Ok(raw) => raw,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to update skill");
        }
    };
    let value: Value =
        serde_json::from_str(&raw).unwrap_or_else(|_| json!({"success": false, "error": raw}));
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return Json(value).into_response();
    }
    let message = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("Failed to update skill");
    let status = if message.to_ascii_lowercase().contains("not found") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    json_error(status, message)
}

/// `GET /api/skills/content?name=...`.
pub(super) async fn get_skill_content(State(state): State<GatewayState>, uri: Uri) -> Response {
    let Some(name) = query_value(uri.query(), "name").filter(|name| !name.trim().is_empty()) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'name'",
        );
    };
    let root = state.profile_root.clone();
    let name_for_read = name.clone();
    let result =
        tokio::task::spawn_blocking(move || dashboard_skill_content(&root, &name_for_read)).await;
    match result {
        Ok(Ok(Some(content))) => Json(json!({
            "name": content.name,
            "content": content.content,
            "path": content.path,
        }))
        .into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, format!("Skill '{name}' not found.")),
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read skill: {error:#}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read skill"),
    }
}

/// `POST /api/skills`.
pub(super) async fn create_skill(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(name) = non_empty_field(&object, "name") else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let Some(content) =
        string_field(&object, "content").filter(|content| !content.trim().is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "content is required");
    };
    let mut payload = json!({
        "action": "create",
        "name": name,
        "content": content,
    });
    if let Some(category) = non_empty_field(&object, "category") {
        payload["category"] = json!(category);
    }
    apply_skill_write(state.profile_root.clone(), payload).await
}

/// `PUT /api/skills/content`.
pub(super) async fn update_skill_content(
    State(state): State<GatewayState>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(name) = non_empty_field(&object, "name") else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let Some(content) =
        string_field(&object, "content").filter(|content| !content.trim().is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "content is required");
    };
    let payload = json!({
        "action": "edit",
        "name": name,
        "content": content,
    });
    apply_skill_write(state.profile_root.clone(), payload).await
}

async fn delete_skill_named(state: GatewayState, name: String) -> Response {
    if name.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    }
    let payload = json!({"action": "delete", "name": name});
    apply_skill_write(state.profile_root.clone(), payload).await
}

/// `DELETE /api/skills/{name}`.
pub(super) async fn delete_skill(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    delete_skill_named(state, name).await
}

/// `DELETE /api/skills?name=...`.
pub(super) async fn delete_skill_query(State(state): State<GatewayState>, uri: Uri) -> Response {
    let Some(name) = query_value(uri.query(), "name").filter(|name| !name.trim().is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    delete_skill_named(state, name).await
}

/// `PUT /api/skills/lock` (`{"name": "...", "locked": true|false}`).
///
/// Locks are keyed by the skill's directory name (`skills/.usage.json`), matching the write
/// guards in `skill_lock`; the row's load name resolves to that directory through the catalog.
pub(super) async fn lock_skill(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(name) = non_empty_field(&object, "name") else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let Some(locked) = object.get("locked").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'locked' field",
        );
    };
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        let rows = hermes_tools::skills_list::catalog_for_dashboard(&root)
            .map_err(|error| format!("{error:#}"))?;
        let row = rows
            .into_iter()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(name_for_write.as_str()));
        let Some(row) = row else {
            return Ok(None);
        };
        let path = row
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        if path.is_empty() {
            return Err("Could not resolve skill directory".to_owned());
        }
        let _guard = state_write_lock();
        if hermes_tools::skill_usage::set_locked(&root, &path, locked) {
            Ok(Some(path))
        } else {
            let verb = if locked { "lock" } else { "unlock" };
            Err(format!(
                "Could not {verb} skill: skills/.usage.json is damaged or not writable."
            ))
        }
    })
    .await;
    match result {
        Ok(Ok(Some(_))) => {
            Json(json!({"ok": true, "name": name, "locked": locked})).into_response()
        }
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, format!("Skill '{name}' not found.")),
        Ok(Err(message)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update skill lock",
        ),
    }
}

/// `PUT /api/skills/toggle`.
pub(super) async fn toggle_skill(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(name) = non_empty_field(&object, "name") else {
        return json_error(StatusCode::BAD_REQUEST, "name is required");
    };
    let Some(enabled) = object.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a boolean 'enabled' field",
        );
    };
    let platform = non_empty_field(&object, "platform");
    let root = state.profile_root.clone();
    let name_for_write = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _guard = state_write_lock();
        admin::set_skill_enabled(&root, &name_for_write, enabled, platform.as_deref())
            .map(|_| ())
            .map_err(|error| format!("{error:#}"))
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "name": name, "enabled": enabled})).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update skill state",
        ),
    }
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        if path == "~" {
            return PathBuf::from(home);
        }
        if let Some(rest) = path.strip_prefix("~/") {
            return Path::new(&home).join(rest);
        }
    }
    PathBuf::from(path)
}

fn resolve_project_dir(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path is required".to_owned());
    }
    let expanded = expand_home(raw);
    let resolved = std::fs::canonicalize(&expanded).unwrap_or(expanded);
    if !resolved.is_dir() {
        return Err(format!("Not a directory: {}", resolved.display()));
    }
    Ok(resolved)
}

/// `GET /api/skills/trust`.
pub(super) async fn get_trusted_dirs(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    match tokio::task::spawn_blocking(move || admin::trusted_project_dirs(&root)).await {
        Ok(Ok(dirs)) => Json(json!({"trusted_project_dirs": dirs})).into_response(),
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read trusted project dirs: {error:#}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read trusted project dirs",
        ),
    }
}

async fn set_trust(state: GatewayState, raw_path: String, trusted: bool) -> Response {
    let resolved = match resolve_project_dir(&raw_path) {
        Ok(path) => path,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let root = state.profile_root.clone();
    let path_for_write = resolved.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        let _guard = state_write_lock();
        if trusted {
            admin::trust_project_dir(&root, &path_for_write)
                .map_err(|error| format!("{error:#}"))?;
        } else {
            admin::untrust_project_dir(&root, &path_for_write)
                .map_err(|error| format!("{error:#}"))?;
        }
        admin::trusted_project_dirs(&root).map_err(|error| format!("{error:#}"))
    })
    .await;
    match result {
        Ok(Ok(dirs)) => Json(json!({
            "ok": true,
            "path": resolved.display().to_string(),
            "trusted": trusted,
            "trusted_project_dirs": dirs,
        }))
        .into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update trusted project dirs",
        ),
    }
}

/// `PUT /api/skills/trust` (`{"path": "...", "trusted": true|false}`).
pub(super) async fn put_trust(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(path) = non_empty_field(&object, "path") else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    let trusted = object
        .get("trusted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    set_trust(state, path, trusted).await
}

/// `DELETE /api/skills/trust` (`{"path": "..."}` or `?path=...`).
pub(super) async fn delete_trust(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let path = if body.is_empty() {
        query_value(uri.query(), "path")
    } else {
        parse_object(&body).and_then(|object| non_empty_field(&object, "path"))
    };
    let Some(path) = path.filter(|path| !path.trim().is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    };
    set_trust(state, path, false).await
}

/// `GET /api/skills/taps`.
pub(super) async fn list_taps(State(state): State<GatewayState>) -> Response {
    let root = state.profile_root.clone();
    match tokio::task::spawn_blocking(move || admin::list_taps(&root)).await {
        Ok(Ok(taps)) => Json(json!({"taps": taps})).into_response(),
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read taps: {error:#}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read taps"),
    }
}

/// `POST /api/skills/taps`.
pub(super) async fn add_tap(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(repo) = non_empty_field(&object, "repo") else {
        return json_error(StatusCode::BAD_REQUEST, "repo is required");
    };
    let path = non_empty_field(&object, "path");
    let root = state.profile_root.clone();
    let repo_for_write = repo.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<(bool, Vec<admin::SkillTap>), String> {
            let _guard = state_write_lock();
            let added = admin::add_tap(&root, &repo_for_write, path.as_deref())
                .map_err(|error| format!("{error:#}"))?;
            let taps = admin::list_taps(&root).map_err(|error| format!("{error:#}"))?;
            Ok((added, taps))
        })
        .await;
    match result {
        Ok(Ok((added, taps))) => Json(json!({
            "ok": true,
            "repo": repo,
            "added": added,
            "taps": taps,
        }))
        .into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to add tap"),
    }
}

/// `DELETE /api/skills/taps` (`{"repo": "..."}` or `?repo=...`).
pub(super) async fn remove_tap(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let repo = if body.is_empty() {
        query_value(uri.query(), "repo")
    } else {
        parse_object(&body).and_then(|object| non_empty_field(&object, "repo"))
    };
    let Some(repo) = repo.filter(|repo| !repo.trim().is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "repo is required");
    };
    let root = state.profile_root.clone();
    let repo_for_write = repo.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<(bool, Vec<admin::SkillTap>), String> {
            let _guard = state_write_lock();
            let removed =
                admin::remove_tap(&root, &repo_for_write).map_err(|error| format!("{error:#}"))?;
            let taps = admin::list_taps(&root).map_err(|error| format!("{error:#}"))?;
            Ok((removed, taps))
        })
        .await;
    match result {
        Ok(Ok((true, taps))) => Json(json!({
            "ok": true,
            "repo": repo,
            "removed": true,
            "taps": taps,
        }))
        .into_response(),
        Ok(Ok((false, _))) => json_error(StatusCode::NOT_FOUND, format!("Tap not found: {repo}")),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to remove tap"),
    }
}
