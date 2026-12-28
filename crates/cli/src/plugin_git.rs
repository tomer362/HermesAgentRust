//! Git plumbing for plugin installs and updates with an injectable executable seam.
//!
//! Real CLI use resolves `git` from `HERMES_PLUGIN_GIT` (tests/offline can point it at a fake
//! process) or `git` on PATH. Commands are non-interactive, timeout-bounded, credential-scrubbed,
//! and never execute shell strings. Local `file://` repos exercise the real command shapes
//! without network access.

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::backup_archive::safe_relative_path;
use crate::plugin_download::scrub_url;

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const DEFAULT_CLONE_TIMEOUT_SECONDS: u64 = 300;
pub(crate) const MAX_CLONE_TIMEOUT_SECONDS: u64 = 3600;
pub(crate) const CLONE_TIMEOUT_HINT: &str =
    "On a slow connection, raise plugins.clone_timeout_seconds in config.yaml.";

#[derive(Clone, Debug)]
pub(crate) struct GitOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub(crate) fn error_text(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        redact_git_text(text)
    }
}

pub(crate) fn git_executable() -> OsString {
    std::env::var_os("HERMES_PLUGIN_GIT")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("git"))
}

fn git_compatible_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

fn git_compatible_arg(arg: &OsString) -> OsString {
    #[cfg(windows)]
    {
        let text = arg.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return OsString::from(stripped);
        }
    }
    arg.clone()
}

pub(crate) fn run_git_os(
    cwd: Option<&Path>,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput> {
    let executable = git_executable();
    let mut command = Command::new(&executable);
    if let Some(cwd) = cwd {
        command.current_dir(git_compatible_path(cwd));
    }
    command
        .args(args.iter().map(git_compatible_arg))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        anyhow!(
            "git is not installed or not runnable ({}): {error}",
            executable.to_string_lossy()
        )
    })?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("git stdout pipe unavailable"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("git stderr pipe unavailable"))?;
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut bytes);
        bytes
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let Some(status) = status else {
        bail!(
            "Git operation timed out after {} seconds.",
            timeout.as_secs()
        );
    };
    Ok(GitOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

pub(crate) fn run_git(cwd: Option<&Path>, args: &[&str]) -> Result<GitOutput> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    run_git_os(cwd, &args, DEFAULT_GIT_TIMEOUT)
}

fn run_git_with_timeout(
    cwd: Option<&Path>,
    args: &[&str],
    timeout: Duration,
    label: &str,
) -> Result<GitOutput> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    run_git_os(cwd, &args, timeout).map_err(|error| {
        let message = error.to_string();
        if message.contains("timed out") {
            anyhow!(
                "Git {label} timed out after {} seconds. {CLONE_TIMEOUT_HINT}",
                timeout.as_secs()
            )
        } else {
            error
        }
    })
}

fn redact_git_text(text: &str) -> String {
    let Ok(pattern) = regex::Regex::new(r#"(?i)\b(?:https?|ssh|git)://[^\s'\"<>]+"#) else {
        return text.trim().to_owned();
    };
    pattern
        .replace_all(text, |captures: &regex::Captures<'_>| {
            scrub_url(&captures[0])
        })
        .trim()
        .to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitSource {
    pub url: String,
    pub subdir: Option<String>,
}

const URL_SCHEMES: [&str; 7] = [
    "https://", "http://", "git@", "ssh://", "git://", "file://", "local:",
];

fn github_browser_segments() -> [&'static str; 9] {
    [
        "actions", "blob", "commit", "commits", "issues", "pull", "pulls", "releases", "tree",
    ]
}

fn validate_subdir(raw: &str) -> Result<Option<String>> {
    let subdir = raw.trim().trim_matches('/');
    if subdir.is_empty() {
        return Ok(None);
    }
    if subdir.contains('\\') || subdir.contains('\0') || subdir.starts_with('/') {
        bail!("Invalid plugin subdirectory '{raw}'.");
    }
    if subdir
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        bail!("Invalid plugin subdirectory '{raw}' (path traversal is not allowed).");
    }
    Ok(Some(subdir.to_owned()))
}

