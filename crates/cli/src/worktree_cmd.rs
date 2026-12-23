//! `hermes worktree` — audit accumulated `.worktrees/` trees and merged local branches.
//!
//! Ports the read-only audit path of `hermes_cli/worktree_cmd.py` + `worktree_gc.py`:
//! `list`/`ls`/`audit` classify every tree under `.worktrees/`, report externally registered
//! worktrees and merged local branches, and emit the upstream JSON shape. Destructive reclaim
//! (`prune`) and archive restore (`restore`) need `worktree_gc`/`worktree_archive` and answer
//! explicit parity errors instead.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};

#[derive(Subcommand)]
pub enum WorktreeAction {
    /// Classify every tree: age, size, verdict, reason (default action).
    #[command(visible_aliases = ["ls", "audit"])]
    List {
        /// Repo root (default: current repo).
        #[arg(long)]
        repo: Option<String>,
        /// Machine-readable audit output (trees, external trees, branches).
        #[arg(long)]
        json: bool,
        /// Treat reapable trees younger than DAYS as keep.
        #[arg(long, value_name = "DAYS")]
        older_than: Option<f64>,
    },
    /// Remove safe trees and delete fully-merged local branches (not ported).
    Prune {
        /// Repo root (default: current repo).
        #[arg(long)]
        repo: Option<String>,
        /// Machine-readable result.
        #[arg(long)]
        json: bool,
        /// Only reap trees idle for at least DAYS days.
        #[arg(long, value_name = "DAYS")]
        older_than: Option<f64>,
        /// Show the plan without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Only remove worktrees.
        #[arg(long)]
        trees_only: bool,
        /// Only delete merged local branches.
        #[arg(long)]
        branches_only: bool,
    },
    /// Recreate an archived worktree (not ported).
    Restore {
        /// Archive name or tree name (see `hermes worktree list`).
        name: String,
        /// Restore here instead of the original path.
        #[arg(long)]
        path: Option<String>,
        /// Repo root (default: current repo).
        #[arg(long)]
        repo: Option<String>,
    },
}

struct RawWorktree {
    path: String,
    branch: Option<String>,
    head: Option<String>,
    locked: bool,
}

fn git(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()
}

fn git_text(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git(cwd, args)?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(windows)]
fn normalize_git_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 4 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b'/' {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let rest = trimmed[3..].replace('/', "\\");
        return PathBuf::from(format!("{drive}:\\{rest}"));
    }
    PathBuf::from(trimmed)
}

#[cfg(not(windows))]
fn normalize_git_path(raw: &str) -> PathBuf {
    PathBuf::from(raw.trim())
}

fn resolve_repo(arg: Option<&str>) -> Option<PathBuf> {
    let path = match arg {
        Some(raw) => normalize_git_path(raw),
        None => {
            let cwd = std::env::current_dir().ok()?;
            let root = git_text(&cwd, &["rev-parse", "--show-toplevel"])?;
            if root.trim().is_empty() {
                return None;
            }
            normalize_git_path(&root)
        }
    };
    if !path.is_dir() {
        return None;
    }
    let path = fs::canonicalize(&path).unwrap_or(path);
    git_text(&path, &["rev-parse", "--git-dir"])?;
    Some(path)
}

fn parse_worktree_list(repo: &Path) -> Vec<RawWorktree> {
    let Some(text) = git_text(repo, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut current: Option<RawWorktree> = None;
    let flush = |current: &mut Option<RawWorktree>, entries: &mut Vec<RawWorktree>| {
        if let Some(entry) = current.take() {
            entries.push(entry);
        }
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            flush(&mut current, &mut entries);
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            flush(&mut current, &mut entries);
            current = Some(RawWorktree {
                path: path.trim().to_owned(),
                branch: None,
                head: None,
                locked: false,
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                entry.branch = Some(branch.trim().to_owned());
            } else if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = Some(head.trim().to_owned());
            } else if line == "locked" || line.starts_with("locked ") {
                entry.locked = true;
            }
        }
    }
    flush(&mut current, &mut entries);
    entries
}

fn dir_size_mb(path: &Path) -> Option<i64> {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                stack.push(entry_path);
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    let mb = total / (1024 * 1024);
    i64::try_from(mb).ok()
}

fn tree_age_days(path: &Path) -> f64 {
    let Ok(metadata) = fs::metadata(path) else {
        return 0.0;
    };
    let Ok(modified) = metadata.modified() else {
        return 0.0;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|elapsed| elapsed.as_secs_f64() / 86_400.0)
        .unwrap_or(0.0)
}

