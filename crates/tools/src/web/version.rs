//! Runtime version identity for outbound web request user agents, after
//! `hermes_cli/version_info.py` and `hermes_user_agent`.
//!
//! Resolution order matches upstream: an install stamp's `baseVersion`, then live git's latest
//! stable release tag, else `"unknown"`. The filesystem/git seam is injectable so tests never run
//! git or depend on the checkout's tags; the process default is cached like upstream's
//! `_cached_version_info`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const UPDATE_MECHANISMS: [&str; 5] = [
    "self",
    "app-installer",
    "electron-updater",
    "external",
    "microsoft-store",
];
const PRODUCT: &str = "HermesAgent";

/// `<product>/<base_version>` for an outbound Perplexity request.
pub(super) fn user_agent(version_override: Option<&str>) -> String {
    let version = version_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(cached_base_version);
    format!("{PRODUCT}/{version}")
}

/// Process-wide cached `get_version_info().base_version` (resolved on first use).
fn cached_base_version() -> String {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let env = |name: &str| {
                hermes_config::credentials::get(name)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            };
            default_base_version(&env, &system_git)
        })
        .clone()
}

fn default_base_version(
    env: &dyn Fn(&str) -> Option<String>,
    git: &dyn Fn(&Path, &[&str]) -> Option<String>,
) -> String {
    let compile_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let stamp_root = env("HERMES_INSTALL_ROOT")
        .map(PathBuf::from)
        .or_else(|| compile_root.clone())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(version) = stamp_base_version(&stamp_root, git) {
        return version;
    }
    let repo_root = compile_root
        .filter(|root| root.join(".git").exists())
        .or_else(|| {
            let home = env("HERMES_HOME").map(PathBuf::from).or_else(|| {
                env("HOME")
                    .or_else(|| env("USERPROFILE"))
                    .map(|home| PathBuf::from(home).join(".hermes"))
            })?;
            let candidate = home.join("hermes-agent");
            candidate.join(".git").exists().then_some(candidate)
        });
    match repo_root {
        Some(root) => git_base_version(&root, git),
        None => "unknown".to_owned(),
    }
}

/// The valid `baseVersion` of `root/install-stamp.json`, or `None` when absent/malformed.
fn stamp_base_version(
    root: &Path,
    git: &dyn Fn(&Path, &[&str]) -> Option<String>,
) -> Option<String> {
    let stamp_file = root.join("install-stamp.json");
    if !stamp_file.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(&stamp_file).ok()?;
    let data: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let object = data.as_object()?;
    if !object.contains_key("commit") {
        return None;
    }
    let mechanism = object
        .get("updateMechanism")
        .and_then(serde_json::Value::as_str);
    if !mechanism.is_some_and(|value| UPDATE_MECHANISMS.contains(&value)) {
        return None;
    }
    if object.get("payload").and_then(serde_json::Value::as_str) == Some("light") {
        return None;
    }
    let commit = object
        .get("commit")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|commit| !commit.is_empty() && commit.chars().any(|ch| ch != '0'))?;
    let source = object
        .get("source")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if source == "git"
        && let Some(parent) = stamp_file.parent()
        && parent.join(".git").exists()
    {
        let live = git(parent, &["rev-parse", "HEAD"])?;
        if live.trim() != commit {
            return None;
        }
    }
    let base = object
        .get("baseVersion")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown");
    Some(base.to_owned())
}

fn stable_version(tag: &str) -> Option<&str> {
    let core = tag.strip_prefix('v')?;
    let mut parts = core.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid_numeric = |part: &str, max_digits: usize| {
        !part.is_empty()
            && part.len() <= max_digits
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
    };
    (valid_numeric(major, 3) && valid_numeric(minor, 20) && valid_numeric(patch, 20))
        .then_some(core)
}

