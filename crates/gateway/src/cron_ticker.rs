//! Gateway-hosted cron ticker loop and its lifecycle guards.
//!
//! Bounded port of the built-in in-process ticker from upstream
//! `cron/scheduler_provider.py::InProcessCronScheduler` plus the per-store heartbeat/error
//! markers in `cron/jobs.py` and the housekeeping-side drain of the durable delivery queue.
//! The loop is explicitly driven by a [`CronTick`] implementation (the CLI wires the real
//! scheduler in), schedules against a deadline rather than sleeping for a duration after work,
//! yields while draining or paused (ESTOP), skips when another ticker holds the daemon lock,
//! isolates tick failures/panics without killing the loop, and records liveness markers for
//! `hermes cron status`.

use std::fs;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const TICKER_HEARTBEAT_FILE: &str = "ticker_heartbeat";
pub const TICKER_SUCCESS_FILE: &str = "ticker_last_success";
pub const TICKER_ERROR_FILE: &str = "ticker_last_error";
pub const DEFAULT_TICK_INTERVAL_SECONDS: u64 = 60;

type TickFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;

/// One scheduler pass invoked by the ticker loop.
pub trait CronTick: Send + Sync {
    fn tick(&self, now: DateTime<Utc>, shutdown: CancellationToken) -> TickFuture;
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn marker_path(profile_root: &Path, name: &str) -> PathBuf {
    profile_root.join("cron").join(name)
}

fn atomic_write_marker(profile_root: &Path, name: &str, text: &str) {
    let path = marker_path(profile_root, name);
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return;
    };
    if file.write_all(text.as_bytes()).is_err() || file.as_file().sync_all().is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600));
    }
    let _ = file.persist(&path);
}

/// Record ticker liveness (`<epoch> <pid>`), plus the last-success marker when `success`.
pub fn record_ticker_heartbeat(profile_root: &Path, success: bool) {
    record_ticker_heartbeat_at(profile_root, now_epoch(), std::process::id(), success);
}

pub fn record_ticker_heartbeat_at(profile_root: &Path, epoch: f64, pid: u32, success: bool) {
    atomic_write_marker(
        profile_root,
        TICKER_HEARTBEAT_FILE,
        &format!("{epoch} {pid}\n"),
    );
    if success {
        atomic_write_marker(profile_root, TICKER_SUCCESS_FILE, &format!("{epoch}\n"));
    }
}

pub fn record_ticker_error(profile_root: &Path, message: &str) {
    record_ticker_error_at(profile_root, now_epoch(), message);
}

pub fn record_ticker_error_at(profile_root: &Path, epoch: f64, message: &str) {
    atomic_write_marker(
        profile_root,
        TICKER_ERROR_FILE,
        &format!("{epoch}\n{}\n", message.trim()),
    );
}

pub fn clear_ticker_error(profile_root: &Path) {
    let _ = fs::remove_file(marker_path(profile_root, TICKER_ERROR_FILE));
}

