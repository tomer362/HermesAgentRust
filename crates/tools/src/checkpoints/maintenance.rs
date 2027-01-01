//! Checkpoint store auto-maintenance, footprint notice and library-level prune/clear
//! (`agent/checkpoints/maintenance.py`).
//!
//! `maybe_auto_prune_checkpoints` / `auto_prune_from_config` are the startup housekeeping
//! entry points: they stamp the `.last_prune` marker before pruning so a crash costs one
//! interval instead of running GC on every tick, and they never delete orphans unattended
//! (a missing workdir may be an unmounted volume). `CheckpointManager::checkpoint_footprint_notice`
//! reports an opt-out hint when an enabled store sits at or above its configured size cap.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_runtime::clock::{Clock, SystemClock};
use serde::Serialize;
use serde_json::{Value, json};

use super::CheckpointSettings;
use super::git;
use super::manager::{
    LEGACY_PREFIX, META_REFS_PREFIX, PROJECTS_DIRNAME, REFS_PREFIX, STORE_DIRNAME, StoreLock,
    normalize_path,
};
use super::pruner::Pruner;

const PRUNE_MARKER_NAME: &str = ".last_prune";
const GIT_TIMEOUT_SECONDS: u64 = 30;
const INDEXES_DIRNAME: &str = "indexes";
const LEDGERS_DIRNAME: &str = "ledgers";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub scanned: usize,
    pub deleted_orphan: usize,
    pub deleted_stale: usize,
    pub errors: usize,
    pub bytes_freed: u64,
}

impl PruneReport {
    pub fn to_json(&self) -> Value {
        json!({
            "scanned": self.scanned,
            "deleted_orphan": self.deleted_orphan,
            "deleted_stale": self.deleted_stale,
            "errors": self.errors,
            "bytes_freed": self.bytes_freed,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoPruneOutcome {
    pub skipped: bool,
    pub result: Option<PruneReport>,
    pub error: Option<String>,
}

impl AutoPruneOutcome {
    pub fn to_json(&self) -> Value {
        let mut value = json!({"skipped": self.skipped});
        if let Some(result) = &self.result {
            value["result"] = result.to_json();
        }
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() && !metadata.is_symlink() {
            total += dir_size(&path);
        } else if metadata.is_file() {
            total += metadata.len();
        }
    }
    total
}

fn mtime_of(path: &Path) -> f64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn newest_mtime(path: &Path) -> f64 {
    let mut newest = 0.0f64;
    let Ok(entries) = fs::read_dir(path) else {
        return newest;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        newest = newest.max(mtime_of(&child));
        if child.is_dir() && !child.is_symlink() {
            newest = newest.max(newest_mtime(&child));
        }
    }
    newest
}

fn git_timeout() -> Duration {
    let seconds = std::env::var("HERMES_CHECKPOINT_TIMEOUT")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(GIT_TIMEOUT_SECONDS);
    Duration::from_secs(seconds.clamp(10, 60))
}

fn git_bin() -> String {
    std::env::var("HERMES_CHECKPOINT_GIT").unwrap_or_else(|_| "git".to_owned())
}

fn git_store(store: &Path, args: &[&str], timeout: Duration) -> bool {
    git::run(
        &git_bin(),
        args,
        store,
        Some(store.parent().unwrap_or(store)),
        None,
        &[],
        timeout,
    )
    .success
}

fn delete_project_meta_refs(store: &Path, hash: &str, timeout: Duration) -> bool {
    let prefix = format!("{META_REFS_PREFIX}/{hash}");
    let output = git::run(
        &git_bin(),
        &["for-each-ref", "--format=%(refname)", &prefix],
        store,
        Some(store.parent().unwrap_or(store)),
        None,
        &[],
        timeout,
    );
    if !output.success {
        return false;
    }
    for name in output
        .text()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if !git_store(store, &["update-ref", "-d", name], timeout) {
            return false;
        }
    }
    true
}

fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        fn clear(path: &Path) {
            if let Ok(metadata) = fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                #[allow(
                    clippy::permissions_set_readonly_false,
                    reason = "Windows-only; clearing the read-only attribute is intentional"
                )]
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
                if metadata.is_dir()
                    && let Ok(entries) = fs::read_dir(path)
                {
                    for entry in entries.flatten() {
                        clear(&entry.path());
                    }
                }
            }
        }
        clear(path);
    }
    fs::remove_dir_all(path)
}

