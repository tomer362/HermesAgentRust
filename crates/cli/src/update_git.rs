//! Bounded git/update plumbing seams ported from upstream `hermes_cli/update_cmd_git.py`,
//! `hermes_cli/update_cmd_stash.py`, `hermes_cli/update_contract.py` and
//! `hermes_cli/update_channel.py` helpers.
//!
//! Every function takes an injectable [`GitRunner`] and an explicit working directory so tests use a
//! deterministic fake runner rather than a real checkout or network. The production
//! [`SystemGitRunner`] disables prompts and lazy fetches and captures output as UTF-8 lossy text.
//!
//! Some seam helpers are currently exercised by unit tests and reserved for the full git updater.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use regex::Regex;
use serde::Serialize;

pub const OFFICIAL_REPO_URL: &str = "https://github.com/NousResearch/hermes-agent.git";
pub const OFFICIAL_REPOSITORY: &str = "NousResearch/hermes-agent";
pub const SKIP_UPSTREAM_PROMPT_FILE: &str = ".skip_upstream_prompt";
pub const ORPHAN_RESCUE_REFS_TO_KEEP: usize = 10;
pub const ORPHAN_RESCUE_REF_MAX_AGE_DAYS: i64 = 30;
pub const AUTOSTASH_NAME_PREFIX: &str = "hermes-update-autostash-";
pub const COMMIT_BUILD_UPDATE_MESSAGE: &str =
    "This build doesn't get updates. Ask the developer who gave it to you for a new build.";

const OFFICIAL_REPO_URLS: [&str; 4] = [
    "https://github.com/NousResearch/hermes-agent.git",
    "git@github.com:NousResearch/hermes-agent.git",
    "https://github.com/NousResearch/hermes-agent",
    "git@github.com:NousResearch/hermes-agent",
];

/// Captured result of one injected git invocation.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GitOutput {
    pub code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable git command boundary. Implementations receive the working directory and argv without
/// a leading `git` token.
pub trait GitRunner: Send + Sync {
    fn run(&self, cwd: &Path, args: &[String]) -> std::result::Result<GitOutput, String>;
}

/// Real git runner used by the CLI surfaces.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemGitRunner;

impl GitRunner for SystemGitRunner {
    fn run(&self, cwd: &Path, args: &[String]) -> std::result::Result<GitOutput, String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "Never")
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()
            .map_err(|error| format!("git: {error}"))?;
        Ok(GitOutput {
            code: output.status.code(),
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// Stripped stdout of a successful git invocation; `None` on failure or runner error.
pub fn git_stdout(git: &dyn GitRunner, cwd: &Path, values: &[&str]) -> Option<String> {
    let output = git.run(cwd, &args(values)).ok()?;
    if !output.success {
        return None;
    }
    let value = output.stdout.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

pub fn git_ok(git: &dyn GitRunner, cwd: &Path, values: &[&str]) -> bool {
    git.run(cwd, &args(values))
        .map(|output| output.success)
        .unwrap_or(false)
}

/// Refspec that always writes `<remote>/<branch>` even for single-branch/tag-pinned clones.
pub fn tracking_refspec(remote: &str, branch: &str) -> String {
    format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}")
}

fn normalize_repo_url(url: &str) -> String {
    url.trim()
        .trim_end_matches('/')
        .strip_suffix(".git")
        .unwrap_or(url.trim().trim_end_matches('/'))
        .to_owned()
}

fn official_url_set() -> BTreeSet<String> {
    OFFICIAL_REPO_URLS
        .iter()
        .map(|url| normalize_repo_url(url))
        .collect()
}

pub fn is_fork_origin(origin_url: Option<&str>) -> bool {
    let Some(origin) = origin_url else {
        return false;
    };
    !official_url_set().contains(&normalize_repo_url(origin))
}

fn github_origin_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?$",
        )
        .expect("valid github origin regex")
    })
}

/// `owner/repo` for a GitHub remote URL, or `None` for local paths and other hosts.
pub fn github_repository_from_url(url: &str) -> Option<String> {
    github_origin_regex()
        .captures(url.trim())
        .map(|captures| captures[1].to_owned())
}

pub fn source_repository(origin_url: Option<&str>) -> String {
    origin_url
        .and_then(github_repository_from_url)
        .unwrap_or_else(|| OFFICIAL_REPOSITORY.to_owned())
}

pub fn get_origin_url(git: &dyn GitRunner, cwd: &Path) -> Option<String> {
    git_stdout(git, cwd, &["remote", "get-url", "origin"])
}

pub fn has_upstream_remote(git: &dyn GitRunner, cwd: &Path) -> bool {
    git_ok(git, cwd, &["remote", "get-url", "upstream"])
}

pub fn add_upstream_remote(git: &dyn GitRunner, cwd: &Path) -> bool {
    git_ok(git, cwd, &["remote", "add", "upstream", OFFICIAL_REPO_URL])
}

