//! Authenticated dashboard git read and mutation routes (`/api/git/status`, worktrees, branches,
//! base-branches, review list/diff, file-diff, rev-parse, commit-context, stage/unstage/revert/
//! commit/push, worktree add/remove, branch switch).
//!
//! Bounded port of upstream `hermes_cli/web_routers/git.py` / `hermes_cli/web_git.py`: arguments
//! are passed directly to `git` (never a shell), prompts are disabled, file query parameters are
//! confined to the repository tree, profile-home boundaries guard mutations, and `gh` PR/auth/
//! ship flows remain explicit gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, scope};

const MAX_FILES: usize = 200;
const MAX_UNTRACKED_SCAN: usize = 500;
const UNTRACKED_LINE_MAX_BYTES: u64 = 1024 * 1024;
const COMMIT_CONTEXT_DIFF_MAX_CHARS: usize = 120_000;
const COMMIT_CONTEXT_UNTRACKED_MAX: usize = 80;

fn expand_home(raw: &str) -> String {
    let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) else {
        return raw.to_owned();
    };
    if raw == "~" {
        return home.to_string_lossy().into_owned();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return Path::new(&home).join(rest).to_string_lossy().into_owned();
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

fn resolve_repo_path(raw: Option<&str>) -> Result<PathBuf, (StatusCode, String)> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "path is required".to_owned()));
    }
    if raw.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "Invalid path".to_owned()));
    }
    let expanded = expand_home(raw);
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
        Ok(fs::canonicalize(&normalized).unwrap_or(normalized))
    } else {
        Ok(normalized)
    }
}

/// Resolve `file` inside `repo` and return its repository-relative slash path.
fn resolve_repo_file(repo: &Path, raw: &str) -> Result<String, (StatusCode, String)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "file is required".to_owned()));
    }
    if raw.contains('\0') {
        return Err((StatusCode::BAD_REQUEST, "Invalid path".to_owned()));
    }
    let expanded = expand_home(raw);
    let candidate = PathBuf::from(&expanded);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        repo.join(&candidate)
    };
    let normalized = normalize_absolute(&absolute);
    let repo_norm = normalize_absolute(repo);
    let repo_real = fs::canonicalize(repo).unwrap_or_else(|_| repo_norm.clone());
    let Ok(relative) = normalized.strip_prefix(&repo_norm) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "Path is outside the repository".to_owned(),
        ));
    };
    if relative.as_os_str().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "file is required".to_owned()));
    }
    if normalized.exists() {
        let target_real = fs::canonicalize(&normalized).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Invalid repository file path".to_owned(),
            )
        })?;
        if !target_real.starts_with(&repo_real) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Path is outside the repository".to_owned(),
            ));
        }
    }
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "file is required".to_owned()));
    }
    Ok(parts.join("/"))
}

fn git_command(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("--no-pager")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
        .ok()
}

fn git(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    match git_command(cwd, args) {
        Some(output) => (
            output.status.code().unwrap_or(1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ),
        None => (1, String::new(), "git invocation failed".to_owned()),
    }
}

fn git_out(cwd: &Path, args: &[&str]) -> String {
    let (code, out, _) = git(cwd, args);
    if code == 0 { out } else { String::new() }
}

fn git_line(cwd: &Path, args: &[&str]) -> String {
    git_out(cwd, args).trim().to_owned()
}

fn ref_exists(cwd: &Path, reference: &str) -> bool {
    git(cwd, &["rev-parse", "--verify", "--quiet", reference]).0 == 0
}

fn resolve_rename_path(raw: &str) -> String {
    let path = raw.trim();
    if !path.contains(" => ") {
        return path.to_owned();
    }
    if let Some((head, tail)) = path.split_once('{')
        && let Some((inner, suffix)) = tail.split_once('}')
        && let Some((_, to)) = inner.split_once(" => ")
    {
        return format!("{head}{to}{suffix}").replace("//", "/");
    }
    path.rsplit(" => ").next().unwrap_or(path).trim().to_owned()
}

#[derive(Clone, Debug)]
struct Entry {
    tag: char,
    xy: String,
    path: String,
}

impl Entry {
    fn staged(&self) -> bool {
        matches!(self.tag, '1' | '2')
            && self
                .xy
                .chars()
                .next()
                .is_some_and(|code| code != '.' && code != '?')
    }

    fn unstaged(&self) -> bool {
        self.tag == '?'
            || (matches!(self.tag, '1' | '2')
                && self
                    .xy
                    .chars()
                    .nth(1)
                    .is_some_and(|code| code != '.' && code != '?'))
    }

    fn status_letter(&self) -> String {
        if self.tag == '?' {
            return "?".to_owned();
        }
        if self.tag == 'u' {
            return "U".to_owned();
        }
        let first = self.xy.chars().next().unwrap_or('.');
        let code = if first != '.' {
            first
        } else {
            self.xy.chars().nth(1).unwrap_or('.')
        };
        (if code == '.' { 'M' } else { code })
            .to_ascii_uppercase()
            .to_string()
    }

    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "staged": self.staged(),
            "unstaged": self.unstaged(),
            "untracked": self.tag == '?',
            "conflicted": self.tag == 'u',
        })
    }
}

fn walk_entries(raw: &str) -> Vec<Entry> {
    let records: Vec<&str> = raw.split('\0').collect();
    let mut index = 0;
    let mut entries = Vec::new();
    while index < records.len() {
        let record = records[index];
        index += 1;
        let Some(tag) = record.chars().next() else {
            continue;
        };
        match tag {
            '?' => entries.push(Entry {
                tag,
                xy: "??".to_owned(),
                path: record[2..].to_owned(),
            }),
            'u' => {
                let parts: Vec<&str> = record.splitn(11, ' ').collect();
                if let (Some(xy), Some(path)) = (parts.get(1), parts.last()) {
                    entries.push(Entry {
                        tag,
                        xy: (*xy).to_owned(),
                        path: (*path).to_owned(),
                    });
                }
            }
            '1' | '2' => {
                let max_parts = if tag == '1' { 9 } else { 10 };
                let parts: Vec<&str> = record.splitn(max_parts, ' ').collect();
                if tag == '2' {
                    index += 1; // rename/copy origin path record
                }
                if let (Some(xy), Some(path)) = (parts.get(1), parts.last()) {
                    entries.push(Entry {
                        tag,
                        xy: (*xy).to_owned(),
                        path: resolve_rename_path(path),
                    });
                }
            }
            _ => {}
        }
    }
    entries
}

fn numstat(cwd: &Path, args: &[&str]) -> BTreeMap<String, (u64, u64)> {
    let mut command = vec!["diff", "--numstat"];
    command.extend_from_slice(args);
    let mut counts = BTreeMap::new();
    for line in git_out(cwd, &command).lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added = parts[0].parse::<u64>().unwrap_or(0);
        let removed = parts[1].parse::<u64>().unwrap_or(0);
        counts.insert(resolve_rename_path(parts[2]), (added, removed));
    }
    counts
}

