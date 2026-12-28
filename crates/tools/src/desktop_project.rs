//! Model-facing `desktop_project` tool: create, switch and list desktop Projects.
//!
//! Mirrors upstream `tools/project_tools.py` over the per-profile `projects.db` store
//! (`hermes_cli/projects_db.py`): the same schema subset (`projects`, `project_folders`,
//! `project_meta`), idempotent create by primary path, slug collision suffixes, exact-then-
//! case-insensitive switch resolution, profile-global active pointer updates, and a bounded
//! workspace-move verdict through [`crate::desktop_ui::DesktopBackend`].
//!
//! Known gaps: live per-session cwd tracking (`cwd_source` overrides / gateway policy) is not
//! ported, so `list` reports the profile active pointer and a switch only moves a session when a
//! backend implements `move_workspace` and the tool has a session id.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::desktop_ui::{DesktopBackend, NoDesktop, WorkspaceMove};

pub const TOOL: &str = "desktop_project";

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS projects (
    id            TEXT PRIMARY KEY,
    slug          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    description   TEXT,
    icon          TEXT,
    color         TEXT,
    board_slug    TEXT,
    primary_path  TEXT,
    created_at    INTEGER NOT NULL,
    archived      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS project_folders (
    project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    label       TEXT,
    is_primary  INTEGER NOT NULL DEFAULT 0,
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (project_id, path)
);
CREATE INDEX IF NOT EXISTS idx_project_folders_path ON project_folders(path);
CREATE TABLE IF NOT EXISTS project_meta (
    key    TEXT PRIMARY KEY,
    value  TEXT
);
CREATE TABLE IF NOT EXISTS discovered_repos (
    root       TEXT PRIMARY KEY,
    label      TEXT,
    last_seen  INTEGER NOT NULL
);
";

/// Upstream `PROJECT_TOOLS` schema (`desktop_project`).
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Create or switch desktop Projects (named workspaces). create: make one; pass path to anchor it to a repo/folder. This chat stays where it is and the active project is unchanged. switch: move this chat into an existing project by name/slug/id (the chat's workspace moves there, the sidebar follows); the intentional way to move the session, not `cd`. list: all projects + which one this chat is in.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "switch", "list"]},
                "name": {"type": "string", "description": "create: human name. switch: name, slug, or id."},
                "path": {"type": "string", "description": "create: repo/folder to anchor to."}
            },
            "required": ["action"]
        }
    })
}

pub struct DesktopProjectTool {
    pub profile: PathBuf,
    pub backend: Arc<dyn DesktopBackend>,
    pub session_id: Option<String>,
}

