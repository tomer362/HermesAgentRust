//! Scratch/dir workspace resolution, completion artifact preservation and post-completion
//! cleanup with containment guards (upstream `hermes_cli/kanban_db_workspace.py` and the
//! artifact staging subset of `hermes_cli/kanban_db.py`).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use rusqlite::TransactionBehavior;
use serde_json::{Value, json};

use crate::kanban::{
    DEFAULT_BOARD, KanbanError, KanbanResult, KanbanStore, MAX_ATTACHMENT_BYTES, Task,
    append_event, validate_board_slug,
};

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        lexical_normalize(&cwd.join(path))
    }
}

fn canonical_loose(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| absolute_lexical(path))
}

/// Managed scratch workspace roots for this store/board. `HERMES_KANBAN_WORKSPACES_ROOT`
/// overrides the default profile layout.
/// One `git` invocation result for the worktree seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn failed(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

/// Injectable git command seam for linked worktree creation/cleanup. Tests supply a
/// deterministic fake; production runs `git` with a fully explicit argv (no shell).
pub trait GitRunner: Send + Sync {
    fn run(&self, cwd: Option<&Path>, args: &[String]) -> Result<GitOutput, String>;
}

/// System git runner used by production workspace resolution and cleanup.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemGitRunner;

impl GitRunner for SystemGitRunner {
    fn run(&self, cwd: Option<&Path>, args: &[String]) -> Result<GitOutput, String> {
        let mut command = Command::new("git");
        if let Some(cwd) = cwd {
            command.arg("-C").arg(cwd);
        }
        command.args(args);
        let output = command
            .output()
            .map_err(|error| format!("failed to run git: {error}"))?;
        Ok(GitOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn git_output(git: &dyn GitRunner, cwd: &Path, args: &[&str]) -> KanbanResult<GitOutput> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    git.run(Some(cwd), &owned).map_err(KanbanError::Invalid)
}

fn git_stdout(git: &dyn GitRunner, cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git_output(git, cwd, args).ok()?;
    (output.status == 0)
        .then(|| output.stdout.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn git_toplevel(git: &dyn GitRunner, path: &Path) -> Option<PathBuf> {
    let out = git_stdout(git, path, &["rev-parse", "--show-toplevel"])?;
    Some(PathBuf::from(out))
}

fn git_common_dir(git: &dyn GitRunner, path: &Path) -> Option<PathBuf> {
    let out = git_stdout(
        git,
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Some(PathBuf::from(out))
}

fn git_current_branch(git: &dyn GitRunner, path: &Path) -> Option<String> {
    git_stdout(git, path, &["branch", "--show-current"])
}

fn git_branch_exists(git: &dyn GitRunner, repo_root: &Path, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    git_output(git, repo_root, &["show-ref", "--verify", &reference])
        .is_ok_and(|output| output.status == 0)
}

fn is_linked_worktree_checkout(git: &dyn GitRunner, path: &Path) -> bool {
    let Some(out) = git_stdout(
        git,
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    ) else {
        return false;
    };
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.len() == 2 && canonical_loose(Path::new(lines[0])) != canonical_loose(Path::new(lines[1]))
}

fn nearest_existing_path(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    while !current.exists() && current != current.parent().unwrap_or(current.as_path()) {
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
    current
}

fn repo_root_for_worktree_target(git: &dyn GitRunner, path: &Path) -> Option<PathBuf> {
    let mut current = canonical_loose(&nearest_existing_path(path));
    loop {
        if let Some(root) = git_toplevel(git, &current) {
            return Some(root);
        }
        if current == current.parent().unwrap_or(current.as_path()) {
            return None;
        }
        let parent = current.parent()?.to_path_buf();
        current = parent;
    }
}

fn ensure_git_worktree(
    git: &dyn GitRunner,
    repo_root: &Path,
    target: &Path,
    branch_name: &str,
) -> KanbanResult<()> {
    let repo_common = git_common_dir(git, repo_root);
    if target.exists()
        && repo_common.is_some()
        && git_common_dir(git, target).map(|path| canonical_loose(&path))
            == repo_common.as_ref().map(|path| canonical_loose(path))
    {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let target_text = target.to_string_lossy().into_owned();
    let output = if git_branch_exists(git, repo_root, branch_name) {
        git_output(
            git,
            repo_root,
            &["worktree", "add", &target_text, branch_name],
        )?
    } else {
        git_output(
            git,
            repo_root,
            &["worktree", "add", "-b", branch_name, &target_text, "HEAD"],
        )?
    };
    if output.status != 0 {
        let detail = if !output.stderr.trim().is_empty() {
            output.stderr.trim()
        } else {
            output.stdout.trim()
        };
        return Err(KanbanError::Invalid(format!(
            "git worktree add failed for {} on branch {branch_name}: {detail}",
            target.display()
        )));
    }
    Ok(())
}

fn resolve_worktree_workspace(
    git: &dyn GitRunner,
    task: &Task,
    board: &str,
    board_default_workdir: Option<&str>,
) -> KanbanResult<PathBuf> {
    let branch_name = format!("wt/{}", task.id);
    let Some(raw) = task
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            board_default_workdir
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    else {
        return Err(KanbanError::Invalid(format!(
            "task {} has workspace_kind=worktree but no workspace_path, and board {board:?} has no default_workdir set. Set a board default workdir (a git repo) or create the task with --workspace worktree:<absolute-repo-path>.",
            task.id
        )));
    };
    let requested = PathBuf::from(raw);
    if !requested.is_absolute() {
        return Err(KanbanError::Invalid(format!(
            "task {} has non-absolute worktree path {raw:?}; use an absolute path",
            task.id
        )));
    }
    if let Some(repo_root) = git_toplevel(git, &requested)
        && canonical_loose(&repo_root) == canonical_loose(&requested)
    {
        let anchored = repo_root.join(".worktrees").join(&task.id);
        ensure_git_worktree(git, &repo_root, &anchored, &branch_name)?;
        return Ok(canonical_loose(&anchored));
    }
    if task.workspace_path.is_none()
        && let Some(repo_root) = git_toplevel(git, &requested)
    {
        let anchored = repo_root.join(".worktrees").join(&task.id);
        ensure_git_worktree(git, &repo_root, &anchored, &branch_name)?;
        return Ok(canonical_loose(&anchored));
    }
    let requested_resolved = canonical_loose(&requested);
    if requested.exists() && is_linked_worktree_checkout(git, &requested) {
        let actual_branch = git_current_branch(git, &requested);
        if actual_branch.as_deref() == Some(branch_name.as_str()) {
            return Ok(requested_resolved);
        }
        if let Some(fallback_root) = requested
            .parent()
            .and_then(|parent| repo_root_for_worktree_target(git, parent))
        {
            let fallback = fallback_root.join(".worktrees").join(&task.id);
            if canonical_loose(&fallback) != requested_resolved {
                ensure_git_worktree(git, &fallback_root, &fallback, &branch_name)?;
                return Ok(canonical_loose(&fallback));
            }
        }
        return Ok(requested_resolved);
    }
    if let Some(repo_root) = git_toplevel(git, &requested)
        && canonical_loose(&repo_root) == requested_resolved
    {
        let anchored = repo_root.join(".worktrees").join(&task.id);
        ensure_git_worktree(git, &repo_root, &anchored, &branch_name)?;
        return Ok(canonical_loose(&anchored));
    }
    let Some(repo_root) = requested
        .parent()
        .and_then(|parent| repo_root_for_worktree_target(git, parent))
    else {
        return Err(KanbanError::Invalid(format!(
            "task {} worktree path {raw:?} is not inside a git repo and does not point at a git repo root",
            task.id
        )));
    };
    ensure_git_worktree(git, &repo_root, &requested, &branch_name)?;
    Ok(requested)
}

pub fn managed_workspace_roots(db_path: &Path, board: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(override_root) = std::env::var("HERMES_KANBAN_WORKSPACES_ROOT")
        && !override_root.trim().is_empty()
    {
        roots.push(PathBuf::from(override_root));
    }
    let home = db_path.parent().unwrap_or_else(|| Path::new("."));
    roots.push(home.join("kanban").join("workspaces"));
    if board != DEFAULT_BOARD {
        roots.push(
            home.join("kanban")
                .join("boards")
                .join(board)
                .join("workspaces"),
        );
    }
    roots
}

/// True iff `path` is a STRICT descendant of a managed root on both resolved and lexical
/// spellings. A root itself is never managed (deleting it would wipe every task's scratch).
pub fn is_managed_scratch_path(path: &Path, roots: &[PathBuf]) -> bool {
    let candidate_resolved = canonical_loose(path);
    let candidate_lexical = absolute_lexical(path);
    for root in roots {
        let root_resolved = canonical_loose(root);
        let root_lexical = absolute_lexical(root);
        if candidate_resolved == root_resolved || candidate_lexical == root_lexical {
            continue;
        }
        if candidate_resolved.starts_with(&root_resolved)
            && candidate_lexical.starts_with(&root_lexical)
        {
            return true;
        }
    }
    false
}

fn unique_destination(directory: &Path, name: &str, reserved: &mut HashSet<PathBuf>) -> PathBuf {
    let safe = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("artifact");
    let direct = directory.join(safe);
    if !direct.exists() && !reserved.contains(&direct) {
        reserved.insert(direct.clone());
        return direct;
    }
    let path = Path::new(safe);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(safe);
    let extension = path.extension().and_then(|value| value.to_str());
    let mut index = 1usize;
    loop {
        let next = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = directory.join(next);
        if !candidate.exists() && !reserved.contains(&candidate) {
            reserved.insert(candidate.clone());
            return candidate;
        }
        index += 1;
    }
}

fn copy_capped(source: &Path, destination: &Path, raw: &str) -> KanbanResult<()> {
    let mut source_file = fs::File::open(source)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut destination_file = options.open(destination)?;
    let mut copied: usize = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = source_file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied = copied.saturating_add(read);
        if copied > MAX_ATTACHMENT_BYTES {
            drop(destination_file);
            let _ = fs::remove_file(destination);
            return Err(KanbanError::Invalid(format!(
                "declared scratch artifact grew beyond the {} MB limit: {raw}",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            )));
        }
        destination_file.write_all(&buffer[..read])?;
    }
    Ok(())
}

/// Guard that removes staged artifact copies on drop unless disarmed after the DB commit.
pub(crate) struct StagedCopiesGuard {
    copies: Vec<PathBuf>,
    armed: bool,
}

impl StagedCopiesGuard {
    fn new() -> Self {
        Self {
            copies: Vec::new(),
            armed: true,
        }
    }

    fn track(&mut self, path: PathBuf) {
        self.copies.push(path);
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedCopiesGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut parents = HashSet::new();
        for copy in &self.copies {
            let _ = fs::remove_file(copy);
            if let Some(parent) = copy.parent() {
                parents.insert(parent.to_path_buf());
            }
        }
        for parent in parents {
            let _ = fs::remove_dir(&parent);
        }
    }
}

pub(crate) struct PreparedArtifacts {
    pub metadata: Option<Value>,
    pub rows: Vec<(String, PathBuf, u64)>,
    pub artifact_paths: Vec<String>,
    pub guard: StagedCopiesGuard,
}

/// Remove a linked worktree only when it holds no work: clean tree and every commit
/// reachable from a remote-tracking ref. Anything uncertain preserves it (best effort).
pub fn remove_worktree_if_clean(git: &dyn GitRunner, task_id: &str, path: &Path) -> bool {
    let workspace = path.to_path_buf();
    if !workspace.is_dir() || !is_linked_worktree_checkout(git, &workspace) {
        return false;
    }
    let Some(common) = git_common_dir(git, &workspace) else {
        return false;
    };
    if common.file_name().and_then(|name| name.to_str()) != Some(".git") {
        return false;
    }
    let Some(repo_root) = common.parent() else {
        return false;
    };
    if canonical_loose(&workspace) == canonical_loose(repo_root) {
        return false;
    }
    let dirty = git_output(git, &workspace, &["status", "--porcelain"])
        .ok()
        .filter(|output| output.status == 0)
        .map(|output| !output.stdout.trim().is_empty());
    if dirty != Some(false) {
        return false;
    }
    let reachable = git_output(git, &workspace, &["branch", "-r", "--contains", "HEAD"])
        .ok()
        .filter(|output| output.status == 0)
        .map(|output| !output.stdout.trim().is_empty());
    if reachable != Some(true) {
        return false;
    }
    let path_text = workspace.to_string_lossy().into_owned();
    let removed = git_output(git, repo_root, &["worktree", "remove", &path_text])
        .is_ok_and(|output| output.status == 0);
    if !removed {
        return false;
    }
    let branch = format!("wt/{task_id}");
    let _ = git_output(git, repo_root, &["branch", "-D", &branch]);
    true
}

/// Absolute paths mentioned in completion prose that live inside the scratch workspace and
/// exist as files. Legacy workers named deliverables only in prose; discovering them before
/// cleanup keeps the files deliverable.
fn prose_artifact_paths(prose: &[&str], workspace: &Path) -> Vec<String> {
    let prefix = workspace.to_string_lossy().into_owned();
    if prefix.trim().is_empty() {
        return Vec::new();
    }
    let text = prose
        .iter()
        .filter(|part| !part.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Vec::new();
    }
    let mut discovered: Vec<String> = Vec::new();
    let mut search_from = 0usize;
    while let Some(relative) = text[search_from..].find(&prefix) {
        let start = search_from + relative;
        let after = start + prefix.len();
        let mut end = after;
        for (offset, ch) in text[after..].char_indices() {
            if ch.is_whitespace() || matches!(ch, '`' | '"' | '\'' | '<' | '>') {
                break;
            }
            end = after + offset + ch.len_utf8();
        }
        search_from = end.max(after);
        let raw = text[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        if raw.len() <= prefix.len() {
            continue;
        }
        let candidate = PathBuf::from(raw);
        if candidate.is_file() && !discovered.iter().any(|existing| existing == raw) {
            discovered.push(raw.to_owned());
        }
        if search_from >= text.len() {
            break;
        }
    }
    discovered
}

/// Recursively remove a directory without ever following symlinks: symlink children are
/// unlinked as links, never traversed. Bounds depth to avoid pathological trees.
fn remove_tree_nofollow(path: &Path, depth: usize) -> std::io::Result<()> {
    if depth > 64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "workspace directory nesting exceeds safety limit",
        ));
    }
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return fs::remove_file(path);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let child_meta = fs::symlink_metadata(&child)?;
        if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
            let _ = fs::remove_file(&child);
        } else {
            remove_tree_nofollow(&child, depth + 1)?;
        }
    }
    fs::remove_dir(path)
}

/// Sibling board databases under the same Hermes home (`kanban.db` plus
/// `kanban/boards/<slug>/kanban.db`), excluding the current store.
fn sibling_board_db_paths(current_db: &Path) -> Vec<PathBuf> {
    let current = canonical_loose(current_db);
    let mut home = current_db
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if current_db.file_name().and_then(|name| name.to_str()) == Some("kanban.db") {
        let board_dir = current_db.parent();
        let boards_dir = board_dir.and_then(Path::parent);
        let kanban_dir = boards_dir.and_then(Path::parent);
        if boards_dir
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("boards")
            && kanban_dir
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                == Some("kanban")
            && let Some(profile_root) = kanban_dir.and_then(Path::parent)
        {
            home = profile_root.to_path_buf();
        }
    }
    let mut candidates = vec![home.join("kanban.db")];
    let boards_root = home.join("kanban").join("boards");
    if let Ok(entries) = fs::read_dir(&boards_root) {
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() {
                candidates.push(child.join("kanban.db"));
            }
        }
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let resolved = canonical_loose(&path);
        if resolved == current || !seen.insert(resolved) {
            continue;
        }
        found.push(path);
    }
    found
}

fn board_db_uses_workspace(db_file: &Path, key: &Path) -> Result<bool, String> {
    let connection = rusqlite::Connection::open_with_flags(
        db_file,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT workspace_path FROM tasks WHERE workspace_path IS NOT NULL              AND status NOT IN ('done', 'archived', 'failed', 'cancelled')",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    for raw in rows {
        let raw = raw.map_err(|error| error.to_string())?;
        if canonical_loose(Path::new(&raw)) == key {
            return Ok(true);
        }
    }
    Ok(false)
}

impl KanbanStore {
    fn workspaces_root_default(&self, board: &str) -> PathBuf {
        if let Ok(override_root) = std::env::var("HERMES_KANBAN_WORKSPACES_ROOT")
            && !override_root.trim().is_empty()
        {
            return PathBuf::from(override_root);
        }
        let home = self.path().parent().unwrap_or_else(|| Path::new("."));
        if board == DEFAULT_BOARD {
            home.join("kanban").join("workspaces")
        } else {
            home.join("kanban")
                .join("boards")
                .join(board)
                .join("workspaces")
        }
    }