/// Count commits on `head` not on `base`, or `-1` when git cannot answer.
pub fn count_commits_between(git: &dyn GitRunner, cwd: &Path, base: &str, head: &str) -> i64 {
    git_stdout(
        git,
        cwd,
        &["rev-list", "--count", &format!("{base}..{head}")],
    )
    .and_then(|value| value.parse::<i64>().ok())
    .unwrap_or(-1)
}

/// `"<branch> @ <short-sha>"` (`"detached @ ..."` when not on a branch), or `None`.
pub fn branch_head_label(git: &dyn GitRunner, cwd: &Path) -> Option<String> {
    let branch = git_stdout(git, cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let sha = git_stdout(git, cwd, &["rev-parse", "--short", "HEAD"])?;
    if branch.is_empty() || sha.is_empty() {
        return None;
    }
    let branch = if branch == "HEAD" {
        "detached"
    } else {
        &branch
    };
    Some(format!("{branch} @ {sha}"))
}

pub fn branch_head_suffix(git: &dyn GitRunner, cwd: &Path) -> String {
    branch_head_label(git, cwd)
        .map(|label| format!(" [{label}]"))
        .unwrap_or_default()
}

/// Upstream `_translate_upstream_name`-free prune of `refs/hermes-update-backups/<kind>-<branch>-*`.
pub fn prune_orphan_rescue_refs(
    git: &dyn GitRunner,
    cwd: &Path,
    branch: &str,
    keep: usize,
    max_age_days: i64,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut stale: BTreeSet<String> = BTreeSet::new();
    for kind in ["orphan", "diverged", "detached"] {
        let prefix = format!("refs/hermes-update-backups/{kind}-{branch}-");
        let Some(output) = git
            .run(
                cwd,
                &args(&[
                    "for-each-ref",
                    "--format=%(refname)",
                    "--sort=refname",
                    &format!("{prefix}*"),
                ]),
            )
            .ok()
        else {
            continue;
        };
        if !output.success {
            continue;
        }
        let refs: Vec<String> = output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if keep == 0 {
            stale.extend(refs.iter().cloned());
        } else if refs.len() > keep {
            stale.extend(refs[..refs.len() - keep].iter().cloned());
        }
        if max_age_days > 0 {
            let cutoff = now - chrono::Duration::days(max_age_days);
            for reference in &refs {
                let stamp = reference
                    .strip_prefix(&prefix)
                    .map(|rest| rest.chars().take(15).collect::<String>());
                if let Some(stamp) = stamp
                    && let Ok(parsed) = NaiveDateTime::parse_from_str(&stamp, "%Y%m%d-%H%M%S")
                {
                    let parsed = parsed.and_utc();
                    if parsed < cutoff {
                        stale.insert(reference.clone());
                    }
                }
            }
        }
    }
    let mut deleted = Vec::new();
    for reference in stale {
        if git_ok(git, cwd, &["update-ref", "-d", &reference]) {
            deleted.push(reference);
        }
    }
    deleted
}

/// Park commits made on a detached HEAD under an expiring rescue ref before moving HEAD.
/// Returns the created rescue ref name, `None` when HEAD is attached/reachable/already safe.
pub fn park_detached_head(
    git: &dyn GitRunner,
    cwd: &Path,
    branch: &str,
    stamp: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    if git_ok(git, cwd, &["symbolic-ref", "-q", "HEAD"]) {
        return Ok(None);
    }
    let Some(sha) = git_stdout(
        git,
        cwd,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    ) else {
        return Ok(None);
    };
    let contains = git.run(
        cwd,
        &args(&["for-each-ref", "--contains", &sha, "--format=%(refname)"]),
    );
    if let Ok(output) = &contains
        && output.success
        && output
            .stdout
            .split_whitespace()
            .any(|reference| reference != "refs/stash")
    {
        return Ok(None);
    }
    let rescue_ref = format!(
        "refs/hermes-update-backups/detached-{branch}-{stamp}-{}",
        &sha[..sha.len().min(12)]
    );
    if !git_ok(git, cwd, &["update-ref", &rescue_ref, &sha]) {
        bail!(
            "HEAD is detached at {} and backing it up to {rescue_ref} failed; update stopped so those commits are not orphaned",
            &sha[..sha.len().min(12)]
        );
    }
    let _ = prune_orphan_rescue_refs(
        git,
        cwd,
        branch,
        ORPHAN_RESCUE_REFS_TO_KEEP,
        ORPHAN_RESCUE_REF_MAX_AGE_DAYS,
        now,
    );
    Ok(Some(rescue_ref))
}

/// Decide whether a clean parked branch may be switched to the update target.
/// Mirrors upstream `_assess_parked_branch_switch`: `(can_switch, reason)` where `reason` is empty,
/// `unmerged:<n>`, `disabled`, `dirty` or `unverifiable`.
pub fn assess_parked_branch_switch(
    git: &dyn GitRunner,
    cwd: &Path,
    target_branch: &str,
    auto_switch_parked_branch: bool,
) -> (bool, String) {
    if !auto_switch_parked_branch {
        return (false, "disabled".to_owned());
    }
    let Some(status) = git.run(cwd, &args(&["status", "--porcelain"])).ok() else {
        return (false, "unverifiable".to_owned());
    };
    if !status.success {
        return (false, "unverifiable".to_owned());
    }
    if !status.stdout.trim().is_empty() {
        return (false, "dirty".to_owned());
    }
    let ahead = git
        .run(
            cwd,
            &args(&[
                "rev-list",
                "--count",
                &format!("origin/{target_branch}..HEAD"),
            ]),
        )
        .ok();
    let Some(ahead) = ahead.filter(|output| output.success) else {
        return (false, "unverifiable".to_owned());
    };
    let Ok(ahead_count) = ahead.stdout.trim().parse::<u64>() else {
        return (false, "unverifiable".to_owned());
    };
    if ahead_count == 0 {
        return (true, String::new());
    }
    let promisor = git
        .run(
            cwd,
            &args(&[
                "config",
                "--get-regexp",
                r"^(remote\..*\.promisor|extensions\.partialclone)$",
            ]),
        )
        .ok()
        .map(|output| output.stdout)
        .unwrap_or_default();
    let partial = promisor.lines().any(|line| {
        line.split_whitespace()
            .last()
            .is_some_and(|value| !value.eq_ignore_ascii_case("false"))
    });
    if partial {
        return (true, format!("unmerged:{ahead_count}"));
    }
    let cherry = git.run(cwd, &args(&["cherry", &format!("origin/{target_branch}")]));
    let Ok(cherry) = cherry else {
        return (true, format!("unmerged:{ahead_count}"));
    };
    if !cherry.success {
        return (true, format!("unmerged:{ahead_count}"));
    }
    let unmerged = cherry
        .stdout
        .lines()
        .filter(|line| line.starts_with('+'))
        .count();
    if unmerged > 0 {
        (true, format!("unmerged:{unmerged}"))
    } else {
        (true, String::new())
    }
}

fn has_http_code(stderr: &str, codes: &[&str]) -> bool {
    codes.iter().any(|code| {
        stderr.contains(&format!("HTTP {code}"))
            || stderr.contains(&format!("returned error: {code}"))
    })
}

/// Map git-fetch stderr to the one-line diagnosis upstream prints.
pub fn classify_fetch_failure(stderr: &str) -> &'static str {
    let lower = stderr.to_ascii_lowercase();
    if has_http_code(stderr, &["429"]) || lower.contains("rate limit") {
        return "✗ GitHub is rate limiting requests or having an outage (HTTP 429) — try again in 5 minutes.";
    }
    if has_http_code(stderr, &["500", "502", "503", "504"]) {
        return "✗ GitHub appears to be having an outage — try again in a few minutes (https://www.githubstatus.com).";
    }
    if stderr.contains("Could not resolve host") || stderr.contains("unable to access") {
        return "✗ Network error — cannot reach the remote repository.";
    }
    if stderr.contains("could not read Username") || stderr.contains("terminal prompts disabled") {
        return "✗ GitHub rejected the anonymous fetch (asked for a login) — this usually means a GitHub outage; try again in a few minutes (https://www.githubstatus.com). If it persists, check `git remote -v` points at a public repo.";
    }
    if stderr.contains("Authentication failed") {
        return "✗ Authentication failed — check your git credentials or SSH key.";
    }
    if stderr.contains("Permission denied (publickey)")
        || stderr.contains("Host key verification failed")
    {
        return "✗ SSH authentication failed — check your SSH key is added to GitHub, or switch `origin` to HTTPS: `git remote set-url origin https://github.com/NousResearch/hermes-agent.git`.";
    }
    "✗ Failed to fetch updates from origin."
}

