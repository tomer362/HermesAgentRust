//! Degraded state tracking and write probes for the profile cron store.
//!
//! Bounded port of upstream `cron/store_health.py`: an unwritable `cron/` directory
//! (`ENOSPC`, `EROFS`, `EACCES`, `EPERM`, `EDQUOT`) is tracked as one process-local record per
//! resolved store path so the scheduler can skip dispatch writes, `hermes cron status`/`doctor`
//! and `hermes monitoring` can report the outage, and the cron health snapshot can export
//! `hermes.cron.store.writable` / `hermes.cron.store.skipped_runs` without failing every tick.
//!
//! The registry is injectable (`CronStoreHealth`) for deterministic tests; module-level
//! free functions wrap the process-wide instance. No `unsafe` and only cross-platform `std`
//! filesystem operations are used.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use uuid::Uuid;

/// Re-probe cadence for a degraded store after a failed dispatch write.
pub const PROBE_INTERVAL_SECONDS: f64 = 60.0;
/// `hermes doctor` warns below this many free bytes.
pub const LOW_FREE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_PROBE_CHUNK: usize = 65_536;
const PROBE_EXTRA_BYTES: u64 = 4096;

/// `_DISPATCH_SITES` upstream: a failed advance/claim write starts the re-probe throttle.
const DISPATCH_SITES: [&str; 2] = ["advance", "claim"];

static MONOTONIC_START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Process-local monotonic seconds used by the re-probe throttle.
pub fn monotonic_now() -> f64 {
    MONOTONIC_START.elapsed().as_secs_f64()
}

/// Current wall-clock epoch seconds.
pub fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// One degraded cron store record.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreDegraded {
    pub store: String,
    pub since: f64,
    pub error: String,
    pub recovered_at: Option<f64>,
    pub sites: BTreeSet<String>,
    pub skipped: BTreeSet<(String, String)>,
    pub last_probe: Option<f64>,
}

impl StoreDegraded {
    pub fn skipped_runs(&self) -> usize {
        self.skipped.len()
    }

    /// Fields `cron status`, doctor and home-channel notices print for an unwritable store.
    pub fn notice_fields(&self) -> Value {
        report_fields(
            &self.store,
            &self.error,
            Some(self.since),
            Some(self.skipped_runs()),
        )
    }
}