fn audit_trees(repo: &Path, older_than: Option<f64>) -> Vec<Value> {
    let worktrees_dir = repo.join(".worktrees");
    if !worktrees_dir.is_dir() {
        return Vec::new();
    }
    let current_branch = git_text(repo, &["branch", "--show-current"]).unwrap_or_default();
    let Ok(entries) = fs::read_dir(&worktrees_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut records = Vec::new();
    for path in dirs {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let age_days = tree_age_days(&path);
        let branch = git_text(&path, &["branch", "--show-current"]).unwrap_or_default();
        let status = git_text(&path, &["status", "--porcelain"]);
        let status_text = status.as_deref().unwrap_or("");
        let untracked: Vec<String> = status_text
            .lines()
            .filter_map(|line| line.strip_prefix("?? "))
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect();
        let dirty = status.is_none() || !status_text.trim().is_empty();
        let protected = matches!(branch.as_str(), "main" | "master")
            || (!current_branch.is_empty() && branch == current_branch);
        let merged = !branch.is_empty()
            && !protected
            && git_text(repo, &["merge-base", "--is-ancestor", &branch, "HEAD"]).is_some();
        let (mut verdict, mut reason) = if status.is_none() {
            ("keep", "could not inspect tree status".to_owned())
        } else if dirty {
            ("keep", "uncommitted or untracked changes".to_owned())
        } else if branch.is_empty() {
            ("keep", "detached HEAD".to_owned())
        } else if protected {
            ("keep", "protected or checked out branch".to_owned())
        } else if merged {
            ("reap", "clean tree, branch merged".to_owned())
        } else {
            ("keep", "branch has commits not merged".to_owned())
        };
        if let Some(threshold) = older_than
            && verdict == "reap"
            && age_days < threshold
        {
            verdict = "keep";
            reason = format!("reapable but only {age_days:.1}d old (--older-than {threshold})");
        }
        records.push(json!({
            "name": name,
            "path": path.to_string_lossy(),
            "branch": branch,
            "age_days": age_days,
            "size_mb": dir_size_mb(&path),
            "verdict": verdict,
            "reason": reason,
            "untracked": untracked,
        }));
    }
    records
}

fn audit_external(repo: &Path) -> Vec<Value> {
    let managed_root = repo.join(".worktrees");
    let managed_root = fs::canonicalize(&managed_root).unwrap_or(managed_root);
    let main_root = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut records = Vec::new();
    for entry in parse_worktree_list(repo) {
        let raw = normalize_git_path(&entry.path);
        let exists = raw.exists();
        let real = fs::canonicalize(&raw).unwrap_or_else(|_| raw.clone());
        if real == main_root || real == managed_root || real.starts_with(&managed_root) {
            continue;
        }
        let branch = match entry.branch {
            Some(branch) if !branch.is_empty() => branch,
            _ => entry
                .head
                .as_deref()
                .map(|head| format!("detached @{}", head.chars().take(10).collect::<String>()))
                .unwrap_or_default(),
        };
        records.push(json!({
            "path": entry.path,
            "branch": branch,
            "locked": entry.locked,
            "missing": !exists,
        }));
    }
    records
}

fn audit_branches(repo: &Path) -> Vec<Value> {
    let base = git_text(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .map(|name| name.strip_prefix("origin/").unwrap_or(&name).to_owned())
    .filter(|name| !name.is_empty())
    .unwrap_or_else(|| "HEAD".to_owned());
    let Some(branches_text) = git_text(repo, &["branch", "--format=%(refname:short)"]) else {
        return Vec::new();
    };
    let merged: BTreeSet<String> = git_text(
        repo,
        &["branch", "--merged", &base, "--format=%(refname:short)"],
    )
    .unwrap_or_default()
    .lines()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .map(str::to_owned)
    .collect();
    let active: BTreeSet<String> = parse_worktree_list(repo)
        .into_iter()
        .filter_map(|entry| entry.branch)
        .collect();
    let current = git_text(repo, &["branch", "--show-current"]).unwrap_or_default();
    let mut records = Vec::new();
    for branch in branches_text
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let (verdict, reason) = if matches!(branch, "main" | "master")
            || branch == current
            || active.contains(branch)
        {
            ("keep", "protected or checked out".to_owned())
        } else if merged.contains(branch) {
            ("delete", format!("fully merged into {base}"))
        } else {
            let ahead = git_text(repo, &["rev-list", "--count", &format!("{base}..{branch}")])
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let noun = if ahead == 1 { "commit" } else { "commits" };
            ("keep", format!("{ahead} unique {noun} not upstream"))
        };
        records.push(json!({
            "name": branch,
            "verdict": verdict,
            "reason": reason,
        }));
    }
    records
}

fn fmt_size(size_mb: Option<i64>) -> String {
    match size_mb {
        None => "?".to_owned(),
        Some(size) if size >= 1024 => format!("{:.1}G", size as f64 / 1024.0),
        Some(size) => format!("{size}M"),
    }
}

fn value_f64(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn value_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn value_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list(repo: &Path, json: bool, older_than: Option<f64>) -> Result<()> {
    let trees = audit_trees(repo, older_than);
    let external = audit_external(repo);
    let branches = audit_branches(repo);
    if json {
        let payload = json!({
            "repo": repo.to_string_lossy(),
            "trees": trees,
            "external_trees": external,
            "branches": branches,
            "archives": [],
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    if trees.is_empty() && external.is_empty() {
        println!("No worktrees under .worktrees/ — nothing to reclaim.");
        return Ok(());
    }
    if !trees.is_empty() {
        let total_mb: i64 = trees
            .iter()
            .map(|row| value_i64(row, "size_mb").unwrap_or(0))
            .sum();
        let reapable_mb: i64 = trees
            .iter()
            .filter(|row| value_str(row, "verdict").starts_with("reap"))
            .map(|row| value_i64(row, "size_mb").unwrap_or(0))
            .sum();
        println!(
            "{:<32} {:>6} {:>6} {:<13} REASON",
            "TREE", "AGE", "SIZE", "VERDICT"
        );
        let mut sorted = trees.clone();
        sorted.sort_by(|left, right| {
            value_i64(right, "size_mb")
                .unwrap_or(0)
                .cmp(&value_i64(left, "size_mb").unwrap_or(0))
        });
        for row in &sorted {
            let name = value_str(row, "name");
            let short: String = name.chars().take(32).collect();
            println!(
                "{short:<32} {:>5.1}d {:>6} {:<13} {}",
                value_f64(row, "age_days"),
                fmt_size(value_i64(row, "size_mb")),
                value_str(row, "verdict"),
                value_str(row, "reason"),
            );
        }
        println!(
            "\n{} tree(s), {} total — {} reclaimable now via `hermes worktree prune`.",
            trees.len(),
            fmt_size(Some(total_mb)),
            fmt_size(Some(reapable_mb)),
        );
    }
    if !external.is_empty() {
        println!(
            "\n{} externally-registered worktree(s) (never touched by prune):",
            external.len()
        );
        for row in &external {
            let missing = row.get("missing").and_then(Value::as_bool).unwrap_or(false);
            let locked = row.get("locked").and_then(Value::as_bool).unwrap_or(false);
            let state = if missing {
                "MISSING"
            } else if locked {
                "locked"
            } else {
                "ok"
            };
            let branch = value_str(row, "branch");
            let branch = if branch.is_empty() { "?" } else { branch };
            println!("  {}  [{branch}]  {state}", value_str(row, "path"));
        }
        if external.iter().any(|row| {
            row.get("missing").and_then(Value::as_bool).unwrap_or(false)
                && !row.get("locked").and_then(Value::as_bool).unwrap_or(false)
        }) {
            println!(
                "  Stale registrations (MISSING) are cleaned by `hermes worktree prune` (metadata only)."
            );
        }
    }
    let deletable = branches
        .iter()
        .filter(|row| value_str(row, "verdict") == "delete")
        .count();
    if deletable > 0 {
        println!(
            "{deletable} local branch(es) fully merged/patch-equivalent upstream would also be deleted."
        );
    }
    Ok(())
}

pub fn run(action: Option<WorktreeAction>) -> Result<()> {
    let action = action.unwrap_or(WorktreeAction::List {
        repo: None,
        json: false,
        older_than: None,
    });
    match action {
        WorktreeAction::List {
            repo,
            json,
            older_than,
        } => {
            if older_than.is_some_and(|days| days < 0.0) {
                println!("--older-than must be a non-negative number of days.");
                std::process::exit(1);
            }
            let Some(repo) = resolve_repo(repo.as_deref()) else {
                println!("Not inside a git repository (or pass --repo <path>).");
                std::process::exit(1);
            };
            list(&repo, json, older_than)
        }
        WorktreeAction::Prune { .. } => bail!(
            "hermes worktree prune is not supported by this port yet: safe reclaim and archive handling need worktree_gc. Use `hermes worktree list --json` to audit first."
        ),
        WorktreeAction::Restore { .. } => bail!(
            "hermes worktree restore is not supported by this port yet: archived worktree restore is not implemented in this build."
        ),
    }
}
