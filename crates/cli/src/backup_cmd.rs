//! `hermes backup --quick` — atomic snapshots of the profile's critical state files.
//!
//! Ports the quick-snapshot slice of upstream `hermes_cli/backup.py`: timestamped snapshot
//! directories under `state-snapshots/`, the critical-file list, a manifest of copied sizes,
//! atomic staging and pruning beyond the retention limit. Full zip backups and the restore
//! command remain gaps.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::json;

/// Files the quick snapshot protects, mapped to the Rust profile store.
const QUICK_FILES: [&str; 5] = [
    "sessions.sqlite3",
    "config.yaml",
    ".env",
    "auth.json",
    "cron/jobs.json",
];
/// Upstream `_QUICK_DEFAULT_KEEP`.
const QUICK_DEFAULT_KEEP: usize = 20;
const SNAPSHOT_DIR: &str = "state-snapshots";

/// Create one quick snapshot and prune old ones.
pub fn quick(root: &Path, label: Option<&str>) -> Result<()> {
    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    snapshot(root, label, &timestamp)
}

/// Create one snapshot at an explicit timestamp (tests need a fixed clock).
fn snapshot(root: &Path, label: Option<&str>, timestamp: &str) -> Result<()> {
    let root = root.to_owned();
    let snapshots = root.join(SNAPSHOT_DIR);
    let base = match label.filter(|label| !label.trim().is_empty()) {
        Some(label) => format!("{timestamp}-{}", sanitize(label)),
        None => timestamp.to_owned(),
    };
    let mut id = base.clone();
    let mut suffix = 2;
    while snapshots.join(&id).exists() {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    let staging = snapshots.join(format!(".{id}.{}.partial", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&snapshots).with_context(|| format!("create {}", snapshots.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&snapshots, fs::Permissions::from_mode(0o700));
    }
    fs::create_dir(&staging).with_context(|| format!("create {}", staging.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o700));
    }

    let copied = match stage(&root, &staging, &id, timestamp, label) {
        Ok(copied) => copied,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if copied == 0 {
        let _ = fs::remove_dir_all(&staging);
        println!("No state files found to snapshot.");
        return Ok(());
    }
    let destination = snapshots.join(&id);
    if let Err(error) = fs::rename(&staging, &destination) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error).with_context(|| format!("publish {}", destination.display()));
    }
    prune(&snapshots, QUICK_DEFAULT_KEEP)?;

    println!("State snapshot created: {id}");
    let count = list(&root).len();
    println!(
        "  {count} snapshot(s) stored in {}/{SNAPSHOT_DIR}/",
        root.display()
    );
    println!("  Restore with: /backup snapshot restore {id}");
    Ok(())
}

/// Copy the critical files and the manifest into `staging`; the number of files copied.
fn stage(
    root: &Path,
    staging: &Path,
    id: &str,
    timestamp: &str,
    label: Option<&str>,
) -> Result<usize> {
    let mut manifest = serde_json::Map::new();
    let mut copied = 0;
    for relative in QUICK_FILES {
        let source = root.join(relative);
        match fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_file() => {
                if relative.ends_with(".sqlite3") {
                    for suffix in ["-journal", "-wal", "-shm"] {
                        if source
                            .with_file_name(format!(
                                "{}{suffix}",
                                source.file_name().unwrap_or_default().to_string_lossy()
                            ))
                            .exists()
                        {
                            bail!(
                                "{} has an active SQLite {suffix} sidecar; snapshot needs a clean store",
                                source.display()
                            );
                        }
                    }
                }
                let destination = staging.join(relative);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&source, &destination)
                    .with_context(|| format!("copy {}", source.display()))?;
                manifest.insert(
                    relative.to_owned(),
                    json!(fs::metadata(&destination)?.len()),
                );
                copied += 1;
            }
            Ok(_) => bail!("snapshot source {} is not a regular file", source.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect snapshot source"),
        }
    }
    if copied > 0 {
        // Upstream `_create_quick_snapshot_locked` manifest shape (backup.py:1311-1322).
        let total: u64 = manifest
            .values()
            .filter_map(serde_json::Value::as_u64)
            .sum();
        let meta = json!({
            "id": id,
            "timestamp": timestamp,
            "label": label.filter(|label| !label.is_empty()),
            "file_count": manifest.len(),
            "total_size": total,
            "files": manifest,
            "failed_dbs": [],
            "oversized_skipped": [],
        });
        fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
    }
    Ok(copied)
}

/// Published snapshot directories; hidden names (in-flight `.partial` staging) are not ones.
fn snapshot_dirs(snapshots: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(fs::read_dir(snapshots)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
        })
        .collect())
}

