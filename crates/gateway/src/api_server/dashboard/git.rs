//! Authenticated dashboard git read routes (`/api/git/status`, worktrees, branches, base-branches,
//! review list/diff, file-diff, rev-parse, commit-context).
//!
//! Safe read-only subset of upstream `hermes_cli/web_routers/git.py` / `hermes_cli/web_git.py`:
//! arguments are passed directly to `git` (never a shell), prompts are disabled, file query
//! parameters are confined to the repository tree, and mutations (stage/unstage/revert/commit/
//! push/create-pr/worktree add/remove/branch switch) plus `gh` network probes remain explicit
//! gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use axum::Json;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::json_error;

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
        } else if line.starts_with("locked") {
            if let Some(tree) = trees.last_mut() {
                tree["locked"] = json!(true);
            }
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
        if let Some(branch) = tree.get("branch").and_then(Value::as_str) {
            if let Some(path) = tree.get("path").and_then(Value::as_str) {
                path_by_branch.insert(branch.to_owned(), path.to_owned());
            }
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

/// Dashboard router fragment for safe git read actions.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/git/status", get(git_status_route))
        .route("/api/git/worktrees", get(git_worktrees_route))
        .route("/api/git/branches", get(git_branches_route))
        .route("/api/git/base-branches", get(git_base_branches_route))
        .route("/api/git/review/list", get(git_review_list_route))
        .route("/api/git/review/diff", get(git_review_diff_route))
        .route("/api/git/file-diff", get(git_file_diff_route))
        .route("/api/git/review/rev-parse", get(git_rev_parse_route))
        .route(
            "/api/git/review/commit-context",
            get(git_commit_context_route),
        )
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