fn untracked_insertions(repo: &Path, rel: &str) -> u64 {
    let target = repo.join(rel);
    let Ok(metadata) = fs::symlink_metadata(&target) else {
        return 0;
    };
    if !metadata.file_type().is_file() || metadata.len() > UNTRACKED_LINE_MAX_BYTES {
        return 0;
    }
    let Ok(data) = fs::read(&target) else {
        return 0;
    };
    if data.contains(&0) {
        return 0;
    }
    let newlines = data.iter().filter(|byte| **byte == b'\n').count() as u64;
    if !data.is_empty() && !data.ends_with(b"\n") {
        newlines + 1
    } else {
        newlines
    }
}

fn origin_head_abbrev(cwd: &Path) -> String {
    git_line(cwd, &["rev-parse", "--abbrev-ref", "origin/HEAD"])
}

fn default_branch_name(cwd: &Path) -> Option<String> {
    let head = origin_head_abbrev(cwd);
    if !head.is_empty() && head != "origin/HEAD" {
        return Some(head.split('/').next_back().unwrap_or(&head).to_owned());
    }
    for reference in [
        "refs/heads/main",
        "refs/heads/master",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ] {
        if ref_exists(cwd, reference) {
            return Some(reference.rsplit('/').next().unwrap_or(reference).to_owned());
        }
    }
    None
}

fn branch_base(cwd: &Path) -> Option<String> {
    let head = origin_head_abbrev(cwd);
    let mut candidates: Vec<String> = Vec::new();
    if !head.is_empty() && head != "origin/HEAD" {
        candidates.push(head);
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if !candidates.iter().any(|value| value == candidate) {
            candidates.push(candidate.to_owned());
        }
    }
    candidates.into_iter().find_map(|reference| {
        let base = git_line(cwd, &["merge-base", "HEAD", &reference]);
        (!base.is_empty()).then_some(base)
    })
}

fn status_entries(repo: &Path, extra: &[&str]) -> Result<Vec<Entry>, String> {
    let mut args = vec!["status", "--porcelain=v2"];
    args.extend_from_slice(extra);
    args.push("-z");
    let (code, raw, stderr) = git(repo, &args);
    if code != 0 {
        return Err(stderr.trim().to_owned());
    }
    Ok(walk_entries(&raw))
}

fn repo_status(repo: &Path) -> Option<Value> {
    if !repo.is_dir() {
        return None;
    }
    let (code, raw, _) = git(repo, &["status", "--porcelain=v2", "--branch", "-z"]);
    if code != 0 {
        return None;
    }
    let mut branch: Option<String> = None;
    let mut detached = false;
    let mut ahead: u64 = 0;
    let mut behind: u64 = 0;
    for record in raw.split('\0') {
        if let Some(head) = record.strip_prefix("# branch.head ") {
            detached = head == "(detached)";
            branch = (!detached).then(|| head.to_owned());
        } else if let Some(ab) = record.strip_prefix("# branch.ab ") {
            for token in ab.split_whitespace() {
                if let Some(value) = token.strip_prefix('+') {
                    ahead = value.parse().unwrap_or(0);
                } else if let Some(value) = token.strip_prefix('-') {
                    behind = value.parse().unwrap_or(0);
                }
            }
        }
    }
    let entries = walk_entries(&raw);
    let counts = numstat(repo, &["HEAD"]);
    let mut added: u64 = counts.values().map(|(added, _)| *added).sum();
    added += entries
        .iter()
        .take(MAX_UNTRACKED_SCAN)
        .filter(|entry| entry.tag == '?')
        .map(|entry| untracked_insertions(repo, &entry.path))
        .sum::<u64>();
    let removed: u64 = counts.values().map(|(_, removed)| *removed).sum();
    let files: Vec<Value> = entries.iter().take(MAX_FILES).map(Entry::to_json).collect();
    Some(json!({
        "branch": branch,
        "defaultBranch": default_branch_name(repo),
        "detached": detached,
        "ahead": ahead,
        "behind": behind,
        "staged": entries.iter().filter(|entry| entry.staged()).count(),
        "unstaged": entries.iter().filter(|entry| entry.unstaged()).count(),
        "untracked": entries.iter().filter(|entry| entry.tag == '?').count(),
        "conflicted": entries.iter().filter(|entry| entry.tag == 'u').count(),
        "changed": entries.len(),
        "added": added,
        "removed": removed,
        "files": files,
    }))
}

fn worktree_list(repo: &Path) -> Vec<Value> {
    let mut trees: Vec<Value> = Vec::new();
    for line in git_out(repo, &["worktree", "list", "--porcelain"]).lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            trees.push(json!({
                "path": path.trim(),
                "branch": null,
                "isMain": trees.is_empty(),
                "detached": false,
                "locked": false,
            }));
        } else if trees.is_empty() {
            continue;
        } else if let Some(branch) = line.strip_prefix("branch ") {
            let branch = branch
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap_or(branch.trim());
            if let Some(tree) = trees.last_mut() {
                tree["branch"] = json!(branch);
            }
        } else if line == "detached" {
            if let Some(tree) = trees.last_mut() {
                tree["detached"] = json!(true);
            }
        } else if line.starts_with("locked")
            && let Some(tree) = trees.last_mut()
        {
            tree["locked"] = json!(true);
        }
    }
    trees
}

