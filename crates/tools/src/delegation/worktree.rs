//! Opt-in git worktree isolation for delegated children (`agent/subagents/worktree.py`).
//!
//! Git-only (outside a repo children share the parent's workspace) and local-friendly: one
//! worktree per child under `<repo>/.worktrees/subagent-<id>` on branch
//! `hermes-subagent/subagent-<id>`. On finish a clean child with zero commits is pruned; work
//! left behind keeps the tree and branch (archive is an explicit gap). Git runs non-interactively
//! with hooks/fsmonitor/pager disabled so untrusted repository config cannot hang or mutate the
//! host.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: String,
    pub repo_root: String,
    pub base_commit: String,
}

/// Injectable worktree isolation seam.
pub trait WorktreeIsolator: Send + Sync {
    /// Create one isolated worktree for `subagent_id` under `parent_cwd`; `None` silently
    /// degrades to the shared workspace outside git or on failure.
    fn create(&self, parent_cwd: &Path, subagent_id: &str) -> Option<WorktreeInfo>;

    /// Inspect (and possibly prune) a finished child's worktree, returning the parent-facing
    /// result payload (`path`, `branch`, `commits`, `dirty`, `pruned`, optional notes).
    fn finalize(&self, info: &WorktreeInfo, prune: bool) -> Value;
}

pub fn build_worktree_context_note(info: &WorktreeInfo) -> String {
    format!(
        "\n\n[WORKTREE ISOLATION] You are working in an isolated git worktree at: {}\nYour dedicated branch is: {}\nAll file edits and shell commands must happen inside this worktree directory. Do NOT cd to the main repository checkout. Commit your changes to your branch when done; the parent agent will review and merge your branch. If you make no commits and leave the tree clean, the worktree is discarded automatically; otherwise it is kept for review.",
        info.path, info.branch
    )
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn hardened_git(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    let hooks = null_device();
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            &format!("core.hooksPath={hooks}"),
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "credential.helper=",
            "-c",
            "protocol.allow=never",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .stdin(Stdio::null());
    let inherited: Vec<String> = std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .filter(|key| {
            key == "GIT_CONFIG_PARAMETERS"
                || key == "GIT_CONFIG_COUNT"
                || key.starts_with("GIT_CONFIG_KEY_")
                || key.starts_with("GIT_CONFIG_VALUE_")
                || matches!(
                    key.as_str(),
                    "GIT_DIR"
                        | "GIT_WORK_TREE"
                        | "GIT_INDEX_FILE"
                        | "GIT_COMMON_DIR"
                        | "GIT_OBJECT_DIRECTORY"
                        | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                )
        })
        .collect();
    for key in inherited {
        command.env_remove(key);
    }
    command.output().ok()
}

fn git_text(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = hardened_git(cwd, args)?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    hardened_git(cwd, args).is_some_and(|output| output.status.success())
}

pub fn resolve_repo_root(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let root = git_text(path, &["rev-parse", "--show-toplevel"])?;
    if root.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(root))
}

