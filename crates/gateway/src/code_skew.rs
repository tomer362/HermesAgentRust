//! Checkout revision fingerprint and stale-code skew detection (`gateway/code_skew.py`).
//!
//! The gateway snapshots the checkout revision once at boot. A hot `git pull` / update moves the
//! files under a running process while its loaded modules stay old; the cron ticker uses the skew
//! pair to yield to a fresher gateway instead of dispatching mixed code. Detection reads `.git`
//! metadata directly without spawning git and fails open (`None`) on non-git or unreadable trees.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static BOOT_FINGERPRINT: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn boot_state() -> &'static Mutex<Option<String>> {
    BOOT_FINGERPRINT.get_or_init(|| Mutex::new(None))
}

/// Resolve the source checkout this process runs from.
pub fn project_root() -> PathBuf {
    for key in ["HERMES_PROJECT_ROOT", "HERMES_INSTALL_ROOT"] {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            return PathBuf::from(value);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for directory in exe.ancestors().skip(1) {
            if directory.join(".git").exists()
                || directory.join("install-stamp.json").is_file()
                || directory.join("pyproject.toml").is_file()
            {
                return directory.to_path_buf();
            }
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn packed_ref(common_dir: &Path, reference: &str) -> Option<String> {
    let source = fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let sha = parts.next()?;
        let name = parts.next()?;
        if name == reference {
            return Some(sha.to_owned());
        }
    }
    None
}

/// Cheap worktree-aware checkout fingerprint (`git:<ref>:<sha>`), or `None` when not a git tree.
pub fn read_git_revision_fingerprint(repo_root: &Path) -> Option<String> {
    let raw_git = repo_root.join(".git");
    let git_dir = if raw_git.is_file() {
        let source = fs::read_to_string(&raw_git).ok()?;
        let mut resolved = PathBuf::from(&raw_git);
        for line in source.trim_start_matches('\u{feff}').lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if key.trim() == "gitdir" && !value.trim().is_empty() {
                let candidate = PathBuf::from(value.trim());
                let joined = if candidate.is_absolute() {
                    candidate
                } else {
                    repo_root.join(candidate)
                };
                resolved = joined.canonicalize().unwrap_or(joined);
                break;
            }
        }
        resolved
    } else {
        raw_git
    };
    if !git_dir.is_dir() {
        return None;
    }
    let mut common_dir = git_dir.clone();
    if let Ok(common) = fs::read_to_string(git_dir.join("commondir"))
        && !common.trim().is_empty()
    {
        let relative = PathBuf::from(common.trim());
        let joined = if relative.is_absolute() {
            relative
        } else {
            git_dir.join(relative)
        };
        common_dir = joined.canonicalize().unwrap_or(joined);
    }
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim_start_matches('\u{feff}').trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        for candidate in [&git_dir, &common_dir] {
            let ref_path = candidate.join(reference);
            if let Ok(sha) = fs::read_to_string(&ref_path) {
                let sha = sha.trim_start_matches('\u{feff}').trim();
                if !sha.is_empty() {
                    return Some(format!("git:{reference}:{sha}"));
                }
            }
        }
        if let Some(sha) = packed_ref(&common_dir, reference) {
            return Some(format!("git:{reference}:{sha}"));
        }
        return Some(format!("git:{reference}:unresolved"));
    }
    if head.is_empty() {
        return None;
    }
    Some(format!("git:HEAD:{head}"))
}

/// Snapshot this process's boot fingerprint (idempotent).
pub fn record_boot_fingerprint() {
    let mut state = boot_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.is_none() {
        *state = read_git_revision_fingerprint(&project_root());
    }
}

/// Snapshot a specific fingerprint (used by tests) without touching process-global environment.
pub fn record_boot_fingerprint_value(value: Option<String>) {
    let mut state = boot_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *state = value;
}