fn ref_names(repo: &Path, patterns: &[&str], format: &str) -> Vec<String> {
    let format_arg = format!("--format={format}");
    let mut args = vec!["for-each-ref", format_arg.as_str(), "--sort=-committerdate"];
    args.extend_from_slice(patterns);
    git_out(repo, &args)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn branch_list(repo: &Path) -> Vec<Value> {
    let locals = ref_names(repo, &["refs/heads"], "%(refname:short)");
    if locals.is_empty() {
        return Vec::new();
    }
    let worktrees = worktree_list(repo);
    let mut path_by_branch: HashMap<String, String> = HashMap::new();
    for tree in &worktrees {
        if let Some(branch) = tree.get("branch").and_then(Value::as_str)
            && let Some(path) = tree.get("path").and_then(Value::as_str)
        {
            path_by_branch.insert(branch.to_owned(), path.to_owned());
        }
    }
    let trunk = default_branch_name(repo);
    let local_set: std::collections::HashSet<&str> = locals.iter().map(String::as_str).collect();
    let remotes: Vec<String> = ref_names(repo, &["refs/remotes"], "%(refname:short)")
        .into_iter()
        .filter(|name| !name.ends_with("/HEAD"))
        .filter(|name| {
            !name
                .split_once('/')
                .map(|(_, leaf)| leaf)
                .is_some_and(|leaf| local_set.contains(leaf))
        })
        .collect();
    let mut rows = Vec::new();
    for name in &locals {
        rows.push(json!({
            "name": name,
            "checkedOut": path_by_branch.contains_key(name),
            "isDefault": trunk.as_deref() == Some(name.as_str()),
            "isRemote": false,
            "worktreePath": path_by_branch.get(name),
        }));
    }
    for name in remotes {
        rows.push(json!({
            "name": name,
            "checkedOut": false,
            "isDefault": false,
            "isRemote": true,
            "worktreePath": Value::Null,
        }));
    }
    rows
}

fn base_branch_list(repo: &Path) -> Vec<Value> {
    let lines = ref_names(
        repo,
        &["refs/heads", "refs/remotes"],
        "%(refname:short)\t%(committerdate:iso)",
    );
    if lines.is_empty() {
        return Vec::new();
    }
    let origin_head = git_line(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    );
    let default = if !origin_head.is_empty() {
        Some(origin_head)
    } else {
        default_branch_name(repo)
    };
    lines
        .into_iter()
        .filter_map(|line| line.split('\t').next().map(str::to_owned))
        .map(|name| {
            json!({
                "isRemote": name.starts_with("origin/"),
                "isDefault": default.as_deref() == Some(name.as_str()),
                "name": name,
            })
        })
        .collect()
}

fn review_result(mut files: Vec<Value>, repo: &Path, base: Option<String>) -> Value {
    for file in &mut files {
        if file["status"] == json!("?")
            && file["added"] == json!(0)
            && file["removed"] == json!(0)
            && let Some(path) = file["path"].as_str()
        {
            file["added"] = json!(untracked_insertions(repo, path));
        }
    }
    files.sort_by(|left, right| {
        left["path"]
            .as_str()
            .unwrap_or("")
            .cmp(right["path"].as_str().unwrap_or(""))
    });
    json!({"files": files, "base": base})
}

fn review_list(repo: &Path, scope: &str, base_ref: Option<&str>) -> Result<Value, String> {
    if !repo.is_dir() {
        return Ok(json!({"files": [], "base": null}));
    }
    if scope == "branch" || scope == "lastTurn" {
        let base = if scope == "branch" {
            branch_base(repo)
        } else {
            base_ref
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .map(str::to_owned)
        };
        let Some(base) = base else {
            return Ok(json!({"files": [], "base": null}));
        };
        let range = if scope == "branch" {
            format!("{base}...HEAD")
        } else {
            base.clone()
        };
        let mut files: Vec<Value> = numstat(repo, &[range.as_str()])
            .into_iter()
            .map(|(path, (added, removed))| {
                json!({
                    "path": path,
                    "added": added,
                    "removed": removed,
                    "status": "M",
                    "staged": false,
                })
            })
            .collect();
        if scope == "lastTurn" {
            let seen: std::collections::HashSet<String> = files
                .iter()
                .filter_map(|file| file["path"].as_str().map(str::to_owned))
                .collect();
            for entry in status_entries(repo, &[])? {
                if entry.tag == '?' && !seen.contains(&entry.path) {
                    files.push(json!({
                        "path": entry.path,
                        "added": 0,
                        "removed": 0,
                        "status": "?",
                        "staged": false,
                    }));
                }
            }
        }
        return Ok(review_result(files, repo, Some(base)));
    }
    let raw_entries = status_entries(repo, &[])?;
    let staged = numstat(repo, &["--cached"]);
    let unstaged = numstat(repo, &[]);
    let files: Vec<Value> = raw_entries
        .iter()
        .map(|entry| {
            let (staged_added, staged_removed) = staged.get(&entry.path).copied().unwrap_or((0, 0));
            let (unstaged_added, unstaged_removed) =
                unstaged.get(&entry.path).copied().unwrap_or((0, 0));
            json!({
                "path": entry.path,
                "added": staged_added + unstaged_added,
                "removed": staged_removed + unstaged_removed,
                "status": entry.status_letter(),
                "staged": entry.staged(),
            })
        })
        .collect();
    Ok(review_result(files, repo, None))
}

fn single_file_diff(repo: &Path, args: &[&str], file: &str) -> Result<String, String> {
    let literal = format!(":(literal){file}");
    let mut name_args = vec![
        "diff",
        "--no-renames",
        "--name-only",
        "-z",
        "--",
        literal.as_str(),
    ];
    name_args.splice(1..1, args.iter().copied());
    let names = git_out(repo, &name_args);
    if names.is_empty() {
        return Ok(String::new());
    }
    let root_configured = git_line(repo, &["rev-parse", "--show-toplevel"]);
    let root = if root_configured.is_empty() {
        repo.to_path_buf()
    } else {
        PathBuf::from(root_configured)
    };
    let target = fs::canonicalize(repo.join(file)).unwrap_or_else(|_| repo.join(file));
    let mut matched = false;
    for name in names.split('\0').filter(|name| !name.is_empty()) {
        let candidate = fs::canonicalize(root.join(name)).unwrap_or_else(|_| root.join(name));
        if candidate == target {
            matched = true;
        }
    }
    if !matched {
        return Err("Expected a single file, not a directory".to_owned());
    }
    let mut diff_args = vec!["diff", "--no-renames"];
    diff_args.extend_from_slice(args);
    diff_args.push("--");
    diff_args.push(literal.as_str());
    Ok(git_out(repo, &diff_args))
}

fn all_add_diff(repo: &Path, file: &str) -> String {
    if !repo.join(file).is_file() {
        return String::new();
    }
    let devnull = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let (_, out, _) = git(repo, &["diff", "--no-index", "--", devnull, file]);
    out
}

fn review_diff(
    repo: &Path,
    file: &str,
    scope: &str,
    base_ref: Option<&str>,
    staged: bool,
) -> Result<String, String> {
    if !repo.is_dir() {
        return Ok(String::new());
    }
    match scope {
        "branch" => {
            let Some(base) = branch_base(repo) else {
                return Ok(String::new());
            };
            single_file_diff(repo, &[&format!("{base}...HEAD")], file)
        }
        "lastTurn" => {
            let Some(base) = base_ref.map(str::trim).filter(|base| !base.is_empty()) else {
                return Ok(String::new());
            };
            single_file_diff(repo, &[base], file)
        }
        _ if staged => single_file_diff(repo, &["--cached"], file),
        _ => {
            let worktree = single_file_diff(repo, &[], file)?;
            if worktree.trim().is_empty() {
                Ok(all_add_diff(repo, file))
            } else {
                Ok(worktree)
            }
        }
    }
}

fn file_diff_vs_head(repo: &Path, file: &str) -> Result<String, String> {
    if !repo.is_dir() {
        return Ok(String::new());
    }
    let head = single_file_diff(repo, &["HEAD"], file)?;
    if !head.trim().is_empty() {
        return Ok(head);
    }
    let literal = format!(":(literal){file}");
    let status = git_out(repo, &["status", "--porcelain", "--", literal.as_str()]);
    if status.trim_start().starts_with("??") {
        Ok(all_add_diff(repo, file))
    } else {
        Ok(String::new())
    }
}

fn commit_context(repo: &Path) -> Value {
    if !repo.is_dir() {
        return json!({"diff": "", "recent": ""});
    }
    let Ok(entries) = status_entries(repo, &[]) else {
        return json!({"diff": "", "recent": ""});
    };
    let has_staged = entries.iter().any(Entry::staged);
    let args: &[&str] = if has_staged {
        &["diff", "--cached"]
    } else {
        &["diff", "HEAD"]
    };
    let mut diff = git_out(repo, args);
    if diff.chars().count() > COMMIT_CONTEXT_DIFF_MAX_CHARS {
        let truncated: String = diff.chars().take(COMMIT_CONTEXT_DIFF_MAX_CHARS).collect();
        let omitted = diff.chars().count() - COMMIT_CONTEXT_DIFF_MAX_CHARS;
        diff = format!("{truncated}\n# diff truncated: {omitted} chars omitted\n");
    }
    let untracked: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.tag == '?')
        .map(|entry| entry.path.as_str())
        .collect();
    if !untracked.is_empty() {
        let visible = &untracked[..untracked.len().min(COMMIT_CONTEXT_UNTRACKED_MAX)];
        diff.push_str("\n# New (untracked) files:\n");
        for path in visible {
            diff.push_str(&format!("#   {path}\n"));
        }
        if untracked.len() > visible.len() {
            diff.push_str(&format!(
                "#   ... {} more omitted\n",
                untracked.len() - visible.len()
            ));
        }
    }
    let recent = git_line(repo, &["log", "-n", "10", "--pretty=format:%s"]);
    json!({"diff": diff, "recent": recent})
}

