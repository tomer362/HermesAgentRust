//! Foreign SQLite database holder detection for restore and maintenance.
//!
//! Ports the Linux `/proc/<pid>/fd` holder scan from upstream `hermes_cli/backup_restore.py`
//! (`_foreign_db_holder_pids`) and the deleted-inode guard (`#90950` / `#110179`): an already
//! unlinked database or WAL/SHM sidecar still open in another process keeps writing to an
//! invisible generation, so publishing a fresh inode over it would split the store. The scan
//! lives in a small injectable helper so tests exercise a fake `/proc` tree and the restore code
//! can fail closed without platform-specific test hacks.

use std::fs;
use std::path::{Path, PathBuf};

fn strip_deleted_suffix(target: &str) -> &str {
    target.strip_suffix(" (deleted)").unwrap_or(target)
}

fn canonical(path: &Path) -> String {
    // Lexical normalization keeps the comparison stable across the fake `/proc` tree and the
    // real filesystem (no symlink resolution: the deleted inode has no path left to resolve).
    let raw = path.to_string_lossy();
    let stripped = strip_deleted_suffix(&raw);
    let mut out = PathBuf::new();
    for component in Path::new(stripped).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    let text = out.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// PIDs of *other* processes holding `db_path` or its `-wal`/`-shm` sidecars open, scanning the
/// supplied `proc_root` (usually `/proc`). Returns `None` when the scan cannot run at all; callers
/// treat `None` as unknown rather than as "no holders".
pub fn scan_proc_holder_pids(proc_root: &Path, db_path: &Path, own_pid: u32) -> Option<Vec<u32>> {
    let entries = fs::read_dir(proc_root).ok()?;
    let db_canon = canonical(db_path);
    let watched = [
        db_canon.clone(),
        format!("{db_canon}-wal"),
        format!("{db_canon}-shm"),
    ];
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue;
        };
        let mut matched = false;
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let target = canonical(&target);
            if watched.iter().any(|candidate| candidate == &target) {
                matched = true;
                break;
            }
        }
        if matched {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Some(pids)
}

/// PIDs of other processes holding `db_path` or its sidecars open. Linux-only live scan; other
/// platforms return `None` (unknown), matching upstream's `/proc` boundary.
pub fn foreign_db_holder_pids(db_path: &Path) -> Option<Vec<u32>> {
    foreign_db_holder_pids_with_proc(Path::new("/proc"), db_path)
}

/// Injectable variant used by restore options to point at a deterministic fake `/proc` tree.
pub fn foreign_db_holder_pids_with_proc(proc_root: &Path, db_path: &Path) -> Option<Vec<u32>> {
    if !cfg!(target_os = "linux") && proc_root == Path::new("/proc") {
        return None;
    }
    scan_proc_holder_pids(proc_root, db_path, std::process::id())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn fake_proc(path: &Path) {
        fs::create_dir_all(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scan_matches_deleted_generation_and_sidecars_excluding_self() {
        let temporary = tempfile::tempdir().unwrap();
        let proc_root = temporary.path().join("proc");
        let db = temporary.path().join("state.db");
        fs::write(&db, b"x").unwrap();
        fake_proc(&proc_root);
        let pid = std::process::id();
        for (number, target) in [
            (100, format!("{} (deleted)", db.display())),
            (200, format!("{}-wal", db.display())),
            (300, "/unrelated/file".to_owned()),
            (pid, format!("{}", db.display())),
        ] {
            let fd_dir = proc_root.join(number.to_string()).join("fd");
            fs::create_dir_all(&fd_dir).unwrap();
            std::os::unix::fs::symlink(&target, fd_dir.join("0")).unwrap();
        }
        let holders = scan_proc_holder_pids(&proc_root, &db, pid).unwrap();
        assert_eq!(holders, vec![100, 200]);
        assert!(scan_proc_holder_pids(&temporary.path().join("missing"), &db, pid).is_none());
    }
}