fn workdir_observably_gone(
    workdir: &str,
    parent_dev: Option<u64>,
    parent_ino: Option<u64>,
    require_parent_identity: bool,
) -> bool {
    if workdir.is_empty() {
        return false;
    }
    let path = Path::new(workdir);
    if path.exists() {
        return false;
    }
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return false;
    };
    if parent == path || !parent.is_dir() {
        return false;
    }
    if let (Some(dev), Some(ino)) = (parent_dev, parent_ino) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(metadata) = fs::metadata(parent) else {
                return false;
            };
            if (metadata.dev(), metadata.ino()) != (dev, ino) {
                return false;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (dev, ino);
            return false;
        }
    } else if require_parent_identity {
        return false;
    }
    match fs::read_dir(parent) {
        Ok(mut entries) => {
            entries.next().is_some() || {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let (Ok(own), Some(grandparent)) = (fs::metadata(parent), parent.parent())
                    else {
                        return false;
                    };
                    fs::metadata(grandparent)
                        .is_ok_and(|parent_meta| parent_meta.dev() != own.dev())
                }
                #[cfg(not(unix))]
                {
                    false
                }
            }
        }
        Err(_) => false,
    }
}

fn metadata_int(meta: &Value, key: &str) -> Option<u64> {
    meta.get(key).and_then(Value::as_u64)
}

/// Prune stale/orphan checkpoints and reclaim store space. Never panics; failures are counted.
pub fn prune_checkpoints(
    base: &Path,
    retention_days: i64,
    delete_orphans: bool,
    max_total_size_mb: usize,
    orphan_allowlist: Option<&BTreeSet<String>>,
) -> PruneReport {
    prune_checkpoints_with_clock(
        base,
        retention_days,
        delete_orphans,
        max_total_size_mb,
        orphan_allowlist,
        &SystemClock,
    )
}

