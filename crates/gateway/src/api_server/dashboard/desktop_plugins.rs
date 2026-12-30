//! Desktop-plugin folder discovery/read/reconcile routes (`/api/desktop-plugins/*`).
//!
//! Bounded port of `hermes_cli/web_routers/desktop_plugins.py`,
//! `hermes_cli/desktop_plugin_halves.py` and the root helper in
//! `hermes_cli/desktop_plugin_install.py`: serves `<root>/desktop-plugins` (`root`, sorted folder
//! listing, and the three loader-readable files `plugin.js` / `.hermes-package.json` /
//! `.hermes-origin.json` capped at 16 MiB) with lexical containment under the root and a
//! no-symlink final file, and reconciles unified package `desktop/` halves from the root and
//! local profiles into that folder through a bounded staging copy. Remote plugin installation is
//! outside this bounded slice.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::fs_safety;
use super::{json_error, scope};

const DESKTOP_PLUGINS_DIR: &str = "desktop-plugins";
const PACKAGE_MARKER: &str = ".hermes-package.json";
const INSTALL_ORIGIN: &str = ".hermes-origin.json";
const READABLE_FILES: [&str; 3] = ["plugin.js", PACKAGE_MARKER, INSTALL_ORIGIN];
const PLUGIN_SOURCE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const TREE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ROOT_LAYOUT_SKIP: [&str; 2] = [".git", "__pycache__"];

fn state_root(state: &GatewayState) -> PathBuf {
    scope::state_root(&state.profile_root)
}

fn desktop_root(state: &GatewayState) -> Result<PathBuf, String> {
    let root = state_root(state).join(DESKTOP_PLUGINS_DIR);
    fs::create_dir_all(&root).map_err(|error| format!("create desktop-plugins root: {error}"))?;
    Ok(root.canonicalize().unwrap_or(root))
}

fn inside_root(raw: &str, root: &Path) -> Result<(PathBuf, Vec<String>), &'static str> {
    if raw.contains('\0') {
        return Err("Not a desktop plugin path");
    }
    let given = Path::new(raw);
    let relative = given
        .strip_prefix(root)
        .map_err(|_| "Not a desktop plugin path")?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or("Not a desktop plugin path")?;
                if text.contains('\\') || text.contains('/') {
                    return Err("Not a desktop plugin path");
                }
                parts.push(text.to_owned());
            }
            Component::CurDir => {}
            _ => return Err("Not a desktop plugin path"),
        }
    }
    if parts.len() > 2 {
        return Err("Not a desktop plugin path");
    }
    Ok((root.join(relative), parts))
}

fn list_folder(raw: &str, root: &Path) -> Result<Value, (&'static str, StatusCode)> {
    let (target, parts) =
        inside_root(raw, root).map_err(|detail| (detail, StatusCode::NOT_FOUND))?;
    if parts.len() > 1 || !target.is_dir() {
        return Err(("Not a desktop plugin folder", StatusCode::NOT_FOUND));
    }
    let mut entries = Vec::new();
    let read = fs::read_dir(&target)
        .map_err(|_| ("Not a desktop plugin folder", StatusCode::NOT_FOUND))?;
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = target.join(&name);
        entries.push(json!({
            "name": name,
            "path": path.display().to_string(),
            "isDirectory": path.is_dir(),
        }));
    }
    entries.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["name"].as_str().unwrap_or_default())
    });
    Ok(json!({"entries": entries}))
}