fn normalized_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        return parent.join(name);
    }
    path.to_path_buf()
}

fn same_path(left: &Path, right: &Path) -> bool {
    let left = normalized_path(left).to_string_lossy().to_lowercase();
    let right = normalized_path(right).to_string_lossy().to_lowercase();
    left == right
}

/// True when a fetch failed because git cannot open the checkout itself (damaged `.git`), not because
/// of its remote.
pub fn checkout_rejected_by_git(git: &dyn GitRunner, root: &Path, stderr: &str) -> bool {
    if !stderr
        .lines()
        .any(|line| line.starts_with("fatal: not a git repository"))
    {
        return false;
    }
    let Some(top) = git.run(root, &args(&["rev-parse", "--show-toplevel"])).ok() else {
        return true;
    };
    if !top.success {
        return true;
    }
    let top_path = Path::new(top.stdout.trim());
    top_path.as_os_str().is_empty() || !same_path(top_path, root)
}

/// Another repository git resolves *root* to (an enclosing repo), or `None` when git sees the root.
pub fn enclosing_repo_of_checkout(git: &dyn GitRunner, root: &Path) -> Option<String> {
    let top = git
        .run(root, &args(&["rev-parse", "--show-toplevel"]))
        .ok()?;
    if !top.success {
        return None;
    }
    let found = top.stdout.trim();
    if found.is_empty() || same_path(Path::new(found), root) {
        return None;
    }
    Some(found.to_owned())
}