/// Resolve a plugin identifier into a cloneable Git URL and optional subdirectory. Supports
/// URLs, GitHub browser URLs, `#subdir` fragments, `.git/subdir` and `owner/repo[/subdir]`.
pub(crate) fn resolve_git_url(identifier: &str) -> Result<GitSource> {
    let identifier = identifier.trim();
    if identifier.is_empty() {
        bail!("Invalid plugin identifier: ''.");
    }
    if URL_SCHEMES
        .iter()
        .any(|scheme| identifier.starts_with(scheme))
    {
        if identifier.starts_with("https://github.com/") {
            let path = identifier
                .strip_prefix("https://github.com/")
                .unwrap_or_default()
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .trim_matches('/');
            let parts = path
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            if parts.len() >= 3
                && !parts[2].is_empty()
                && github_browser_segments().contains(&parts[2])
            {
                let repo = parts[1].trim_end_matches(".git");
                let subdir = if parts[2] == "tree" && parts.len() >= 5 {
                    validate_subdir(&parts[4..].join("/"))?
                } else {
                    None
                };
                return Ok(GitSource {
                    url: format!("https://github.com/{}/{repo}.git", parts[0]),
                    subdir,
                });
            }
        }
        if let Some((url, fragment)) = identifier.split_once('#') {
            return Ok(GitSource {
                url: url.to_owned(),
                subdir: validate_subdir(fragment)?,
            });
        }
        if let Some((url, subdir)) = identifier.split_once(".git/") {
            return Ok(GitSource {
                url: format!("{url}.git"),
                subdir: validate_subdir(subdir)?,
            });
        }
        return Ok(GitSource {
            url: identifier.to_owned(),
            subdir: None,
        });
    }
    let (base, fragment) = identifier
        .split_once('#')
        .map_or((identifier, ""), |(base, fragment)| (base, fragment));
    let parts = base
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() >= 2 {
        let mut subdir_parts = parts[2..].to_vec();
        if !fragment.is_empty() {
            subdir_parts.push(fragment.trim_matches('/'));
        }
        return Ok(GitSource {
            url: format!(
                "https://github.com/{}/{}.git",
                parts[0],
                parts[1].trim_end_matches(".git")
            ),
            subdir: validate_subdir(&subdir_parts.join("/"))?,
        });
    }
    bail!(
        "Invalid plugin identifier: '{identifier}'. Use a Git URL or 'owner/repo' shorthand (optionally with a subdirectory: 'owner/repo/path/to/plugin')."
    )
}

pub(crate) fn canonical_source(url: &str, subdir: Option<&str>) -> String {
    let scrubbed = scrub_url(url);
    match subdir.filter(|subdir| !subdir.trim().is_empty()) {
        Some(subdir) => format!("{scrubbed}#{}", subdir.trim_matches('/')),
        None => scrubbed,
    }
}

pub(crate) fn looks_like_catalog_name(identifier: &str) -> bool {
    let identifier = identifier.trim();
    !identifier.is_empty()
        && identifier.len() <= 64
        && !identifier.contains(['/', '\\'])
        && !URL_SCHEMES
            .iter()
            .any(|scheme| identifier.starts_with(scheme))
        && identifier
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

pub(crate) fn repo_name_from_url(url: &str) -> String {
    let cleaned = url.trim_end_matches('/').trim_end_matches(".git");
    let last = cleaned.rsplit('/').next().unwrap_or(cleaned);
    let last = last.rsplit(':').next().unwrap_or(last);
    last.to_owned()
}

pub(crate) fn resolve_subdir_within(clone_root: &Path, subdir: &str) -> Result<PathBuf> {
    let root = fs::canonicalize(clone_root)
        .with_context(|| format!("resolve clone root '{}'", clone_root.display()))?;
    let candidate = root.join(subdir);
    let resolved = fs::canonicalize(&candidate).with_context(|| {
        format!(
            "resolve plugin subdirectory '{subdir}' in '{}'",
            clone_root.display()
        )
    })?;
    if resolved != root && !resolved.starts_with(&root) {
        bail!("Plugin subdirectory '{subdir}' escapes the repository.");
    }
    if !resolved.is_dir() {
        bail!("Plugin subdirectory '{subdir}' is not a directory.");
    }
    Ok(resolved)
}

pub(crate) fn resolve_commit(repo: &Path, revision: &str) -> Result<String> {
    let spec = format!("{revision}^{{commit}}");
    let output = run_git(Some(repo), &["rev-parse", "--verify", "--quiet", &spec])?;
    let resolved = output.stdout.trim().to_ascii_lowercase();
    if output.success && !resolved.is_empty() {
        Ok(resolved)
    } else {
        Ok(revision.trim().to_ascii_lowercase())
    }
}

pub(crate) fn git_head_revision(repo: &Path) -> Result<String> {
    let output = run_git(Some(repo), &["rev-parse", "HEAD"])?;
    if !output.success {
        bail!(
            "Could not determine installed Git revision:\n{}",
            output.error_text()
        );
    }
    let revision = output.stdout.trim().to_ascii_lowercase();
    if !matches!(revision.len(), 40 | 64) || !revision.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("Git returned an unexpected HEAD revision '{revision}'.");
    }
    Ok(revision)
}

