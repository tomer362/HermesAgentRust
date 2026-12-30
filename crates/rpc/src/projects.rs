//! Per-profile first-class project RPCs (`projects.*`).
//!
//! Backed by the shared `projects.db` store in `hermes_tools::desktop_project` (the same store
//! the model-facing `desktop_project` tool uses). Covers project CRUD/folders/active pointer,
//! discovery policy/cache, `for_cwd` and a bounded project → repo → lane → session tree over
//! the profile session store. Git probes read `.git` metadata only (no subprocesses, no network).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use hermes_tools::desktop_project as store;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_PROJECTS: i32 = 5061;
const E_NO_PROJECT: i32 = 5062;
const E_PROJECT_ARG: i32 = 5063;

const NO_PROJECT_ID: &str = "__no_project__";
const EXCLUDED_SOURCES: &[&str] = &[
    "cron",
    "kanban",
    "oneshot",
    "telegram",
    "discord",
    "slack",
    "mattermost",
    "matrix",
    "signal",
    "whatsapp",
    "bluebubbles",
    "photon",
    "homeassistant",
    "email",
    "sms",
    "webhook",
    "api_server",
    "weixin",
    "wecom",
    "qqbot",
    "yuanbao",
    "dingtalk",
    "feishu",
];

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn arg_error(message: impl Into<String>) -> RpcError {
    RpcError::new(E_PROJECT_ARG, message.into())
}

fn no_project() -> RpcError {
    RpcError::new(E_NO_PROJECT, "no such project")
}

fn store_error(error: String) -> RpcError {
    if error == "no such project" {
        no_project()
    } else {
        arg_error(error)
    }
}

fn profile_name(params: &Map<String, Value>) -> String {
    let raw = param_string(params, "profile");
    if raw.is_empty() {
        "default".to_owned()
    } else {
        raw
    }
}

fn project_payload(profile_root: &Path) -> Result<Value, RpcError> {
    let projects =
        store::store_list_projects(profile_root, true).map_err(|e| RpcError::new(E_PROJECTS, e))?;
    let active_id =
        store::store_active_id(profile_root).map_err(|e| RpcError::new(E_PROJECTS, e))?;
    Ok(json!({"projects": projects, "active_id": active_id}))
}

fn require_project(profile_root: &Path, id: &str) -> Result<Value, RpcError> {
    match store::store_get_project(profile_root, id).map_err(|e| RpcError::new(E_PROJECTS, e))? {
        Some(project) => Ok(project),
        None => Err(no_project()),
    }
}