pub fn damaged_checkout_message(root: &Path, windows: bool) -> String {
    if windows {
        let quoted = root.display().to_string().replace('\'', "''");
        format!(
            "✗ This Hermes checkout's git data is damaged (git no longer recognizes {}), so it cannot be updated in place.\n  Run the installer again to repair it; it moves the damaged checkout aside and keeps your config and chats:\n    & ([scriptblock]::Create((irm https://hermes-agent.nousresearch.com/install.ps1))) -InstallDir '{quoted}'",
            root.join(".git").display()
        )
    } else {
        let quoted = shell_quote(&root.display().to_string());
        format!(
            "✗ This Hermes checkout's git data is damaged (git no longer recognizes {}), so it cannot be updated in place.\n  Run the installer again to repair it; it moves the damaged checkout aside and keeps your config and chats:\n    curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash -s -- --dir {quoted}",
            root.join(".git").display()
        )
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Restore `package-lock.json` files npm rewrote, unless the sibling `package.json` is dirty.
pub fn discard_lockfile_churn(git: &dyn GitRunner, repo_root: &Path) -> Result<usize> {
    let diff = git
        .run(repo_root, &args(&["diff", "--name-only"]))
        .map_err(anyhow::Error::msg)?;
    if !diff.success {
        return Ok(0);
    }
    let changed: Vec<&str> = diff
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let dirty_manifests: BTreeSet<&Path> = changed
        .iter()
        .filter(|path| path.ends_with("package.json"))
        .map(|path| Path::new(path).parent().unwrap_or_else(|| Path::new("")))
        .collect();
    let dirty: Vec<&str> = changed
        .iter()
        .copied()
        .filter(|path| path.ends_with("package-lock.json"))
        .filter(|path| {
            !dirty_manifests.contains(Path::new(path).parent().unwrap_or_else(|| Path::new("")))
        })
        .collect();
    if dirty.is_empty() {
        return Ok(0);
    }
    let mut checkout_args = vec!["checkout".to_owned(), "--".to_owned()];
    checkout_args.extend(dirty.iter().map(|path| (*path).to_owned()));
    // Best effort, matching upstream `_git_run` (errors are ignored).
    let _ = git.run(repo_root, &checkout_args);
    Ok(dirty.len())
}

/// Take a managed checkout off `core.autocrlf=true` without leaving line-ending churn dirty.
/// Returns the number of normalized paths when the pin was written, `None` otherwise.
pub fn normalize_managed_eol(git: &dyn GitRunner, repo_root: &Path) -> Result<Option<usize>> {
    let current = git
        .run(repo_root, &args(&["config", "--get", "core.autocrlf"]))
        .map_err(anyhow::Error::msg)?;
    if !current.stdout.trim().eq_ignore_ascii_case("true") {
        return Ok(None);
    }
    let probe = |values: &[&str]| -> Option<GitOutput> {
        let mut full = vec!["-c".to_owned(), "core.autocrlf=false".to_owned()];
        full.extend(values.iter().map(|value| (*value).to_owned()));
        git.run(repo_root, &full).ok()
    };
    let eol_only = || -> Option<BTreeSet<String>> {
        let all_dirty = probe(&["diff", "-z", "--name-only"])?;
        let real_dirty = probe(&[
            "-c",
            "core.quotepath=false",
            "diff",
            "--numstat",
            "--ignore-cr-at-eol",
        ])?;
        if !all_dirty.success || !real_dirty.success {
            return None;
        }
        let all: BTreeSet<String> = all_dirty
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        let real: BTreeSet<String> = real_dirty
            .stdout
            .lines()
            .filter_map(|line| line.split('\t').nth(2))
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect();
        Some(all.difference(&real).cloned().collect())
    };
    let Some(paths) = eol_only() else {
        return Ok(None);
    };
    if !paths.is_empty() {
        let mut checkout = vec![
            "-c".to_owned(),
            "core.autocrlf=false".to_owned(),
            "checkout".to_owned(),
            "--".to_owned(),
        ];
        checkout.extend(paths.iter().cloned());
        let _ = git.run(repo_root, &checkout);
        if eol_only().is_some_and(|remaining| !remaining.is_empty()) {
            return Ok(None);
        }
    }
    let pinned = git
        .run(repo_root, &args(&["config", "core.autocrlf", "false"]))
        .map_err(anyhow::Error::msg)?;
    if !pinned.success {
        return Ok(None);
    }
    Ok(Some(paths.len()))
}

/// A refused in-place update with the remediation command to print.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateRefusal {
    pub code: String,
    pub message: String,
    pub update_command: String,
}

fn read_stamp(root: &Path) -> serde_json::Value {
    fs::read_to_string(root.join("install-stamp.json"))
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}))
}