fn epoch_text(since: Option<f64>) -> String {
    let Some(since) = since else {
        return "unknown".to_owned();
    };
    chrono::DateTime::from_timestamp(since as i64, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%dT%H:%M:%S%:z")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The `_report_fields` shape shared by status/doctor and notices.
pub fn report_fields(
    store: &str,
    error: &str,
    since: Option<f64>,
    skipped: Option<usize>,
) -> Value {
    let mut fields = json!({
        "store": store,
        "error": error,
        "since": epoch_text(since),
        "fix": format!(
            "free disk space, remount it read-write, or fix permissions on {store}"
        ),
    });
    if let Some(skipped) = skipped
        && let Some(object) = fields.as_object_mut()
    {
        object.insert("skipped".into(), json!(skipped));
    }
    fields
}

/// Result of recording a write failure.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreTransition {
    pub entered: bool,
    pub new_site: bool,
    pub record: StoreDegraded,
}

/// Process-local tracker of degraded cron stores. Mirrors upstream's `_degraded` / `_recovered`
/// maps and listener-free bookkeeping.
#[derive(Default)]
pub struct CronStoreHealth {
    degraded: BTreeMap<String, StoreDegraded>,
    recovered: BTreeMap<String, StoreDegraded>,
}

impl CronStoreHealth {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(cron_dir: &Path) -> String {
        fs::canonicalize(cron_dir)
            .unwrap_or_else(|_| cron_dir.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    fn run_keys(skipped_jobs: &[(String, String)]) -> BTreeSet<(String, String)> {
        skipped_jobs
            .iter()
            .filter(|(job_id, next_run)| !job_id.is_empty() || !next_run.is_empty())
            .cloned()
            .collect()
    }

    /// Record a failed write to `cron_dir`. Returns whether the store just entered the degraded
    /// state, whether this is a new call site, and the updated record.
    #[allow(clippy::too_many_arguments)]
    pub fn note_unwritable(
        &mut self,
        cron_dir: &Path,
        error: &str,
        site: &str,
        skipped_jobs: &[(String, String)],
        now_epoch: f64,
        now_mono: f64,
    ) -> StoreTransition {
        let store = Self::key(cron_dir);
        let entered = !self.degraded.contains_key(&store);
        if entered {
            let since = self
                .recovered
                .remove(&store)
                .map_or(now_epoch, |ended| ended.since);
            self.degraded.insert(
                store.clone(),
                StoreDegraded {
                    store: store.clone(),
                    since,
                    error: error.to_owned(),
                    recovered_at: None,
                    sites: BTreeSet::new(),
                    skipped: BTreeSet::new(),
                    last_probe: None,
                },
            );
        }
        let record = self
            .degraded
            .get_mut(&store)
            .expect("degraded record inserted above");
        let new_site = record.sites.insert(site.to_owned());
        if DISPATCH_SITES.contains(&site) || record.last_probe.is_some() {
            record.last_probe = Some(now_mono);
        }
        record.error = error.to_owned();
        record.skipped.extend(Self::run_keys(skipped_jobs));
        StoreTransition {
            entered,
            new_site,
            record: record.clone(),
        }
    }

    /// Record a failed write from an `io::Error` (`describe_error` upstream).
    #[allow(clippy::too_many_arguments)]
    pub fn note_write_error(
        &mut self,
        cron_dir: &Path,
        error: &io::Error,
        site: &str,
        skipped_jobs: &[(String, String)],
        now_epoch: f64,
        now_mono: f64,
    ) -> StoreTransition {
        self.note_unwritable(
            cron_dir,
            &describe_error(error),
            site,
            skipped_jobs,
            now_epoch,
            now_mono,
        )
    }

    /// A `jobs.json` save landed: clear degraded state for that store and keep the just-ended
    /// outage in the recovery map for `outage_covers`.
    pub fn note_writable(&mut self, cron_dir: &Path, now_epoch: f64) -> Option<StoreDegraded> {
        let store = Self::key(cron_dir);
        let mut record = self.degraded.remove(&store)?;
        record.recovered_at = Some(now_epoch);
        self.recovered.insert(store, record.clone());
        Some(record)
    }

    pub fn degraded_record(&self, cron_dir: &Path) -> Option<StoreDegraded> {
        let store = Self::key(cron_dir);
        self.degraded.get(&store).cloned()
    }

    pub fn recovered_record(&self, cron_dir: &Path) -> Option<StoreDegraded> {
        let store = Self::key(cron_dir);
        self.recovered.get(&store).cloned()
    }

    pub fn degraded_records(&self) -> Vec<StoreDegraded> {
        self.degraded.values().cloned().collect()
    }

    /// Whether a run due at `due_at` fell inside this store's current or just-ended outage.
    pub fn outage_covers(&self, cron_dir: &Path, due_at: f64, grace: f64) -> bool {
        let store = Self::key(cron_dir);
        [self.degraded.get(&store), self.recovered.get(&store)]
            .into_iter()
            .flatten()
            .any(|record| {
                record.since <= due_at + grace
                    && record
                        .recovered_at
                        .is_none_or(|recovered| due_at <= recovered)
            })
    }

    /// Drop the state of stores whose profile this process no longer ticks.
    pub fn forget_stores(&mut self, stores: &[String]) {
        let keys: BTreeSet<&str> = stores.iter().map(String::as_str).collect();
        self.degraded
            .retain(|store, _| !keys.contains(store.as_str()));
        self.recovered
            .retain(|store, _| !keys.contains(store.as_str()));
    }

    /// Whether this tick skips advance/claim for `due_jobs` because the store is degraded and the
    /// minute-throttled re-probe still fails. `probe` performs file I/O outside the lock in the
    /// module-level wrapper; the method form is for deterministic tests.
    pub fn dispatch_blocked_with_probe(
        &mut self,
        cron_dir: &Path,
        due_jobs: &[(String, String)],
        now_mono: f64,
        probe: &dyn Fn(&Path) -> Option<String>,
    ) -> bool {
        let store = Self::key(cron_dir);
        let Some(record) = self.degraded.get(&store) else {
            return false;
        };
        // Entered in load/scan (last_probe None): dispatch has not been tried yet, let it try.
        let Some(last_probe) = record.last_probe else {
            return false;
        };
        let throttled = now_mono - last_probe < PROBE_INTERVAL_SECONDS;
        let probe_error = if throttled { None } else { probe(cron_dir) };
        let record = self
            .degraded
            .get_mut(&store)
            .expect("degraded record checked above");
        if !throttled {
            record.last_probe = Some(now_mono);
        }
        if let Some(error) = &probe_error {
            record.error = error.clone();
        }
        let blocked = throttled || probe_error.is_some();
        if blocked {
            record.skipped.extend(Self::run_keys(due_jobs));
        }
        blocked
    }

    /// A due scan's save landed after the outage ended: normal grace applies again.
    pub fn end_recovery_window(&mut self, cron_dir: &Path) {
        let store = Self::key(cron_dir);
        self.recovered.remove(&store);
    }

    pub fn clear(&mut self) {
        self.degraded.clear();
        self.recovered.clear();
    }
}

fn describe_error(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("OS error {code}: {error}"),
        None => error.to_string(),
    }
}

/// `UNWRITABLE_ERRNOS` upstream (`EROFS`, `EACCES`, `EPERM`, `ENOSPC`, `EDQUOT`).
pub fn is_unwritable_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    ) {
        return true;
    }
    // Linux + macOS errno values for the upstream set; keep 0 (unknown) out.
    matches!(error.raw_os_error(), Some(1 | 13 | 28 | 30 | 69 | 122))
}

