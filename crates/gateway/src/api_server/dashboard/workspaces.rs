//! Dashboard chat workspace picker (`GET /api/chat/workspaces`) and `?cwd=` validation.
//!
//! Bounded port of upstream `hermes_cli/web_routers/chat_workspaces.py`: lists the profile's
//! projects and cached discovered repositories for the chat picker and validates a picked
//! directory for a fresh `/api/pty` chat, failing closed (400) for a missing path instead of
//! silently falling back to the listener's launch directory. Disk repo scanning and
//! session-derived repo roots remain gaps (the cached `discovered_repos` rows are returned).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::{json_error, scope};

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn expand_user(raw: &str) -> String {
    let Some(home) = home_dir() else {
        return raw.to_owned();
    };
    if raw == "~" {
        return home.to_string_lossy().into_owned();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest).to_string_lossy().into_owned();
    }
    raw.to_owned()
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Validate and absolutize a `?cwd=` workspace pick. Empty/unset means no override.
pub(super) fn resolve_chat_cwd(raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let text = raw.unwrap_or("").trim();
    if text.is_empty() {
        return Ok(None);
    }
    let expanded = expand_user(text);
    let path = PathBuf::from(&expanded);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    };
    let normalized = normalize_absolute(&absolute);
    if normalized.is_dir() {
        Ok(Some(normalized))
    } else {
        Err(format!("Working directory does not exist: {text}"))
    }
}

fn scan_enabled(root: &Path) -> bool {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let document = hermes_config::document::parse_document(&raw)
        .unwrap_or_else(|_| Value::Object(Default::default()));
    document
        .get("desktop")
        .and_then(|desktop| desktop.get("repo_scan_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(super) fn workspaces_payload(root: &Path, scan: bool) -> Result<Value, String> {
    let mut listing = hermes_tools::desktop_project::dashboard_workspace_listing(root)?;
    let _ = scan; // Disk scanning is not ported; only cached discovered repos are returned.
    let default_cwd = std::env::current_dir()
        .or_else(|_| Ok::<PathBuf, std::io::Error>(root.to_path_buf()))
        .unwrap_or_else(|_| root.to_path_buf());
    let home = home_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(object) = listing.as_object_mut() {
        object.insert(
            "default_cwd".to_owned(),
            json!(default_cwd.to_string_lossy().into_owned()),
        );
        object.insert("home".to_owned(), json!(home));
        object.insert("scan_enabled".to_owned(), json!(scan_enabled(root)));
    }
    Ok(listing)
}

/// `GET /api/chat/workspaces` — projects, cached repos, default cwd and host home.
pub(super) async fn get_chat_workspaces(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let requested = query.get("profile").map(String::as_str);
    let profile = match scope::resolve_requested(&state, requested, true) {
        Ok(profile) => profile,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let scan = matches!(
        query.get("scan").map(String::as_str),
        Some("1" | "true" | "yes" | "on")
    );
    let root = profile.root;
    let result = tokio::task::spawn_blocking(move || workspaces_payload(&root, scan)).await;
    match result {
        Ok(Ok(payload)) => Json(payload).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to list workspaces: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list workspaces",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_chat_cwd_fails_closed_for_dead_paths_and_accepts_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_chat_cwd(None).unwrap(), None);
        assert_eq!(resolve_chat_cwd(Some("   ")).unwrap(), None);
        let error = resolve_chat_cwd(Some(&dir.path().join("gone").to_string_lossy())).unwrap_err();
        assert!(error.contains("Working directory does not exist"));
        let picked = resolve_chat_cwd(Some(&dir.path().to_string_lossy()))
            .unwrap()
            .unwrap();
        assert!(picked.is_dir());
        assert!(picked.is_absolute());
    }

    #[test]
    fn workspaces_payload_lists_projects_and_cached_repos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        std::fs::create_dir_all(&root).unwrap();
        let project_dir = dir.path().join("proj");
        let repo_dir = dir.path().join("scanned");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        let tool = hermes_tools::desktop_project::DesktopProjectTool::new(&root);
        let created = tool.invoke(&json!({
            "action": "create",
            "name": "Demo",
            "path": project_dir.to_string_lossy(),
        }));
        assert!(created.contains("\"success\":true"), "{created}");
        let connection = rusqlite::Connection::open(root.join("projects.db")).unwrap();
        connection
            .execute(
                "INSERT INTO discovered_repos (root, label, last_seen) VALUES (?1, ?2, 1)",
                rusqlite::params![repo_dir.to_string_lossy().to_string(), "scanned"],
            )
            .unwrap();
        drop(connection);

        let payload = workspaces_payload(&root, false).unwrap();
        assert_eq!(payload["projects"][0]["name"], "Demo");
        assert_eq!(
            payload["projects"][0]["folders"][0]["path"],
            json!(project_dir.to_string_lossy())
        );
        assert_eq!(
            payload["repos"][0]["root"],
            json!(repo_dir.to_string_lossy())
        );
        let default_cwd = PathBuf::from(payload["default_cwd"].as_str().unwrap());
        assert!(default_cwd.is_dir());
        assert_eq!(
            payload["home"],
            json!(
                std::env::var("HOME")
                    .or_else(|_| std::env::var("USERPROFILE"))
                    .unwrap_or_default()
            )
        );
        assert_eq!(payload["scan_enabled"], json!(true));
    }

    #[test]
    fn workspaces_payload_handles_missing_store() {
        let dir = tempfile::tempdir().unwrap();
        let payload = workspaces_payload(dir.path(), true).unwrap();
        assert_eq!(payload["projects"], json!([]));
        assert_eq!(payload["repos"], json!([]));
    }
}