fn sealed_steward(root: &Path) -> Option<String> {
    if root.join(".git").exists() {
        return None;
    }
    let stamp = read_stamp(root);
    Some(
        stamp
            .get("distribution")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_owned(),
    )
}

pub fn steward_update_message(steward: &str) -> String {
    match steward {
        "desktop-app" => "✗ This Hermes runs from inside the desktop app bundle.\n\nManage updates from within the desktop app.\nPrefer a self-managed source install? See:\n  https://hermes-agent.nousresearch.com/docs/user-guide/switching-to-source".to_owned(),
        "nix" => "✗ This Hermes runs from the Nix store.\n\nThe store path is immutable. Update through your flake:\n  nix flake update && rebuild your profile or system".to_owned(),
        "apt-termux" => "✗ This Hermes runs from a Termux APT package.\n\nThe package manager owns the code tree. Update with:\n  pkg upgrade hermes-agent".to_owned(),
        other => format!("✗ This Hermes install is managed by {other}.\n\nThe tree has no git checkout, so `hermes update` cannot update it.\nUpdate it with the tool that installed it."),
    }
}

pub fn docker_update_message() -> &'static str {
    "✗ ``hermes update`` doesn't apply inside the Docker container.\n\nHermes Agent runs as a published image (nousresearch/hermes-agent), not a\ngit checkout — the container has no working tree to pull into.  Update by\npulling a fresh image and restarting your container instead:\n\n  docker pull nousresearch/hermes-agent:latest\n  # then restart whatever started the container, e.g.:\n  docker compose up -d --force-recreate hermes-agent\n\nNotes:\n  • Your config and session history live under ``$HERMES_HOME`` and persist\n    across image upgrades — re-pulling doesn't lose any state."
}

fn refusal_for_method(code: &str, method: &str, message: Option<String>) -> UpdateRefusal {
    let command = match method {
        "docker" => "docker pull nousresearch/hermes-agent:latest".to_owned(),
        "apt" => "pkg upgrade hermes-agent".to_owned(),
        "nix" => "nix flake update && rebuild your profile or system".to_owned(),
        other => other.to_owned(),
    };
    let message = message.unwrap_or_else(|| {
        if method == "docker" {
            docker_update_message().to_owned()
        } else {
            command.clone()
        }
    });
    UpdateRefusal {
        code: code.to_owned(),
        message,
        update_command: command,
    }
}

fn steward_refusal(steward: &str) -> UpdateRefusal {
    let method = match steward {
        "docker" => Some("docker"),
        "nix" => Some("nix"),
        "apt-termux" => Some("apt"),
        _ => None,
    };
    match method {
        Some("docker") => refusal_for_method(steward, "docker", None),
        Some(method) => refusal_for_method(steward, method, Some(steward_update_message(steward))),
        None => UpdateRefusal {
            code: steward.to_owned(),
            message: steward_update_message(steward),
            update_command: if steward == "desktop-app" {
                "Manage updates from within the desktop app".to_owned()
            } else {
                format!("update via {steward}")
            },
        },
    }
}

fn install_method_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "docker" => Some("docker"),
        "apt" | "apt-termux" | "termux" => Some("apt"),
        "nix" | "nixos" | "home-manager" => Some("nix"),
        "desktop-app" => Some("desktop"),
        _ => None,
    }
}

fn refusal_for_install_method(code: &str, method: &str) -> UpdateRefusal {
    if method == "docker" || method == "apt" || method == "nix" {
        refusal_for_method(code, method, None)
    } else {
        refusal_for_method(
            code,
            "desktop-app",
            Some(steward_update_message("desktop-app")),
        )
    }
}