/// [`prune_checkpoints`] with an injectable retention-cutoff clock.
pub fn prune_checkpoints_with_clock(
    base: &Path,
    retention_days: i64,
    delete_orphans: bool,
    max_total_size_mb: usize,
    orphan_allowlist: Option<&BTreeSet<String>>,
    clock: &dyn Clock,
) -> PruneReport {
    let base = normalize_path(base);
    let mut report = PruneReport::default();
    if !base.exists() {
        return report;
    }
    let lock = match StoreLock::acquire(&base) {
        Ok(lock) => lock,
        Err(_) => {
            report.errors += 1;
            return report;
        }
    };
    let timeout = git_timeout();
    let size_before = dir_size(&base);
    let now = clock.now();
    let cutoff = if retention_days > 0 {
        now - retention_days as f64 * 86_400.0
    } else {
        0.0
    };
    let store = base.join(STORE_DIRNAME);

    // Legacy archives by directory mtime.
    if retention_days > 0
        && let Ok(entries) = fs::read_dir(&base)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !path.is_dir() || !name.starts_with(LEGACY_PREFIX) {
                continue;
            }
            if mtime_of(&path) >= cutoff {
                continue;
            }
            let size = dir_size(&path);
            match remove_dir_all_force(&path) {
                Ok(()) => {
                    report.bytes_freed += size;
                    report.deleted_stale += 1;
                }
                Err(_) => report.errors += 1,
            }
        }
    }

    // Pre-v2 per-project shadow repos.
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !path.is_dir()
                || name == STORE_DIRNAME
                || name.starts_with(LEGACY_PREFIX)
                || !path.join("HEAD").exists()
            {
                continue;
            }
            report.scanned += 1;
            let marker = path.join("HERMES_WORKDIR");
            let workdir = fs::read_to_string(&marker)
                .ok()
                .map(|text| text.trim_start_matches('\u{feff}').trim().to_owned());
            let marker_unreadable = marker.exists() && workdir.is_none();
            let allowed =
                orphan_allowlist.is_none_or(|allow| allow.contains(&path.display().to_string()));
            let orphan = delete_orphans
                && !marker_unreadable
                && allowed
                && workdir
                    .as_deref()
                    .is_none_or(|dir| workdir_observably_gone(dir, None, None, false));
            let stale = retention_days > 0 && {
                let newest = newest_mtime(&path);
                newest > 0.0 && newest < cutoff
            };
            if !orphan && !stale {
                continue;
            }
            let size = dir_size(&path);
            match remove_dir_all_force(&path) {
                Ok(()) => {
                    report.bytes_freed += size;
                    if orphan {
                        report.deleted_orphan += 1;
                    } else {
                        report.deleted_stale += 1;
                    }
                }
                Err(_) => report.errors += 1,
            }
        }
    }

    // Shared v2 store: per-project refs via metadata.
    if store.join("HEAD").exists() {
        let mut deleted_any = false;
        if let Ok(entries) = fs::read_dir(store.join(PROJECTS_DIRNAME)) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
                else {
                    continue;
                };
                let hash = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or_default()
                    .to_owned();
                if hash.is_empty() {
                    continue;
                }
                report.scanned += 1;
                let workdir = meta.get("workdir").and_then(Value::as_str).unwrap_or("");
                let allowed = orphan_allowlist
                    .is_none_or(|allow| allow.contains(&hash) || allow.contains(workdir));
                let orphan = delete_orphans
                    && allowed
                    && (workdir.is_empty()
                        || workdir_observably_gone(
                            workdir,
                            metadata_int(&meta, "workdir_parent_dev"),
                            metadata_int(&meta, "workdir_parent_ino"),
                            true,
                        ));
                let stale = retention_days > 0 && {
                    let last_touch = meta
                        .get("last_touch")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    last_touch > 0.0 && last_touch < cutoff
                };
                if !orphan && !stale {
                    continue;
                }
                let ref_name = format!("{REFS_PREFIX}/{hash}");
                if !git_store(&store, &["update-ref", "-d", &ref_name], timeout)
                    || !delete_project_meta_refs(&store, &hash, timeout)
                {
                    report.errors += 1;
                    break;
                }
                let _ = fs::remove_file(store.join(INDEXES_DIRNAME).join(&hash));
                let _ = fs::remove_file(store.join(PROJECTS_DIRNAME).join(format!("{hash}.json")));
                let _ = fs::remove_file(store.join(LEDGERS_DIRNAME).join(format!("{hash}.json")));
                if orphan {
                    report.deleted_orphan += 1;
                } else {
                    report.deleted_stale += 1;
                }
                deleted_any = true;
            }
        }
        let git_binary = git_bin();
        let pruner = Pruner::new(&git_binary, &store, &base, timeout);
        if (deleted_any || pruner.gc_pending()) && pruner.reclaim().is_err() {
            report.errors += 1;
        }
        if max_total_size_mb > 0 {
            let cap = (max_total_size_mb as u64).saturating_mul(1024 * 1024) as i64;
            let mut fits = dir_size(&store) as i64 <= cap;
            for _ in 0..20 {
                if fits {
                    break;
                }
                match pruner.drop_one_round(cap) {
                    Ok(true) => {
                        if pruner.reclaim().is_err() {
                            report.errors += 1;
                            break;
                        }
                        fits = dir_size(&store) as i64 <= cap;
                    }
                    Ok(false) => break,
                    Err(_) => {
                        report.errors += 1;
                        break;
                    }
                }
            }
            if !fits {
                report.errors += 1;
            }
        }
    }
    let size_after = dir_size(&base);
    report.bytes_freed = report
        .bytes_freed
        .max(size_before.saturating_sub(size_after));
    drop(lock);
    report
}