fn repo_from_query(query: &HashMap<String, String>) -> Result<PathBuf, Response> {
    resolve_repo_path(query.get("path").map(String::as_str))
        .map_err(|(status, detail)| json_error(status, detail))
}

fn query_bool(query: &HashMap<String, String>, key: &str) -> bool {
    query
        .get(key)
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
}

async fn run_git<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Value, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "git operation failed"),
    }
}

/// `GET /api/git/status?path=...`.
pub(super) async fn git_status_route(Query(query): Query<HashMap<String, String>>) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    run_git(move || Ok(repo_status(&repo).unwrap_or(Value::Null))).await
}

/// `GET /api/git/worktrees?path=...`.
pub(super) async fn git_worktrees_route(Query(query): Query<HashMap<String, String>>) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    run_git(move || Ok(json!({"worktrees": worktree_list(&repo)}))).await
}

/// `GET /api/git/branches?path=...`.
pub(super) async fn git_branches_route(Query(query): Query<HashMap<String, String>>) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    run_git(move || Ok(json!({"branches": branch_list(&repo)}))).await
}

/// `GET /api/git/base-branches?path=...`.
pub(super) async fn git_base_branches_route(
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    run_git(move || Ok(json!({"branches": base_branch_list(&repo)}))).await
}

/// `GET /api/git/review/list?path=...&scope=uncommitted&base=...`.
pub(super) async fn git_review_list_route(
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    let scope = query
        .get("scope")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "uncommitted".to_owned());
    if !matches!(scope.as_str(), "uncommitted" | "branch" | "lastTurn") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "scope must be uncommitted, branch, or lastTurn",
        );
    }
    let base = query.get("base").cloned();
    run_git(move || review_list(&repo, &scope, base.as_deref())).await
}

/// `GET /api/git/review/diff?path=...&file=...&scope=...&base=...&staged=false`.
pub(super) async fn git_review_diff_route(
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    let file = match resolve_repo_file(&repo, query.get("file").map(String::as_str).unwrap_or("")) {
        Ok(file) => file,
        Err((status, detail)) => return json_error(status, detail),
    };
    let scope = query
        .get("scope")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "uncommitted".to_owned());
    if !matches!(scope.as_str(), "uncommitted" | "branch" | "lastTurn") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "scope must be uncommitted, branch, or lastTurn",
        );
    }
    let base = query.get("base").cloned();
    let staged = query_bool(&query, "staged");
    run_git(move || {
        let diff = review_diff(&repo, &file, &scope, base.as_deref(), staged)?;
        Ok(json!({"diff": diff}))
    })
    .await
}

/// `GET /api/git/file-diff?path=...&file=...`.
pub(super) async fn git_file_diff_route(Query(query): Query<HashMap<String, String>>) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    let file = match resolve_repo_file(&repo, query.get("file").map(String::as_str).unwrap_or("")) {
        Ok(file) => file,
        Err((status, detail)) => return json_error(status, detail),
    };
    run_git(move || {
        let diff = file_diff_vs_head(&repo, &file)?;
        Ok(json!({"diff": diff}))
    })
    .await
}

/// `GET /api/git/review/rev-parse?path=...&ref=...`.
pub(super) async fn git_rev_parse_route(Query(query): Query<HashMap<String, String>>) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    let reference = query
        .get("ref")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "HEAD".to_owned());
    if reference.len() > 256
        || reference.contains('\0')
        || reference.starts_with('-')
        || reference
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return json_error(StatusCode::BAD_REQUEST, "Invalid ref");
    }
    run_git(move || {
        let sha = git_line(&repo, &["rev-parse", &reference]);
        Ok(json!({"sha": (!sha.is_empty()).then_some(sha)}))
    })
    .await
}

/// `GET /api/git/review/commit-context?path=...`.
pub(super) async fn git_commit_context_route(
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = match repo_from_query(&query) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    run_git(move || Ok(commit_context(&repo))).await
}

fn git_write_output(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(String, String)],
) -> Option<std::process::Output> {
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.stdin(Stdio::null()).output().ok()
}

fn git_write(cwd: &Path, args: &[&str]) -> Result<(), String> {
    git_write_with_env(cwd, args, &[])
}

fn git_write_with_env(cwd: &Path, args: &[&str], env: &[(String, String)]) -> Result<(), String> {
    let Some(output) = git_write_output(cwd, args, env) else {
        return Err("git invocation failed".to_owned());
    };
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            stderr
        })
    }
}

