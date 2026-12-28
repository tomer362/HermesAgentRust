//! Pre-update state.db emergency snapshots and the post-update integrity/auto-restore guard.
//!
//! Bounded port of upstream `hermes_cli/backup_sqlite.py:preflight_state_db` and
//! `hermes_cli/update_cmd_maint.py:{_verify_and_restore_one_state_db,_verify_and_restore_state_dbs_post_update}`:
//! before publishing an update each home's `state.db` is snapshotted through SQLite (`VACUUM INTO`,
//! WAL-safe); after publishing, each home's `state.db` is integrity-checked and restored only from
//! THIS update's own snapshot when SQLite finds it corrupt. Older snapshots are never used, a
//! locked/unreadable database is treated as indeterminate and left untouched, and a damaged
//! database is copied aside before being replaced.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::backup_archive::{
    remove_sqlite_sidecars, restore_sqlite_file, snapshot_sqlite_file, verify_sqlite_file,
};

const EMERGENCY_PREFIX: &str = "state.db.pre-update-emergency-";
const EMERGENCY_KEEP: usize = 2;

fn stamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H-%M-%S-%6fZ")
        .to_string()
}

fn sqlite_sidecar(path: &Path, suffix: &str) -> PathBuf {
    path.with_file_name(format!(
        "{}{suffix}",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// Publish an emergency snapshot of `home/state.db` through SQLite's `VACUUM INTO`, owner-only,
/// retaining the newest two recovery files. Returns `Ok(None)` when there is no state.db.
pub fn create_pre_update_emergency_snapshot(home: &Path) -> Result<Option<PathBuf>> {
    let source = home.join("state.db");
    if !source.exists() {
        return Ok(None);
    }
    let stamp = stamp();
    let destination = home.join(format!(
        "{EMERGENCY_PREFIX}{stamp}-{}.bak",
        std::process::id()
    ));
    let staged = home.join(format!(
        "{EMERGENCY_PREFIX}{stamp}-{}.partial",
        std::process::id()
    ));
    let result = (|| -> Result<()> {
        let _ = fs::remove_file(&staged);
        let _ = remove_sqlite_sidecars(&staged);
        snapshot_sqlite_file(&source, &staged)
            .with_context(|| format!("snapshot pre-update state.db {}", source.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&staged, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&staged, &destination)
            .with_context(|| format!("publish emergency snapshot {}", destination.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
        let _ = remove_sqlite_sidecars(&staged);
    }
    result?;
    prune_emergency_snapshots(home);
    Ok(Some(destination))
}

fn prune_emergency_snapshots(home: &Path) {
    let Ok(entries) = fs::read_dir(home) else {
        return;
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(EMERGENCY_PREFIX) && name.ends_with(".bak"))
        })
        .collect();
    names.sort();
    if names.len() <= EMERGENCY_KEEP {
        return;
    }
    let excess = names.len() - EMERGENCY_KEEP;
    for path in names.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}

fn is_indeterminate(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "locked",
        "busy",
        "unable to open",
        "permission denied",
        "access is denied",
        "not a regular file",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Copy the damaged database (main file + sidecars) aside before an auto-restore replaces it.
fn keep_damaged_state_db(state_path: &Path) -> Result<PathBuf> {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let kept =
        state_path.with_file_name(format!("state.db.replaced-{stamp}-{}", std::process::id()));
    let _ = remove_sqlite_sidecars(&kept);
    let _ = fs::remove_file(&kept);
    fs::copy(state_path, &kept)
        .with_context(|| format!("copy damaged state.db aside to {}", kept.display()))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let source = sqlite_sidecar(state_path, suffix);
        if source.exists() {
            let _ = fs::copy(&source, sqlite_sidecar(&kept, suffix));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&kept, fs::Permissions::from_mode(0o600));
    }
    Ok(kept)
}

/// Outcome of the post-update integrity guard for one home's state.db.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateDbGuardOutcome {
    Missing,
    Valid,
    Deferred,
    Restored,
    Unrecoverable,
    RestoreFailed,
}

/// Verify one home's `state.db` after an update and auto-restore only from `snapshot` (this
/// update's emergency snapshot). Never raises into the update tail.
pub fn guard_state_db(label: &str, home: &Path, snapshot: Option<&Path>) -> StateDbGuardOutcome {
    let state_path = home.join("state.db");
    if !state_path.exists() {
        return StateDbGuardOutcome::Missing;
    }
    let check = match verify_sqlite_file(&state_path) {
        Ok(()) => return StateDbGuardOutcome::Valid,
        Err(error) => error,
    };
    if is_indeterminate(&check) {
        println!("  \u{26a0} state.db verification deferred ({label}): {check:#}");
        return StateDbGuardOutcome::Deferred;
    }
    println!("\u{26a0} state.db is corrupted after update ({label}): {check:#}");
    let Some(snapshot) = snapshot.filter(|path| path.is_file()) else {
        println!(
            "  \u{26a0} No state.db snapshot from this update for this home; state.db left unchanged."
        );
        return StateDbGuardOutcome::Unrecoverable;
    };
    if let Err(error) = verify_sqlite_file(snapshot) {
        println!(
            "  \u{26a0} Snapshot {} did not verify; state.db left unchanged ({error:#}).",
            snapshot.display()
        );
        return StateDbGuardOutcome::Unrecoverable;
    }
    let kept = match keep_damaged_state_db(&state_path) {
        Ok(kept) => kept,
        Err(error) => {
            println!(
                "  \u{2717} Auto-restore file copy failed: {error:#}; state.db was not restored."
            );
            return StateDbGuardOutcome::RestoreFailed;
        }
    };
    println!("  \u{26a0} Replaced state.db kept at {}", kept.display());
    if let Err(error) = restore_sqlite_file(snapshot, &state_path, Some(0o600)) {
        println!("  \u{2717} Auto-restore failed: {error:#}; state.db may be missing or changed.");
        println!("    The pre-restore state.db is kept at {}", kept.display());
        return StateDbGuardOutcome::RestoreFailed;
    }
    if let Err(error) = verify_sqlite_file(&state_path) {
        println!(
            "  \u{2717} state.db WAS replaced from snapshot {}, but SQLite finds the restored copy damaged ({error:#}).",
            snapshot.display()
        );
        println!("    The database it replaced is kept at {}", kept.display());
        return StateDbGuardOutcome::RestoreFailed;
    }
    println!(
        "  \u{2713} Auto-restored state.db from snapshot {} ({label})",
        snapshot.display()
    );
    StateDbGuardOutcome::Restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn make_db(path: &Path, rows: usize) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT);",
        )
        .unwrap();
        for index in 0..rows {
            conn.execute(
                "INSERT INTO sessions (name) VALUES (?1)",
                [format!("s{index}")],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO messages (content) VALUES ('hello')", [])
            .unwrap();
    }

    fn row_count(path: &Path, table: &str) -> i64 {
        let conn = Connection::open(path).unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn emergency_snapshot_is_wal_safe_and_prunes_to_two_recovery_files() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let live = home.join("state.db");
        make_db(&live, 3);
        // Leave a hot WAL behind while another connection is still open.
        let conn = Connection::open(&live).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        conn.execute("INSERT INTO sessions (name) VALUES ('wal-row')", [])
            .unwrap();
        assert!(home.join("state.db-wal").exists());
        let first = create_pre_update_emergency_snapshot(&home)
            .unwrap()
            .unwrap();
        assert!(first.is_file());
        assert_eq!(row_count(&first, "sessions"), 4);
        drop(conn);
        for _ in 0..3 {
            fs::write(
                home.join(format!("{EMERGENCY_PREFIX}old-{}.bak", std::process::id())),
                b"old",
            )
            .unwrap();
        }
        let snapshots: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(EMERGENCY_PREFIX) && name.ends_with(".bak")
                    })
            })
            .collect();
        assert!(snapshots.len() >= 2);
        let second = create_pre_update_emergency_snapshot(&home)
            .unwrap()
            .unwrap();
        assert!(second.is_file());
        let remaining = fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(EMERGENCY_PREFIX) && name.ends_with(".bak")
                    })
            })
            .count();
        assert_eq!(remaining, 2);
        assert!(
            create_pre_update_emergency_snapshot(&temporary.path().join("absent"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn guard_restores_corrupt_state_db_only_from_this_updates_snapshot_and_keeps_damaged_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let live = home.join("state.db");
        make_db(&live, 25);
        let snapshot = temporary.path().join("state.db.snapshot");
        snapshot_sqlite_file(&live, &snapshot).unwrap();
        fs::write(&live, b"\x00".repeat(4096)).unwrap();
        let outcome = guard_state_db("default home", &home, Some(&snapshot));
        assert_eq!(outcome, StateDbGuardOutcome::Restored);
        assert_eq!(row_count(&live, "sessions"), 25);
        let kept: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("state.db.replaced-"))
            })
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(&kept[0]).unwrap().len(), 4096);

        // Healthy DB is left untouched.
        let healthy = fs::read(&live).unwrap();
        assert_eq!(
            guard_state_db("default home", &home, Some(&snapshot)),
            StateDbGuardOutcome::Valid
        );
        assert_eq!(fs::read(&live).unwrap(), healthy);

        // Missing snapshot leaves a corrupt DB unchanged (never falls back to an older file).
        fs::write(&live, b"\x00".repeat(128)).unwrap();
        assert_eq!(
            guard_state_db("default home", &home, None),
            StateDbGuardOutcome::Unrecoverable
        );
        assert_eq!(fs::read(&live).unwrap(), vec![0u8; 128]);
    }

    #[test]
    fn guard_treats_unreadable_database_as_deferred_not_corrupt() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let live = home.join("state.db");
        make_db(&live, 2);
        let snapshot = temporary.path().join("snapshot.db");
        snapshot_sqlite_file(&live, &snapshot).unwrap();
        // A non-file entry where state.db would be is indeterminate (never overwritten).
        fs::remove_file(&live).unwrap();
        fs::create_dir(&live).unwrap();
        assert_eq!(
            guard_state_db("profile work", &home, Some(&snapshot)),
            StateDbGuardOutcome::Deferred
        );
        assert!(live.is_dir());
    }
}