    /// Resolve (and materialize) a task's workspace, persisting `workspace_path` on change.
    /// `scratch` creates `<workspaces-root>/<task-id>/`; `dir` requires an absolute path;
    /// `worktree` creates/reuses a linked git worktree through the system git runner.
    pub fn resolve_task_workspace(&self, board: &str, task_id: &str) -> KanbanResult<PathBuf> {
        self.resolve_task_workspace_with_git(board, task_id, None, &SystemGitRunner)
    }

    pub fn resolve_task_workspace_with_root(
        &self,
        board: &str,
        task_id: &str,
        root_override: Option<&Path>,
    ) -> KanbanResult<PathBuf> {
        self.resolve_task_workspace_with_git(board, task_id, root_override, &SystemGitRunner)
    }

    pub fn resolve_task_workspace_with_git(
        &self,
        board: &str,
        task_id: &str,
        root_override: Option<&Path>,
        git: &dyn GitRunner,
    ) -> KanbanResult<PathBuf> {
        let board = validate_board_slug(board)?;
        let task = self.task_for_dispatch(&board, task_id)?;
        let kind = task.workspace_kind.as_str();
        let path = match kind {
            "scratch" => {
                let path = match task.workspace_path.as_deref() {
                    Some(raw) if !raw.trim().is_empty() => {
                        let candidate = PathBuf::from(raw.trim());
                        if !candidate.is_absolute() {
                            return Err(KanbanError::Invalid(format!(
                                "task {task_id} has non-absolute workspace_path {raw:?}; workspace paths must be absolute"
                            )));
                        }
                        candidate
                    }
                    _ => {
                        let root = root_override
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| self.workspaces_root_default(&board));
                        root.join(task_id)
                    }
                };
                fs::create_dir_all(&path)?;
                if !fs::metadata(&path)?.is_dir() {
                    return Err(KanbanError::Invalid(format!(
                        "workspace path {} is not a directory",
                        path.display()
                    )));
                }
                path
            }
            "dir" => {
                let Some(raw) = task.workspace_path.as_deref() else {
                    return Err(KanbanError::Invalid(format!(
                        "task {task_id} has workspace_kind=dir but no workspace_path"
                    )));
                };
                let candidate = PathBuf::from(raw.trim());
                if !candidate.is_absolute() {
                    return Err(KanbanError::Invalid(format!(
                        "task {task_id} has non-absolute workspace_path {raw:?}; use an absolute path"
                    )));
                }
                fs::create_dir_all(&candidate)?;
                if !fs::metadata(&candidate)?.is_dir() {
                    return Err(KanbanError::Invalid(format!(
                        "workspace path {} is not a directory",
                        candidate.display()
                    )));
                }
                candidate
            }
            "worktree" => {
                let board_default = self.board_default_workdir(&board)?;
                resolve_worktree_workspace(git, &task, &board, board_default.as_deref())?
            }
            other => {
                return Err(KanbanError::Invalid(format!(
                    "unknown workspace_kind: {other}"
                )));
            }
        };
        let stored = path.to_string_lossy().into_owned();
        if task.workspace_path.as_deref() != Some(stored.as_str()) {
            self.set_workspace_path(&board, task_id, &stored)?;
        }
        Ok(path)
    }