fn escape_sparse_pattern(subdir: &str) -> String {
    let mut out = String::new();
    for ch in subdir.trim_matches('/').chars() {
        if matches!(ch, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Sparse-checkout only `subdir`, written as `info/sparse-checkout` so older Git clients work too
/// (mirrors upstream `_restrict_checkout_to_subdir`).
fn restrict_checkout_to_subdir(destination: &Path, subdir: &str) -> Result<()> {
    let config = run_git_with_timeout(
        Some(destination),
        &["config", "core.sparseCheckout", "true"],
        Duration::from_secs(15),
        "sparse checkout configuration",
    )?;
    if !config.success {
        bail!("Could not enable sparse checkout:\n{}", config.error_text());
    }
    let pattern = destination
        .join(".git")
        .join("info")
        .join("sparse-checkout");
    if let Some(parent) = pattern.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create sparse-checkout directory '{}'", parent.display()))?;
    }
    fs::write(&pattern, format!("/{}/\n", escape_sparse_pattern(subdir)))
        .with_context(|| format!("write sparse-checkout pattern '{}'", pattern.display()))?;
    Ok(())
}

/// Clone `url` into a fresh directory, optionally detach at an exact revision, scrub embedded
/// credentials from the recorded origin and verify the resulting HEAD. Returns the commit SHA.
/// Matches upstream `_clone_plugin_repo`: a depth-1 shallow clone, blobless + sparse checkout for
/// a monorepo subdirectory, and `plugins.clone_timeout_seconds` for clone/fetch/checkout.
pub(crate) fn clone_pinned(
    destination: &Path,
    url: &str,
    revision: Option<&str>,
    subdir: Option<&str>,
    clone_timeout: Duration,
) -> Result<String> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create clone parent '{}'", parent.display()))?;
    }
    let scrubbed = scrub_url(url);
    let revision = revision.map(str::trim).filter(|value| !value.is_empty());
    let subdir = subdir
        .map(|value| value.trim_matches('/'))
        .filter(|value| !value.is_empty());
    let mut args = vec![
        OsString::from("clone"),
        OsString::from("--quiet"),
        OsString::from(url),
        destination.as_os_str().to_os_string(),
        OsString::from("--depth"),
        OsString::from("1"),
    ];
    if subdir.is_some() {
        args.push(OsString::from("--filter=blob:none"));
    }
    if revision.is_some() || subdir.is_some() {
        args.push(OsString::from("--no-checkout"));
    }
    let clone = run_git_os(None, &args, clone_timeout).map_err(|error| {
        let message = error.to_string();
        if message.contains("timed out") {
            anyhow!(
                "Git clone timed out after {} seconds. {CLONE_TIMEOUT_HINT}",
                clone_timeout.as_secs()
            )
        } else {
            error
        }
    })?;
    if !clone.success {
        bail!(
            "Could not download the plugin from {scrubbed}. Check the address (browse the catalog with `hermes plugins search`), check your internet connection, or, if the repository is private, sign in first with `gh auth login` (or set GITHUB_TOKEN in your .env).\nDetails: {}",
            clone.error_text()
        );
    }
    if scrubbed != url {
        let _ = run_git(
            Some(destination),
            &["remote", "set-url", "origin", &scrubbed],
        );
    }
    if let Some(subdir) = subdir {
        restrict_checkout_to_subdir(destination, subdir)?;
    }
    let actual = if let Some(revision) = revision {
        let fetch = run_git_with_timeout(
            Some(destination),
            &["fetch", "--quiet", "--depth", "1", "origin", revision],
            clone_timeout,
            &format!("fetch of commit '{revision}'"),
        )?;
        if !fetch.success {
            bail!(
                "Git commit '{revision}' could not be fetched:\n{}",
                fetch.error_text()
            );
        }
        let checkout = run_git_with_timeout(
            Some(destination),
            &["checkout", "--quiet", "--detach", revision],
            clone_timeout,
            &format!("checkout of commit '{revision}'"),
        )?;
        if !checkout.success {
            bail!(
                "Git checkout of commit '{revision}' failed:\n{}",
                checkout.error_text()
            );
        }
        let actual = git_head_revision(destination)?;
        let target = resolve_commit(destination, revision)?;
        if actual != target {
            bail!("Checked-out revision '{actual}' does not match requested commit '{revision}'.");
        }
        actual
    } else if subdir.is_some() {
        let checkout = run_git_with_timeout(
            Some(destination),
            &["checkout", "--quiet", "HEAD"],
            clone_timeout,
            "checkout of the plugin subdirectory",
        )?;
        if !checkout.success {
            bail!(
                "Git checkout of the plugin subdirectory failed:\n{}",
                checkout.error_text()
            );
        }
        git_head_revision(destination)?
    } else {
        git_head_revision(destination)?
    };
    args.clear();
    Ok(actual)
}