/// Idempotent startup wrapper around [`prune_checkpoints`] with an injectable clock.
pub fn maybe_auto_prune_checkpoints(
    base: &Path,
    retention_days: i64,
    min_interval_hours: i64,
    delete_orphans: bool,
    max_total_size_mb: usize,
    clock: &dyn Clock,
) -> AutoPruneOutcome {
    let base = normalize_path(base);
    if !base.exists() {
        return AutoPruneOutcome {
            skipped: false,
            result: Some(PruneReport::default()),
            error: None,
        };
    }
    let marker = base.join(PRUNE_MARKER_NAME);
    let now = clock.now();
    if let Ok(text) = fs::read_to_string(&marker)
        && let Ok(stamp) = text.trim().parse::<f64>()
        && now - stamp < min_interval_hours as f64 * 3600.0
    {
        return AutoPruneOutcome {
            skipped: true,
            result: None,
            error: None,
        };
    }
    // Claim the interval before pruning: a prune that dies mid-way costs one interval, not a
    // git gc on every startup tick.
    let _ = fs::write(&marker, format!("{now}"));
    let result = prune_checkpoints_with_clock(
        &base,
        retention_days,
        delete_orphans,
        max_total_size_mb,
        None,
        clock,
    );
    AutoPruneOutcome {
        skipped: false,
        result: Some(result),
        error: None,
    }
}

/// `maybe_auto_prune_checkpoints` driven by the `checkpoints:` config section. `delete_orphans`
/// is never honoured unattended; orphan cleanup is only via explicit prune.
pub fn auto_prune_from_config(
    profile_root: &Path,
    config_source: &str,
    clock: &dyn Clock,
) -> AutoPruneOutcome {
    let settings = CheckpointSettings::from_source(config_source);
    if !settings.auto_prune {
        return AutoPruneOutcome {
            skipped: true,
            ..AutoPruneOutcome::default()
        };
    }
    maybe_auto_prune_checkpoints(
        &profile_root.join("checkpoints"),
        settings.retention_days,
        settings.min_interval_hours,
        false,
        settings.max_total_size_mb,
        clock,
    )
}

/// Remove the entire checkpoint base (irreversible) behind the cross-process store lock.
pub fn clear_all(base: &Path) -> PruneReport {
    let base = normalize_path(base);
    let mut report = PruneReport::default();
    if !base.exists() {
        return report;
    }
    let size = dir_size(&base);
    let Ok(_lock) = StoreLock::acquire(&base) else {
        report.errors += 1;
        return report;
    };
    match remove_dir_all_force(&base) {
        Ok(()) => report.bytes_freed = size,
        Err(_) => report.errors += 1,
    }
    report
}

/// Delete all `legacy-*` archive directories.
pub fn clear_legacy(base: &Path) -> PruneReport {
    let base = normalize_path(base);
    let mut report = PruneReport::default();
    if !base.exists() {
        return report;
    }
    let Ok(_lock) = StoreLock::acquire(&base) else {
        report.errors += 1;
        return report;
    };
    let Ok(entries) = fs::read_dir(&base) else {
        report.errors += 1;
        return report;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !path.is_dir() || !name.starts_with(LEGACY_PREFIX) {
            continue;
        }
        let size = dir_size(&path);
        match remove_dir_all_force(&path) {
            Ok(()) => {
                report.bytes_freed += size;
                report.deleted_stale += 1;
            }
            Err(_) => report.errors += 1,
        }
    }
    report
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    for unit in ["KB", "MB", "GB"] {
        size /= 1024.0;
        if size < 1024.0 {
            return format!("{size:.1} {unit}");
        }
    }
    format!("{:.1} TB", size / 1024.0)
}