/// Cross-process view for `cron status` / doctor: `None` when the store accepts writes, else the
/// notice fields. `since` is `jobs.json`'s mtime (last write that landed).
pub fn probe_report(cron_dir: &Path) -> Option<Value> {
    let error = probe_store(cron_dir)?;
    let since = fs::metadata(cron_dir.join("jobs.json"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64());
    Some(report_fields(
        &cron_dir.to_string_lossy(),
        &error,
        since,
        None,
    ))
}

/// Write probe mirroring a `jobs.json` save: `None` when it would land (or the store does not
/// exist yet), else a description of the error it would hit. Stages a temporary payload the size
/// of the current `jobs.json` plus a page beside the file (or its symlink target) and fsyncs it,
/// matching the save path.
pub fn probe_store(cron_dir: &Path) -> Option<String> {
    if !cron_dir.is_dir() {
        return None;
    }
    let jobs_file = cron_dir.join("jobs.json");
    let size = fs::metadata(&jobs_file)
        .map(|metadata| metadata.len() + PROBE_EXTRA_BYTES)
        .unwrap_or(PROBE_EXTRA_BYTES);
    let resolved_jobs = fs::canonicalize(&jobs_file).unwrap_or_else(|_| jobs_file.clone());
    for target in [resolved_jobs.clone(), cron_dir.join(".tick.lock")] {
        if target.exists() {
            if let Ok(metadata) = fs::metadata(&target)
                && metadata.permissions().readonly()
            {
                return Some(format!(
                    "OS error 13: Permission denied ({})",
                    target.display()
                ));
            }
            if let Err(error) = OpenOptions::new().write(true).open(&target) {
                return Some(describe_error(&error));
            }
        }
    }
    let stage_dir = resolved_jobs
        .parent()
        .filter(|parent| parent.is_dir())
        .unwrap_or(cron_dir);
    let temp_path: PathBuf = stage_dir.join(format!(".probe_{}", Uuid::new_v4().simple()));
    let outcome = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        let chunk = vec![
            0u8;
            MAX_PROBE_CHUNK
                .min(usize::try_from(size.max(1)).unwrap_or(MAX_PROBE_CHUNK))
                .max(1)
        ];
        let mut written = 0u64;
        while written < size {
            let count = (size - written).min(chunk.len() as u64) as usize;
            file.write_all(&chunk[..count])?;
            written += count as u64;
        }
        file.flush()?;
        file.sync_all()
    })();
    let _ = fs::remove_file(&temp_path);
    outcome.err().map(|error| describe_error(&error))
}