/// Origin URL for a cloned plugin: git command first, `.git/config` fallback when git is absent.
pub(crate) fn git_origin_url(repo: &Path) -> Option<String> {
    if let Ok(output) = run_git(Some(repo), &["remote", "get-url", "origin"])
        && output.success
    {
        let url = output.stdout.trim();
        if !url.is_empty() {
            return Some(url.to_owned());
        }
    }
    let config = repo.join(".git").join("config");
    let text = fs::read_to_string(config).ok()?;
    let mut in_origin = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped == "[remote \"origin\"]" {
            in_origin = true;
            continue;
        }
        if stripped.starts_with('[') {
            in_origin = false;
            continue;
        }
        if in_origin
            && stripped.starts_with("url")
            && let Some((_, value)) = stripped.split_once('=')
        {
            let url = value.trim();
            if !url.is_empty() {
                return Some(url.to_owned());
            }
        }
    }
    None
}

/// `git ls-remote <source> HEAD`: the remote HEAD commit (empty when the remote has no HEAD).
pub(crate) fn git_ls_remote(source: &str) -> Result<String> {
    let source = source.split('#').next().unwrap_or(source);
    let output = run_git(None, &["ls-remote", source, "HEAD"])?;
    if !output.success {
        let detail = output.error_text();
        bail!(
            "{}",
            detail
                .lines()
                .next()
                .unwrap_or("ls-remote failed")
                .chars()
                .take(200)
                .collect::<String>()
        );
    }
    let head = output
        .stdout
        .lines()
        .next()
        .and_then(|line| line.split('\t').next())
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if head.is_empty() {
        return Ok(String::new());
    }
    if !matches!(head.len(), 40 | 64) || !head.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("git ls-remote returned an unexpected revision '{head}'.");
    }
    Ok(head)
}

fn foreign_checkout_error(target: &Path) -> Result<Option<String>> {
    let output = run_git(Some(target), &["rev-parse", "--show-toplevel"])?;
    let top = output.stdout.trim();
    let same = output.success
        && !top.is_empty()
        && fs::canonicalize(top).ok() == fs::canonicalize(target).ok();
    if same {
        return Ok(None);
    }
    Ok(Some(format!(
        "{} is not its own git checkout (git resolves it to {}); reinstall the plugin from its source.",
        target.display(),
        if top.is_empty() { "no repository" } else { top }
    )))
}