fn git_write_probe(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    match git_write_output(cwd, args, &[]) {
        Some(output) => (
            output.status.code().unwrap_or(1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ),
        None => (1, String::new(), "git invocation failed".to_owned()),
    }
}

fn commit_identity_env(cwd: &Path) -> Result<Vec<(String, String)>, String> {
    let mut env = Vec::new();
    for role in ["AUTHOR", "COMMITTER"] {
        let (code, out, err) = git(cwd, &["var", &format!("GIT_{role}_IDENT")]);
        if code != 0 {
            let detail = if err.trim().is_empty() {
                "git identity lookup failed".to_owned()
            } else {
                err.trim().to_owned()
            };
            return Err(detail);
        }
        let line = out.trim();
        let Some((name, rest)) = line.split_once(" <") else {
            return Err("git returned an invalid commit identity".to_owned());
        };
        let Some((email, _)) = rest.split_once("> ") else {
            return Err("git returned an invalid commit identity".to_owned());
        };
        env.push((format!("GIT_{role}_NAME"), name.to_owned()));
        env.push((format!("GIT_{role}_EMAIL"), email.to_owned()));
    }
    Ok(env)
}

fn has_staged(repo: &Path) -> Result<bool, String> {
    Ok(status_entries(repo, &[])?.iter().any(Entry::staged))
}

fn push_repo(repo: &Path) -> Result<(), String> {
    let upstream = git_line(
        repo,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    );
    if !upstream.is_empty() {
        return git_write(repo, &["push"]);
    }
    let branch = git_line(repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if !branch.is_empty() && branch != "HEAD" {
        git_write(repo, &["push", "-u", "origin", &branch])?;
    }
    Ok(())
}

fn json_body_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn body_repo_path(body: &Map<String, Value>) -> Result<PathBuf, Response> {
    let Some(raw) = body.get("path").and_then(Value::as_str) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'path' field",
        ));
    };
    resolve_repo_path(Some(raw)).map_err(|(status, detail)| json_error(status, detail))
}

fn body_optional_file(repo: &Path, body: &Map<String, Value>) -> Result<Option<String>, Response> {
    match body.get("file") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(file)) if file.trim().is_empty() => Ok(None),
        Some(Value::String(file)) => resolve_repo_file(repo, file)
            .map(Some)
            .map_err(|(status, detail)| json_error(status, detail)),
        Some(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "file must be a string or null",
        )),
    }
}

/// Guard git mutations against crossing Hermes profile homes: a repository inside another
/// profile's directory is refused unless `?profile=` names that profile; repositories in ordinary
/// workspace directories stay addressable. The served/default profile home layouts are guarded
/// when a sibling profile is explicitly selected.
fn guard_profile_boundary(
    state: &GatewayState,
    query: &HashMap<String, String>,
    repo: &Path,
) -> Result<(), Response> {
    let scope = scope::resolve_query(state, query, true)?;
    let state_root = scope::state_root(&state.profile_root);
    let state_root_canonical = fs::canonicalize(&state_root).unwrap_or_else(|_| state_root.clone());
    let repo_canonical = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let profiles_root = state_root_canonical.join("profiles");
    if let Ok(relative) = repo_canonical.strip_prefix(&profiles_root) {
        let owner = relative
            .components()
            .next()
            .and_then(|component| match component {
                Component::Normal(name) => name.to_str().map(str::to_owned),
                _ => None,
            });
        if let Some(owner) = owner
            && owner != scope.name
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                format!(
                    "Repository is inside profile '{owner}', not the selected profile '{}'",
                    scope.name
                ),
            ));
        }
    } else if scope.name != "default"
        && repo_canonical.starts_with(&state_root_canonical)
        && !repo_canonical.starts_with(&profiles_root)
    {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Repository is inside another Hermes profile home",
        ));
    }
    Ok(())
}

fn require_repo_dir(repo: &Path) -> Result<(), Response> {
    if repo.is_dir() {
        Ok(())
    } else {
        Err(json_error(
            StatusCode::BAD_REQUEST,
            "Repository path is not a directory",
        ))
    }
}

fn sanitize_branch(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/') {
            out.push(ch);
            last_dash = false;
        } else if ch.is_whitespace() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    while out.contains("..") {
        out = out.replace("..", ".");
    }
    let trimmed = out.trim_matches(|ch| matches!(ch, '-' | '.' | '/'));
    trimmed.chars().take(120).collect()
}

fn slugify(raw: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in raw.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            if slug.len() < 40 {
                slug.push(ch);
            }
        } else {
            pending_dash = true;
        }
    }
    let slug = slug.trim_matches('-').chars().take(40).collect::<String>();
    if slug.is_empty() {
        "work".to_owned()
    } else {
        slug
    }
}