/// Evaluate the in-place update admission gate. `None` means the install may be updated in place;
/// `Some(refusal)` means the caller must print the message and exit 2 without mutating anything.
pub fn evaluate_update_admission(
    project_root: &Path,
    home_root: Option<&Path>,
    managed_system: Option<&str>,
) -> Option<UpdateRefusal> {
    let stamp = read_stamp(project_root);
    if stamp.get("source").and_then(serde_json::Value::as_str) == Some("commit-build") {
        return Some(UpdateRefusal {
            code: "commit-build".to_owned(),
            message: COMMIT_BUILD_UPDATE_MESSAGE.to_owned(),
            update_command: String::new(),
        });
    }
    if let Ok(raw) = fs::read_to_string(project_root.join(".install_method"))
        && let Some(method) = install_method_value(&raw)
    {
        return Some(refusal_for_install_method(method, method));
    }
    if let Some(managed) = managed_system {
        if let Some(method) = install_method_value(managed) {
            return Some(refusal_for_install_method(method, method));
        }
        return Some(UpdateRefusal {
            code: "managed".to_owned(),
            message: format!(
                "✗ This Hermes installation is managed by {managed}.\n\nUse your package manager to upgrade or reinstall Hermes."
            ),
            update_command: format!("update via {managed}"),
        });
    }
    if let Some(home) = home_root {
        let method = home.join(".install_method");
        if let Ok(raw) = fs::read_to_string(&method)
            && let Some(found) = install_method_value(&raw)
            && !(found == "docker" && !is_container())
        {
            return Some(refusal_for_install_method(found, found));
        }
    }
    let sealed = sealed_steward(project_root);
    if let Some(steward) = sealed.filter(|steward| steward != "unknown") {
        return Some(steward_refusal(&steward));
    }
    if normalized_path(project_root)
        .to_string_lossy()
        .starts_with("/nix/store/")
    {
        return Some(refusal_for_method("nix", "nix", None));
    }
    if project_root.join(".git").exists() {
        return None;
    }
    // Unknown sealed tree (no stamp distribution): upstream falls through when method is unknown;
    // bounded parity also refuses `.install_method` values handled above only.
    None
}

fn is_container() -> bool {
    Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || fs::read_to_string("/proc/1/cgroup")
            .ok()
            .is_some_and(|text| {
                text.contains("docker") || text.contains("kubepods") || text.contains("containerd")
            })
}

/// Parsed summary of a checkout used by `hermes release git-preflight`.
#[derive(Clone, Debug, Serialize)]
pub struct GitPreflight {
    pub repo: String,
    pub branch_label: Option<String>,
    pub origin_url: Option<String>,
    pub official: bool,
    pub fork: bool,
    pub repository: String,
    pub upstream_remote: bool,
    pub skip_upstream_prompt: bool,
    pub auto_switch_parked_branch: bool,
    pub can_switch_parked_branch: bool,
    pub switch_reason: String,
    pub rescue_refs: Vec<String>,
}