fn read_plugin_file(raw: &str, root: &Path) -> Result<Value, (&'static str, StatusCode)> {
    let (target, parts) =
        inside_root(raw, root).map_err(|detail| (detail, StatusCode::NOT_FOUND))?;
    if parts.len() != 2 || !READABLE_FILES.contains(&parts[1].as_str()) {
        return Err(("Not a desktop plugin file", StatusCode::NOT_FOUND));
    }
    let not_found = || ("Not a desktop plugin file", StatusCode::NOT_FOUND);
    // Follow a linked plugin folder (as native Desktop does), never a linked entry file inside it.
    let parent = target
        .parent()
        .ok_or_else(not_found)?
        .canonicalize()
        .map_err(|_| not_found())?;
    let entry = parent.join(&parts[1]);
    if fs_safety::is_sensitive_path(&entry) {
        return Err(not_found());
    }
    let metadata = fs::symlink_metadata(&entry).map_err(|_| not_found())?;
    if !metadata.file_type().is_file() {
        return Err(not_found());
    }
    if metadata.len() > PLUGIN_SOURCE_MAX_BYTES {
        return Err((
            "Plugin source exceeds 16 MiB",
            StatusCode::PAYLOAD_TOO_LARGE,
        ));
    }
    let bytes = fs::read(&entry).map_err(|_| not_found())?;
    if bytes.len() as u64 > PLUGIN_SOURCE_MAX_BYTES {
        return Err((
            "Plugin source exceeds 16 MiB",
            StatusCode::PAYLOAD_TOO_LARGE,
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
    Ok(json!({
        "byteSize": bytes.len(),
        "path": target.display().to_string(),
        "text": text,
        "truncated": false,
    }))
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn sorted_subdirs(folder: &Path) -> Vec<String> {
    let Ok(read) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).ok()?;
            let is_dir = metadata.is_dir() || (metadata.file_type().is_symlink() && path.is_dir());
            is_dir.then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

fn desktop_source(package_dir: &Path) -> Option<PathBuf> {
    let root_plugin = package_dir.join("plugin.js");
    if root_plugin.is_file() {
        return Some(package_dir.to_path_buf());
    }
    let nested = package_dir.join("desktop");
    if nested.join("plugin.js").is_file() {
        return Some(nested);
    }
    None
}

fn mtime_ms(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| {
            duration.as_secs() as f64 * 1000.0 + duration.subsec_nanos() as f64 / 1_000_000.0
        })
        .unwrap_or(-1.0)
}

fn read_marker(folder: &Path) -> Option<Value> {
    let text = fs::read_to_string(folder.join(PACKAGE_MARKER)).ok()?;
    let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}').trim()).ok()?;
    let object = parsed.as_object()?;
    if object
        .get("package")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
        || object
            .get("source")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return None;
    }
    Some(parsed)
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::read(left), fs::read(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn check_tree(source: &Path, package_dir: &Path) -> Result<u64, String> {
    let root_layout = source == package_dir;
    let mut total = 0u64;
    let mut stack = vec![source.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let read = fs::read_dir(&folder).map_err(|error| format!("read plugin folder: {error}"))?;
        for entry in read.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if root_layout && ROOT_LAYOUT_SKIP.contains(&name.as_ref()) {
                continue;
            }
            let path = entry.path();
            let metadata =
                fs::symlink_metadata(&path).map_err(|error| format!("stat plugin: {error}"))?;
            if metadata.file_type().is_symlink() {
                let relative = path.strip_prefix(package_dir).unwrap_or(&path);
                return Err(format!(
                    "The desktop plugin contains a link ({}); links are not installed.",
                    relative.display()
                ));
            }
            if metadata.is_dir() {
                stack.push(path);
            } else {
                total = total.saturating_add(metadata.len());
                if total > TREE_MAX_BYTES {
                    return Err(format!(
                        "The desktop plugin is larger than {} MB.",
                        TREE_MAX_BYTES / (1024 * 1024)
                    ));
                }
            }
        }
    }
    Ok(total)
}

fn copy_tree(source: &Path, package_dir: &Path, destination: &Path) -> Result<(), String> {
    let root_layout = source == package_dir;
    fs::create_dir_all(destination).map_err(|error| format!("create staging folder: {error}"))?;
    for entry in fs::read_dir(source)
        .map_err(|error| format!("read plugin folder: {error}"))?
        .flatten()
    {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if root_layout && ROOT_LAYOUT_SKIP.contains(&name_text.as_ref()) {
            continue;
        }
        let from = entry.path();
        let to = destination.join(&name);
        let metadata =
            fs::symlink_metadata(&from).map_err(|error| format!("stat plugin: {error}"))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "The desktop plugin contains a link ({})",
                from.strip_prefix(package_dir).unwrap_or(&from).display()
            ));
        }
        if metadata.is_dir() {
            copy_tree(&from, package_dir, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|error| format!("copy plugin file: {error}"))?;
        }
    }
    Ok(())
}

fn source_gone(marker: &Value) -> bool {
    let Some(source) = marker.get("source").and_then(Value::as_str) else {
        return true;
    };
    !Path::new(source).join("plugin.js").is_file()
}