fn boot_fingerprint() -> Option<String> {
    boot_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn sha_of(fingerprint: &str) -> Option<&str> {
    let sha = fingerprint.rsplit(':').next()?;
    (!sha.is_empty() && sha != "unresolved").then_some(sha)
}

fn short_revision(fingerprint: &str) -> String {
    let sha = fingerprint.rsplit(':').next().unwrap_or(fingerprint);
    if sha.len() > 10 {
        sha[..10].to_owned()
    } else if !sha.is_empty() {
        sha.to_owned()
    } else {
        fingerprint.to_owned()
    }
}

/// Full checkout SHA currently on disk, or `None` when unresolved / non-git.
pub fn current_code_sha() -> Option<String> {
    let fingerprint = read_git_revision_fingerprint(&project_root())?;
    sha_of(&fingerprint).map(str::to_owned)
}

/// Full checkout SHA this process booted on, or `None` when unavailable.
pub fn boot_code_sha() -> Option<String> {
    let fingerprint = boot_fingerprint()?;
    sha_of(&fingerprint).map(str::to_owned)
}

/// `(boot_rev, disk_rev)` short labels when the disk moved since boot, else `None`.
pub fn detect_code_skew() -> Option<(String, String)> {
    let boot = boot_fingerprint()?;
    detect_skew_between(
        Some(&boot),
        read_git_revision_fingerprint(&project_root()).as_deref(),
    )
}

/// Pure skew comparison for deterministic tests.
pub fn detect_skew_between(boot: Option<&str>, disk: Option<&str>) -> Option<(String, String)> {
    let boot = boot?;
    let disk = disk?;
    (boot != disk).then(|| (short_revision(boot), short_revision(disk)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(dir: &Path, head: &str) {
        fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        fs::write(dir.join(".git/HEAD"), head).unwrap();
    }

    #[test]
    fn reads_loose_packed_and_worktree_git_dirs_without_spawning_git() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        commit(&repo, "ref: refs/heads/main\n");
        fs::write(repo.join(".git/refs/heads/main"), "a".repeat(40)).unwrap();
        assert_eq!(
            read_git_revision_fingerprint(&repo),
            Some(format!("git:refs/heads/main:{}", "a".repeat(40)))
        );

        let packed = dir.path().join("packed");
        commit(&packed, "ref: refs/heads/main\n");
        fs::write(
            packed.join(".git/packed-refs"),
            format!(
                "# pack-refs with: peeled\n{} refs/heads/main\n",
                "b".repeat(40)
            ),
        )
        .unwrap();
        assert_eq!(
            read_git_revision_fingerprint(&packed),
            Some(format!("git:refs/heads/main:{}", "b".repeat(40)))
        );

        let unresolved = dir.path().join("unresolved");
        commit(&unresolved, "ref: refs/heads/missing\n");
        assert_eq!(
            read_git_revision_fingerprint(&unresolved),
            Some("git:refs/heads/missing:unresolved".to_owned())
        );

        let main = dir.path().join("main");
        fs::create_dir_all(main.join(".git/refs/heads")).unwrap();
        fs::write(main.join(".git/refs/heads/main"), "c".repeat(40)).unwrap();
        let worktree = dir.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: ../main/.git/worktrees/wt\n").unwrap();
        let wt_git = main.join(".git/worktrees/wt");
        fs::create_dir_all(&wt_git).unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(main.join(".git/refs/heads/feature"), "d".repeat(40)).unwrap();
        assert_eq!(
            read_git_revision_fingerprint(&worktree),
            Some(format!("git:refs/heads/feature:{}", "d".repeat(40)))
        );
    }

    #[test]
    fn skew_labels_shorten_and_missing_tree_fails_open() {
        let boot = format!("git:refs/heads/main:{}", "a".repeat(40));
        let disk = format!("git:refs/heads/main:{}", "b".repeat(40));
        assert_eq!(
            detect_skew_between(Some(&boot), Some(&disk)),
            Some(("a".repeat(10), "b".repeat(10)))
        );
        assert_eq!(detect_skew_between(Some(&boot), Some(&boot)), None);
        assert_eq!(detect_skew_between(None, Some(&disk)), None);
        assert_eq!(detect_skew_between(Some(&boot), None), None);
    }
}