/// One-line notice when `/rollback` checkpoints are on and their store sits at or above
/// `checkpoints.max_total_size_mb`, else `None`. Never raises.
pub fn checkpoint_footprint_notice(
    profile_root: &Path,
    settings: &CheckpointSettings,
) -> Option<String> {
    if !settings.enabled || settings.max_total_size_mb == 0 {
        return None;
    }
    let base = normalize_path(&profile_root.join("checkpoints"));
    let size = dir_size(&base);
    let cap = settings.max_total_size_mb as u64 * 1024 * 1024;
    if size < cap {
        return None;
    }
    let store = base.join(STORE_DIRNAME);
    let projects = if store.join("HEAD").exists() {
        fs::read_dir(store.join(PROJECTS_DIRNAME))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                    .count()
            })
            .unwrap_or(0)
    } else {
        0
    };
    Some(format!(
        "Filesystem checkpoints (/rollback) are on: {} across {projects} project(s), above the {} MB cap (one snapshot per project is always kept). Not using /rollback? `hermes config set checkpoints.enabled false` then `hermes checkpoints clear`; or lower `checkpoints.retention_days`.",
        format_bytes(size),
        settings.max_total_size_mb
    ))
}

/// Convenience helper used by startup hooks: returns the notice for the profile config.
pub fn checkpoint_footprint_notice_from_config(
    profile_root: &Path,
    config_source: &str,
) -> Option<String> {
    let settings = CheckpointSettings::from_source(config_source);
    checkpoint_footprint_notice(profile_root, &settings)
}