fn materialize(package_dir: &Path, app_root: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    let Some(source_dir) = desktop_source(package_dir) else {
        return Ok(None);
    };
    check_tree(&source_dir, package_dir)?;
    let plugin_js = source_dir.join("plugin.js");
    let target = app_root.join(name);
    let existing = if target.exists() || is_link(&target) {
        if is_link(&target) && read_marker(&target).is_none() {
            // A user's own linked plugin stays untouched.
            return Ok(None);
        }
        read_marker(&target)
    } else {
        None
    };
    let linked = is_link(package_dir);
    let source_text = source_dir.display().to_string();
    let mut marker = json!({
        "package": name,
        "source": source_text.clone(),
        "sourceMtimeMs": mtime_ms(&plugin_js),
    });
    if linked {
        marker["linked"] = json!(true);
    }

    if target.exists() || is_link(&target) {
        if existing.is_none() && target.join("plugin.js").is_file() {
            if same_file(&target.join("plugin.js"), &plugin_js) {
                write_marker(&target, &marker)?;
                return Ok(Some(target));
            }
            // A standalone plugin the user placed there is left as it is.
            return Ok(None);
        }
        if let Some(existing) = &existing {
            let same_source =
                existing.get("source").and_then(Value::as_str) == Some(source_text.as_str());
            let same_linked = existing
                .get("linked")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                == linked;
            if same_source
                && same_linked
                && !is_link(&target)
                && same_file(&target.join("plugin.js"), &plugin_js)
                && existing
                    .get("sourceMtimeMs")
                    .and_then(Value::as_f64)
                    .zip(marker.get("sourceMtimeMs").and_then(Value::as_f64))
                    // JSON float parsing may differ by one ULP; sub-microsecond mtime
                    // equality is what matters here.
                    .is_some_and(|(existing, current)| (existing - current).abs() < 0.001)
            {
                return Ok(None);
            }
        }
    }

    let staging = app_root.join(format!(".{name}.staging-{}", uuid::Uuid::new_v4().simple()));
    let staged = staging.join(name);
    let outcome = (|| -> Result<(), String> {
        copy_tree(&source_dir, package_dir, &staged)?;
        write_marker(&staged, &marker)?;
        if is_link(&target) {
            fs::remove_file(&target).map_err(|error| format!("replace linked target: {error}"))?;
        } else if target.is_dir() {
            fs::remove_dir_all(&target).map_err(|error| format!("replace old target: {error}"))?;
        } else if target.exists() {
            fs::remove_file(&target).map_err(|error| format!("replace old target: {error}"))?;
        }
        fs::rename(&staged, &target).map_err(|error| format!("publish plugin folder: {error}"))?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging);
    outcome.map(|()| Some(target))
}

fn write_marker(folder: &Path, marker: &Value) -> Result<(), String> {
    let mut file = fs::File::create(folder.join(PACKAGE_MARKER))
        .map_err(|error| format!("write package marker: {error}"))?;
    serde_json::to_writer_pretty(&mut file, marker).map_err(|error| error.to_string())?;
    file.write_all(b"\n").map_err(|error| error.to_string())?;
    Ok(())
}

fn reconcile(hermes_root: &Path, app_root: &Path) -> Result<Value, String> {
    fs::create_dir_all(app_root)
        .map_err(|error| format!("create desktop-plugins root: {error}"))?;
    let mut homes = vec![hermes_root.to_path_buf()];
    for name in sorted_subdirs(&hermes_root.join("profiles")) {
        homes.push(hermes_root.join("profiles").join(name));
    }
    let mut touched = Vec::new();
    let mut refused = Vec::new();
    let mut seen = HashSet::new();
    for home in homes {
        let plugins_root = home.join("plugins");
        for name in sorted_subdirs(&plugins_root) {
            if seen.contains(&name) {
                continue;
            }
            let package_dir = plugins_root.join(&name);
            match materialize(&package_dir, app_root, &name) {
                Ok(result) => {
                    if result.is_some() || desktop_source(&package_dir).is_some() {
                        seen.insert(name.clone());
                    }
                    if let Some(path) = result {
                        touched.push(path.display().to_string());
                    }
                }
                Err(reason) => {
                    refused.push(json!({"name": name, "reason": reason}));
                }
            }
        }
    }
    // Drop copies whose package source is gone; links lose only the link itself.
    for name in sorted_subdirs(app_root) {
        let folder = app_root.join(&name);
        let Some(marker) = read_marker(&folder) else {
            continue;
        };
        if source_gone(&marker) {
            if is_link(&folder) {
                let _ = fs::remove_file(&folder);
            } else {
                let _ = fs::remove_dir_all(&folder);
            }
            touched.push(folder.display().to_string());
        }
    }
    refused.retain(|entry| {
        entry
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !seen.contains(name))
    });
    Ok(json!({"touched": touched, "refused": refused}))
}

/// `GET /api/desktop-plugins/root`.
pub(super) async fn root_route(State(state): State<GatewayState>) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let root = desktop_root(&state)?;
        let _ = reconcile(&state_root(&state), &root);
        Ok(json!({"root": root.display().to_string()}))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resolve desktop plugins root",
        ),
    }
}

/// `POST /api/desktop-plugins/reconcile`.
pub(super) async fn reconcile_route(State(state): State<GatewayState>) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let root = desktop_root(&state)?;
        reconcile(&state_root(&state), &root)
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to reconcile desktop plugins",
        ),
    }
}

/// `GET /api/desktop-plugins/list?path=...`.
pub(super) async fn list_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = query.get("path").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'path'",
        );
    };
    let result =
        tokio::task::spawn_blocking(move || -> Result<Value, (&'static str, StatusCode)> {
            let root = desktop_root(&state).map_err(|_| {
                (
                    "Desktop plugins root unavailable",
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?;
            list_folder(&path, &root)
        })
        .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((detail, status))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list desktop plugin folder",
        ),
    }
}