fn ensure_gitignore_entry(repo_root: &Path) {
    let gitignore = repo_root.join(".gitignore");
    let existing = fs::read_to_string(&gitignore).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == ".worktrees/") {
        return;
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&gitignore)
    {
        let separator = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let _ = file.write_all(format!("{separator}.worktrees/\n").as_bytes());
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GitWorktreeIsolator;

impl WorktreeIsolator for GitWorktreeIsolator {
    fn create(&self, parent_cwd: &Path, subagent_id: &str) -> Option<WorktreeInfo> {
        let repo_root = resolve_repo_root(parent_cwd)?;
        let safe_id: String = subagent_id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        let name = format!("subagent-{}", safe_id.trim_matches('-'));
        let branch = format!("hermes-subagent/{name}");
        let worktree_path = repo_root.join(".worktrees").join(&name);
        fs::create_dir_all(worktree_path.parent()?).ok()?;
        ensure_gitignore_entry(&repo_root);
        let base_commit = git_text(&repo_root, &["rev-parse", "HEAD"]).unwrap_or_default();
        let path_text = worktree_path.to_string_lossy().into_owned();
        let created = hardened_git(
            &repo_root,
            &["worktree", "add", &path_text, "-b", &branch, "HEAD"],
        )?;
        if !created.status.success() {
            return None;
        }
        Some(WorktreeInfo {
            path: path_text,
            branch,
            repo_root: repo_root.to_string_lossy().into_owned(),
            base_commit,
        })
    }

    fn finalize(&self, info: &WorktreeInfo, prune: bool) -> Value {
        let mut payload = json!({
            "path": info.path,
            "branch": info.branch,
            "commits": 0,
            "dirty": false,
            "pruned": false,
        });
        let path = Path::new(&info.path);
        if !path.is_dir() {
            if let Some(object) = payload.as_object_mut() {
                object.insert("pruned".to_owned(), json!(true));
            }
            return payload;
        }
        if info.base_commit.trim().is_empty() {
            return mark_unproven(
                payload,
                "no base_commit recorded — commit count unmeasurable",
                "commits/dirty",
            );
        }
        let commit_range = format!("{}..HEAD", info.base_commit);
        let Some(commits) = git_text(path, &["rev-list", "--count", &commit_range])
            .and_then(|text| text.parse::<u64>().ok())
        else {
            return mark_unproven(payload, "rev-list probe failed", "commits");
        };
        let Some(status) =
            hardened_git(path, &["status", "--porcelain", "--untracked-files=normal"])
        else {
            return mark_unproven(payload, "status probe failed", "dirty");
        };
        if !status.status.success() {
            return mark_unproven(payload, "status probe failed", "dirty");
        }
        let dirty = !String::from_utf8_lossy(&status.stdout).trim().is_empty();
        if let Some(object) = payload.as_object_mut() {
            object.insert("commits".to_owned(), json!(commits));
            object.insert("dirty".to_owned(), json!(dirty));
        }
        if !prune || commits > 0 || dirty {
            if let Some(object) = payload.as_object_mut() {
                object.insert(
                    "note".to_owned(),
                    json!(format!(
                        "Worktree kept at {} (branch {}); commits/dirty changes were left for parent review.",
                        info.path, info.branch
                    )),
                );
            }
            return payload;
        }
        let repo_root = if info.repo_root.is_empty() {
            path
        } else {
            Path::new(&info.repo_root)
        };
        let removed = git_ok(repo_root, &["worktree", "remove", "--force", &info.path]);
        if removed {
            let _ = git_ok(repo_root, &["branch", "-D", &info.branch]);
            if let Some(object) = payload.as_object_mut() {
                object.insert("pruned".to_owned(), json!(true));
            }
        }
        payload
    }
}

fn mark_unproven(mut payload: Value, reason: &str, unmeasured: &str) -> Value {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(object) = payload.as_object_mut() {
        object.insert("inspection_failed".to_owned(), json!(true));
        object.insert(
            "note".to_owned(),
            json!(format!(
                "git inspection failed ({reason}): {unmeasured} UNKNOWN — not proven zero/clean. The worktree and branch were preserved — inspect {path} before assuming no work."
            )),
        );
    }
    payload
}

type StoredWorktree = (std::sync::Arc<dyn WorktreeIsolator>, WorktreeInfo);

/// Per-host store of active child worktrees, finalized on result collection and dropped on
/// teardown.
#[derive(Default)]
pub(crate) struct WorktreeStore {
    entries: std::sync::Mutex<HashMap<String, StoredWorktree>>,
}

impl WorktreeStore {
    pub fn insert(
        &self,
        subagent_id: &str,
        isolator: std::sync::Arc<dyn WorktreeIsolator>,
        info: WorktreeInfo,
    ) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(subagent_id.to_owned(), (isolator, info));
    }

    pub fn report(&self, subagent_id: &str) -> Value {
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(subagent_id)
            .cloned();
        let Some((isolator, info)) = entry else {
            return Value::Object(Default::default());
        };
        let mut report = serde_json::Map::new();
        report.insert("worktree".to_owned(), isolator.finalize(&info, true));
        Value::Object(report)
    }

    pub fn release(&self, subagent_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(subagent_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null_device())
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "Hermes Tests"]);
        git(
            dir.path(),
            &["config", "user.email", "hermes@example.invalid"],
        );
        fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        git(dir.path(), &["add", "README.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);
        dir
    }

    #[test]
    fn create_and_prune_clean_worktree_and_keep_dirty_one() {
        let dir = repo();
        let isolator = GitWorktreeIsolator;
        let info = isolator.create(dir.path(), "sa-1").expect("worktree");
        assert!(Path::new(&info.path).is_dir());
        assert!(
            std::fs::read_to_string(dir.path().join(".gitignore"))
                .unwrap()
                .contains(".worktrees/")
        );
        let payload = isolator.finalize(&info, true);
        assert_eq!(payload["pruned"], json!(true));
        assert_eq!(payload["commits"], json!(0));
        assert_eq!(payload["dirty"], json!(false));
        assert!(!Path::new(&info.path).exists());

        let dirty = isolator.create(dir.path(), "sa-2").expect("worktree");
        fs::write(Path::new(&dirty.path).join("new.txt"), "work\n").unwrap();
        let payload = isolator.finalize(&dirty, true);
        assert_eq!(payload["pruned"], json!(false));
        assert_eq!(payload["dirty"], json!(true));
        assert!(Path::new(&dirty.path).is_dir());
        assert!(payload["note"].as_str().unwrap().contains("Worktree kept"));
    }

    #[test]
    fn outside_git_degrades_to_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GitWorktreeIsolator.create(dir.path(), "sa-none").is_none());
        assert!(
            build_worktree_context_note(&WorktreeInfo {
                path: "/tmp/wt".to_owned(),
                branch: "hermes-subagent/subagent-x".to_owned(),
                repo_root: "/tmp".to_owned(),
                base_commit: "abc".to_owned(),
            })
            .contains("WORKTREE ISOLATION")
        );
    }
}