fn project_id(project: &Value) -> String {
    project
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "projects.list" => project_payload(profile_root),
        "projects.get" => {
            let project = require_project(profile_root, &param_string(params, "id"))?;
            Ok(json!({"project": project}))
        }
        "projects.create" => {
            let mut body = Map::new();
            for key in [
                "name",
                "slug",
                "primary_path",
                "description",
                "icon",
                "color",
                "board_slug",
            ] {
                if let Some(value) = params.get(key) {
                    body.insert(key.to_owned(), value.clone());
                }
            }
            if let Some(folders) = params.get("folders") {
                body.insert("folders".to_owned(), folders.clone());
            }
            let project = store::store_create_project(profile_root, &Value::Object(body))
                .map_err(store_error)?;
            if params.get("use").and_then(Value::as_bool) == Some(true) {
                store::store_set_active(profile_root, Some(&project_id(&project)))
                    .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            }
            Ok(json!({"project": project}))
        }
        "projects.update" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            let project = store::store_update_project(
                profile_root,
                &project_id(&existing),
                &Value::Object(params.clone()),
            )
            .map_err(store_error)?;
            Ok(json!({"project": project}))
        }
        "projects.add_folder" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            let path = param_string(params, "path");
            let label = params
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty());
            let project = store::store_add_folder(
                profile_root,
                &project_id(&existing),
                &path,
                label,
                params.get("is_primary").and_then(Value::as_bool) == Some(true),
            )
            .map_err(store_error)?;
            Ok(json!({"project": project}))
        }
        "projects.remove_folder" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            let project = store::store_remove_folder(
                profile_root,
                &project_id(&existing),
                &param_string(params, "path"),
            )
            .map_err(store_error)?;
            Ok(json!({"project": project}))
        }
        "projects.set_primary" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            let project = store::store_set_primary(
                profile_root,
                &project_id(&existing),
                &param_string(params, "path"),
            )
            .map_err(store_error)?;
            Ok(json!({"project": project}))
        }
        "projects.archive" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            let restore = params.get("restore").and_then(Value::as_bool) == Some(true);
            store::store_archive_project(profile_root, &project_id(&existing), restore)
                .map_err(store_error)?;
            project_payload(profile_root)
        }
        "projects.delete" => {
            let existing = require_project(profile_root, &param_string(params, "id"))?;
            store::store_delete_project(profile_root, &project_id(&existing))
                .map_err(store_error)?;
            project_payload(profile_root)
        }
        "projects.set_active" => {
            let id = param_string(params, "id");
            let resolved = if id.is_empty() {
                None
            } else {
                Some(project_id(&require_project(profile_root, &id)?))
            };
            store::store_set_active(profile_root, resolved.as_deref())
                .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            let active_id =
                store::store_active_id(profile_root).map_err(|e| RpcError::new(E_PROJECTS, e))?;
            Ok(json!({"active_id": active_id}))
        }
        "projects.for_cwd" => {
            let raw = param_string(params, "cwd");
            let cwd = if raw.is_empty() {
                default_cwd()
            } else {
                expand_path(&raw).to_string_lossy().into_owned()
            };
            let project = store::store_project_for_path(profile_root, &cwd)
                .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            Ok(json!({
                "project": project,
                "cwd": cwd,
                "branch": git_branch(&cwd),
            }))
        }
        "projects.discover_repos" => {
            let policy = discovery_policy(profile_root);
            let policy_key_value = policy_key(&policy);
            let preserve_unversioned = policy_is_default(&policy);
            store::store_reconcile_discovery_policy(
                profile_root,
                &policy_key_value,
                preserve_unversioned,
            )
            .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            if params.get("scan").and_then(Value::as_bool) == Some(true) && policy.enabled {
                scan_discovered_repos(profile_root, &policy, &policy_key_value);
            }
            let repos = discover_repos_payload(profile_root, &policy)?;
            Ok(json!({"repos": repos, "discovery_policy": policy.to_json()}))
        }
        "projects.record_repos" => {
            let policy = discovery_policy(profile_root);
            let policy_key_value = policy_key(&policy);
            let default_policy = policy_is_default(&policy);
            let accepted = match params.get("discovery_policy") {
                Some(Value::Object(incoming)) => {
                    let incoming_policy = policy_from_value(profile_root, Some(incoming));
                    policy_key(&incoming_policy) == policy_key_value && policy.enabled
                }
                _ => default_policy && policy.enabled,
            };
            store::store_reconcile_discovery_policy(
                profile_root,
                &policy_key_value,
                default_policy,
            )
            .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            if accepted {
                let mut pairs: Vec<(String, Option<String>)> = Vec::new();
                if let Some(items) = params.get("repos").and_then(Value::as_array) {
                    for item in items {
                        match item {
                            Value::String(root) if !root.trim().is_empty() => {
                                pairs.push((root.clone(), None));
                            }
                            Value::Object(object) => {
                                if let Some(root) = object
                                    .get("root")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|root| !root.is_empty())
                                {
                                    let label = object
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned);
                                    pairs.push((root.to_owned(), label));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                store::store_record_discovered_repos(
                    profile_root,
                    &pairs,
                    true,
                    Some(&policy_key_value),
                )
                .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            } else if !policy.enabled {
                store::store_clear_discovered_repos(profile_root, Some(&policy_key_value))
                    .map_err(|e| RpcError::new(E_PROJECTS, e))?;
            }
            let repos = discover_repos_payload(profile_root, &policy)?;
            Ok(json!({
                "repos": repos,
                "accepted": accepted,
                "discovery_policy": policy.to_json(),
            }))
        }
        "projects.tree" => {
            let preview_limit = params
                .get("preview_limit")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .min(200) as usize;
            let session_limit = params
                .get("session_limit")
                .and_then(Value::as_u64)
                .unwrap_or(2000)
                .clamp(1, 10_000) as u32;
            let name = profile_name(params);
            let (tree, active_id) =
                build_tree(profile_root, preview_limit, false, session_limit, true)?;
            let mut projects = tree;
            stamp_profile(&mut projects, &name);
            Ok(json!({
                "projects": projects,
                "active_id": active_id,
                "scoped_session_ids": scoped_ids(&projects),
            }))
        }
        "projects.project_sessions" => {
            let project_id = param_string(params, "project_id");
            if project_id.is_empty() {
                return Err(arg_error("project_id required"));
            }
            let session_limit = params
                .get("session_limit")
                .and_then(Value::as_u64)
                .unwrap_or(5000)
                .clamp(1, 20_000) as u32;
            let name = profile_name(params);
            let (projects, _) = build_tree(profile_root, 0, true, session_limit, false)?;
            let mut found = projects.into_iter().find(|project| {
                project.get("id").and_then(Value::as_str) == Some(project_id.as_str())
            });
            if let Some(project) = found.as_mut() {
                let mut list = vec![project.clone()];
                stamp_profile(&mut list, &name);
                *project = list.remove(0);
            }
            Ok(json!({"project": found}))
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}

fn stamp_profile(projects: &mut [Value], profile: &str) {
    for project in projects {
        if let Some(rows) = project
            .get_mut("previewSessions")
            .and_then(Value::as_array_mut)
        {
            for row in rows {
                if let Some(object) = row.as_object_mut() {
                    object.insert("profile".to_owned(), json!(profile));
                }
            }
        }
        if let Some(repos) = project.get_mut("repos").and_then(Value::as_array_mut) {
            for repo in repos {
                if let Some(groups) = repo.get_mut("groups").and_then(Value::as_array_mut) {
                    for lane in groups {
                        if let Some(rows) = lane.get_mut("sessions").and_then(Value::as_array_mut) {
                            for row in rows {
                                if let Some(object) = row.as_object_mut() {
                                    object.insert("profile".to_owned(), json!(profile));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn scoped_ids(projects: &[Value]) -> Vec<String> {
    let mut ids = Vec::new();
    for project in projects {
        if let Some(rows) = project.get("sessionIds").and_then(Value::as_array) {
            for id in rows {
                if let Some(id) = id.as_str()
                    && !ids.iter().any(|existing| existing == id)
                {
                    ids.push(id.to_owned());
                }
            }
        }
    }
    ids
}

fn default_cwd() -> String {
    std::env::var("TERMINAL_CWD")
        .ok()
        .map(|cwd| cwd.trim().to_owned())
        .filter(|cwd| !cwd.is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

fn expand_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(trimmed));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn normalize_path_buf(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn find_git_dir(cwd: &str) -> Option<PathBuf> {
    let start = expand_path(cwd);
    let mut current = normalize_path_buf(&start);
    if current.is_file() {
        current.pop();
    }
    loop {
        let dot_git = current.join(".git");
        match fs::metadata(&dot_git) {
            Ok(metadata) if metadata.is_dir() => return Some(dot_git),
            Ok(metadata) if metadata.is_file() => {
                let text = fs::read_to_string(&dot_git).ok()?;
                let rest = text.trim().strip_prefix("gitdir:")?.trim();
                let gitdir = if Path::new(rest).is_absolute() {
                    PathBuf::from(rest)
                } else {
                    current.join(rest)
                };
                return Some(normalize_path_buf(&gitdir));
            }
            _ => {}
        }
        if !current.pop() {
            return None;
        }
    }
}

fn git_common_root(cwd: &str) -> Option<String> {
    let gitdir = find_git_dir(cwd)?;
    // Linked worktrees carry `<main>/.git/worktrees/<name>`; a `commondir` file points at the
    // main `.git` directory. Resolve it so worktree sessions fold under their main repo.
    let common = if let Ok(commondir) = fs::read_to_string(gitdir.join("commondir")) {
        let trimmed = commondir.trim();
        if trimmed.is_empty() {
            gitdir.clone()
        } else if Path::new(trimmed).is_absolute() {
            PathBuf::from(trimmed)
        } else {
            normalize_path_buf(&gitdir.join(trimmed))
        }
    } else {
        gitdir.clone()
    };
    if common.file_name().and_then(|name| name.to_str()) == Some(".git") {
        common
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
    } else {
        gitdir
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
    }
}

fn git_branch(cwd: &str) -> String {
    let Some(gitdir) = find_git_dir(cwd) else {
        return String::new();
    };
    let head_path = gitdir.join("HEAD");
    let Ok(head) = fs::read_to_string(head_path) else {
        return String::new();
    };
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: refs/heads/") {
        return reference.to_owned();
    }
    if head.len() >= 7 && head.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return head[..7].to_owned();
    }
    String::new()
}

fn non_workspace_dirs() -> HashSet<String> {
    let mut dirs = HashSet::new();
    let mut roots = vec![
        PathBuf::from("/"),
        PathBuf::from("/home"),
        PathBuf::from("/Users"),
    ];
    if let Some(home) = home_dir() {
        roots.push(home.clone());
        if let Some(parent) = home.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    for root in roots {
        let rendered = normalize_path_buf(&root).to_string_lossy().into_owned();
        dirs.insert(case_key(&rendered));
        if let Ok(canonical) = root.canonicalize() {
            dirs.insert(case_key(&canonical.to_string_lossy()));
        }
    }
    dirs
}

fn case_key(path: &str) -> String {
    #[cfg(windows)]
    {
        path.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.trim_end_matches(['/', '\\']).to_owned()
    }
}

fn is_repo_junk(root: &str, profile_root: &Path) -> bool {
    if root.trim().is_empty() {
        return true;
    }
    let real = fs::canonicalize(root).unwrap_or_else(|_| normalize_path_buf(Path::new(root)));
    let real_text = real.to_string_lossy().into_owned();
    if non_workspace_dirs().contains(&case_key(&real_text)) {
        return true;
    }
    let hermes_home =
        fs::canonicalize(profile_root).unwrap_or_else(|_| normalize_path_buf(profile_root));
    let home_text = hermes_home.to_string_lossy().into_owned();
    case_key(&real_text) == case_key(&home_text) || real.starts_with(&hermes_home)
}

fn is_session_cwd_junk(cwd: &str, profile_root: &Path) -> bool {
    if cwd.trim().is_empty() {
        return true;
    }
    let real = fs::canonicalize(cwd).unwrap_or_else(|_| normalize_path_buf(Path::new(cwd)));
    let real_text = real.to_string_lossy().into_owned();
    if non_workspace_dirs().contains(&case_key(&real_text)) {
        return true;
    }
    let hermes_home =
        fs::canonicalize(profile_root).unwrap_or_else(|_| normalize_path_buf(profile_root));
    case_key(&real_text) == case_key(&hermes_home.to_string_lossy())
}

// ── repo discovery policy ───────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct DiscoveryPolicy {
    enabled: bool,
    roots: Vec<String>,
    exclude_paths: Vec<String>,
}

impl DiscoveryPolicy {
    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "roots": self.roots,
            "exclude_paths": self.exclude_paths,
        })
    }
}

fn config_desktop(profile_root: &Path) -> Map<String, Value> {
    let raw = hermes_config::profile_config::read_config(profile_root).unwrap_or_default();
    let merged = hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
    hermes_config::document::get_path(&merged, "desktop")
        .ok()
        .flatten()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    let mut out = Vec::new();
    for item in items {
        if let Some(text) = item.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    Some(out)
}

fn policy_from_value(
    profile_root: &Path,
    incoming: Option<&Map<String, Value>>,
) -> DiscoveryPolicy {
    let defaults = config_desktop(profile_root);
    let source: Map<String, Value> = incoming.cloned().unwrap_or(defaults);
    let get = |short: &str, long: &str| -> Option<&Value> {
        source.get(short).or_else(|| source.get(long))
    };
    let enabled = get("enabled", "repo_scan_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let roots = string_list(get("roots", "repo_scan_roots")).unwrap_or_default();
    let exclude_paths =
        string_list(get("exclude_paths", "repo_scan_exclude_paths")).unwrap_or_default();
    DiscoveryPolicy {
        enabled,
        roots,
        exclude_paths,
    }
}

fn discovery_policy(profile_root: &Path) -> DiscoveryPolicy {
    policy_from_value(profile_root, None)
}

fn normalized_policy_paths(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = values
        .iter()
        .map(|raw| {
            normalize_path_buf(&expand_path(raw))
                .to_string_lossy()
                .into_owned()
        })
        .map(|path| case_key(&path))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn policy_key(policy: &DiscoveryPolicy) -> String {
    json!({
        "enabled": policy.enabled,
        "roots": normalized_policy_paths(&policy.roots),
        "exclude_paths": normalized_policy_paths(&policy.exclude_paths),
    })
    .to_string()
}

fn policy_is_default(policy: &DiscoveryPolicy) -> bool {
    policy.enabled && policy.roots.is_empty() && policy.exclude_paths.is_empty()
}

fn path_excluded(path: &Path, excludes: &[String]) -> bool {
    let path_text = case_key(&path.to_string_lossy());
    excludes.iter().any(|exclude| {
        let exclude = case_key(&normalize_path_buf(&expand_path(exclude)).to_string_lossy());
        !exclude.is_empty()
            && (path_text == exclude
                || path_text.starts_with(&format!(
                    "{}{}",
                    exclude.trim_end_matches(['/', '\\']),
                    std::path::MAIN_SEPARATOR
                )))
    })
}

fn scan_discovered_repos(profile_root: &Path, policy: &DiscoveryPolicy, policy_key_value: &str) {
    let excludes = policy.exclude_paths.clone();
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut authoritative = true;
    const MAX_REPOS: usize = 500;
    const MAX_DEPTH: usize = 8;

    fn walk(
        root: &Path,
        dir: &Path,
        depth: usize,
        excludes: &[String],
        seen: &mut HashSet<String>,
        pairs: &mut Vec<(String, Option<String>)>,
        authoritative: &mut bool,
    ) {
        if pairs.len() >= 500 {
            *authoritative = false;
            return;
        }
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            *authoritative = false;
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        let has_git = children
            .iter()
            .any(|child| child.file_name().and_then(|n| n.to_str()) == Some(".git"));
        if has_git && dir != root {
            let key = case_key(&normalize_path_buf(dir).to_string_lossy());
            if seen.insert(key) {
                let label = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned();
                pairs.push((
                    normalize_path_buf(dir).to_string_lossy().into_owned(),
                    Some(label),
                ));
            }
            return;
        }
        for child in children {
            let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&child) else {
                continue;
            };
            if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
                continue;
            }
            if path_excluded(&child, excludes) {
                continue;
            }
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            walk(
                root,
                &child,
                depth + 1,
                excludes,
                seen,
                pairs,
                authoritative,
            );
            if pairs.len() >= 500 {
                *authoritative = false;
                break;
            }
        }
    }

    for raw in &policy.roots {
        let root = normalize_path_buf(&expand_path(raw));
        if !root.is_dir() {
            authoritative = false;
            continue;
        }
        // A repo root itself may be the configured root.
        let has_git = root.join(".git").exists();
        if has_git {
            let key = case_key(&root.to_string_lossy());
            if seen.insert(key) {
                pairs.push((
                    root.to_string_lossy().into_owned(),
                    root.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned),
                ));
            }
            continue;
        }
        walk(
            &root,
            &root,
            0,
            &excludes,
            &mut seen,
            &mut pairs,
            &mut authoritative,
        );
        if pairs.len() >= MAX_REPOS {
            authoritative = false;
            break;
        }
    }
    if !pairs.is_empty() {
        let _ = store::store_record_discovered_repos(
            profile_root,
            &pairs,
            authoritative,
            Some(policy_key_value),
        );
    }
}

fn repo_root_key(path: &str) -> String {
    let normalized = normalize_path_buf(&expand_path(path));
    let canonical = normalized.canonicalize().unwrap_or(normalized);
    case_key(&canonical.to_string_lossy())
}

fn discover_repos_payload(
    profile_root: &Path,
    policy: &DiscoveryPolicy,
) -> Result<Vec<Value>, RpcError> {
    let mut repos: BTreeMap<String, (String, String, u64, f64)> = BTreeMap::new();
    let usages = hermes_sqlite::distinct_session_cwds(profile_root)
        .map_err(|e| RpcError::new(E_PROJECTS, e.to_string()))?;
    for usage in usages {
        let Some(root) = git_common_root(&usage.cwd) else {
            continue;
        };
        if is_repo_junk(&root, profile_root) {
            continue;
        }
        let display_root = normalize_path_buf(Path::new(&root))
            .canonicalize()
            .unwrap_or_else(|_| normalize_path_buf(Path::new(&root)))
            .to_string_lossy()
            .into_owned();
        let entry = repos.entry(repo_root_key(&root)).or_insert_with(|| {
            (
                display_root.clone(),
                Path::new(&display_root)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(display_root.as_str())
                    .to_owned(),
                0,
                0.0,
            )
        });
        entry.2 = entry.2.saturating_add(usage.sessions);
        entry.3 = entry.3.max(usage.last_active);
    }
    if policy.enabled {
        let cached = store::store_list_discovered_repos(profile_root)
            .map_err(|e| RpcError::new(E_PROJECTS, e))?;
        for entry in cached {
            let Some(root) = entry.get("root").and_then(Value::as_str) else {
                continue;
            };
            if root.is_empty() || is_repo_junk(root, profile_root) {
                continue;
            }
            let label = entry
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    Path::new(root)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(root)
                        .to_owned()
                });
            let item = repos
                .entry(repo_root_key(root))
                .or_insert_with(|| (root.to_owned(), label.clone(), 0, 0.0));
            if item.1.is_empty() {
                item.1 = label;
            }
        }
    }
    let mut rows: Vec<Value> = repos
        .into_values()
        .map(|(root, label, sessions, last_active)| {
            json!({
                "root": root,
                "label": label,
                "sessions": sessions,
                "last_active": last_active,
            })
        })
        .collect();
    rows.sort_by(|left, right| {
        let la = left
            .get("last_active")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let ra = right
            .get("last_active")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        ra.total_cmp(&la).then_with(|| {
            left.get("root")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(right.get("root").and_then(Value::as_str).unwrap_or(""))
        })
    });
    Ok(rows)
}

// ── project tree ────────────────────────────────────────────────────────────

fn session_json(row: &hermes_sqlite::ProjectTreeSession) -> Value {
    json!({
        "id": row.id,
        "_lineage_root_id": null,
        "_lineage_ids": null,
        "parent_session_id": row.parent_session_id,
        "title": row.title,
        "preview": row.preview,
        "started_at": row.started_at,
        "ended_at": row.ended_at,
        "last_active": row.last_active,
        "source": row.source,
        "archived": row.archived,
        "message_count": row.message_count,
        "tool_call_count": row.tool_call_count,
        "input_tokens": row.input_tokens,
        "output_tokens": row.output_tokens,
        "actual_cost_usd": row.actual_cost_usd,
        "estimated_cost_usd": row.estimated_cost_usd,
        "model": row.model,
        "is_active": false,
        "cwd": row.cwd,
        "git_branch": row.git_branch,
        "git_repo_root": row.git_repo_root,
    })
}

fn row_string(row: &Value, key: &str) -> String {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn row_time(row: &Value) -> f64 {
    row.get("last_active")
        .and_then(Value::as_f64)
        .or_else(|| row.get("started_at").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

fn session_repo_root(row: &Value) -> String {
    let cwd = row_string(row, "cwd");
    if !cwd.is_empty()
        && let Some(root) = git_common_root(&cwd)
    {
        return root;
    }
    row_string(row, "git_repo_root")
}

fn compare_path(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| normalize_path_buf(path))
}

fn folder_index(projects: &[Value]) -> Vec<(String, String, usize)> {
    let mut folders: Vec<(String, String, usize)> = Vec::new();
    for project in projects {
        let id = row_string(project, "id");
        let Some(rows) = project.get("folders").and_then(Value::as_array) else {
            continue;
        };
        for folder in rows {
            let path = row_string(folder, "path");
            if path.is_empty() {
                continue;
            }
            let normalized = compare_path(&normalize_path_buf(&expand_path(&path)));
            let depth = normalized.components().count();
            folders.push((id.clone(), normalized.to_string_lossy().into_owned(), depth));
        }
    }
    folders
}

fn project_for_path(folders: &[(String, String, usize)], path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    let target = compare_path(&normalize_path_buf(&expand_path(path)));
    let mut best: Option<(usize, String)> = None;
    for (id, folder, depth) in folders {
        let folder_path = Path::new(folder);
        if (target == folder_path || target.starts_with(folder_path))
            && best
                .as_ref()
                .is_none_or(|(best_depth, _)| *depth > *best_depth)
        {
            best = Some((*depth, id.clone()));
        }
    }
    best.map(|(_, id)| id)
}

fn build_repos(sessions: &[Value], folders: &[String], hydrate: bool) -> Vec<Value> {
    #[derive(Clone)]
    struct Lane {
        repo_key: String,
        repo_label: String,
        id: String,
        label: String,
        path: Option<String>,
        is_main: bool,
        is_kanban: bool,
        is_git: bool,
        sessions: Vec<Value>,
    }
    let mut lanes: BTreeMap<String, Lane> = BTreeMap::new();
    for session in sessions {
        let cwd = row_string(session, "cwd");
        let repo_root = session_repo_root(session);
        let anchor = if !cwd.is_empty() {
            cwd.clone()
        } else {
            repo_root.clone()
        };
        if anchor.is_empty() {
            continue;
        }
        let branch = {
            let recorded = row_string(session, "git_branch");
            if !recorded.is_empty() {
                recorded
            } else {
                let probed = git_branch(&cwd);
                if probed.is_empty() {
                    "main".to_owned()
                } else {
                    probed
                }
            }
        };
        let is_git = !repo_root.is_empty();
        let (repo_key, lane_id, lane_label, lane_path, is_main, is_kanban) = if is_git {
            let repo_key = repo_root.clone();
            let repo_path = Path::new(&repo_key);
            let cwd_path = normalize_path_buf(&expand_path(&anchor));
            let qa_worktree = cwd_path
                .strip_prefix(repo_path)
                .ok()
                .and_then(|relative| relative.components().next())
                .and_then(|component| component.as_os_str().to_str())
                == Some(".worktrees");
            let worktree_name = if cwd_path != repo_path {
                cwd_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned()
            } else {
                String::new()
            };
            let is_kanban = qa_worktree
                && worktree_name.starts_with("t_")
                && worktree_name[2..].chars().all(|ch| ch.is_ascii_hexdigit());
            if is_kanban {
                (
                    repo_key.clone(),
                    format!("{repo_key}::kanban"),
                    "kanban".to_owned(),
                    Some(repo_path.join(".worktrees").to_string_lossy().into_owned()),
                    false,
                    true,
                )
            } else if cwd_path != repo_path && !worktree_name.is_empty() {
                (
                    repo_key,
                    cwd_path.to_string_lossy().into_owned(),
                    worktree_name,
                    Some(cwd_path.to_string_lossy().into_owned()),
                    false,
                    false,
                )
            } else {
                (
                    repo_key.clone(),
                    format!("{repo_key}::branch::{branch}"),
                    branch.clone(),
                    Some(repo_key),
                    true,
                    false,
                )
            }
        } else {
            let base = Path::new(&anchor)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&anchor)
                .to_owned();
            (
                anchor.clone(),
                format!("{anchor}::branch::main"),
                base,
                Some(anchor.clone()),
                true,
                false,
            )
        };
        let label_repo = Path::new(&repo_key)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&repo_key)
            .to_owned();
        let key = lane_id.to_ascii_lowercase();
        let lane = lanes.entry(key).or_insert_with(|| Lane {
            repo_key,
            repo_label: label_repo,
            id: lane_id,
            label: lane_label,
            path: lane_path,
            is_main,
            is_kanban,
            is_git,
            sessions: Vec::new(),
        });
        if hydrate {
            lane.sessions.push(session.clone());
        }
    }
    let mut by_repo: BTreeMap<String, Vec<Lane>> = BTreeMap::new();
    for lane in lanes.into_values() {
        by_repo
            .entry(case_key(&lane.repo_key))
            .or_default()
            .push(lane);
    }
    let mut repos: Vec<Value> = Vec::new();
    for (_, mut repo_lanes) in by_repo {
        let first = repo_lanes[0].clone();
        let mut repo_sessions = 0usize;
        for lane in &mut repo_lanes {
            lane.sessions
                .sort_by(|left, right| row_time(right).total_cmp(&row_time(left)));
            repo_sessions += lane.sessions.len();
        }
        repo_lanes.sort_by(|left, right| {
            let left_trunk = left.is_main
                && matches!(left.label.as_str(), "main" | "master" | "trunk" | "develop");
            let right_trunk = right.is_main
                && matches!(
                    right.label.as_str(),
                    "main" | "master" | "trunk" | "develop"
                );
            (left.is_kanban, !left_trunk, left.label.to_ascii_lowercase()).cmp(&(
                right.is_kanban,
                !right_trunk,
                right.label.to_ascii_lowercase(),
            ))
        });
        let groups: Vec<Value> = repo_lanes
            .into_iter()
            .map(|lane| {
                json!({
                    "id": lane.id,
                    "label": lane.label,
                    "path": lane.path,
                    "isMain": lane.is_main,
                    "isKanban": lane.is_kanban,
                    "isGit": lane.is_git,
                    "sessions": lane.sessions,
                })
            })
            .collect();
        repos.push(json!({
            "id": first.repo_key,
            "label": first.repo_label,
            "path": first.repo_key,
            "groups": groups,
            "sessionCount": repo_sessions,
        }));
    }
    // Ensure every declared project folder shows as a repo even with zero sessions.
    for folder in folders {
        let root = git_common_root(folder).unwrap_or_else(|| {
            compare_path(&expand_path(folder))
                .to_string_lossy()
                .into_owned()
        });
        let key = case_key(&root);
        let exists = repos.iter().any(|repo| {
            repo.get("id")
                .or_else(|| repo.get("path"))
                .and_then(Value::as_str)
                .is_some_and(|value| case_key(value) == key)
        });
        if exists {
            continue;
        }
        let label = Path::new(&root)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&root)
            .to_owned();
        let lane_id = format!("{root}::branch::main");
        repos.push(json!({
            "id": root,
            "label": label,
            "path": root,
            "groups": [{
                "id": lane_id,
                "label": "main",
                "path": root,
                "isMain": true,
                "isKanban": false,
                "isGit": true,
                "sessions": [],
            }],
            "sessionCount": 0,
        }));
    }
    repos
}

#[allow(clippy::too_many_arguments)]
fn project_node(
    id: &str,
    label: &str,
    path: Option<&str>,
    sessions: &[Value],
    preview_limit: usize,
    hydrate: bool,
    folders: &[String],
    flags: Value,
) -> Value {
    let mut sorted = sessions.to_vec();
    sorted.sort_by(|left, right| row_time(right).total_cmp(&row_time(left)));
    let repos = build_repos(&sorted, folders, hydrate);
    let previews: Vec<Value> = if preview_limit == 0 {
        Vec::new()
    } else {
        sorted.iter().take(preview_limit).cloned().collect()
    };
    let last_active = sorted.iter().map(row_time).fold(0.0_f64, f64::max);
    let total_tokens: u64 = sorted
        .iter()
        .map(|row| {
            row.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
                + row
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
        })
        .sum();
    let total_cost: f64 = sorted
        .iter()
        .map(|row| {
            row.get("actual_cost_usd")
                .and_then(Value::as_f64)
                .or_else(|| row.get("estimated_cost_usd").and_then(Value::as_f64))
                .unwrap_or(0.0)
        })
        .sum();
    let ids: Vec<String> = sorted.iter().map(|row| row_string(row, "id")).collect();
    let mut node = json!({
        "id": id,
        "label": label,
        "path": path,
        "color": null,
        "icon": null,
        "isAuto": false,
        "isNoProject": false,
        "sessionCount": sorted.len(),
        "lastActive": last_active,
        "totalTokens": total_tokens,
        "totalCostUsd": total_cost,
        "repos": repos,
        "previewSessions": previews,
        "sessionIds": ids,
    });
    if let (Some(target), Some(flags)) = (node.as_object_mut(), flags.as_object()) {
        for (key, value) in flags {
            target.insert(key.clone(), value.clone());
        }
    }
    node
}

fn build_tree(
    profile_root: &Path,
    preview_limit: usize,
    hydrate: bool,
    session_limit: u32,
    include_discovered: bool,
) -> Result<(Vec<Value>, Option<String>), RpcError> {
    let policy = discovery_policy(profile_root);
    let projects = store::store_list_projects(profile_root, false)
        .map_err(|e| RpcError::new(E_PROJECTS, e))?;
    let active_id =
        store::store_active_id(profile_root).map_err(|e| RpcError::new(E_PROJECTS, e))?;
    let stored_sessions =
        hermes_sqlite::project_tree_sessions(profile_root, session_limit, EXCLUDED_SOURCES)
            .map_err(|e| RpcError::new(E_PROJECTS, e.to_string()))?;
    let sessions: Vec<Value> = stored_sessions.iter().map(session_json).collect();
    let folders = folder_index(&projects);
    let mut by_project: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut unowned: Vec<Value> = Vec::new();
    for session in sessions {
        let cwd = row_string(&session, "cwd");
        let repo_root = session_repo_root(&session);
        let mut owner: Option<(usize, String)> = None;
        for candidate in [cwd.as_str(), repo_root.as_str()] {
            if candidate.is_empty() {
                continue;
            }
            if let Some(id) = project_for_path(&folders, candidate) {
                let depth = folders
                    .iter()
                    .filter(|(folder_id, _, _)| folder_id == &id)
                    .filter(|(_, folder, _)| {
                        let target = compare_path(&normalize_path_buf(&expand_path(candidate)));
                        let folder_path = Path::new(folder);
                        target == folder_path || target.starts_with(folder_path)
                    })
                    .map(|(_, _, depth)| *depth)
                    .max()
                    .unwrap_or(0);
                if owner.as_ref().is_none_or(|(best, _)| depth > *best) {
                    owner = Some((depth, id));
                }
            }
        }
        match owner {
            Some((_, id)) => by_project.entry(id).or_default().push(session),
            None => unowned.push(session),
        }
    }

    let mut result: Vec<Value> = Vec::new();
    let mut seen_roots: HashSet<String> = HashSet::new();
    let mut scoped: Vec<String> = Vec::new();
    for project in &projects {
        let id = row_string(project, "id");
        let assigned = by_project.get(&id).cloned().unwrap_or_default();
        for row in &assigned {
            scoped.push(row_string(row, "id"));
        }
        let label = row_string(project, "name");
        let primary = project
            .get("primary_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let folder_paths: Vec<String> = project
            .get("folders")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .map(|row| row_string(row, "path"))
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let mut node = project_node(
            &id,
            if label.is_empty() { &id } else { &label },
            primary.as_deref(),
            &assigned,
            preview_limit,
            hydrate,
            &folder_paths,
            json!({
                "color": project.get("color").cloned().unwrap_or(Value::Null),
                "icon": project.get("icon").cloned().unwrap_or(Value::Null),
            }),
        );
        let _ = &mut node;
        result.push(node);
    }

    // Auto projects from unowned sessions.
    let mut by_auto: BTreeMap<String, (String, Vec<Value>)> = BTreeMap::new();
    let mut homeless: Vec<Value> = Vec::new();
    for session in unowned {
        let cwd = row_string(&session, "cwd");
        let mut root = session_repo_root(&session);
        if root.is_empty() && !cwd.is_empty() && !is_session_cwd_junk(&cwd, profile_root) {
            root = normalize_path_buf(&expand_path(&cwd))
                .to_string_lossy()
                .into_owned();
        }
        if root.is_empty() || is_repo_junk(&root, profile_root) || !Path::new(&root).is_dir() {
            homeless.push(session);
            continue;
        }
        let key = case_key(&root);
        by_auto
            .entry(key)
            .or_insert_with(|| (root.clone(), Vec::new()))
            .1
            .push(session);
    }
    for (key, (root, auto_sessions)) in by_auto {
        if seen_roots.contains(&key) {
            homeless.extend(auto_sessions);
            continue;
        }
        seen_roots.insert(key);
        for row in &auto_sessions {
            scoped.push(row_string(row, "id"));
        }
        let label = Path::new(&root)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&root)
            .to_owned();
        let folders = vec![root.clone()];
        result.push(project_node(
            &root,
            &label,
            Some(&root),
            &auto_sessions,
            preview_limit,
            hydrate,
            &folders,
            json!({"isAuto": true}),
        ));
    }

    if include_discovered && policy.enabled {
        let repos = discover_repos_payload(profile_root, &policy)?;
        for repo in repos {
            let root = row_string(&repo, "root");
            if root.is_empty() {
                continue;
            }
            let key = case_key(&root);
            if seen_roots.contains(&key)
                || is_repo_junk(&root, profile_root)
                || project_for_path(&folders, &root).is_some()
            {
                continue;
            }
            seen_roots.insert(key);
            let label = repo
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    Path::new(&root)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&root)
                        .to_owned()
                });
            result.push(json!({
                "id": root,
                "label": label,
                "path": root,
                "color": null,
                "icon": null,
                "isAuto": true,
                "isNoProject": false,
                "sessionCount": repo.get("sessions").cloned().unwrap_or(json!(0)),
                "lastActive": repo.get("last_active").cloned().unwrap_or(json!(0.0)),
                "totalTokens": 0,
                "totalCostUsd": 0.0,
                "repos": [{
                    "id": root,
                    "label": label,
                    "path": root,
                    "groups": [],
                    "sessionCount": 0,
                }],
                "previewSessions": [],
                "sessionIds": [],
            }));
        }
    }

    if !homeless.is_empty() {
        homeless.sort_by(|left, right| row_time(right).total_cmp(&row_time(left)));
        for row in &homeless {
            scoped.push(row_string(row, "id"));
        }
        let last_active = homeless.iter().map(row_time).fold(0.0_f64, f64::max);
        let total_tokens: u64 = homeless
            .iter()
            .map(|row| {
                row.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
                    + row
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
            })
            .sum();
        let total_cost: f64 = homeless
            .iter()
            .map(|row| {
                row.get("actual_cost_usd")
                    .and_then(Value::as_f64)
                    .or_else(|| row.get("estimated_cost_usd").and_then(Value::as_f64))
                    .unwrap_or(0.0)
            })
            .sum();
        let previews: Vec<Value> = if preview_limit == 0 {
            Vec::new()
        } else {
            homeless.iter().take(preview_limit).cloned().collect()
        };
        let ids: Vec<String> = homeless.iter().map(|row| row_string(row, "id")).collect();
        let home = json!({
            "id": NO_PROJECT_ID,
            "label": "Home",
            "path": null,
            "color": null,
            "icon": null,
            "isAuto": false,
            "isNoProject": true,
            "sessionCount": homeless.len(),
            "lastActive": last_active,
            "totalTokens": total_tokens,
            "totalCostUsd": total_cost,
            "repos": [{
                "id": NO_PROJECT_ID,
                "label": "Home",
                "path": null,
                "groups": [{
                    "id": NO_PROJECT_ID,
                    "label": "Home",
                    "path": null,
                    "isMain": false,
                    "isKanban": false,
                    "isGit": false,
                    "sessions": if hydrate { homeless } else { Vec::new() },
                }],
                "sessionCount": ids.len(),
            }],
            "previewSessions": previews,
            "sessionIds": ids,
        });
        result.insert(0, home);
    }
    Ok((result, active_id))
}