fn stash_ref(target: &Path) -> Option<String> {
    let output = run_git(Some(target), &["rev-parse", "--verify", "refs/stash"]).ok()?;
    output
        .success
        .then(|| output.stdout.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// `git pull --ff-only` with autostash protection for local edits and untracked files.
pub(crate) fn git_pull_plugin_dir(target: &Path) -> Result<String> {
    if let Some(foreign) = foreign_checkout_error(target)? {
        bail!("{foreign}");
    }
    let status = run_git(Some(target), &["status", "--porcelain", "-z"])?;
    if !status.success {
        bail!("{}", status.error_text());
    }
    let dirty = !status.stdout.trim_matches('\0').trim().is_empty();
    let mut stash_sha = String::new();
    if dirty {
        let pre = stash_ref(target);
        let push = run_git(
            Some(target),
            &[
                "stash",
                "push",
                "--include-untracked",
                "-m",
                "hermes-plugin-update-autostash",
            ],
        )?;
        let post = stash_ref(target);
        if !push.success || post.is_none() || post == pre {
            bail!(
                "Local changes in the plugin checkout could not be stashed; update aborted before touching the checkout.\n{}",
                push.error_text()
            );
        }
        stash_sha = post.unwrap_or_default();
    }
    let origin = run_git(Some(target), &["remote", "get-url", "origin"])
        .ok()
        .map(|output| output.stdout.trim().to_owned())
        .unwrap_or_default();
    let pull = run_git(Some(target), &["pull", "--quiet", "--ff-only"])?;
    if !pull.success {
        let detail = pull.error_text();
        if stash_sha.is_empty() {
            bail!(
                "{}",
                if detail.is_empty() {
                    "git pull failed."
                } else {
                    &detail
                }
            );
        }
        let applied = run_git(Some(target), &["stash", "apply", &stash_sha])
            .map(|output| output.success)
            .unwrap_or(false);
        let note = if applied {
            "Local changes were restored."
        } else {
            "Local changes are preserved in git stash (restore with: git stash pop)."
        };
        let _ = origin;
        bail!(
            "{}\n{note}",
            if detail.is_empty() {
                "git pull failed."
            } else {
                &detail
            }
        );
    }
    let mut message = pull.stdout.trim().to_owned();
    if !stash_sha.is_empty() {
        let apply = run_git(Some(target), &["stash", "apply", &stash_sha])?;
        let unmerged = run_git(Some(target), &["diff", "--name-only", "--diff-filter=U"])?;
        if apply.success && unmerged.stdout.trim().is_empty() {
            if stash_ref(target).as_deref() == Some(stash_sha.as_str()) {
                let _ = run_git(Some(target), &["stash", "drop"]);
            }
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str("Local changes were re-applied on top of the update.");
        } else {
            let _ = run_git(Some(target), &["reset", "--hard", "HEAD"]);
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(
                "⚠ Local changes in this plugin conflicted with the update and were NOT re-applied. They are preserved in git stash — inspect with `git stash show -p` and re-apply with `git stash pop` inside the plugin directory.",
            );
        }
    }
    if message.is_empty() {
        message = "Up to date.".to_owned();
    }
    Ok(message)
}

/// Local change classification for a Git checkout: `(untracked_or_ignored, modified_tracked)`.
/// Returns `(None, [])` when the directory is not a git checkout.
pub(crate) fn git_local_changes(target: &Path) -> Result<(Option<Vec<String>>, Vec<String>)> {
    if !target.join(".git").exists() {
        return Ok((None, Vec::new()));
    }
    let output = run_git(
        Some(target),
        &[
            "status",
            "--porcelain",
            "--ignored",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
    )?;
    if !output.success {
        bail!(
            "Could not inspect local changes for '{}': {}",
            target.display(),
            output.error_text()
        );
    }
    let mut local = Vec::new();
    let mut modified = Vec::new();
    for item in output.stdout.split('\0') {
        if item.len() < 4 {
            continue;
        }
        let code = &item[..2];
        let rel = item[3..].to_owned();
        if rel.is_empty() {
            continue;
        }
        if matches!(code, "??" | "!!") {
            let normalized = rel.trim_end_matches('/').to_owned();
            if !normalized.is_empty() {
                local.push(normalized);
            }
        } else if !code.starts_with(' ') || !code.trim().is_empty() {
            modified.push(rel);
        }
    }
    Ok((Some(local), modified))
}

/// Copy edited tracked files to `<root>/plugins-backup/<name>-<sha8>/` before a re-pin replaces
/// the tree. Returns the backup directory when anything was copied.
pub(crate) fn backup_tracked_edits(
    root: &Path,
    target: &Path,
    old_sha: &str,
    modified: &[String],
) -> Result<Option<PathBuf>> {
    if modified.is_empty() {
        return Ok(None);
    }
    let short = if old_sha.len() >= 8 {
        &old_sha[..8]
    } else {
        old_sha
    };
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("plugin");
    let backup = root.join("plugins-backup").join(format!(
        "{name}-{}",
        if short.is_empty() { "old" } else { short }
    ));
    let mut wrote = false;
    for rel in modified {
        let Ok(relative) = safe_relative_path(rel) else {
            continue;
        };
        let source = target.join(&relative);
        if !source.is_file() {
            continue;
        }
        let destination = backup.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, &destination)?;
        wrote = true;
    }
    Ok(wrote.then_some(backup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_checkout_pattern_escapes_git_glob_metacharacters() {
        assert_eq!(
            escape_sparse_pattern("/plugins/my[1]*?/"),
            "plugins/my\\[1]\\*\\?"
        );
        assert_eq!(escape_sparse_pattern("sub/dir"), "sub/dir");
    }

    #[test]
    fn resolve_git_url_validates_subdirs_and_browser_urls() {
        let source =
            resolve_git_url("https://github.com/owner/repo/tree/main/plugins/demo").unwrap();
        assert_eq!(source.url, "https://github.com/owner/repo.git");
        assert_eq!(source.subdir.as_deref(), Some("plugins/demo"));
        assert!(resolve_git_url("owner/repo/../escape").is_err());
        let shorthand = resolve_git_url("owner/repo/plugins/demo").unwrap();
        assert_eq!(shorthand.url, "https://github.com/owner/repo.git");
        assert_eq!(shorthand.subdir.as_deref(), Some("plugins/demo"));
    }
}