/// `GET /api/desktop-plugins/read?path=...`.
pub(super) async fn read_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = query.get("path").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Missing required query parameter 'path'",
        );
    };
    let result =
        tokio::task::spawn_blocking(move || -> Result<Value, (&'static str, StatusCode)> {
            let root = desktop_root(&state).map_err(|_| {
                (
                    "Desktop plugins root unavailable",
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?;
            read_plugin_file(&path, &root)
        })
        .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((detail, status))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read desktop plugin file",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/desktop-plugins/root", get(root_route))
        .route("/api/desktop-plugins/reconcile", post(reconcile_route))
        .route("/api/desktop-plugins/list", get(list_route))
        .route("/api/desktop-plugins/read", get(read_route))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_and_read_stay_inside_root_and_refuse_links() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("desktop-plugins");
        let demo = app.join("demo");
        fs::create_dir_all(&demo).unwrap();
        fs::write(demo.join("plugin.js"), "export default 1;\n").unwrap();
        fs::write(demo.join("secret.txt"), "nope").unwrap();
        let root = app.canonicalize().unwrap();

        let listed = list_folder(root.to_str().unwrap(), &root).unwrap();
        assert_eq!(listed["entries"].as_array().unwrap().len(), 1);
        assert_eq!(listed["entries"][0]["name"], json!("demo"));
        assert_eq!(listed["entries"][0]["isDirectory"], json!(true));

        let read = read_plugin_file(root.join("demo/plugin.js").to_str().unwrap(), &root).unwrap();
        assert_eq!(read["text"], json!("export default 1;\n"));
        assert_eq!(read["byteSize"], json!(18));

        assert!(read_plugin_file(root.join("demo/secret.txt").to_str().unwrap(), &root).is_err());
        let outside = dir.path().join("outside.js");
        fs::write(&outside, "outside").unwrap();
        assert!(read_plugin_file(outside.to_str().unwrap(), &root).is_err());
        assert!(list_folder(root.join("nope").to_str().unwrap(), &root).is_err());
        assert!(list_folder(&format!("{}/../etc", root.display()), &root).is_err());

        #[cfg(unix)]
        {
            let plugin_link = root.join("linked-plugin");
            fs::create_dir_all(&plugin_link).unwrap();
            std::os::unix::fs::symlink(&outside, plugin_link.join("plugin.js")).unwrap();
            assert!(
                read_plugin_file(plugin_link.join("plugin.js").to_str().unwrap(), &root).is_err()
            );
        }
    }

    #[test]
    fn reconcile_materializes_desktop_half_and_prunes_removed_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        let package = root.join("plugins/pair");
        fs::create_dir_all(package.join("desktop")).unwrap();
        fs::write(package.join("desktop/plugin.js"), "console.log('pair');\n").unwrap();
        fs::write(package.join("desktop/extra.txt"), "extra").unwrap();
        let app = root.join("desktop-plugins");
        let report = reconcile(&root, &app).unwrap();
        assert_eq!(report["refused"], json!([]));
        assert!(app.join("pair/plugin.js").is_file());
        assert!(app.join("pair/extra.txt").is_file());
        let marker = read_marker(&app.join("pair")).unwrap();
        assert_eq!(marker["package"], json!("pair"));
        assert_eq!(report["touched"].as_array().unwrap().len(), 1);
        // Second pass is a no-op.
        let again = reconcile(&root, &app).unwrap();
        assert_eq!(again["touched"], json!([]));
        // Removing the source prunes the published copy.
        fs::remove_dir_all(&package).unwrap();
        let pruned = reconcile(&root, &app).unwrap();
        assert!(!app.join("pair").exists());
        assert_eq!(pruned["touched"].as_array().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_refuses_symlinked_tree_and_leaves_user_plugin_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        let package = root.join("plugins/bad");
        fs::create_dir_all(&package).unwrap();
        let outside = dir.path().join("outside.js");
        fs::write(&outside, "evil").unwrap();
        fs::write(package.join("plugin.js"), "console.log('x');\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, package.join("link.js")).unwrap();
        let app = root.join("desktop-plugins");
        fs::create_dir_all(app.join("mine")).unwrap();
        fs::write(app.join("mine/plugin.js"), "mine").unwrap();
        let report = reconcile(&root, &app).unwrap();
        assert_eq!(report["refused"].as_array().unwrap().len(), 1);
        assert_eq!(report["refused"][0]["name"], json!("bad"));
        assert_eq!(
            fs::read_to_string(app.join("mine/plugin.js")).unwrap(),
            "mine"
        );
    }
}