fn version_key(version: &str) -> (u64, u64, u64) {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

fn git_base_version(repo: &Path, git: &dyn Fn(&Path, &[&str]) -> Option<String>) -> String {
    let tags = git(repo, &["tag", "--merged", "HEAD", "--list", "v[0-9]*"]).unwrap_or_default();
    let mut releases: Vec<&str> = tags
        .lines()
        .map(str::trim)
        .filter_map(stable_version)
        .collect();
    releases.sort_by_key(|version| version_key(version));
    if let Some(latest) = releases.last().copied() {
        return latest.to_owned();
    }
    // Releases before semver tags existed are CalVer tags whose pyproject holds the real version.
    if let Some(described) = git(
        repo,
        &[
            "describe",
            "--tags",
            "--long",
            "--match",
            "v2[0-9][0-9][0-9].*",
            "HEAD",
        ],
    ) {
        let mut parts = described.trim().rsplitn(3, '-');
        let _hash = parts.next();
        let count = parts.next();
        let tag = parts.next();
        if let (Some(tag), Some(_count)) = (tag, count)
            && let Some(project) = git(repo, &["show", &format!("{tag}:pyproject.toml")])
        {
            for line in project.lines() {
                let trimmed = line.trim();
                let Some(rest) = trimmed.strip_prefix("version") else {
                    continue;
                };
                let Some(value) = rest.trim_start().strip_prefix('=') else {
                    continue;
                };
                let value = value.trim().trim_matches(['"', '\'']);
                if let Some(version) = stable_version(&format!("v{value}")) {
                    return version.to_owned();
                }
                break;
            }
        }
    }
    "unknown".to_owned()
}

fn system_git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_base_version_wins_and_validates_mechanism() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("install-stamp.json"),
            r#"{"commit":"abc123","updateMechanism":"self","baseVersion":"0.19.0"}"#,
        )
        .unwrap();
        let git = |_: &Path, _: &[&str]| -> Option<String> { None };
        assert_eq!(
            stamp_base_version(dir.path(), &git).as_deref(),
            Some("0.19.0")
        );
        // A malformed stamp degrades to git/unknown rather than failing the tool.
        std::fs::write(
            dir.path().join("install-stamp.json"),
            r#"{"commit":"abc123","updateMechanism":"invalid","baseVersion":"0.20.0"}"#,
        )
        .unwrap();
        assert_eq!(stamp_base_version(dir.path(), &git), None);
        assert_eq!(git_base_version(dir.path(), &git), "unknown");
    }

    #[test]
    fn git_resolution_picks_the_highest_stable_tag_and_falls_back_to_calver() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let git = |_: &Path, args: &[&str]| -> Option<String> {
            match args.first().copied() {
                Some("tag") => Some("v0.9.0\nv0.19.0\nnot-a-tag\nv0.21.0-rc1\n".to_owned()),
                Some("describe") => Some("v2025.7.1-3-gabcdef".to_owned()),
                Some("show") => Some("[project]\nversion = \"0.12.4\"\n".to_owned()),
                _ => None,
            }
        };
        assert_eq!(git_base_version(dir.path(), &git), "0.19.0");
        let calver_git = |_: &Path, args: &[&str]| -> Option<String> {
            match args.first().copied() {
                Some("tag") => Some("nothing".to_owned()),
                Some("describe") => Some("v2025.7.1-3-gabcdef".to_owned()),
                Some("show") => Some("[project]\nversion = \"0.12.4\"\n".to_owned()),
                _ => None,
            }
        };
        assert_eq!(git_base_version(dir.path(), &calver_git), "0.12.4");
        assert_eq!(
            resolve_with_roots(dir.path(), Some(dir.path()), &git),
            "0.19.0"
        );
    }

    #[test]
    fn user_agent_uses_injected_version_and_default_product_spelling() {
        assert_eq!(user_agent(Some("0.19.0")), "HermesAgent/0.19.0");
        assert_eq!(
            user_agent(Some("  ")),
            format!("HermesAgent/{}", cached_base_version())
        );
    }

    fn resolve_with_roots(
        stamp_root: &Path,
        repo_root: Option<&Path>,
        git: &dyn Fn(&Path, &[&str]) -> Option<String>,
    ) -> String {
        if let Some(version) = stamp_base_version(stamp_root, git) {
            return version;
        }
        match repo_root {
            Some(root) if root.join(".git").exists() => git_base_version(root, git),
            _ => "unknown".to_owned(),
        }
    }

    #[test]
    fn default_resolution_follows_hermes_install_root_stamp() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("install-stamp.json"),
            r#"{"commit":"abc123","updateMechanism":"external","baseVersion":"0.22.0"}"#,
        )
        .unwrap();
        let env = |name: &str| {
            (name == "HERMES_INSTALL_ROOT").then(|| dir.path().to_string_lossy().into_owned())
        };
        let git = |_: &Path, _: &[&str]| -> Option<String> { None };
        assert_eq!(default_base_version(&env, &git), "0.22.0");
    }
}