fn unique_dir(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    for index in 2..10_000u32 {
        let name = format!(
            "{}-{}",
            base.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("work"),
            index
        );
        let candidate = base.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    base.to_path_buf()
}

fn ensure_repo(repo: &Path) -> Result<(), String> {
    let (code, out, _) = git_write_probe(repo, &["rev-parse", "--is-inside-work-tree"]);
    let mut needs_root = code != 0 || out.trim() != "true";
    if needs_root {
        git_write(repo, &["init"])?;
        needs_root = true;
    } else {
        needs_root = !ref_exists(repo, "HEAD");
    }
    if needs_root {
        git_write(
            repo,
            &[
                "-c",
                "user.email=hermes@localhost",
                "-c",
                "user.name=Hermes",
                "commit",
                "--allow-empty",
                "-m",
                "Initial commit",
            ],
        )?;
    }
    Ok(())
}

fn main_worktree_root(repo: &Path) -> PathBuf {
    let trees = worktree_list(repo);
    trees
        .first()
        .and_then(|tree| tree.get("path"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.to_path_buf())
}

fn default_branch_for_worktrees(cwd: &Path) -> String {
    let origin = origin_head_abbrev(cwd);
    if !origin.is_empty() && origin != "origin/HEAD" {
        return origin
            .split_once('/')
            .map(|(_, branch)| branch.to_owned())
            .unwrap_or(origin);
    }
    let configured = git_line(cwd, &["config", "--get", "init.defaultBranch"]);
    if !configured.is_empty() {
        return configured;
    }
    for branch in ["main", "master"] {
        if ref_exists(cwd, &format!("refs/heads/{branch}")) {
            return branch.to_owned();
        }
    }
    String::new()
}

fn worktree_add(repo: &Path, body: &Map<String, Value>) -> Result<Value, String> {
    ensure_repo(repo)?;
    let root = main_worktree_root(repo);
    let option_text = |key: &str| -> Result<Option<String>, String> {
        match body.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
            }
            Some(_) => Err(format!("{key} must be a string")),
        }
    };
    if let Some(existing) = option_text("existingBranch")? {
        let requested = sanitize_branch(&existing);
        if requested.is_empty() {
            return Err("Branch name is required.".to_owned());
        }
        let remote_ref = format!("refs/remotes/{requested}");
        let remote = ref_exists(&root, &remote_ref);
        let branch = if remote {
            requested
                .split_once('/')
                .map(|(_, branch)| branch.to_owned())
                .unwrap_or_else(|| requested.clone())
        } else {
            requested.clone()
        };
        if !remote && !ref_exists(&root, &format!("refs/heads/{branch}")) {
            return Err(format!("Branch '{requested}' does not exist"));
        }
        if !remote && branch == default_branch_for_worktrees(&root) {
            git_write(&root, &["switch", &branch])?;
            return Ok(json!({
                "path": root.display().to_string(),
                "branch": branch,
                "repoRoot": root.display().to_string(),
            }));
        }
        let target = unique_dir(&root.join(".worktrees").join(slugify(&branch)));
        if remote {
            if let Err(error) = git_write(
                &root,
                &[
                    "worktree",
                    "add",
                    "--track",
                    "-b",
                    &branch,
                    &target.to_string_lossy(),
                    &requested,
                ],
            ) {
                if !error.to_lowercase().contains("already exists") {
                    git_write(
                        &root,
                        &[
                            "worktree",
                            "add",
                            "-b",
                            &branch,
                            &target.to_string_lossy(),
                            &requested,
                        ],
                    )?;
                } else {
                    git_write(
                        &root,
                        &["worktree", "add", &target.to_string_lossy(), &branch],
                    )?;
                }
            }
        } else {
            git_write(
                &root,
                &["worktree", "add", &target.to_string_lossy(), &branch],
            )?;
        }
        return Ok(json!({
            "path": target.display().to_string(),
            "branch": branch,
            "repoRoot": root.display().to_string(),
        }));
    }
    let slug_source = option_text("name")?.unwrap_or_else(|| {
        let value = uuid::Uuid::new_v4().simple().to_string();
        format!("work-{}", &value[..8])
    });
    let slug = slugify(&slug_source);
    let branch = option_text("branch")?
        .map(|branch| sanitize_branch(&branch))
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| format!("hermes/{slug}"));
    let target = unique_dir(&root.join(".worktrees").join(&slug));
    let target_text = target.to_string_lossy().into_owned();
    let mut args: Vec<String> = vec![
        "worktree".to_owned(),
        "add".to_owned(),
        "-b".to_owned(),
        branch.clone(),
        target_text.clone(),
    ];
    if let Some(base) = option_text("base")? {
        if base.len() > 256
            || base.contains('\0')
            || base.chars().any(char::is_control)
            || base.starts_with('-')
        {
            return Err("Invalid base branch".to_owned());
        }
        if let Some(remote_branch) = base.strip_prefix("origin/") {
            let (code, _, _) =
                git_write_probe(&root, &["check-ref-format", "--branch", remote_branch]);
            if code == 0 {
                args.push("--no-track".to_owned());
            }
        }
        args.push(base);
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) = git_write(&root, &arg_refs) {
        if error.to_lowercase().contains("already exists") {
            git_write(&root, &["worktree", "add", &target_text, &branch])?;
        } else {
            return Err(error);
        }
    }
    Ok(json!({
        "path": target.display().to_string(),
        "branch": branch,
        "repoRoot": root.display().to_string(),
    }))
}

fn worktree_remove(repo: &Path, raw_path: &str, force: bool) -> Result<Value, String> {
    let expanded = expand_home(raw_path.trim());
    let candidate = PathBuf::from(&expanded);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&candidate))
            .unwrap_or(candidate)
    };
    let normalized = normalize_absolute(&absolute);
    let canonical = fs::canonicalize(&normalized).unwrap_or_else(|_| normalized.clone());
    let trees = worktree_list(repo);
    let Some(main_root) = trees
        .first()
        .and_then(|tree| tree.get("path"))
        .and_then(Value::as_str)
    else {
        return Err("Repository has no worktrees".to_owned());
    };
    let main_canonical = fs::canonicalize(main_root).unwrap_or_else(|_| PathBuf::from(main_root));
    if canonical == main_canonical {
        return Err("Cannot remove the main worktree".to_owned());
    }
    let listed = trees.iter().any(|tree| {
        tree.get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| {
                let listed = fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
                listed == canonical
            })
    });
    if !listed {
        return Err("Worktree path is not registered with this repository".to_owned());
    }
    let root = main_worktree_root(repo);
    let target = canonical.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&target);
    git_write(&root, &args)?;
    Ok(json!({"removed": normalized.display().to_string()}))
}

fn branch_switch(repo: &Path, raw_branch: &str) -> Result<Value, String> {
    let branch = sanitize_branch(raw_branch);
    if branch.is_empty() {
        return Err("Branch name is required.".to_owned());
    }
    git_write(repo, &["switch", &branch])?;
    Ok(json!({"branch": branch}))
}

/// Injectable `gh` CLI seam for the GitHub auth/ship-info/PR routes (tests inject a fake).
pub(super) trait GhRunner: Send + Sync {
    fn available(&self) -> bool;
    fn run(&self, cwd: &Path, args: &[&str]) -> (bool, String, String);
}

pub(super) struct ProcessGhRunner;

fn gh_on_path() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(if cfg!(windows) { "gh.exe" } else { "gh" });
        fs::metadata(candidate).is_ok_and(|metadata| metadata.is_file())
    })
}

impl GhRunner for ProcessGhRunner {
    fn available(&self) -> bool {
        gh_on_path()
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> (bool, String, String) {
        let output = Command::new("gh")
            .args(args)
            .current_dir(cwd)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .output();
        match output {
            Ok(output) => (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ),
            Err(_) => (false, String::new(), String::new()),
        }
    }
}

pub(super) fn default_gh_runner() -> std::sync::Arc<dyn GhRunner> {
    std::sync::Arc::new(ProcessGhRunner)
}

const GH_AUTH_CACHE_TTL: Duration = Duration::from_secs(300);
const GH_ERROR_TAIL_CHARS: usize = 400;
const PR_QUERY_BRANCH_CHUNK: usize = 50;
const PR_QUERY_BRANCH_CAP: usize = 300;
const PR_NODE_FIELDS: &str = "number state isDraft isCrossRepository title url headRefName";

fn truthy_query(query: &HashMap<String, String>, name: &str) -> bool {
    query.get(name).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `GET /api/git/gh-auth` — cached `{available, authenticated}` for the `gh` CLI.
pub(super) async fn git_gh_auth_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let refresh = truthy_query(&query, "refresh");
    let now = Instant::now();
    if !refresh
        && let Some((cached_at, payload)) = state
            .dashboard
            .gh_auth_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        && now.duration_since(cached_at) < GH_AUTH_CACHE_TTL
    {
        return Json(payload).into_response();
    }
    let runner = state.dashboard.gh_runner();
    let payload = match tokio::task::spawn_blocking(move || {
        if !runner.available() {
            json!({"available": false, "authenticated": false})
        } else {
            let (ok, _, _) = runner.run(Path::new("."), &["auth", "status"]);
            json!({"available": true, "authenticated": ok})
        }
    })
    .await
    {
        Ok(payload) => payload,
        Err(_) => json!({"available": false, "authenticated": false}),
    };
    *state
        .dashboard
        .gh_auth_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((Instant::now(), payload.clone()));
    Json(payload).into_response()
}

/// `GET /api/git/review/ship-info` — `gh` readiness + this branch's PR.
pub(super) async fn git_ship_info_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let repo = match resolve_repo_path(query.get("path").map(String::as_str)) {
        Ok(repo) => repo,
        Err((status, detail)) => return json_error(status, detail),
    };
    let runner = state.dashboard.gh_runner();
    let payload = tokio::task::spawn_blocking(move || {
        if !repo.is_dir() || !runner.available() {
            return json!({"ghReady": false, "pr": null});
        }
        let (ok, _, _) = runner.run(&repo, &["auth", "status"]);
        if !ok {
            return json!({"ghReady": false, "pr": null});
        }
        let (view_ok, out, _) = runner.run(&repo, &["pr", "view", "--json", "url,state,number"]);
        if view_ok
            && let Ok(parsed) = serde_json::from_str::<Value>(out.trim())
            && let Some(url) = parsed
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
        {
            return json!({
                "ghReady": true,
                "pr": {
                    "url": url,
                    "state": parsed.get("state").cloned().unwrap_or(Value::Null),
                    "number": parsed.get("number").cloned().unwrap_or(Value::Null),
                }
            });
        }
        json!({"ghReady": true, "pr": null})
    })
    .await;
    match payload {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "gh operation failed"),
    }
}