pub fn git_preflight(
    git: &dyn GitRunner,
    repo: &Path,
    target_branch: &str,
    auto_switch_parked_branch: bool,
    home_root: Option<&Path>,
) -> GitPreflight {
    let origin_url = get_origin_url(git, repo);
    let official = origin_url
        .as_deref()
        .is_some_and(|url| !is_fork_origin(Some(url)));
    let (can_switch, switch_reason) =
        assess_parked_branch_switch(git, repo, target_branch, auto_switch_parked_branch);
    let rescue_refs = git
        .run(
            repo,
            &args(&[
                "for-each-ref",
                "--format=%(refname)",
                "refs/hermes-update-backups/*",
            ]),
        )
        .ok()
        .filter(|output| output.success)
        .map(|output| {
            output
                .stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    GitPreflight {
        repo: repo.display().to_string(),
        branch_label: branch_head_label(git, repo),
        origin_url: origin_url.clone(),
        official,
        fork: is_fork_origin(origin_url.as_deref()),
        repository: source_repository(origin_url.as_deref()),
        upstream_remote: has_upstream_remote(git, repo),
        skip_upstream_prompt: home_root
            .map(|home| home.join(SKIP_UPSTREAM_PROMPT_FILE).exists())
            .unwrap_or(false),
        auto_switch_parked_branch,
        can_switch_parked_branch: can_switch,
        switch_reason,
        rescue_refs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeGit {
        calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
        responses: Mutex<Vec<(Vec<String>, GitOutput)>>,
    }

    impl FakeGit {
        fn respond(&self, argv: &[&str], output: GitOutput) {
            self.responses.lock().unwrap().push((args(argv), output));
        }
        fn calls(&self) -> Vec<(PathBuf, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl GitRunner for FakeGit {
        fn run(&self, cwd: &Path, args: &[String]) -> std::result::Result<GitOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((cwd.to_path_buf(), args.to_vec()));
            let mut responses = self.responses.lock().unwrap();
            if let Some(index) = responses.iter().position(|(expected, _)| {
                expected == args
                    || (expected.len() == args.len()
                        && expected
                            .iter()
                            .zip(args)
                            .all(|(left, right)| left == right || left.is_empty()))
            }) {
                return Ok(responses.remove(index).1);
            }
            Ok(GitOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn ok(stdout: &str) -> GitOutput {
        GitOutput {
            code: Some(0),
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    fn fail(stderr: &str) -> GitOutput {
        GitOutput {
            code: Some(1),
            success: false,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }
    }

    #[test]
    fn origin_url_classification_and_repository_parsing() {
        assert!(!is_fork_origin(Some(OFFICIAL_REPO_URL)));
        assert!(!is_fork_origin(Some(
            "https://github.com/NousResearch/hermes-agent"
        )));
        assert!(is_fork_origin(Some(
            "https://github.com/acme/hermes-agent.git"
        )));
        assert!(!is_fork_origin(None));
        assert_eq!(
            github_repository_from_url("git@github.com:acme/hermes-agent.git").as_deref(),
            Some("acme/hermes-agent")
        );
        assert_eq!(
            github_repository_from_url("ssh://git@github.com/NousResearch/hermes-agent/")
                .as_deref(),
            Some("NousResearch/hermes-agent")
        );
        assert_eq!(source_repository(None), OFFICIAL_REPOSITORY);
        assert_eq!(
            tracking_refspec("upstream", "main"),
            "+refs/heads/main:refs/remotes/upstream/main"
        );
    }

    #[test]
    fn fetch_failure_classification_matches_upstream_order() {
        assert!(classify_fetch_failure("unable to access... HTTP 429").contains("rate limiting"));
        assert!(
            classify_fetch_failure("unable to access... returned error: 503").contains("outage")
        );
        assert!(
            classify_fetch_failure("Could not resolve host: github.com").contains("Network error")
        );
        assert!(
            classify_fetch_failure("fatal: could not read Username for 'https://github.com'")
                .contains("anonymous fetch")
        );
        assert!(
            classify_fetch_failure("fatal: Authentication failed for 'https://x'")
                .contains("Authentication failed")
        );
        assert!(
            classify_fetch_failure("Permission denied (publickey).")
                .contains("SSH authentication failed")
        );
        assert_eq!(
            classify_fetch_failure("other"),
            "✗ Failed to fetch updates from origin."
        );
    }

    #[test]
    fn parked_branch_assessment_covers_clean_unmerged_dirty_and_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let git = FakeGit::default();
        git.respond(&["status", "--porcelain"], ok(""));
        git.respond(&["rev-list", "--count", "origin/main..HEAD"], ok("0"));
        assert_eq!(
            assess_parked_branch_switch(&git, dir.path(), "main", true),
            (true, String::new())
        );

        let git = FakeGit::default();
        git.respond(&["status", "--porcelain"], ok(" M file.txt\n"));
        assert_eq!(
            assess_parked_branch_switch(&git, dir.path(), "main", true),
            (false, "dirty".to_owned())
        );

        let git = FakeGit::default();
        git.respond(&["status", "--porcelain"], ok(""));
        git.respond(&["rev-list", "--count", "origin/main..HEAD"], ok("3"));
        git.respond(
            &[
                "config",
                "--get-regexp",
                r"^(remote\..*\.promisor|extensions\.partialclone)$",
            ],
            fail(""),
        );
        git.respond(&["cherry", "origin/main"], ok("+ abcdef\n- 123456\n"));
        assert_eq!(
            assess_parked_branch_switch(&git, dir.path(), "main", true),
            (true, "unmerged:1".to_owned())
        );

        let git = FakeGit::default();
        assert_eq!(
            assess_parked_branch_switch(&git, dir.path(), "main", false),
            (false, "disabled".to_owned())
        );
        assert!(git.calls().is_empty());
    }

    #[test]
    fn park_detached_head_creates_rescue_ref_and_prunes_stale_refs() {
        let dir = tempfile::tempdir().unwrap();
        let git = FakeGit::default();
        git.respond(&["symbolic-ref", "-q", "HEAD"], fail(""));
        git.respond(
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            ok("abcdef1234567890abcdef1234567890abcdef12"),
        );
        git.respond(
            &[
                "for-each-ref",
                "--contains",
                "abcdef1234567890abcdef1234567890abcdef12",
                "--format=%(refname)",
            ],
            ok(""),
        );
        git.respond(
            &["for-each-ref", "--format=%(refname)", "--sort=refname", "refs/hermes-update-backups/orphan-main-*"],
            ok("refs/hermes-update-backups/orphan-main-20200101-000000-aaaa\nrefs/hermes-update-backups/orphan-main-20260120-000000-bbbb\n"),
        );
        git.respond(
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=refname",
                "refs/hermes-update-backups/diverged-main-*",
            ],
            ok(""),
        );
        git.respond(
            &[
                "for-each-ref",
                "--format=%(refname)",
                "--sort=refname",
                "refs/hermes-update-backups/detached-main-*",
            ],
            ok(""),
        );
        let now = DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rescue = park_detached_head(&git, dir.path(), "main", "20260201-120000", now)
            .unwrap()
            .unwrap();
        assert_eq!(
            rescue,
            "refs/hermes-update-backups/detached-main-20260201-120000-abcdef123456"
        );
        let calls = git.calls();
        assert!(calls.iter().any(|(_, argv)| argv
            == &args(&[
                "update-ref",
                &rescue,
                "abcdef1234567890abcdef1234567890abcdef12"
            ])));
        assert!(calls.iter().any(|(_, argv)| argv
            == &args(&[
                "update-ref",
                "-d",
                "refs/hermes-update-backups/orphan-main-20200101-000000-aaaa"
            ])));
        // The newer ref stays (keep=10 and within 30 days).
        assert!(
            !calls
                .iter()
                .any(|(_, argv)| argv.iter().any(|value| value.ends_with("bbbb")))
        );
    }

    #[test]
    fn discard_lockfile_churn_skips_dirty_sibling_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let git = FakeGit::default();
        git.respond(
            &["diff", "--name-only"],
            ok("apps/a/package-lock.json\napps/a/package.json\napps/b/package-lock.json\n"),
        );
        let count = discard_lockfile_churn(&git, dir.path()).unwrap();
        assert_eq!(count, 1);
        let calls = git.calls();
        assert!(
            calls
                .iter()
                .any(|(_, argv)| argv == &args(&["checkout", "--", "apps/b/package-lock.json"]))
        );
    }

    #[test]
    fn normalize_managed_eol_pins_only_after_clean_crlf_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let git = FakeGit::default();
        git.respond(&["config", "--get", "core.autocrlf"], ok("true\n"));
        git.respond(
            &["-c", "core.autocrlf=false", "diff", "-z", "--name-only"],
            ok("a.txt\0b.txt\0"),
        );
        // a.txt is pure CRLF churn (no numstat record); b.txt has real content changes.
        git.respond(
            &[
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.quotepath=false",
                "diff",
                "--numstat",
                "--ignore-cr-at-eol",
            ],
            ok("1\t0\tb.txt\n"),
        );
        git.respond(
            &["-c", "core.autocrlf=false", "checkout", "--", "a.txt"],
            ok(""),
        );
        git.respond(&["config", "core.autocrlf", "false"], ok(""));
        // After checkout the second probe sees b.txt still dirty, but a.txt is gone from all_dirty.
        git.respond(
            &["-c", "core.autocrlf=false", "diff", "-z", "--name-only"],
            ok("b.txt\0"),
        );
        git.respond(
            &[
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.quotepath=false",
                "diff",
                "--numstat",
                "--ignore-cr-at-eol",
            ],
            ok("1\t0\tb.txt\n"),
        );
        let normalized = normalize_managed_eol(&git, dir.path()).unwrap();
        assert_eq!(normalized, Some(1));
        assert!(
            git.calls()
                .iter()
                .any(|(_, argv)| argv == &args(&["config", "core.autocrlf", "false"]))
        );
    }

    #[test]
    fn admission_refuses_commit_builds_sealed_stewards_and_managed_installs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(evaluate_update_admission(root, None, None).is_none());

        fs::write(
            root.join("install-stamp.json"),
            r#"{"source":"commit-build","commit":"abcdef"}"#,
        )
        .unwrap();
        let refusal = evaluate_update_admission(root, None, None).unwrap();
        assert_eq!(refusal.code, "commit-build");
        assert_eq!(refusal.message, COMMIT_BUILD_UPDATE_MESSAGE);

        let sealed = dir.path().join("sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(
            sealed.join("install-stamp.json"),
            r#"{"distribution":"nix"}"#,
        )
        .unwrap();
        let refusal = evaluate_update_admission(&sealed, None, None).unwrap();
        assert_eq!(refusal.code, "nix");
        assert!(refusal.message.contains("Nix store"));

        let git_root = dir.path().join("checkout");
        fs::create_dir_all(git_root.join(".git")).unwrap();
        fs::write(
            git_root.join("install-stamp.json"),
            r#"{"distribution":"nix"}"#,
        )
        .unwrap();
        assert!(evaluate_update_admission(&git_root, None, None).is_none());

        let managed =
            evaluate_update_admission(&root.with_file_name("empty"), None, Some("nixos")).unwrap();
        assert_eq!(managed.code, "nix");
    }

    #[test]
    fn checkout_rejection_and_enclosing_repo_use_git_probe() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let elsewhere = dir.path().join("elsewhere");
        let elsewhere_text = elsewhere.to_str().unwrap().to_owned();
        let git = FakeGit::default();
        git.respond(&["rev-parse", "--show-toplevel"], ok(&elsewhere_text));
        assert!(checkout_rejected_by_git(
            &git,
            root,
            "fatal: not a git repository (or any parent)\n"
        ));
        git.respond(&["rev-parse", "--show-toplevel"], ok(&elsewhere_text));
        assert_eq!(
            enclosing_repo_of_checkout(&git, root).as_deref(),
            Some(elsewhere_text.as_str())
        );
        assert!(!checkout_rejected_by_git(
            &git,
            root,
            "fatal: unable to access\n"
        ));
        assert!(damaged_checkout_message(root, true).contains("-InstallDir"));
        assert!(damaged_checkout_message(root, false).contains("install.sh"));
    }
}
