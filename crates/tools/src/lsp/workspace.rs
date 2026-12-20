//! Workspace and trust resolution for LSP, ported from
//! `agent/lsp/workspace.py`.

use std::collections::HashSet;
use std::env;
use std::path::{Component, Path, PathBuf};

const MAX_WALK: usize = 64;

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `normalize_path`: expand `~`, make absolute, collapse `.`/`..` lexically.
/// Symlinks are deliberately not resolved, matching upstream.
pub fn normalize_path(raw: &str) -> PathBuf {
    normalize_path_buf(&expand_tilde(raw))
}

pub fn normalize_path_buf(path: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn start_dir(start: &Path) -> Option<PathBuf> {
    let path = normalize_path_buf(start);
    if path.is_file() {
        path.parent().map(Path::to_path_buf)
    } else {
        Some(path)
    }
}

fn walk_up(start: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let mut current = Some(start.to_path_buf());
    let mut remaining = MAX_WALK;
    std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        remaining -= 1;
        let dir = current.take()?;
        if let Some(parent) = dir.parent()
            && parent != dir
        {
            current = Some(parent.to_path_buf());
        }
        Some(dir)
    })
}

/// Return the nearest ancestor directory containing `.git` (file or dir).
pub fn find_git_worktree(start: &Path) -> Option<PathBuf> {
    let start = start_dir(start)?;
    walk_up(&start).find(|dir| dir.join(".git").exists())
}

fn same_or_inside(path: &Path, root: &Path) -> bool {
    if path == root {
        return true;
    }
    path.starts_with(root)
}

/// True iff `path` is inside (or equal to) `workspace_root`. Raw lexical
/// comparison first; then canonical paths when both exist (the Rust workspace
/// root is canonicalized, so `/var` vs `/private/var` on macOS must still match).
pub fn is_inside_workspace(path: &Path, workspace_root: &Path) -> bool {
    let p = normalize_path_buf(path);
    let root = normalize_path_buf(workspace_root);
    if same_or_inside(&p, &root) {
        return true;
    }
    if let (Ok(pc), Ok(rc)) = (p.canonicalize(), root.canonicalize()) {
        return same_or_inside(&pc, &rc);
    }
    false
}

pub fn nearest_root(
    start: &Path,
    markers: &[String],
    excludes: &[String],
    ceiling: Option<&Path>,
) -> Option<PathBuf> {
    let start = start_dir(start)?;
    let ceiling = ceiling.map(normalize_path_buf);
    let ceiling = ceiling.as_deref();
    for dir in walk_up(&start) {
        if excludes.iter().any(|name| dir.join(name).exists()) {
            return None;
        }
        let is_package = dir.join("__init__.py").exists();
        if !is_package && markers.iter().any(|name| dir.join(name).exists()) {
            return Some(dir);
        }
        if ceiling.is_some_and(|ceiling| dir == ceiling) {
            return None;
        }
    }
    None
}

/// `resolve_workspace_for_file`: cwd's worktree wins when the file is inside
/// it; otherwise the file's own worktree is the fallback anchor.
pub fn resolve_workspace_for_file(file_path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    let cwd_anchor = cwd
        .map(Path::to_path_buf)
        .or_else(|| env::current_dir().ok());
    if let Some(cwd_anchor) = cwd_anchor
        && let Some(cwd_root) = find_git_worktree(&cwd_anchor)
        && is_inside_workspace(file_path, &cwd_root)
    {
        return Some(cwd_root);
    }
    find_git_worktree(file_path)
}

fn truthy_env(name: &str) -> bool {
    hermes_config::credentials::get(name).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Git worktrees the operator pointed Hermes at: the launch cwd and the
/// surface-set workspace cwd. Cron/Kanban workdirs get no implicit trust; a
/// repository at or above `$HOME` never counts.
pub fn operator_workspace_roots(surface_cwd: Option<&Path>) -> HashSet<PathBuf> {
    if env::var_os("HERMES_KANBAN_TASK").is_some_and(|value| !value.is_empty()) {
        return HashSet::new();
    }
    let mut anchors: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        anchors.push(cwd);
    }
    if !truthy_env("HERMES_CRON_SESSION")
        && let Some(cwd) = surface_cwd
    {
        let normalized = normalize_path_buf(cwd);
        if !anchors.contains(&normalized) {
            anchors.push(normalized);
        }
    }
    let home = home_dir();
    let mut roots = HashSet::new();
    for anchor in anchors {
        if let Some(root) = find_git_worktree(&anchor)
            && !is_inside_workspace(&home, &root)
        {
            roots.insert(root);
        }
    }
    roots
}

pub fn is_trusted_workspace(
    root: &Path,
    trusted_roots: &[PathBuf],
    operator_roots: &HashSet<PathBuf>,
) -> bool {
    if trusted_roots
        .iter()
        .any(|trusted| is_inside_workspace(root, trusted))
    {
        return true;
    }
    find_git_worktree(root).is_some_and(|root| operator_roots.contains(&root))
}