fn pr_query(owner: &str, name: &str, branches: &[String], numbers: &[i64]) -> String {
    let mut fields: Vec<String> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let branch_json = serde_json::to_string(branch).unwrap_or_else(|_| String::from("\"\""));
        fields.push(format!(
            "b{index}: pullRequests(headRefName: {branch_json}, first: 5,              orderBy: {{field: CREATED_AT, direction: DESC}}) {{ nodes {{ {PR_NODE_FIELDS} }} }}"
        ));
    }
    for (index, number) in numbers.iter().enumerate() {
        fields.push(format!(
            "n{index}: pullRequest(number: {number}) {{ {PR_NODE_FIELDS} }}"
        ));
    }
    let owner_json = serde_json::to_string(owner).unwrap_or_else(|_| String::from("\"\""));
    let name_json = serde_json::to_string(name).unwrap_or_else(|_| String::from("\"\""));
    format!(
        "query {{ repository(owner: {owner_json}, name: {name_json}) {{\n{}\n}} }}",
        fields.join("\n")
    )
}

fn pr_payload(pr: &Value) -> Value {
    let branch = pr
        .get("headRefName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let draft = pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    let number = pr.get("number").and_then(Value::as_i64).unwrap_or(0);
    let state = pr
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let title = pr
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let url = pr
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    json!({
        "branch": branch,
        "draft": draft,
        "number": number,
        "state": state,
        "title": title,
        "url": url,
    })
}

fn own_pr(key: &str, field: &Value) -> Option<Value> {
    if key.starts_with('n') {
        return field.is_object().then(|| field.clone());
    }
    let nodes = field.get("nodes").and_then(Value::as_array)?;
    nodes
        .iter()
        .find(|node| {
            node.is_object()
                && !node
                    .get("isCrossRepository")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        })
        .cloned()
}

/// `POST /api/git/review/pr-list` — PRs for branches/numbers via `gh api graphql`.
pub(super) async fn git_pr_list_route(State(state): State<GatewayState>, body: Bytes) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    let branches = match body.get("branches") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "branches must be an array of strings",
                    );
                };
                if !text.is_empty() && !out.iter().any(|existing| existing == text) {
                    out.push(text.to_owned());
                    if out.len() >= PR_QUERY_BRANCH_CAP {
                        break;
                    }
                }
            }
            out
        }
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "branches must be an array of strings",
            );
        }
    };
    let numbers = match body.get("numbers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out: Vec<i64> = Vec::new();
            for item in items {
                let Some(number) = item.as_i64() else {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "numbers must be an array of integers",
                    );
                };
                if !out.contains(&number) {
                    out.push(number);
                    if out.len() >= PR_QUERY_BRANCH_CAP {
                        break;
                    }
                }
            }
            out
        }
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "numbers must be an array of integers",
            );
        }
    };
    let runner = state.dashboard.gh_runner();
    let payload = tokio::task::spawn_blocking(move || {
        let not_ready = json!({"ghReady": false, "prs": []});
        if !repo.is_dir() || (branches.is_empty() && numbers.is_empty()) || !runner.available() {
            return not_ready;
        }
        let (repo_ok, repo_out, _) = runner.run(
            &repo,
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "-q",
                ".nameWithOwner",
            ],
        );
        let repo_name = repo_out.trim();
        let Some((owner, name)) = repo_name.split_once('/') else {
            return not_ready;
        };
        if !repo_ok || owner.is_empty() || name.is_empty() {
            return not_ready;
        }
        let mut prs = Vec::new();
        let mut run_chunk = |chunk_branches: &[String], chunk_numbers: &[i64]| {
            let query = pr_query(owner, name, chunk_branches, chunk_numbers);
            let query_arg = format!("query={query}");
            let (ok, out, _) = runner.run(&repo, &["api", "graphql", "-f", query_arg.as_str()]);
            if !ok {
                return;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(out.trim()) else {
                return;
            };
            let Some(repository) = parsed
                .get("data")
                .and_then(|data| data.get("repository"))
                .and_then(Value::as_object)
            else {
                return;
            };
            let mut keys: Vec<String> = Vec::new();
            for index in 0..chunk_branches.len() {
                keys.push(format!("b{index}"));
            }
            for index in 0..chunk_numbers.len() {
                keys.push(format!("n{index}"));
            }
            for key in keys {
                let Some(field) = repository.get(&key) else {
                    continue;
                };
                let Some(pr) = own_pr(&key, field) else {
                    continue;
                };
                let payload = pr_payload(&pr);
                if !payload["branch"].as_str().unwrap_or("").is_empty() {
                    prs.push(payload);
                }
            }
        };
        for chunk in branches.chunks(PR_QUERY_BRANCH_CHUNK) {
            run_chunk(chunk, &[]);
        }
        for chunk in numbers.chunks(PR_QUERY_BRANCH_CHUNK) {
            run_chunk(&[], chunk);
        }
        json!({"ghReady": true, "prs": prs})
    })
    .await;
    match payload {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "gh operation failed"),
    }
}

fn gh_error_tail(error: &str) -> String {
    let trimmed = error.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= GH_ERROR_TAIL_CHARS {
        return trimmed.to_owned();
    }
    chars[chars.len() - GH_ERROR_TAIL_CHARS..].iter().collect()
}

