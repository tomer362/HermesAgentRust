//! Dashboard chat workspace picker (`GET /api/chat/workspaces`) and `?cwd=` validation.
//!
//! Bounded port of upstream `hermes_cli/web_routers/chat_workspaces.py`: lists the profile's
//! projects, cached/disk-scanned discovered repositories and session-derived git roots for the
//! chat picker and validates a picked directory for a fresh `/api/pty` chat, failing closed
//! (400) for a missing path instead of silently falling back to the listener's launch directory.
//! A `scan=1` request walks configured `desktop.repo_scan_roots` (bounded depth/count) and merges
//! or replaces the profile `projects.db` discovery cache.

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

fn config_document(root: &Path) -> Value {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    hermes_config::document::parse_document(&raw)
        .unwrap_or_else(|_| Value::Object(Default::default()))
}

fn scan_enabled_document(document: &Value) -> bool {
    document
        .get("desktop")
        .and_then(|desktop| desktop.get("repo_scan_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn config_path_list(document: &Value, key: &str) -> Vec<PathBuf> {
    document
        .get("desktop")
        .and_then(|desktop| desktop.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| {
                    let expanded = expand_user(value);
                    let path = PathBuf::from(&expanded);
                    if path.is_absolute() {
                        normalize_absolute(&path)
                    } else {
                        std::env::current_dir()
                            .map(|cwd| normalize_absolute(&cwd.join(&path)))
                            .unwrap_or_else(|_| normalize_absolute(&path))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_excluded(path: &Path, excludes: &[PathBuf]) -> bool {
    excludes
        .iter()
        .any(|exclude| path == exclude || path.starts_with(exclude))
}

fn discover_repo_dirs(roots: &[PathBuf], excludes: &[PathBuf]) -> (Vec<(String, String)>, bool) {
    const MAX_REPOS: usize = 500;
    const MAX_DEPTH: usize = 12;
    const MAX_VISITED: usize = 50_000;
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut authoritative = true;
    let mut visited = 0usize;
    for root in roots {
        if !root.is_dir() {
            authoritative = false;
            continue;
        }
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((directory, depth)) = stack.pop() {
            if is_excluded(&directory, excludes) {
                continue;
            }
            visited += 1;
            if visited > MAX_VISITED {
                authoritative = false;
                break;
            }
            let git_marker = directory.join(".git");
            if git_marker.exists() {
                let rendered = directory.to_string_lossy().into_owned();
                if seen.insert(rendered.clone()) {
                    let label = directory
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&rendered)
                        .to_owned();
                    pairs.push((rendered, label));
                }
                if pairs.len() >= MAX_REPOS {
                    authoritative = false;
                    break;
                }
                continue;
            }
            if depth >= MAX_DEPTH {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&directory) else {
                authoritative = false;
                continue;
            };
            let mut children: Vec<PathBuf> = entries
                .flatten()
                .filter(|entry| {
                    let Ok(file_type) = entry.file_type() else {
                        return false;
                    };
                    if !file_type.is_dir() || file_type.is_symlink() {
                        return false;
                    }
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with('.') && name != "node_modules"
                })
                .map(|entry| entry.path())
                .collect();
            children.sort();
            children.reverse();
            for child in children {
                stack.push((child, depth + 1));
            }
        }
        if pairs.len() >= MAX_REPOS {
            break;
        }
    }
    (pairs, authoritative)
}

fn resolve_git_common_root(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_dir() {
        return None;
    }
    let mut current = Some(cwd);
    let mut worktree_root = None;
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            worktree_root = Some(directory.to_path_buf());
            break;
        }
        current = directory.parent();
    }
    let worktree_root = worktree_root?;
    let marker = worktree_root.join(".git");
    let git_dir = if marker.is_dir() {
        marker
    } else {
        let raw = std::fs::read_to_string(&marker).ok()?;
        let target = raw.trim().strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            worktree_root.join(target)
        }
    };
    let common = git_dir
        .join("commondir")
        .is_file()
        .then(|| std::fs::read_to_string(git_dir.join("commondir")).ok())
        .flatten()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|value| {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        })
        .unwrap_or(git_dir);
    let common = normalize_absolute(&common);
    let common = if common.file_name().and_then(|name| name.to_str()) == Some(".git") {
        common.parent().map(Path::to_path_buf).unwrap_or(common)
    } else {
        common
    };
    Some(normalize_absolute(&common))
}

fn non_workspace_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/"),
        PathBuf::from("/home"),
        PathBuf::from("/Users"),
    ];
    if let Some(home) = home_dir() {
        if let Some(parent) = home.parent() {
            dirs.push(parent.to_path_buf());
        }
        dirs.push(home);
    }
    dirs.into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect()
}

fn is_repo_junk(root: &Path, profile_root: &Path) -> bool {
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if non_workspace_dirs().iter().any(|junk| junk == &real) {
        return true;
    }
    if let Ok(profile) = profile_root.canonicalize()
        && (real == profile || real.starts_with(&profile))
    {
        return true;
    }
    false
}

fn session_repo_roots(profile_root: &Path) -> Result<Vec<(String, String, u64, f64)>, String> {
    let rows =
        hermes_sqlite::distinct_session_cwds(profile_root).map_err(|error| error.to_string())?;
    let mut roots: std::collections::HashMap<String, (String, u64, f64)> =
        std::collections::HashMap::new();
    for row in rows {
        let cwd = PathBuf::from(row.cwd.trim());
        let Some(root) = resolve_git_common_root(&cwd) else {
            continue;
        };
        if is_repo_junk(&root, profile_root) {
            continue;
        }
        let rendered = root.to_string_lossy().into_owned();
        let label = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&rendered)
            .to_owned();
        let entry = roots.entry(rendered).or_insert_with(|| (label, 0, 0.0));
        entry.1 = entry.1.saturating_add(row.sessions);
        entry.2 = entry.2.max(row.last_active);
    }
    Ok(roots
        .into_iter()
        .map(|(root, (label, sessions, last_active))| (root, label, sessions, last_active))
        .collect())
}