    /// Validate declared artifacts and copy any that live inside a managed scratch workspace
    /// into the durable attachments directory before workspace cleanup. Returns the rewritten
    /// metadata, attachment rows and cleaned artifact path list. Copies are removed on drop
    /// unless the caller disarms the guard after committing the DB transaction.
    pub(crate) fn prepare_artifacts_for_handoff(
        &self,
        board: &str,
        task: &Task,
        metadata: Option<&Value>,
        attachments_root: Option<&Path>,
        prose: &[&str],
    ) -> KanbanResult<PreparedArtifacts> {
        let mut guard = StagedCopiesGuard::new();
        let roots = managed_workspace_roots(self.path(), board);
        let scratch_raw = if task.workspace_kind == "scratch" {
            task.workspace_path
                .as_deref()
                .map(Path::new)
                .filter(|workspace| is_managed_scratch_path(workspace, &roots))
        } else {
            None
        };
        let scratch_workspace = scratch_raw.map(canonical_loose);
        let mut effective_metadata = metadata.cloned();
        if let Some(workspace) = scratch_raw {
            let discovered = prose_artifact_paths(prose, workspace);
            if !discovered.is_empty() {
                let mut updated = effective_metadata
                    .clone()
                    .and_then(|value| value.as_object().cloned())
                    .unwrap_or_default();
                let existing = updated
                    .get("artifacts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut merged = existing;
                let mut seen: HashSet<String> = merged
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                for path in discovered {
                    if seen.insert(path.clone()) {
                        merged.push(json!(path));
                    }
                }
                updated.insert("artifacts".to_owned(), Value::Array(merged));
                effective_metadata = Some(Value::Object(updated));
            }
        }
        let Some(raw_artifacts) = effective_metadata
            .as_ref()
            .and_then(|value| value.get("artifacts"))
            .and_then(Value::as_array)
        else {
            return Ok(PreparedArtifacts {
                metadata: effective_metadata,
                rows: Vec::new(),
                artifact_paths: Vec::new(),
                guard,
            });
        };
        let mut updated_metadata = effective_metadata.clone();
        let root_dir = attachments_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| Self::attachments_root_for(self.path()))
            .join(board)
            .join(&task.id);
        let mut rows = Vec::new();
        let mut artifact_paths = Vec::new();
        let mut rewritten: Vec<Value> = Vec::new();
        let mut reserved: HashSet<PathBuf> = HashSet::new();
        for item in raw_artifacts {
            let Some(raw) = item
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Err(KanbanError::Invalid(
                    "artifacts must be a list of non-empty file paths".to_owned(),
                ));
            };
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                return Err(KanbanError::Invalid(format!(
                    "artifact path must be absolute: {raw}"
                )));
            }
            let metadata_info = fs::metadata(&path).map_err(|_| {
                KanbanError::Invalid(format!("artifact path does not exist: {raw}"))
            })?;
            if !metadata_info.is_file() {
                return Err(KanbanError::Invalid(format!(
                    "artifact path is not a regular file: {raw}"
                )));
            }
            if metadata_info.len() as usize > MAX_ATTACHMENT_BYTES {
                return Err(KanbanError::Invalid(format!(
                    "artifact exceeds {} MB limit: {raw}",
                    MAX_ATTACHMENT_BYTES / (1024 * 1024)
                )));
            }
            let resolved_source = canonical_loose(&path);
            if let Some(workspace) = scratch_raw {
                let lexical_source = absolute_lexical(&path);
                let lexical_workspace = absolute_lexical(workspace);
                let lexical_in_scratch = lexical_source.starts_with(&lexical_workspace);
                let resolved_in_scratch = scratch_workspace
                    .as_ref()
                    .is_some_and(|resolved| resolved_source.starts_with(resolved));
                if lexical_in_scratch && !resolved_in_scratch {
                    return Err(KanbanError::Invalid(format!(
                        "artifact path escapes the managed scratch workspace through a symlink: {raw}"
                    )));
                }
            }
            let in_scratch = scratch_workspace
                .as_ref()
                .is_some_and(|workspace| resolved_source.starts_with(workspace));
            let (record_path, artifact_string) = if in_scratch {
                fs::create_dir_all(&root_dir)?;
                let filename = resolved_source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("artifact");
                let destination = unique_destination(&root_dir, filename, &mut reserved);
                copy_capped(&resolved_source, &destination, raw).inspect_err(|_| {
                    let _ = fs::remove_file(&destination);
                })?;
                guard.track(destination.clone());
                let stored = canonical_loose(&destination);
                (
                    (filename.to_owned(), stored.clone(), metadata_info.len()),
                    stored.to_string_lossy().into_owned(),
                )
            } else {
                (
                    (
                        resolved_source
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("artifact")
                            .to_owned(),
                        resolved_source.clone(),
                        metadata_info.len(),
                    ),
                    resolved_source.to_string_lossy().into_owned(),
                )
            };
            rows.push(record_path);
            artifact_paths.push(artifact_string.clone());
            rewritten.push(json!(artifact_string));
        }
        if let Some(Value::Object(map)) = updated_metadata.as_mut() {
            map.insert("artifacts".to_owned(), Value::Array(rewritten));
        }
        Ok(PreparedArtifacts {
            metadata: updated_metadata,
            rows,
            artifact_paths,
            guard,
        })
    }

    fn has_active_children(&self, board: &str, task_id: &str) -> KanbanResult<bool> {
        let connection = self.connection()?;
        let active: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_links l JOIN tasks t ON t.id = l.child_id \
             WHERE l.board = ?1 AND l.parent_id = ?2 AND t.status NOT IN ('done', 'archived', 'failed', 'cancelled'))",
            rusqlite::params![board, task_id],
            |row| row.get(0),
        )?;
        Ok(active)
    }

    /// Why a workspace path must be kept: `Some("shared")`, `Some("unknown")` when a
    /// board database cannot be inspected, or `None` when free. Same-board plus
    /// sibling-board scans mirror upstream `_workspace_in_use_by_other`.
    fn workspace_sharing_reason(
        &self,
        board: &str,
        task_id: &str,
        workspace: &Path,
    ) -> Option<String> {
        let key = canonical_loose(workspace);
        let Ok(connection) = self.connection() else {
            return Some("unknown".to_owned());
        };
        let mut statement = match connection.prepare(
            "SELECT id, workspace_path FROM tasks WHERE board = ?1 AND id != ?2 \
             AND workspace_path IS NOT NULL AND status NOT IN ('done', 'archived', 'failed', 'cancelled')",
        ) {
            Ok(statement) => statement,
            Err(_) => return Some("unknown".to_owned()),
        };
        let rows = match statement.query_map(rusqlite::params![board, task_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            Ok(rows) => rows,
            Err(_) => return Some("unknown".to_owned()),
        };
        for row in rows {
            let Ok((_id, raw)) = row else {
                return Some("unknown".to_owned());
            };
            if canonical_loose(Path::new(&raw)) == key {
                return Some("shared".to_owned());
            }
        }
        for db_file in sibling_board_db_paths(self.path()) {
            match board_db_uses_workspace(&db_file, &key) {
                Ok(true) => return Some("shared".to_owned()),
                Ok(false) => {}
                Err(_) => return Some("unknown".to_owned()),
            }
        }
        None
    }

    fn remove_managed_scratch(
        &self,
        board: &str,
        task_id: &str,
        workspace: &Path,
        roots: &[PathBuf],
    ) -> KanbanResult<bool> {
        if !is_managed_scratch_path(workspace, roots) {
            return Ok(false);
        }
        if self.has_active_children(board, task_id)? {
            return Ok(false);
        }
        if let Some(reason) = self.workspace_sharing_reason(board, task_id, workspace) {
            self.defer_shared_workspace_event(board, task_id, workspace, &reason)?;
            return Ok(false);
        }
        let Ok(meta) = fs::symlink_metadata(workspace) else {
            return Ok(false);
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Ok(false);
        }
        remove_tree_nofollow(workspace, 0)?;
        Ok(true)
    }

    fn defer_shared_workspace_event(
        &self,
        board: &str,
        task_id: &str,
        workspace: &Path,
        reason: &str,
    ) -> KanbanResult<()> {
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        append_event(
            &transaction,
            board,
            task_id,
            None,
            "workspace_cleanup_deferred_shared",
            Some(json!({"path": workspace.to_string_lossy(), "reason": reason})),
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn remove_worktree_workspace(
        &self,
        board: &str,
        task_id: &str,
        workspace: &Path,
        git: &dyn GitRunner,
    ) -> KanbanResult<bool> {
        if !workspace.is_dir() {
            return Ok(false);
        }
        if self.has_active_children(board, task_id)? {
            return Ok(false);
        }
        if let Some(reason) = self.workspace_sharing_reason(board, task_id, workspace) {
            self.defer_shared_workspace_event(board, task_id, workspace, &reason)?;
            return Ok(false);
        }
        Ok(remove_worktree_if_clean(git, task_id, workspace))
    }

    /// Best-effort post-completion scratch/worktree workspace cleanup with containment,
    /// sharing and worktree-safety guards, plus deferred parent cleanup when children finish.
    pub fn cleanup_workspace_after_terminal(
        &self,
        board: &str,
        task_id: &str,
    ) -> KanbanResult<bool> {
        self.cleanup_workspace_after_terminal_with_git(board, task_id, &SystemGitRunner)
    }

    pub fn cleanup_workspace_after_terminal_with_git(
        &self,
        board: &str,
        task_id: &str,
        git: &dyn GitRunner,
    ) -> KanbanResult<bool> {
        let board = validate_board_slug(board)?;
        let task = match self.task_for_dispatch(&board, task_id) {
            Ok(task) => task,
            Err(_) => return Ok(false),
        };
        let roots = managed_workspace_roots(self.path(), &board);
        let mut removed = false;
        if matches!(
            task.status.as_str(),
            "done" | "archived" | "failed" | "cancelled"
        ) && let Some(raw) = task.workspace_path.as_deref()
            && !raw.trim().is_empty()
        {
            let workspace = PathBuf::from(raw.trim());
            match task.workspace_kind.as_str() {
                "scratch" => {
                    removed = self
                        .remove_managed_scratch(&board, task_id, &workspace, &roots)
                        .unwrap_or(false);
                }
                "worktree" => {
                    removed = self
                        .remove_worktree_workspace(&board, task_id, &workspace, git)
                        .unwrap_or(false);
                }
                _ => {}
            }
        }
        if let Ok(parents) = self.parent_ids(&board, task_id) {
            for parent_id in parents {
                let Ok(parent) = self.task_for_dispatch(&board, &parent_id) else {
                    continue;
                };
                if !matches!(parent.status.as_str(), "done" | "archived") {
                    continue;
                }
                let Some(raw) = parent.workspace_path.as_deref() else {
                    continue;
                };
                if raw.trim().is_empty() {
                    continue;
                }
                let workspace = PathBuf::from(raw.trim());
                let parent_removed = match parent.workspace_kind.as_str() {
                    "scratch" => self
                        .remove_managed_scratch(&board, &parent_id, &workspace, &roots)
                        .unwrap_or(false),
                    "worktree" => self
                        .remove_worktree_workspace(&board, &parent_id, &workspace, git)
                        .unwrap_or(false),
                    _ => false,
                };
                if parent_removed {
                    removed = true;
                }
            }
        }
        Ok(removed)
    }

    /// Test/ops helper: append an arbitrary lifecycle event.
    pub fn emit_event(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        kind: &str,
        payload: Option<Value>,
    ) -> KanbanResult<i64> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = append_event(&transaction, &board, task_id, run_id, kind, payload)?;
        transaction.commit()?;
        Ok(id)
    }
}