/// `POST /api/git/review/create-pr` — push (best effort) then `gh pr create --fill`.
pub(super) async fn git_create_pr_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let runner = state.dashboard.gh_runner();
    run_mutation(move || {
        if !runner.available() {
            return Err("gh pr create failed: is gh installed and authenticated?".to_owned());
        }
        let _ = push_repo(&repo);
        let (ok, out, err) = runner.run(&repo, &["pr", "create", "--fill"]);
        if !ok {
            let detail = gh_error_tail(&err);
            let detail = if detail.is_empty() {
                "is gh installed and authenticated?".to_owned()
            } else {
                detail
            };
            return Err(format!("gh pr create failed: {detail}"));
        }
        let url = out
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .to_owned();
        Ok(json!({"url": url}))
    })
    .await
}

/// `POST /api/git/review/stage`.
pub(super) async fn git_stage_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let file = match body_optional_file(&repo, &body) {
        Ok(file) => file,
        Err(response) => return response,
    };
    run_mutation(move || {
        let mut args = vec!["add"];
        if let Some(file) = file.as_deref() {
            args.push("--");
            args.push(file);
        } else {
            args.push("-A");
        }
        git_write(&repo, &args)?;
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/git/review/unstage`.
pub(super) async fn git_unstage_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let file = match body_optional_file(&repo, &body) {
        Ok(file) => file,
        Err(response) => return response,
    };
    run_mutation(move || {
        let mut args = vec!["reset", "-q", "HEAD"];
        if let Some(file) = file.as_deref() {
            args.push("--");
            args.push(file);
        }
        git_write(&repo, &args)?;
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/git/review/revert`.
pub(super) async fn git_revert_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let file = match body_optional_file(&repo, &body) {
        Ok(file) => file,
        Err(response) => return response,
    };
    run_mutation(move || {
        let target = file.as_deref().unwrap_or(".");
        // Untracked files make `checkout HEAD --` fail; clean still removes them, matching
        // upstream's best-effort checkout + clean pair.
        let _ = git_write_probe(&repo, &["checkout", "HEAD", "--", target]);
        let (code, _, stderr) = git_write_probe(&repo, &["clean", "-fd", "--", target]);
        if code != 0 {
            return Err(if stderr.trim().is_empty() {
                "git clean failed".to_owned()
            } else {
                stderr.trim().to_owned()
            });
        }
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/git/review/commit`.
pub(super) async fn git_commit_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let Some(message) = body
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a non-empty string 'message' field",
        );
    };
    if message.len() > 16 * 1024 {
        return json_error(StatusCode::BAD_REQUEST, "Commit message is too large");
    }
    let message = message.to_owned();
    let push = body.get("push").and_then(Value::as_bool).unwrap_or(false);
    run_mutation(move || {
        let env = commit_identity_env(&repo)?;
        if !has_staged(&repo)? {
            git_write(&repo, &["add", "-A"])?;
        }
        git_write_with_env(&repo, &["commit", "-m", &message], &env)?;
        if push {
            push_repo(&repo)?;
        }
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/git/review/push`.
pub(super) async fn git_push_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    run_mutation(move || {
        push_repo(&repo)?;
        Ok(json!({"ok": true}))
    })
    .await
}

/// `POST /api/git/worktree/add`.
pub(super) async fn git_worktree_add_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    run_mutation(move || worktree_add(&repo, &body)).await
}

/// `POST /api/git/worktree/remove`.
pub(super) async fn git_worktree_remove_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let Some(worktree_path) = body.get("worktreePath").and_then(Value::as_str) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'worktreePath' field",
        );
    };
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let worktree_path = worktree_path.to_owned();
    run_mutation(move || worktree_remove(&repo, &worktree_path, force)).await
}

/// `POST /api/git/branch/switch`.
pub(super) async fn git_branch_switch_route(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let body = match json_body_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let repo = match body_repo_path(&body) {
        Ok(repo) => repo,
        Err(response) => return response,
    };
    if let Err(response) = require_repo_dir(&repo) {
        return response;
    }
    if let Err(response) = guard_profile_boundary(&state, &query, &repo) {
        return response;
    }
    let Some(branch) = body.get("branch").and_then(Value::as_str) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'branch' field",
        );
    };
    let branch = branch.to_owned();
    run_mutation(move || branch_switch(&repo, &branch)).await
}

async fn run_mutation<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Value, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => json_error(StatusCode::BAD_REQUEST, message),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "git operation failed"),
    }
}

/// Dashboard router fragment for safe git reads and profile-guarded mutations.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/git/status", get(git_status_route))
        .route("/api/git/worktrees", get(git_worktrees_route))
        .route("/api/git/branches", get(git_branches_route))
        .route("/api/git/base-branches", get(git_base_branches_route))
        .route("/api/git/review/list", get(git_review_list_route))
        .route("/api/git/review/diff", get(git_review_diff_route))
        .route("/api/git/file-diff", get(git_file_diff_route))
        .route("/api/git/review/rev-parse", get(git_rev_parse_route))
        .route("/api/git/gh-auth", get(git_gh_auth_route))
        .route("/api/git/review/ship-info", get(git_ship_info_route))
        .route("/api/git/review/pr-list", post(git_pr_list_route))
        .route("/api/git/review/create-pr", post(git_create_pr_route))
        .route(
            "/api/git/review/commit-context",
            get(git_commit_context_route),
        )
        .route("/api/git/review/stage", post(git_stage_route))
        .route("/api/git/review/unstage", post(git_unstage_route))
        .route("/api/git/review/revert", post(git_revert_route))
        .route("/api/git/review/commit", post(git_commit_route))
        .route("/api/git/review/push", post(git_push_route))
        .route("/api/git/worktree/add", post(git_worktree_add_route))
        .route("/api/git/worktree/remove", post(git_worktree_remove_route))
        .route("/api/git/branch/switch", post(git_branch_switch_route))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_and_file_guards_are_strict() {
        assert_eq!(resolve_rename_path("a.txt"), "a.txt");
        assert_eq!(resolve_rename_path("old => new.txt"), "new.txt");
        assert_eq!(
            resolve_rename_path("dir/{old => new}/file.txt"),
            "dir/new/file.txt"
        );

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/a.txt"), "hi").unwrap();
        let repo = fs::canonicalize(repo).unwrap();
        assert_eq!(resolve_repo_file(&repo, "sub/a.txt").unwrap(), "sub/a.txt");
        let escaped = resolve_repo_file(&repo, "../outside.txt").unwrap_err();
        assert_eq!(escaped.0, StatusCode::BAD_REQUEST);
        let absolute = repo.join("sub/a.txt");
        assert_eq!(
            resolve_repo_file(&repo, &absolute.to_string_lossy()).unwrap(),
            "sub/a.txt"
        );
    }
}