pub(super) fn workspaces_payload(root: &Path, scan: bool) -> Result<Value, String> {
    let document = config_document(root);
    let scan_enabled = scan_enabled_document(&document);
    if scan && scan_enabled {
        let roots = config_path_list(&document, "repo_scan_roots");
        if !roots.is_empty() {
            let excludes = config_path_list(&document, "repo_scan_exclude_paths");
            let (pairs, authoritative) = discover_repo_dirs(&roots, &excludes);
            if !pairs.is_empty() {
                hermes_tools::desktop_project::record_discovered_repos(
                    root,
                    &pairs,
                    authoritative,
                )?;
            }
        }
    }
    let mut listing = hermes_tools::desktop_project::dashboard_workspace_listing(root)?;
    let session_roots = session_repo_roots(root)?;
    let cached: Vec<Value> = listing
        .get("repos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged: Vec<Value> = Vec::new();
    let mut by_root: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in cached {
        let root_text = row
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if root_text.is_empty() || by_root.contains_key(&root_text) {
            continue;
        }
        let label = row
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let entry = json!({
            "root": root_text,
            "label": label,
            "last_seen": row.get("last_seen").cloned().unwrap_or(json!(0)),
            "sessions": 0,
            "last_active": 0.0,
        });
        by_root.insert(root_text, merged.len());
        merged.push(entry);
    }
    for (root_text, label, sessions, last_active) in session_roots {
        if let Some(index) = by_root.get(&root_text).copied() {
            if let Some(object) = merged[index].as_object_mut() {
                if object
                    .get("label")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    object.insert("label".to_owned(), json!(label));
                }
                object.insert("sessions".to_owned(), json!(sessions));
                object.insert("last_active".to_owned(), json!(last_active));
            }
        } else {
            by_root.insert(root_text.clone(), merged.len());
            merged.push(json!({
                "root": root_text,
                "label": label,
                "last_seen": 0,
                "sessions": sessions,
                "last_active": last_active,
            }));
        }
    }
    merged.sort_by(|left, right| {
        let left_active = left["last_active"].as_f64().unwrap_or(0.0);
        let right_active = right["last_active"].as_f64().unwrap_or(0.0);
        right_active
            .total_cmp(&left_active)
            .then_with(|| left["root"].as_str().cmp(&right["root"].as_str()))
    });
    let default_cwd = std::env::current_dir()
        .or_else(|_| Ok::<PathBuf, std::io::Error>(root.to_path_buf()))
        .unwrap_or_else(|_| root.to_path_buf());
    let home = home_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(object) = listing.as_object_mut() {
        object.insert("repos".to_owned(), Value::Array(merged));
        object.insert(
            "default_cwd".to_owned(),
            json!(default_cwd.to_string_lossy().into_owned()),
        );
        object.insert("home".to_owned(), json!(home));
        object.insert("scan_enabled".to_owned(), json!(scan_enabled));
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
    fn workspaces_payload_derives_session_repo_roots_and_scans_configured_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        std::fs::create_dir_all(&root).unwrap();
        let repo = dir.path().join("work").join("my-repo");
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let scan_root = dir.path().join("scan-me");
        let scanned_repo = scan_root.join("found-repo");
        std::fs::create_dir_all(scanned_repo.join(".git")).unwrap();
        std::fs::create_dir_all(scan_root.join(".hidden").join("ignored")).unwrap();

        let sessions = hermes_sqlite::initialize_session_store(&root.join("sessions.sqlite3"))
            .map(|_| root.join("sessions.sqlite3"))
            .unwrap();
        let connection = rusqlite::Connection::open(sessions).unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata(session_id, cwd, started_at, last_activity_at, archived) \
                 VALUES ('s1', ?1, 1, 20, 0), ('s2', ?2, 1, 30, 0), ('s3', '/no/such/path', 1, 40, 0)",
                rusqlite::params![
                    nested.to_string_lossy(),
                    repo.to_string_lossy(),
                ],
            )
            .unwrap();
        drop(connection);

        let payload = workspaces_payload(&root, false).unwrap();
        let repos = payload["repos"].as_array().unwrap();
        let derived = repos
            .iter()
            .find(|row| row["root"] == json!(repo.to_string_lossy()))
            .expect("session-derived repo root");
        assert_eq!(derived["sessions"], 2);
        assert_eq!(derived["last_active"], json!(30.0));

        std::fs::write(
            root.join("config.yaml"),
            format!(
                "desktop:\n  repo_scan_enabled: true\n  repo_scan_roots:\n    - {}\n",
                scan_root.to_string_lossy()
            ),
        )
        .unwrap();
        let payload = workspaces_payload(&root, true).unwrap();
        let repos = payload["repos"].as_array().unwrap();
        assert!(
            repos
                .iter()
                .any(|row| row["root"] == json!(scanned_repo.to_string_lossy())),
            "{repos:?}"
        );
        assert!(
            !repos.iter().any(|row| row["root"]
                .as_str()
                .is_some_and(|root| root.contains(".hidden"))),
            "{repos:?}"
        );
    }

    #[test]
    fn workspaces_payload_handles_missing_store() {
        let dir = tempfile::tempdir().unwrap();
        let payload = workspaces_payload(dir.path(), true).unwrap();
        assert_eq!(payload["projects"], json!([]));
        assert_eq!(payload["repos"], json!([]));
    }
}