/// Helper for tests and hosts: the checkpoint base path for a profile root.
pub fn checkpoint_base(profile_root: &Path) -> PathBuf {
    profile_root.join("checkpoints")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoints::manager::CheckpointManager;
    use hermes_runtime::clock::FakeClock;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn auto_prune_stamps_marker_and_skips_inside_interval() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let base = profile.join("checkpoints");
        fs::create_dir_all(&base).unwrap();
        let clock = FakeClock::new(1_700_000_000.0);
        let first = maybe_auto_prune_checkpoints(&base, 7, 24, false, 0, &clock);
        assert!(!first.skipped);
        assert!(first.result.is_some());
        let marker = fs::read_to_string(base.join(".last_prune")).unwrap();
        assert_eq!(marker, "1700000000");
        clock.advance(3600.0);
        let second = maybe_auto_prune_checkpoints(&base, 7, 24, false, 0, &clock);
        assert!(second.skipped);
        assert!(second.result.is_none());
        // A corrupt marker is treated as no prior run.
        fs::write(base.join(".last_prune"), "not-a-number").unwrap();
        let third = maybe_auto_prune_checkpoints(&base, 7, 24, false, 0, &clock);
        assert!(!third.skipped);
    }

    #[test]
    fn auto_prune_from_config_respects_auto_prune_switch() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_700_000_000.0);
        let off = auto_prune_from_config(
            dir.path(),
            "checkpoints:\n  enabled: true\n  auto_prune: false\n",
            &clock,
        );
        assert!(off.skipped);
        let on = auto_prune_from_config(
            dir.path(),
            "checkpoints:\n  enabled: true\n  auto_prune: true\n  retention_days: 3\n  min_interval_hours: 6\n",
            &clock,
        );
        assert!(!on.skipped);
    }

    #[test]
    fn prune_retention_cutoff_uses_injected_clock() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.txt"), "a\n").unwrap();
        let clock = Arc::new(FakeClock::new(SystemClock.now()));
        let manager = CheckpointManager::from_profile(
            &profile,
            CheckpointSettings {
                enabled: true,
                ..CheckpointSettings::default()
            },
            Some("s-clock"),
        )
        .with_clock(clock.clone());
        manager.begin_turn();
        assert!(manager.ensure_checkpoint(&project.to_string_lossy(), "first"));
        clock.set(100_000.0);
        let base = profile.join("checkpoints");
        let store = base.join("store");
        let hash = super::super::manager::project_hash(&project);
        let meta_path = store.join(format!("projects/{hash}.json"));
        let mut meta: Value =
            serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
        // The system clock is far past this value: only the injected clock sees it as fresh.
        meta["last_touch"] = json!(50_000.0);
        fs::write(&meta_path, meta.to_string()).unwrap();
        let fresh = prune_checkpoints_with_clock(&base, 1, false, 0, None, &*clock);
        assert_eq!(fresh.deleted_stale, 0, "{fresh:?}");
        assert!(meta_path.exists());
        clock.set(200_000.0);
        let stale = prune_checkpoints_with_clock(&base, 1, false, 0, None, &*clock);
        assert_eq!(stale.deleted_stale, 1, "{stale:?}");
        assert!(!meta_path.exists());
    }

    #[test]
    fn prune_deletes_stale_project_ref_and_keeps_fresh_one() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.txt"), "a\n").unwrap();
        let now = SystemClock.now();
        let clock = Arc::new(FakeClock::new(now));
        let settings = CheckpointSettings {
            enabled: true,
            ..CheckpointSettings::default()
        };
        let manager = CheckpointManager::from_profile(&profile, settings, Some("s1"))
            .with_clock(clock.clone());
        manager.begin_turn();
        assert!(manager.ensure_checkpoint(&project.to_string_lossy(), "first"));
        let store = profile.join("checkpoints/store");
        let hash = super::super::manager::project_hash(&project);
        assert!(store.join(format!("refs/hermes/{hash}")).exists());
        // Before retention passes nothing is stale.
        let fresh = prune_checkpoints(&profile.join("checkpoints"), 7, false, 0, None);
        assert_eq!(fresh.deleted_stale, 0);
        // Age the metadata's last_touch beyond retention and prune.
        let meta_path = store.join(format!("projects/{hash}.json"));
        let mut meta: Value =
            serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta["last_touch"] = json!(now - 2.0 * 86_400.0);
        fs::write(&meta_path, meta.to_string()).unwrap();
        let report = prune_checkpoints(&profile.join("checkpoints"), 1, false, 0, None);
        assert_eq!(report.deleted_stale, 1, "{report:?}");
        assert_eq!(report.errors, 0);
        assert!(!store.join(format!("projects/{hash}.json")).exists());
        assert!(!store.join(format!("refs/hermes/{hash}")).exists());
        assert!(report.bytes_freed > 0);
    }

    #[test]
    fn footprint_notice_reports_enabled_over_cap_store_and_clear_helpers_work() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let base = profile.join("checkpoints");
        fs::create_dir_all(base.join("legacy-old")).unwrap();
        fs::write(base.join("legacy-old/blob"), vec![0u8; 2048]).unwrap();
        let mut settings = CheckpointSettings {
            enabled: true,
            max_total_size_mb: 1,
            ..CheckpointSettings::default()
        };
        assert!(checkpoint_footprint_notice(profile, &settings).is_none());
        // A 1 MiB+ store triggers the opt-out notice.
        fs::write(base.join("big.bin"), vec![0u8; 1024 * 1024]).unwrap();
        let notice = checkpoint_footprint_notice(profile, &settings).expect("notice");
        assert!(
            notice.contains("Filesystem checkpoints (/rollback) are on"),
            "{notice}"
        );
        assert!(notice.contains("above the 1 MB cap"), "{notice}");
        assert!(notice.contains("checkpoints.enabled false"), "{notice}");
        settings.enabled = false;
        assert!(checkpoint_footprint_notice(profile, &settings).is_none());

        let legacy = clear_legacy(&base);
        assert_eq!(legacy.deleted_stale, 1);
        assert!(!base.join("legacy-old").exists());
        let cleared = clear_all(&base);
        assert_eq!(cleared.errors, 0);
        assert!(cleared.bytes_freed > 0);
        assert!(!base.exists());
    }
}