impl DesktopProjectTool {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            backend: Arc::new(NoDesktop),
            session_id: None,
        }
    }

    pub fn with_backend(&self, backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend,
            session_id: self.session_id.clone(),
        }
    }

    pub fn with_session_id(&self, session_id: Option<String>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend: Arc::clone(&self.backend),
            session_id,
        }
    }

    pub fn definition(&self) -> Value {
        definition()
    }

    pub fn invoke(&self, arguments: &Value) -> String {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match action {
            "list" => self.list(),
            "create" => self.create(
                arguments.get("name").and_then(Value::as_str).unwrap_or(""),
                arguments.get("path").and_then(Value::as_str),
            ),
            "switch" => self.switch(arguments.get("name").and_then(Value::as_str).unwrap_or("")),
            _ => json!({"success": false, "error": "action must be one of: create, switch, list."})
                .to_string(),
        }
    }

    fn connect(&self) -> Result<Connection, String> {
        std::fs::create_dir_all(&self.profile)
            .map_err(|error| format!("open projects store: {error}"))?;
        let connection = Connection::open(self.profile.join("projects.db"))
            .map_err(|error| format!("open projects store: {error}"))?;
        connection
            .execute_batch(SCHEMA_SQL)
            .map_err(|error| format!("initialize projects store: {error}"))?;
        // Additive columns for older stores (upstream `_OPTIONAL_PROJECT_COLUMNS`).
        for column in ["board_slug", "primary_path", "icon", "color"] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name = ?1)",
                    [column],
                    |row| row.get(0),
                )
                .map_err(|error| format!("inspect projects store: {error}"))?;
            if !exists {
                connection
                    .execute(
                        &format!("ALTER TABLE projects ADD COLUMN {column} TEXT"),
                        [],
                    )
                    .map_err(|error| format!("migrate projects store: {error}"))?;
            }
        }
        Ok(connection)
    }

    fn list(&self) -> String {
        let result = (|| -> Result<Value, String> {
            let connection = self.connect()?;
            let active_id: Option<String> = connection
                .query_row(
                    "SELECT value FROM project_meta WHERE key = 'active_id'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .flatten();
            let mut statement = connection
                .prepare(
                    "SELECT id, slug, name, primary_path FROM projects WHERE archived = 0 ORDER BY created_at ASC, id ASC",
                )
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(|error| error.to_string())?;
            let mut projects = Vec::new();
            for row in rows {
                let (id, slug, name, primary_path) = row.map_err(|error| error.to_string())?;
                let primary = match primary_path.filter(|path| !path.is_empty()) {
                    Some(path) => Some(path),
                    None => folder_primary(&connection, &id)?,
                };
                let active = active_id.as_deref() == Some(id.as_str());
                projects.push(json!({
                    "id": id,
                    "slug": slug,
                    "name": name,
                    "primary_path": primary,
                    "active": active,
                }));
            }
            Ok(json!({"active_id": active_id, "projects": projects}))
        })();
        match result {
            Ok(value) => value.to_string(),
            Err(error) => json!({"success": false, "error": error}).to_string(),
        }
    }

    fn create(&self, name: &str, path: Option<&str>) -> String {
        let result = (|| -> Result<Value, String> {
            let name = name.trim();
            if name.is_empty() {
                return Ok(json!({"success": false, "error": "name is required"}));
            }
            let folder = path
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(normalize_path);
            let mut connection = self.connect()?;
            if let Some(folder) = folder.as_deref()
                && let Some(existing) = find_by_primary_path(&connection, folder)?
            {
                let primary = project_primary(&connection, &existing.id, existing.primary_path)?;
                return Ok(json!({
                    "success": true,
                    "id": existing.id,
                    "slug": existing.slug,
                    "name": existing.name,
                    "primary_path": primary,
                }));
            }
            let now = now_secs();
            let id = format!("p_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let slug = unique_slug(&connection, &slugify(name))?;
            let transaction = connection
                .transaction()
                .map_err(|error| error.to_string())?;
            transaction
                .execute(
                    "INSERT INTO projects (id, slug, name, description, icon, color, board_slug, primary_path, created_at, archived) \
                     VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, ?4, ?5, 0)",
                    params![id, slug, name, folder, now],
                )
                .map_err(|error| error.to_string())?;
            if let Some(folder) = folder.as_deref() {
                transaction
                    .execute(
                        "INSERT INTO project_folders (project_id, path, label, is_primary, added_at) \
                         VALUES (?1, ?2, NULL, 1, ?3)",
                        params![id, folder, now],
                    )
                    .map_err(|error| error.to_string())?;
            }
            transaction.commit().map_err(|error| error.to_string())?;
            Ok(json!({
                "success": true,
                "id": id,
                "slug": slug,
                "name": name,
                "primary_path": folder,
            }))
        })();
        match result {
            Ok(value) => value.to_string(),
            Err(error) => json!({"success": false, "error": error}).to_string(),
        }
    }

    fn switch(&self, token: &str) -> String {
        let result = (|| -> Result<Value, String> {
            let token = token.trim();
            let connection = self.connect()?;
            let Some(project) = resolve_project(&connection, token)? else {
                return Ok(
                    json!({"success": false, "error": format!("no project matching '{token}'")}),
                );
            };
            let primary = project_primary(&connection, &project.id, project.primary_path.clone())?;
            let (moved, reason) = self.apply_workspace(&primary, &project.name);
            let moved_value = match &moved {
                MoveVerdict::Moved => json!(true),
                MoveVerdict::Pending => json!("pending"),
                MoveVerdict::NotMoved(_) => json!(false),
            };
            if !matches!(&moved, MoveVerdict::Moved | MoveVerdict::Pending) {
                connection
                    .execute(
                        "INSERT INTO project_meta (key, value) VALUES ('active_id', ?1) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [project.id.as_str()],
                    )
                    .map_err(|error| error.to_string())?;
            }
            let mut result = json!({
                "success": true,
                "id": project.id,
                "slug": project.slug,
                "name": project.name,
                "primary_path": primary,
                "moved": moved_value,
            });
            if let Some(reason) = reason {
                result["not_moved_reason"] = json!(reason);
            }
            if matches!(&moved, MoveVerdict::Pending) {
                result["note"] = json!(format!(
                    "This chat moves to {} when this turn ends; commands in this turn still run in the current folder. If the folder is gone by then, the chat stays put.",
                    primary.unwrap_or_default()
                ));
            }
            Ok(result)
        })();
        match result {
            Ok(value) => value.to_string(),
            Err(error) => json!({"success": false, "error": error}).to_string(),
        }
    }

    fn apply_workspace(&self, path: &Option<String>, name: &str) -> (MoveVerdict, Option<String>) {
        let Some(path) = path.as_deref().filter(|path| !path.is_empty()) else {
            return (
                MoveVerdict::NotMoved(String::new()),
                Some("project has no folder".to_owned()),
            );
        };
        let Some(session) = self
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|session| !session.is_empty())
        else {
            return (
                MoveVerdict::NotMoved(String::new()),
                Some("no calling session".to_owned()),
            );
        };
        match self.backend.move_workspace(session, path, name) {
            Ok(WorkspaceMove::Moved) => (MoveVerdict::Moved, None),
            Ok(WorkspaceMove::Pending) => (MoveVerdict::Pending, None),
            Ok(WorkspaceMove::NotMoved(reason)) => {
                (MoveVerdict::NotMoved(String::new()), Some(reason))
            }
            Err(error) => (
                MoveVerdict::NotMoved(String::new()),
                Some(format!("workspace move failed: {error}")),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MoveVerdict {
    Moved,
    Pending,
    NotMoved(String),
}

struct ProjectRow {
    id: String,
    slug: String,
    name: String,
    primary_path: Option<String>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut previous_dash = false;
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            previous_dash = false;
        } else if !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }
    let trimmed = slug.trim_matches(['-', '_']);
    let capped: String = trimmed.chars().take(64).collect();
    let trimmed = capped.trim_matches(['-', '_']).to_owned();
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed
    }
}

fn unique_slug(connection: &Connection, candidate: &str) -> Result<String, String> {
    let mut number = 1;
    let mut slug = candidate.to_owned();
    loop {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE slug = ?1)",
                [slug.as_str()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if !exists {
            return Ok(slug);
        }
        number += 1;
        let suffix = format!("-{number}");
        let max_prefix = 64usize.saturating_sub(suffix.len());
        let prefix: String = candidate.chars().take(max_prefix).collect();
        let prefix = prefix.trim_end_matches(['-', '_']);
        slug = format!("{prefix}{suffix}");
    }
}

fn normalize_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix('~') {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        let rest = rest.strip_prefix('/').unwrap_or(rest);
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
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
    let rendered = normalized.to_string_lossy().into_owned();
    if rendered.len() > 1 {
        rendered.trim_end_matches(['/', '\\']).to_owned()
    } else {
        rendered
    }
}

fn folder_primary(connection: &Connection, project_id: &str) -> Result<Option<String>, String> {
    connection
        .query_row(
            "SELECT path FROM project_folders WHERE project_id = ?1 ORDER BY is_primary DESC, added_at ASC LIMIT 1",
            [project_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())
}

fn project_primary(
    connection: &Connection,
    project_id: &str,
    primary_path: Option<String>,
) -> Result<Option<String>, String> {
    match primary_path.filter(|path| !path.is_empty()) {
        Some(path) => Ok(Some(path)),
        None => folder_primary(connection, project_id),
    }
}

fn find_by_primary_path(connection: &Connection, path: &str) -> Result<Option<ProjectRow>, String> {
    let mut statement = connection
        .prepare(
            "SELECT id, slug, name, primary_path FROM projects WHERE archived = 0 ORDER BY created_at ASC",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(ProjectRow {
                id: row.get(0)?,
                slug: row.get(1)?,
                name: row.get(2)?,
                primary_path: row.get(3)?,
            })
        })
        .map_err(|error| error.to_string())?;
    for row in rows {
        let row = row.map_err(|error| error.to_string())?;
        let primary = project_primary(connection, &row.id, row.primary_path.clone())?;
        if let Some(primary) = primary
            && normalize_path(&primary) == normalize_path(path)
        {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

fn resolve_project(connection: &Connection, token: &str) -> Result<Option<ProjectRow>, String> {
    if token.is_empty() {
        return Ok(None);
    }
    let mut statement = connection
        .prepare("SELECT id, slug, name, primary_path FROM projects ORDER BY created_at ASC")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(ProjectRow {
                id: row.get(0)?,
                slug: row.get(1)?,
                name: row.get(2)?,
                primary_path: row.get(3)?,
            })
        })
        .map_err(|error| error.to_string())?;
    let projects: Vec<ProjectRow> = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    if let Some(exact) = projects
        .iter()
        .find(|project| project.id == token || project.slug == token || project.name == token)
    {
        return Ok(Some(ProjectRow {
            id: exact.id.clone(),
            slug: exact.slug.clone(),
            name: exact.name.clone(),
            primary_path: exact.primary_path.clone(),
        }));
    }
    let lower = token.to_lowercase();
    Ok(projects.into_iter().find(|project| {
        project.slug.to_lowercase() == lower || project.name.to_lowercase() == lower
    }))
}

/// Persist scanned `(root, label)` repository rows into the profile's `projects.db` discovery
/// cache (creating the lightweight schema when needed). `replace` is authoritative: stale rows
/// are deleted first; a partial scan merges. Returns the number of rows written.
pub fn record_discovered_repos(
    profile: &Path,
    repos: &[(String, String)],
    replace: bool,
) -> Result<usize, String> {
    if repos.is_empty() && !replace {
        return Ok(0);
    }
    let path = profile.join("projects.db");
    let connection = Connection::open(&path).map_err(|error| error.to_string())?;
    connection
        .execute_batch(SCHEMA_SQL)
        .map_err(|error| error.to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    if replace {
        transaction
            .execute("DELETE FROM discovered_repos", [])
            .map_err(|error| error.to_string())?;
    }
    let mut written = 0usize;
    for (root, label) in repos {
        let root = root.trim();
        if root.is_empty() {
            continue;
        }
        let label = if label.trim().is_empty() {
            Path::new(root)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(root)
                .to_owned()
        } else {
            label.trim().to_owned()
        };
        transaction
            .execute(
                "INSERT INTO discovered_repos(root, label, last_seen) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(root) DO UPDATE SET label = excluded.label, last_seen = excluded.last_seen",
                params![root, label, now],
            )
            .map_err(|error| error.to_string())?;
        written += 1;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(written)
}

/// Read the profile's `projects.db` (when present) into the dashboard chat workspace picker
/// shape: active projects with their folders plus cached discovered git roots. Missing tables
/// or an absent store contribute empty lists; this never creates the database.
pub fn dashboard_workspace_listing(profile: &Path) -> Result<Value, String> {
    let path = profile.join("projects.db");
    let mut projects = Vec::new();
    let mut repos = Vec::new();
    if !path.is_file() {
        return Ok(json!({"projects": projects, "repos": repos}));
    }
    let connection = Connection::open(&path).map_err(|error| error.to_string())?;
    let table_exists = |name: &str| -> bool {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [name],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    };
    if table_exists("projects") {
        let mut statement = connection
            .prepare(
                "SELECT id, slug, name, COALESCE(description, ''), COALESCE(icon, ''),
                        COALESCE(color, ''), COALESCE(board_slug, ''), COALESCE(primary_path, ''),
                        created_at, COALESCE(archived, 0)
                 FROM projects WHERE COALESCE(archived, 0) = 0 ORDER BY created_at ASC",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (
                id,
                slug,
                name,
                description,
                icon,
                color,
                board_slug,
                primary_path,
                created_at,
                archived,
            ) = row.map_err(|error| error.to_string())?;
            let mut folders = Vec::new();
            if table_exists("project_folders")
                && let Ok(mut folder_statement) = connection.prepare(
                    "SELECT path, COALESCE(label, ''), COALESCE(is_primary, 0), COALESCE(added_at, 0)
                     FROM project_folders WHERE project_id = ?1
                     ORDER BY is_primary DESC, added_at ASC",
                )
                && let Ok(folder_rows) = folder_statement.query_map([&id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
            {
                for folder in folder_rows.flatten() {
                    let (folder_path, label, is_primary, added_at) = folder;
                    folders.push(json!({
                        "path": folder_path,
                        "label": if label.is_empty() { Value::Null } else { json!(label) },
                        "is_primary": is_primary != 0,
                        "added_at": added_at,
                    }));
                }
            }
            let primary = if primary_path.is_empty() {
                folders
                    .first()
                    .and_then(|folder| folder.get("path"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                Some(primary_path)
            };
            projects.push(json!({
                "id": id,
                "slug": slug,
                "name": name,
                "description": if description.is_empty() { Value::Null } else { json!(description) },
                "icon": if icon.is_empty() { Value::Null } else { json!(icon) },
                "color": if color.is_empty() { Value::Null } else { json!(color) },
                "board_slug": if board_slug.is_empty() { Value::Null } else { json!(board_slug) },
                "primary_path": primary,
                "folders": folders,
                "created_at": created_at,
                "archived": archived != 0,
            }));
        }
    }
    if table_exists("discovered_repos")
        && let Ok(mut statement) = connection.prepare(
            "SELECT root, COALESCE(label, ''), COALESCE(last_seen, 0)
             FROM discovered_repos ORDER BY last_seen DESC",
        )
        && let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
    {
        for row in rows.flatten() {
            let (root, label, last_seen) = row;
            let label = if label.is_empty() {
                Path::new(&root)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(root.as_str())
                    .to_owned()
            } else {
                label
            };
            repos.push(json!({
                "root": root,
                "label": label,
                "last_seen": last_seen,
            }));
        }
    }
    Ok(json!({"projects": projects, "repos": repos}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_and_normalize_paths() {
        assert_eq!(slugify("My Project!"), "my-project");
        assert_eq!(slugify("***"), "project");
        assert_eq!(slugify("a".repeat(100).as_str()).len(), 64);
        let normalized = normalize_path("/tmp//a/./b/../c/");
        let expected_tail = if cfg!(windows) {
            r"\tmp\a\c"
        } else {
            "/tmp/a/c"
        };
        assert!(normalized.ends_with(expected_tail), "{normalized}");
    }
}