fn marker_fields(profile_root: &Path, name: &str) -> Vec<String> {
    fs::read_to_string(marker_path(profile_root, name))
        .unwrap_or_default()
        .trim_start_matches('\u{feff}')
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn marker_age(profile_root: &Path, name: &str, now: f64) -> Option<f64> {
    let fields = marker_fields(profile_root, name);
    let epoch: f64 = fields.first()?.parse().ok()?;
    Some((now - epoch).max(0.0))
}

/// Seconds since the ticker loop last iterated; `None` when the marker is missing/unreadable.
pub fn ticker_heartbeat_age(profile_root: &Path, now: f64) -> Option<f64> {
    marker_age(profile_root, TICKER_HEARTBEAT_FILE, now)
}

/// Seconds since the ticker last completed a pass without raising.
pub fn ticker_success_age(profile_root: &Path, now: f64) -> Option<f64> {
    marker_age(profile_root, TICKER_SUCCESS_FILE, now)
}

/// Whether the process that wrote the heartbeat marker is still alive (legacy bare-epoch stamps
/// name no writer and are not proof of a live scheduler).
pub fn ticker_heartbeat_writer_alive(profile_root: &Path) -> bool {
    let fields = marker_fields(profile_root, TICKER_HEARTBEAT_FILE);
    let Some(pid) = fields.get(1).and_then(|value| value.parse::<u32>().ok()) else {
        return false;
    };
    hermes_config::gateway_pid::is_alive(pid)
}

/// Most recent recorded tick error, or `None`.
pub fn ticker_last_error(profile_root: &Path) -> Option<String> {
    let raw = fs::read_to_string(marker_path(profile_root, TICKER_ERROR_FILE)).ok()?;
    let mut lines = raw.trim_start_matches('\u{feff}').lines();
    lines.next()?;
    let rest = lines.collect::<Vec<_>>().join("\n");
    (!rest.trim().is_empty()).then(|| rest.trim().to_owned())
}

/// Deadline scheduling: tick k is due at `start + k * interval`; an overrun (or suspended host)
/// re-baselines to `now + interval` rather than firing a burst of zero-length waits.
pub fn schedule_next(deadline: f64, now: f64, interval: f64) -> (f64, f64) {
    let mut target = deadline + interval;
    if target < now {
        target = now + interval;
    }
    (target, (target - now).max(0.0))
}

/// Non-blocking profile tick lock shared with the explicit `hermes cron daemon` lock so the two
/// schedulers never race the same store.
pub fn try_acquire_tick_lock(profile_root: &Path) -> Option<fs::File> {
    let cron = profile_root.join("cron");
    fs::create_dir_all(&cron).ok()?;
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(cron.join(".scheduler-daemon.lock"))
        .ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

fn tick_held_reason(profile_root: &Path) -> Option<String> {
    if hermes_config::estop::is_engaged(profile_root) {
        return Some("paused by ESTOP".to_owned());
    }
    if crate::continuity::drain_requested(profile_root) {
        return Some("gateway draining".to_owned());
    }
    None
}

/// Watch the profile's durable delivery queue file (and WAL) by stat stamps so a worker that
/// enqueues a handoff between ticks triggers a drain promptly (upstream
/// `gateway.run_delivery_queue_watch.DeliveryQueueWatch`).
pub struct DeliveryQueueWatch {
    profile_root: PathBuf,
    seen: Vec<(PathBuf, u64, u128)>,
}

impl DeliveryQueueWatch {
    pub fn new(profile_root: &Path) -> Self {
        let mut watch = Self {
            profile_root: profile_root.to_path_buf(),
            seen: Vec::new(),
        };
        watch.seen = watch.stamp();
        watch
    }

    fn stamp(&self) -> Vec<(PathBuf, u64, u128)> {
        let queue = self.profile_root.join("cron").join("deliveries.db");
        [queue.clone(), queue.with_file_name("deliveries.db-wal")]
            .into_iter()
            .filter_map(|path| {
                let metadata = fs::metadata(&path).ok()?;
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_nanos());
                Some((path, metadata.len(), modified))
            })
            .collect()
    }

    /// True when the queue file or WAL moved since the last poll/drain.
    pub fn changed(&mut self) -> bool {
        let current = self.stamp();
        if current == self.seen {
            return false;
        }
        self.seen = current;
        true
    }
}

async fn run_pass(
    profile_root: &Path,
    shutdown: &CancellationToken,
    tick: &Arc<dyn CronTick>,
) -> bool {
    if tick_held_reason(profile_root).is_some() {
        record_ticker_heartbeat(profile_root, false);
        return false;
    }
    let Some(lock) = try_acquire_tick_lock(profile_root) else {
        record_ticker_heartbeat(profile_root, false);
        return false;
    };
    let pass = std::panic::AssertUnwindSafe(tick.tick(Utc::now(), shutdown.clone()))
        .catch_unwind()
        .await;
    let result = match pass {
        Ok(result) => result,
        Err(_) => Err("cron tick panicked".to_owned()),
    };
    let success = match result {
        Ok(lines) => {
            record_ticker_heartbeat(profile_root, true);
            clear_ticker_error(profile_root);
            for line in lines {
                eprintln!("[gateway] cron: {line}");
            }
            true
        }
        Err(error) => {
            record_ticker_error(profile_root, &error);
            record_ticker_heartbeat(profile_root, false);
            false
        }
    };
    let _ = lock.unlock();
    success
}

/// Spawn the guarded gateway cron ticker loop. The caller owns `shutdown`; dropping it cancels
/// the loop between passes and interrupts the wait. A queue stamp change wakes a drain pass
/// between scheduled ticks; the scheduled pass remains the fallback for anything stat misses.
pub fn spawn(
    profile_root: PathBuf,
    interval: Duration,
    shutdown: CancellationToken,
    tick: Arc<dyn CronTick>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let interval_secs = interval.as_secs_f64().max(1.0);
        let mut deadline = now_epoch();
        let mut queue_watch = DeliveryQueueWatch::new(&profile_root);
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let _ = run_pass(&profile_root, &shutdown, &tick).await;
            if shutdown.is_cancelled() {
                break;
            }
            let (next_deadline, wait) = schedule_next(deadline, now_epoch(), interval_secs);
            deadline = next_deadline;
            let mut remaining = wait.max(0.01);
            while remaining > 0.0 {
                let step = remaining.min(1.0);
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_secs_f64(step)) => {}
                }
                remaining -= step;
                if queue_watch.changed() {
                    // Queue handoff arrived between ticks: drain through a normal pass and
                    // re-anchor the next scheduled tick from now.
                    if !shutdown.is_cancelled() {
                        let _ = run_pass(&profile_root, &shutdown, &tick).await;
                    }
                    deadline = now_epoch() + interval_secs;
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeTick {
        calls: AtomicUsize,
        result: Mutex<Result<Vec<String>, String>>,
    }

    impl CronTick for FakeTick {
        fn tick(&self, _now: DateTime<Utc>, _shutdown: CancellationToken) -> TickFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let result = self
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { result })
        }
    }

    /// Deterministic virtual-clock drift check mirroring the upstream ticker test (no sleeps).
    #[test]
    fn schedule_does_not_accumulate_tick_cost_and_rebaselines_overruns() {
        let mut now = 100.0;
        let mut deadline = now;
        let mut waits = Vec::new();
        for _ in 0..20 {
            let (next, wait) = schedule_next(deadline, now, 60.0);
            waits.push(wait);
            deadline = next;
            now += wait + 0.25;
        }
        assert!((waits[0] - 60.0).abs() < 0.001, "{waits:?}");
        assert!(
            waits[1..].iter().all(|wait| (wait - 59.75).abs() < 0.001),
            "{waits:?}"
        );
        // After 20 ticks the deadline stayed start + 20 * interval.
        assert!((deadline - (100.0 + 20.0 * 60.0)).abs() < 0.001);
        // Overrun: a tick costing more than the interval re-baselines to a full wait.
        let (_, wait) = schedule_next(100.0, 100.0 + 1.7 * 60.0, 60.0);
        assert!((wait - 60.0).abs() < 0.01, "{wait}");
    }

    #[test]
    fn markers_round_trip_and_redact_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record_ticker_heartbeat_at(root, 1000.0, std::process::id(), true);
        assert_eq!(ticker_heartbeat_age(root, 1005.0), Some(5.0));
        assert_eq!(ticker_success_age(root, 1010.0), Some(10.0));
        assert!(ticker_heartbeat_writer_alive(root));
        record_ticker_error_at(root, 1000.0, "tick failed\nsecond line");
        assert_eq!(
            ticker_last_error(root).as_deref(),
            Some("tick failed\nsecond line")
        );
        clear_ticker_error(root);
        assert_eq!(ticker_last_error(root), None);
    }

    #[test]
    fn delivery_queue_watch_detects_file_and_wal_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("cron")).unwrap();
        let mut watch = DeliveryQueueWatch::new(root);
        assert!(!watch.changed());
        fs::write(root.join("cron/deliveries.db"), b"one").unwrap();
        assert!(watch.changed());
        assert!(!watch.changed());
        fs::write(root.join("cron/deliveries.db-wal"), b"wal").unwrap();
        assert!(watch.changed());
        assert!(!watch.changed());
    }

    #[tokio::test]
    async fn ticker_records_heartbeat_and_survives_failing_tick() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let fake = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Err("boom".to_owned())),
        });
        let shutdown = CancellationToken::new();
        let handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown.clone(),
            fake.clone(),
        );
        for _ in 0..100 {
            if fake.calls.load(Ordering::SeqCst) > 0
                && ticker_last_error(&root).as_deref() == Some("boom")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(fake.calls.load(Ordering::SeqCst) > 0);
        assert_eq!(ticker_last_error(&root).as_deref(), Some("boom"));
        assert!(ticker_heartbeat_age(&root, now_epoch()).is_some());
        assert_eq!(ticker_success_age(&root, now_epoch()), None);
        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn ticker_yields_on_held_estop_and_lock_and_clears_error_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let fake = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(vec!["ran".to_owned()])),
        });
        let _lock = try_acquire_tick_lock(&root).unwrap();
        let shutdown = CancellationToken::new();
        let handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown.clone(),
            fake.clone(),
        );
        for _ in 0..100 {
            if ticker_heartbeat_age(&root, now_epoch()).is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            0,
            "lock holder must yield"
        );
        shutdown.cancel();
        handle.await.unwrap();
        drop(_lock);

        record_ticker_error(&root, "stale error");
        fs::write(root.join("ESTOP"), "").unwrap();
        let shutdown = CancellationToken::new();
        let handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown.clone(),
            fake.clone(),
        );
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            0,
            "ESTOP must hold dispatch"
        );
        shutdown.cancel();
        handle.await.unwrap();
        fs::remove_file(root.join("ESTOP")).unwrap();

        let shutdown = CancellationToken::new();
        let handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown.clone(),
            fake.clone(),
        );
        for _ in 0..100 {
            if ticker_success_age(&root, now_epoch()).is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert_eq!(ticker_last_error(&root), None);
        shutdown.cancel();
        handle.await.unwrap();
    }
}