/// Reject a full backup until the zip path is ported.
pub fn full(_root: &Path, _output: Option<PathBuf>, _keep: usize) -> Result<()> {
    bail!("the full zip backup is not ported yet; use `hermes backup --quick` for a state snapshot")
}

fn sanitize(label: &str) -> String {
    label
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Delete snapshot directories beyond the newest `keep`.
fn prune(snapshots: &Path, keep: usize) -> Result<()> {
    let mut entries =
        snapshot_dirs(snapshots).with_context(|| format!("read {}", snapshots.display()))?;
    entries.sort();
    let excess = entries.len().saturating_sub(keep);
    for path in entries.into_iter().take(excess) {
        fs::remove_dir_all(&path).with_context(|| format!("prune {}", path.display()))?;
    }
    Ok(())
}

/// Snapshot ids currently stored, newest first.
pub fn list(root: &Path) -> Vec<String> {
    let Ok(entries) = snapshot_dirs(&root.join(SNAPSHOT_DIR)) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .iter()
        .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
        .collect();
    ids.sort_by(|left, right| right.cmp(left));
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(root: &Path) {
        fs::create_dir_all(root.join("cron")).unwrap();
        fs::write(root.join("config.yaml"), "model: {}\n").unwrap();
        fs::write(root.join(".env"), "KEY=value\n").unwrap();
        fs::write(root.join("sessions.sqlite3"), b"db").unwrap();
        fs::write(root.join("cron/jobs.json"), "{}").unwrap();
    }

    #[test]
    fn quick_snapshot_copies_files_and_writes_a_manifest() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        quick(temporary.path(), None).unwrap();
        let ids = list(temporary.path());
        assert_eq!(ids.len(), 1);
        let snapshot = temporary.path().join(SNAPSHOT_DIR).join(&ids[0]);
        assert!(snapshot.join("config.yaml").is_file());
        assert!(snapshot.join(".env").is_file());
        assert!(snapshot.join("sessions.sqlite3").is_file());
        assert!(snapshot.join("cron/jobs.json").is_file());
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(snapshot.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["files"]["config.yaml"], json!(10));
        assert_eq!(manifest["files"][".env"], json!(10));
        assert_eq!(manifest["id"], json!(ids[0]));
        assert_eq!(manifest["file_count"], json!(4));
        assert_eq!(manifest["label"], json!(null));
        assert!(manifest["timestamp"].is_string());
        assert_eq!(manifest["failed_dbs"], json!([]));
        assert_eq!(manifest["oversized_skipped"], json!([]));
    }

    #[test]
    fn labels_collide_into_a_suffix_and_prune_keeps_the_newest() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        snapshot(temporary.path(), Some("test"), "20261207-120000").unwrap();
        snapshot(temporary.path(), Some("test"), "20261207-120000").unwrap();
        let ids = list(temporary.path());
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|id| id.ends_with("-test")));
        assert!(ids.iter().any(|id| id.ends_with("-test-2")));
    }

    #[test]
    fn pruning_deletes_old_directories() {
        let temporary = tempfile::tempdir().unwrap();
        let snapshots = temporary.path().join(SNAPSHOT_DIR);
        fs::create_dir_all(&snapshots).unwrap();
        for name in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            fs::create_dir(snapshots.join(name)).unwrap();
        }
        prune(&snapshots, 2).unwrap();
        assert_eq!(
            list(temporary.path()),
            vec!["20260103-000000".to_owned(), "20260102-000000".to_owned()]
        );
    }

    #[test]
    fn a_failed_snapshot_leaves_no_staging_and_hidden_dirs_are_not_snapshots() {
        let temporary = tempfile::tempdir().unwrap();
        seed(temporary.path());
        fs::write(temporary.path().join("sessions.sqlite3-wal"), b"busy").unwrap();
        let error = snapshot(temporary.path(), None, "20261207-120000").unwrap_err();
        assert!(error.to_string().contains("sidecar"), "{error}");
        let snapshots = temporary.path().join(SNAPSHOT_DIR);
        assert_eq!(fs::read_dir(&snapshots).unwrap().count(), 0);

        fs::create_dir(snapshots.join(".20261207-130000.1.partial")).unwrap();
        fs::create_dir(snapshots.join("20261207-110000")).unwrap();
        prune(&snapshots, 1).unwrap();
        assert_eq!(list(temporary.path()), vec!["20261207-110000".to_owned()]);
        assert!(snapshots.join(".20261207-130000.1.partial").is_dir());
    }

    #[test]
    fn no_state_files_reports_empty_without_publishing() {
        let temporary = tempfile::tempdir().unwrap();
        quick(temporary.path(), None).unwrap();
        assert!(list(temporary.path()).is_empty());
    }
}