/// Convert a JSON job list into the `(job_id, next_run_at)` skip keys upstream tracks.
pub fn skipped_run_keys(jobs: &[Value]) -> Vec<(String, String)> {
    jobs.iter()
        .filter_map(|job| {
            let object = job.as_object()?;
            Some((
                object
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                object
                    .get("next_run_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ))
        })
        .filter(|(id, next)| !id.is_empty() || !next.is_empty())
        .collect()
}

static GLOBAL_STORE_HEALTH: LazyLock<Mutex<CronStoreHealth>> =
    LazyLock::new(|| Mutex::new(CronStoreHealth::new()));

fn global() -> std::sync::MutexGuard<'static, CronStoreHealth> {
    GLOBAL_STORE_HEALTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Resolved record key for a profile home's cron store.
pub fn store_key(home: &Path) -> String {
    CronStoreHealth::key(&home.join("cron"))
}

#[allow(clippy::too_many_arguments)]
pub fn note_unwritable(
    cron_dir: &Path,
    error: &str,
    site: &str,
    skipped_jobs: &[(String, String)],
    now_epoch: f64,
    now_mono: f64,
) -> StoreTransition {
    global().note_unwritable(cron_dir, error, site, skipped_jobs, now_epoch, now_mono)
}

#[allow(clippy::too_many_arguments)]
pub fn note_write_error(
    cron_dir: &Path,
    error: &io::Error,
    site: &str,
    skipped_jobs: &[(String, String)],
    now_epoch: f64,
    now_mono: f64,
) -> StoreTransition {
    global().note_write_error(cron_dir, error, site, skipped_jobs, now_epoch, now_mono)
}

pub fn note_writable(cron_dir: &Path, now_epoch: f64) -> Option<StoreDegraded> {
    global().note_writable(cron_dir, now_epoch)
}

pub fn degraded_record(cron_dir: &Path) -> Option<StoreDegraded> {
    global().degraded_record(cron_dir)
}

pub fn degraded_records() -> Vec<StoreDegraded> {
    global().degraded_records()
}

pub fn outage_covers(cron_dir: &Path, due_at: f64, grace: f64) -> bool {
    global().outage_covers(cron_dir, due_at, grace)
}

pub fn forget_stores(stores: &[String]) {
    global().forget_stores(stores);
}

/// Process-wide throttled dispatch check. File I/O (`probe`) runs outside the lock, matching
/// upstream's lock discipline.
pub fn dispatch_blocked(cron_dir: &Path, due_jobs: &[(String, String)], now_mono: f64) -> bool {
    let store = CronStoreHealth::key(cron_dir);
    let probe_needed = {
        let health = global();
        match health.degraded.get(&store) {
            None => return false,
            Some(record) => match record.last_probe {
                None => return false,
                Some(last_probe) => now_mono - last_probe >= PROBE_INTERVAL_SECONDS,
            },
        }
    };
    let error = if probe_needed {
        probe_store(cron_dir)
    } else {
        None
    };
    let mut health = global();
    let Some(record) = health.degraded.get_mut(&store) else {
        return false;
    };
    if probe_needed {
        record.last_probe = Some(now_mono);
        if let Some(error) = &error {
            record.error = error.clone();
        }
    }
    // A passing probe does not unblock until the dispatch's own durable save lands and calls
    // `note_writable`; a throttled tick or a failing probe both skip dispatch.
    let blocked = !probe_needed || error.is_some();
    if blocked {
        record.skipped.extend(CronStoreHealth::run_keys(due_jobs));
    }
    blocked
}

pub fn end_recovery_window(cron_dir: &Path) {
    global().end_recovery_window(cron_dir);
}

/// Test helper: clear the process-wide registry.
pub fn reset_for_tests() {
    global().clear();
}

/// Cross-process probe helper for status/doctor consumers.
pub fn probe_store_status(cron_dir: &Path) -> Option<String> {
    probe_store(cron_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(jobs: &[(&str, &str)]) -> Vec<(String, String)> {
        jobs.iter()
            .map(|(id, next)| ((*id).to_owned(), (*next).to_owned()))
            .collect()
    }

    #[test]
    fn degrade_recover_cycle_tracks_skips_and_outage_window() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        fs::create_dir_all(&cron).unwrap();
        let mut health = CronStoreHealth::new();
        let skipped = keys(&[("job-1", "2030-01-01T00:00:00Z")]);
        let first = health.note_unwritable(
            &cron,
            "OS error 28: No space left on device",
            "advance",
            &skipped,
            1000.0,
            10.0,
        );
        assert!(first.entered);
        assert!(first.new_site);
        assert_eq!(first.record.skipped_runs(), 1);
        assert_eq!(first.record.last_probe, Some(10.0));
        assert_eq!(health.degraded_records()[0].skipped_runs(), 1);
        assert_eq!(
            health.degraded_record(&cron).unwrap().notice_fields()["skipped"],
            json!(1)
        );

        let second = health.note_unwritable(
            &cron,
            "still full",
            "scan",
            &keys(&[("job-2", "2030-01-02T00:00:00Z")]),
            1001.0,
            11.0,
        );
        assert!(!second.entered);
        assert!(second.new_site);
        assert_eq!(second.record.skipped_runs(), 2);

        assert!(health.outage_covers(&cron, 1005.0, 10.0));
        let recovered = health.note_writable(&cron, 1010.0).unwrap();
        assert_eq!(recovered.skipped_runs(), 2);
        assert_eq!(recovered.recovered_at, Some(1010.0));
        assert!(health.degraded_record(&cron).is_none());
        assert!(health.outage_covers(&cron, 1008.0, 0.0));
        assert!(!health.outage_covers(&cron, 1015.0, 0.0));
        health.end_recovery_window(&cron);
        assert!(!health.outage_covers(&cron, 1008.0, 0.0));
    }

    #[test]
    fn recovered_outage_start_is_carried_into_the_next_outage() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        fs::create_dir_all(&cron).unwrap();
        let mut health = CronStoreHealth::new();
        health.note_unwritable(&cron, "full", "scan", &[], 100.0, 1.0);
        health.note_writable(&cron, 200.0);
        let again = health.note_unwritable(&cron, "full again", "scan", &[], 300.0, 2.0);
        assert_eq!(again.record.since, 100.0);
    }

    #[test]
    fn dispatch_blocked_throttles_and_unblocks_only_after_save_lands() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        fs::create_dir_all(&cron).unwrap();
        let mut health = CronStoreHealth::new();
        // Load/scan entry (no probe yet) lets dispatch try once.
        health.note_unwritable(&cron, "full", "scan", &[], 100.0, 10.0);
        assert!(!health.dispatch_blocked_with_probe(&cron, &keys(&[("a", "1")]), 11.0, &|_| None));
        // Failed advance write starts the probe throttle.
        health.note_unwritable(&cron, "full", "advance", &[], 100.0, 12.0);
        assert!(health.dispatch_blocked_with_probe(&cron, &keys(&[("b", "2")]), 13.0, &|_| None));
        assert_eq!(health.degraded_record(&cron).unwrap().skipped_runs(), 1);
        // After the probe interval, a passing probe lets dispatch try again; skipped stays
        // recorded until the save lands and `note_writable` clears the degradation.
        assert!(!health.dispatch_blocked_with_probe(&cron, &keys(&[("c", "3")]), 100.0, &|_| None));
        assert_eq!(health.degraded_record(&cron).unwrap().skipped_runs(), 1);
        assert!(health.note_writable(&cron, 200.0).is_some());
    }

    #[test]
    fn forget_stores_drops_records_for_departed_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a/cron");
        let b = dir.path().join("b/cron");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let mut health = CronStoreHealth::new();
        health.note_unwritable(&a, "full", "scan", &[], 1.0, 1.0);
        health.note_unwritable(&b, "full", "scan", &[], 1.0, 1.0);
        assert_eq!(health.degraded_records().len(), 2);
        health.forget_stores(&[CronStoreHealth::key(&a)]);
        assert!(health.degraded_record(&a).is_none());
        assert!(health.degraded_record(&b).is_some());
    }

    #[test]
    fn writable_store_probe_passes_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        fs::create_dir_all(&cron).unwrap();
        fs::write(cron.join("jobs.json"), b"{\"jobs\":[]}\n").unwrap();
        assert_eq!(probe_store(&cron), None);
        let leftovers: Vec<_> = fs::read_dir(&cron)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".probe_"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert!(probe_report(&cron).is_none());
        // A missing store is not degraded (no jobs file to fail).
        assert_eq!(probe_store(&dir.path().join("missing")), None);
    }

    #[test]
    fn unwritable_errno_classification_covers_upstream_set() {
        for code in [1, 13, 28, 30, 69, 122] {
            let error = io::Error::from_raw_os_error(code);
            assert!(is_unwritable_error(&error), "{code}");
        }
        assert!(!is_unwritable_error(&io::Error::new(
            io::ErrorKind::NotFound,
            "missing"
        )));
    }

    #[test]
    fn skipped_keys_extract_non_empty_jobs() {
        let jobs = vec![
            json!({"id": "j", "next_run_at": "2030-01-01T00:00:00Z"}),
            json!({"id": "", "next_run_at": ""}),
            json!({"id": "k"}),
        ];
        let keys = skipped_run_keys(&jobs);
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&("j".to_owned(), "2030-01-01T00:00:00Z".to_owned())));
        assert!(keys.contains(&("k".to_owned(), String::new())));
    }
}
