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

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const TICKER_HEARTBEAT_FILE: &str = "ticker_heartbeat";
pub const TICKER_SUCCESS_FILE: &str = "ticker_last_success";
pub const TICKER_ERROR_FILE: &str = "ticker_last_error";
pub const DEFAULT_TICK_INTERVAL_SECONDS: u64 = 60;
/// Cap for exponential tick backoff during fd exhaustion (EMFILE/ENFILE), matching upstream
/// `cron/scheduler_provider.py::_EMFILE_BACKOFF_MAX_SECONDS`.
pub const EMFILE_BACKOFF_MAX_SECONDS: f64 = 15.0 * 60.0;
/// Housekeeping queue-watch poll cadence (upstream `DELIVERY_QUEUE_WATCH_SECONDS`).
pub const DELIVERY_QUEUE_WATCH_SECONDS: f64 = 1.0;

type TickFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;

/// One scheduler pass invoked by the ticker loop.
pub trait CronTick: Send + Sync {
    fn tick(&self, now: DateTime<Utc>, shutdown: CancellationToken) -> TickFuture;

    /// Queue-only handoff drain invoked by the housekeeping queue watch between scheduled ticks.
    /// The default is a no-op so tickers that do not own a durable delivery queue need not
    /// implement it; the real scheduler overrides it.
    fn drain(&self, _now: DateTime<Utc>, _shutdown: CancellationToken) -> TickFuture {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// A profile home enumerator (`(name, home)` pairs). Live callables are re-run every cycle so a
/// profile created or deleted while the gateway runs is picked up without a restart; entries
/// whose home no longer exists on disk are filtered before ticking so a deleted profile is never
/// resurrected.
pub type ProfileHomes = Arc<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync>;
/// Builds the scheduler pass for one profile home.
pub type ProfileTickFactory = Arc<dyn Fn(&str, &Path) -> Arc<dyn CronTick> + Send + Sync>;
/// Per-cycle profile gate (e.g. stand down for a home owned by another gateway process).
pub type ProfileGate = Arc<dyn Fn(&str, &Path) -> bool + Send + Sync>;
/// Injectable detached delivery-drain spawner (`profile_root -> worker pid`). The CLI wires the
/// real background process; tests inject a deterministic fake.
pub type DrainSpawner = Arc<dyn Fn(&Path) -> Result<u32, String> + Send + Sync>;
/// Per-profile stale-code yield probe: `(boot_rev, disk_rev)` when this tick must yield to a
/// fresher live gateway, else `None`. Injectable for deterministic ticker tests.
pub type StaleCodeGate = Arc<dyn Fn(&str, &Path) -> Option<(String, String)> + Send + Sync>;
/// Per-profile housekeeping hook run once per ticker cycle (checkpoint auto-prune etc.).
/// Returns display lines; panics are isolated per profile.
pub type HousekeepingHook = Arc<dyn Fn(&str, &Path) -> Vec<String> + Send + Sync>;

/// Optional ticker extensions. Defaults preserve the in-process drain and no stale-code hook.
#[derive(Clone, Default)]
pub struct TickerHooks {
    /// Spawn a detached queue-only drain process instead of draining in-process.
    pub drain_spawner: Option<DrainSpawner>,
    /// Yield a profile's tick when another fresh gateway owns it after a checkout update.
    pub stale_code_gate: Option<StaleCodeGate>,
    /// Periodic per-profile housekeeping sweep (e.g. checkpoint auto-prune).
    pub housekeeping: Option<HousekeepingHook>,
}

/// Built-in housekeeping sweep: checkpoint auto-prune (the 24h `.last_prune` marker keeps
/// repeated ticker cycles cheap; footprint notices are surfaced at startup/doctor/dashboard).
pub fn checkpoint_housekeeping(_profile_name: &str, home: &Path) -> Vec<String> {
    let Ok(source) = hermes_config::profile_config::read_config(home) else {
        return Vec::new();
    };
    let outcome = hermes_tools::checkpoints::auto_prune_from_config(
        home,
        &source,
        &hermes_runtime::clock::SystemClock,
    );
    let mut lines = Vec::new();
    if let Some(error) = outcome.error {
        lines.push(format!("checkpoint auto-prune failed: {error}"));
    }
    if let Some(result) = outcome.result
        && (result.deleted_orphan > 0 || result.deleted_stale > 0 || result.errors > 0)
    {
        lines.push(format!(
            "checkpoint auto-prune: scanned={} deleted_stale={} deleted_orphan={} errors={}",
            result.scanned, result.deleted_stale, result.deleted_orphan, result.errors
        ));
    }
    lines
}

/// Run the optional housekeeping hook for every accepted profile this cycle; a panicking hook
/// is recorded in that profile's agent log and never cancels sibling profiles.
pub fn run_housekeeping_cycle(
    hook: Option<&HousekeepingHook>,
    homes: &[(String, PathBuf)],
) -> Vec<(String, Vec<String>)> {
    let Some(hook) = hook else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for (name, home) in homes {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(name, home)));
        let lines = match outcome {
            Ok(lines) => lines,
            Err(_) => {
                log_agent(home, "ERROR", "Housekeeping hook panicked");
                vec!["housekeeping hook panicked".to_owned()]
            }
        };
        for line in &lines {
            eprintln!("[gateway] housekeeping ({name}): {line}");
        }
        results.push((name.clone(), lines));
    }
    results
}

/// Whether `root` is a root profile dir or a named profile dir, returning its `(name, root)`.
pub fn profile_name_for_home(home: &Path) -> String {
    if home
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
        && let Some(name) = home.file_name().and_then(|name| name.to_str())
        && !name.is_empty()
    {
        return name.to_owned();
    }
    "default".to_owned()
}

/// Enumerate profile homes the ticker serves: `default` plus every named profile with an identity
/// marker under `<state_root>/profiles/`, augmented with the selected launch home when it lives
/// outside that roster. Roster names are deduplicated and homes canonicalized when possible.
pub fn enumerate_profile_homes(
    state_root: &Path,
    launch_name: &str,
    launch_root: &Path,
) -> Vec<(String, PathBuf)> {
    let mut homes: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(profiles) = hermes_config::profiles::Profiles::at(state_root.to_path_buf())
        && let Ok(listing) = profiles.list(None)
    {
        for (name, _) in listing {
            let home = if name == "default" {
                state_root.to_path_buf()
            } else {
                state_root.join("profiles").join(&name)
            };
            if home.is_dir() {
                homes.push((name, home));
            }
        }
    }
    let launch_canonical = launch_root
        .canonicalize()
        .unwrap_or_else(|_| launch_root.to_path_buf());
    if launch_root.is_dir()
        && !homes.iter().any(|(_, home)| {
            home.canonicalize().unwrap_or_else(|_| home.clone()) == launch_canonical
        })
    {
        homes.push((launch_name.to_owned(), launch_root.to_path_buf()));
    }
    homes
        .into_iter()
        .map(|(name, home)| {
            let canonical = home.canonicalize().unwrap_or(home);
            (name, canonical)
        })
        .filter(|(_, home)| !hermes_config::profiles_run_elsewhere::home_runs_elsewhere(home))
        .collect()
}

fn default_root_for_profile(profile_root: &Path) -> PathBuf {
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        return profile_root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| profile_root.to_path_buf());
    }
    profile_root.to_path_buf()
}

fn runtime_pid(record: &Value) -> Option<u32> {
    let field = record.get("pid").or_else(|| record.get("owner_pid"))?;
    let raw = match field {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    u32::try_from(raw).ok().filter(|pid| *pid != 0)
}

fn runtime_served_profiles(record: &Value) -> Vec<String> {
    record
        .get("served_profiles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn same_home(left: &str, right: &Path) -> bool {
    let left = Path::new(left.trim());
    let norm = |path: &Path| {
        path.canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_owned()
    };
    norm(left) == norm(right)
}

fn runtime_record_serves(record: &Value, name: &str, profile_root: &Path) -> bool {
    if let Some(home) = record.get("hermes_home").and_then(Value::as_str)
        && same_home(home, profile_root)
    {
        return true;
    }
    runtime_served_profiles(record)
        .iter()
        .any(|served| served == name)
}

fn runtime_pid_alive(record: &Value) -> bool {
    let Some(pid) = runtime_pid(record) else {
        return false;
    };
    if !hermes_config::gateway_pid::is_alive(pid) {
        return false;
    }
    // Reject a recycled PID whose recorded start-time fingerprint disagrees with the live process.
    if let Some(recorded) = record.get("process_started_at").and_then(Value::as_i64)
        && let Some(current) = hermes_config::gateway_pid::process_start_time(pid)
    {
        return hermes_config::gateway_pid::start_times_match(
            recorded,
            current,
            hermes_config::gateway_pid::START_TIME_DRIFT_TOLERANCE,
        );
    }
    true
}

/// Whether a live foreign gateway's published `served_profiles` record covers this profile.
fn published_gateway_owns(name: &str, profile_root: &Path) -> bool {
    let default_root = default_root_for_profile(profile_root);
    let Some(record) = crate::continuity::read_runtime_status(&default_root) else {
        return false;
    };
    let Some(pid) = runtime_pid(&record) else {
        return false;
    };
    if pid == std::process::id() || !runtime_pid_alive(&record) {
        return false;
    }
    runtime_record_serves(&record, name, profile_root)
}

/// Own pid-file gate, a marker for a profile a plugin runs elsewhere, and the live multiplexer's
/// published `served_profiles` roster: a marked profile or one covered by another live gateway's
/// runtime status stands down even when that gateway's pid file lives in the default root rather
/// than the secondary profile. Missing/junk records fail open.
pub fn profile_gate_allows_served(profile_name: &str, profile_root: &Path) -> bool {
    profile_gate_allows(profile_root)
        && !hermes_config::profiles_run_elsewhere::home_runs_elsewhere(profile_root)
        && !published_gateway_owns(profile_name, profile_root)
}

/// `stale_code_yield_labels` (`cron/scheduler.py`): parse the persisted ticker error from a
/// stale-code yield back into `(boot_rev, disk_rev)` for `hermes cron status`.
pub fn stale_code_yield_labels(recorded_error: &str) -> Option<(String, String)> {
    if !recorded_error.starts_with("CronTickYielded") {
        return None;
    }
    let marker = "stale code: booted on ";
    let start = recorded_error.find(marker)? + marker.len();
    let rest = &recorded_error[start..];
    let (boot, disk_part) = rest.split_once(", disk is at ")?;
    let disk = disk_part.strip_suffix(')').unwrap_or(disk_part);
    Some((boot.trim().to_owned(), disk.trim().to_owned()))
}

fn fresh_holder_covers(
    record: &Value,
    name: &str,
    profile_root: &Path,
    current_disk_sha: &str,
    now: f64,
    own_pid: u32,
) -> bool {
    let Some(pid) = runtime_pid(record) else {
        return false;
    };
    if pid == own_pid || !runtime_pid_alive(record) {
        return false;
    }
    let code_sha = record.get("code_sha").and_then(Value::as_str);
    if code_sha != Some(current_disk_sha) {
        return false;
    }
    let heartbeat = record
        .get("last_heartbeat")
        .and_then(Value::as_f64)
        .or_else(|| record.get("updated_at").and_then(Value::as_f64))
        .or_else(|| {
            record
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|parsed| parsed.timestamp() as f64)
        });
    let Some(heartbeat) = heartbeat else {
        return false;
    };
    // Upstream `_RUNTIME_STATUS_STALE_TTL_S`: 2x the 60s housekeeping interval.
    if now - heartbeat > 120.0 {
        return false;
    }
    runtime_record_serves(record, name, profile_root)
}

/// `_should_yield_tick_to_fresh_gateway`: `(boot_rev, disk_rev)` when this profile must yield.
///
/// Yields only when the checkout revision moved since boot AND another live gateway whose
/// published served set covers this profile reports a fresh runtime record stamped with the disk
/// revision. Every probe failure / missing signal returns `None` (fail open). Pure record check
/// lives in [`fresh_holder_covers`] for deterministic tests.
pub fn stale_code_yield_for_profile(
    profile_name: &str,
    profile_root: &Path,
) -> Option<(String, String)> {
    let skew = crate::code_skew::detect_code_skew()?;
    let disk_sha = crate::code_skew::current_code_sha()?;
    let default_root = default_root_for_profile(profile_root);
    let record = crate::continuity::read_runtime_status(&default_root)?;
    fresh_holder_covers(
        &record,
        profile_name,
        profile_root,
        &disk_sha,
        now_epoch(),
        std::process::id(),
    )
    .then_some(skew)
}

/// Keep only profile entries whose home directory still exists, is not marked as run by a plugin
/// elsewhere, and deduplicate repeated homes (a `--profile` launch home can also appear in the
/// served roster).
pub fn existing_profile_homes(homes: Vec<(String, PathBuf)>) -> Vec<(String, PathBuf)> {
    let mut seen = HashSet::new();
    homes
        .into_iter()
        .filter(|(_, home)| home.is_dir())
        .filter(|(_, home)| !hermes_config::profiles_run_elsewhere::home_runs_elsewhere(home))
        .filter(|(_, home)| {
            let key = home.canonicalize().unwrap_or_else(|_| home.clone());
            seen.insert(key)
        })
        .collect()
}

/// True unless ANOTHER live gateway process owns `profile_root` (`gateway.pid` alive and a
/// different pid). A missing/junk record or probe failure fails open so cron keeps firing; this
/// process's own record never stands itself down.
pub fn profile_gate_allows(profile_root: &Path) -> bool {
    !matches!(
        hermes_config::gateway_pid::read(profile_root),
        Some(record)
            if record.pid != std::process::id() && hermes_config::gateway_pid::alive(&record)
    )
}

/// Exponential backoff shared by ticker loops during fd exhaustion (`EMFILE`/`ENFILE`).
pub fn backoff_wait_seconds(interval: f64, consecutive_failures: usize) -> f64 {
    if consecutive_failures == 0 {
        return interval;
    }
    let exponent = u32::try_from(consecutive_failures - 1)
        .unwrap_or(u32::MAX)
        .min(30);
    (interval * 2_f64.powi(exponent as i32)).min(EMFILE_BACKOFF_MAX_SECONDS)
}

/// Whether an error is fd exhaustion (Linux/macOS/Windows wording).
pub fn is_fd_exhaustion(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("too many open files")
        || lower.contains("emfile")
        || lower.contains("enfile")
        || lower.contains("os error 24")
        || lower.contains("os error 23")
        || lower.contains("errno 24")
        || lower.contains("errno 23")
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

/// Watch the durable delivery queue file (and WAL) of one or more profile homes by stat stamps
/// so a worker that enqueues a handoff between ticks triggers a drain promptly (upstream
/// `gateway.run_delivery_queue_watch.DeliveryQueueWatch`). Multi-profile tickers watch every
/// served profile and report only the roots whose stamps moved.
pub struct DeliveryQueueWatch {
    roots: Vec<PathBuf>,
    seen: BTreeMap<PathBuf, Vec<(PathBuf, u64, u128)>>,
}

impl DeliveryQueueWatch {
    pub fn new(profile_root: &Path) -> Self {
        Self::from_roots([profile_root.to_path_buf()])
    }

    pub fn from_roots(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut roots: Vec<PathBuf> = roots.into_iter().collect();
        roots.dedup();
        let mut seen = BTreeMap::new();
        for root in &roots {
            seen.insert(root.clone(), queue_stamp(root));
        }
        Self { roots, seen }
    }

    /// Re-resolve the served profile set once per scheduled tick; a new root with an existing
    /// queue file reports changed on the next poll so its rows drain promptly.
    pub fn refresh_roots(&mut self, roots: impl IntoIterator<Item = PathBuf>) {
        let mut roots: Vec<PathBuf> = roots.into_iter().collect();
        roots.dedup();
        self.roots = roots;
    }

    /// Profile roots whose queue file or WAL moved since the last poll; marks the new stamps seen.
    pub fn changed_roots(&mut self) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        let mut next = BTreeMap::new();
        for root in &self.roots {
            let current = queue_stamp(root);
            let previous = self.seen.get(root).cloned().unwrap_or_default();
            if current != previous {
                changed.push(root.clone());
            }
            next.insert(root.clone(), current);
        }
        self.seen = next;
        changed
    }

    /// True when any watched queue file or WAL moved since the last poll/drain.
    pub fn changed(&mut self) -> bool {
        !self.changed_roots().is_empty()
    }
}

fn queue_stamp(profile_root: &Path) -> Vec<(PathBuf, u64, u128)> {
    let queue = profile_root.join("cron").join("deliveries.db");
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

fn log_agent(profile_root: &Path, level: &str, message: &str) {
    let _ = crate::logging::append(
        profile_root,
        "agent.log",
        level,
        "cron.scheduler",
        "",
        message,
    );
}

/// In-process ticker ownership: two callers spawning a ticker for the same profile must not both
/// run the loop (the OS profile lock still serializes passes across processes). Released when the
/// spawned task exits or its join handle is dropped/aborted.
static ACTIVE_TICKERS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct TickerRegistration(PathBuf);

impl TickerRegistration {
    fn acquire(profile_root: &Path) -> Option<Self> {
        let key = profile_root
            .canonicalize()
            .unwrap_or_else(|_| profile_root.to_path_buf());
        let mut active = ACTIVE_TICKERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Do not build the guard eagerly with `then_some`: its Drop would re-lock the mutex
        // while `active` is still held (self-deadlock on the duplicate-spawn path).
        if active.insert(key.clone()) {
            Some(Self(key))
        } else {
            None
        }
    }
}

impl Drop for TickerRegistration {
    fn drop(&mut self) {
        let mut active = ACTIVE_TICKERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.0);
    }
}

/// Outcome of one profile pass: `Ok(true)` ticked cleanly, `Ok(false)` yielded (held/lock),
/// `Err(error)` tick failure already recorded in that profile's error marker and agent.log.
async fn run_pass_with_stale_gate(
    profile_name: &str,
    profile_root: &Path,
    shutdown: &CancellationToken,
    tick: &Arc<dyn CronTick>,
    stale_gate: Option<&StaleCodeGate>,
) -> Result<bool, String> {
    if let Some(gate) = stale_gate {
        let yielded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            gate(profile_name, profile_root)
        }))
        .ok()
        .flatten();
        if let Some((boot, disk)) = yielded {
            let message = format!(
                "CronTickYielded: Cron tick yielded to a fresh gateway process (stale code: booted on {boot}, disk is at {disk})"
            );
            record_ticker_error(profile_root, &message);
            record_ticker_heartbeat(profile_root, false);
            log_agent(
                profile_root,
                "ERROR",
                &format!(
                    "Cron tick yielded: this process is running stale code (boot={boot} disk={disk}) and a fresher gateway owns the runtime lock — jobs will fire from that process. Restart this one to reclaim its ticks."
                ),
            );
            return Ok(false);
        }
    }
    if tick_held_reason(profile_root).is_some() {
        record_ticker_heartbeat(profile_root, false);
        return Ok(false);
    }
    let Some(lock) = try_acquire_tick_lock(profile_root) else {
        log_agent(
            profile_root,
            "INFO",
            "Tick skipped — another instance holds the lock",
        );
        record_ticker_heartbeat(profile_root, false);
        return Ok(false);
    };
    let pass = std::panic::AssertUnwindSafe(tick.tick(Utc::now(), shutdown.clone()))
        .catch_unwind()
        .await;
    let result = match pass {
        Ok(result) => result,
        Err(_) => Err("cron tick panicked".to_owned()),
    };
    let outcome = match result {
        Ok(lines) => {
            record_ticker_heartbeat(profile_root, true);
            clear_ticker_error(profile_root);
            for line in lines {
                eprintln!("[gateway] cron: {line}");
            }
            Ok(true)
        }
        Err(error) => {
            record_ticker_error(profile_root, &error);
            record_ticker_heartbeat(profile_root, false);
            log_agent(profile_root, "ERROR", &format!("Cron tick failed: {error}"));
            Err(error)
        }
    };
    let _ = lock.unlock();
    outcome
}

/// Queue-only handoff drain between scheduled ticks: no heartbeat/success/error marker updates
/// (the next scheduled tick owns those), skipped while held or while another scheduler holds the
/// profile lock. Failures are best-effort records in that profile's agent.log.
async fn run_drain_pass(
    profile_root: &Path,
    shutdown: &CancellationToken,
    tick: &Arc<dyn CronTick>,
) {
    if tick_held_reason(profile_root).is_some() {
        return;
    }
    let Some(lock) = try_acquire_tick_lock(profile_root) else {
        return;
    };
    let pass = std::panic::AssertUnwindSafe(tick.drain(Utc::now(), shutdown.clone()))
        .catch_unwind()
        .await;
    match pass {
        Ok(Ok(lines)) => {
            for line in lines {
                eprintln!("[gateway] cron: {line}");
            }
        }
        Ok(Err(error)) => log_agent(
            profile_root,
            "ERROR",
            &format!("Cron delivery queue drain failed: {error}"),
        ),
        Err(_) => log_agent(profile_root, "ERROR", "Cron delivery queue drain panicked"),
    }
    let _ = lock.unlock();
}

/// Queue-watch drain dispatch: spawn the detached drain worker when a spawner hook is wired; on
/// spawn failure fall back to the in-process queue-only drain under the same lock/marker rules.
/// With no spawner hook this preserves the existing in-process drain behavior.
async fn run_drain_dispatch(
    profile_root: &Path,
    shutdown: &CancellationToken,
    tick: &Arc<dyn CronTick>,
    spawner: Option<&DrainSpawner>,
) {
    let Some(spawner) = spawner else {
        run_drain_pass(profile_root, shutdown, tick).await;
        return;
    };
    if tick_held_reason(profile_root).is_some() {
        return;
    }
    let Some(lock) = try_acquire_tick_lock(profile_root) else {
        return;
    };
    let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| spawner(profile_root)))
        .unwrap_or_else(|_| Err("drain spawner panicked".to_owned()));
    match spawned {
        Ok(pid) => {
            log_agent(
                profile_root,
                "INFO",
                &format!("Cron delivery queue drain spawned (pid {pid})"),
            );
        }
        Err(error) => {
            log_agent(
                profile_root,
                "WARNING",
                &format!("Cron delivery queue drain spawn failed: {error}; draining in-process"),
            );
            let pass = std::panic::AssertUnwindSafe(tick.drain(Utc::now(), shutdown.clone()))
                .catch_unwind()
                .await;
            match pass {
                Ok(Ok(lines)) => {
                    for line in lines {
                        eprintln!("[gateway] cron: {line}");
                    }
                }
                Ok(Err(error)) => log_agent(
                    profile_root,
                    "ERROR",
                    &format!("Cron delivery queue drain failed: {error}"),
                ),
                Err(_) => log_agent(profile_root, "ERROR", "Cron delivery queue drain panicked"),
            }
        }
    }
    let _ = lock.unlock();
}

/// Spawn the guarded single-profile gateway cron ticker loop. The caller owns `shutdown`;
/// dropping it cancels the loop between passes and interrupts the wait. Kept as the stable
/// single-profile entry point; [`spawn_profiles`] adds live multi-profile enumeration and gates.
pub fn spawn(
    profile_root: PathBuf,
    interval: Duration,
    shutdown: CancellationToken,
    tick: Arc<dyn CronTick>,
) -> JoinHandle<()> {
    let root = profile_root.clone();
    let homes: ProfileHomes = Arc::new(move || vec![(String::new(), root.clone())]);
    let tick_for: ProfileTickFactory = Arc::new(move |_, _| tick.clone());
    let gate: ProfileGate = Arc::new(|_, _| true);
    spawn_profiles(profile_root, homes, interval, shutdown, tick_for, gate)
}

/// Spawn the guarded multi-profile gateway cron ticker loop. Every cycle re-enumerates
/// `profile_homes`, drops entries whose home no longer exists, applies `gate` per profile, and
/// ticks each accepted profile under its own lock/ESTOP/drain guards and marker files. One
/// profile's failure never cancels a healthy sibling. A queue stamp change on any served profile
/// wakes a queue-only drain for that profile between scheduled ticks without re-anchoring the
/// tick deadline. `scope_root` keys in-process duplicate-spawn protection for the whole loop.
pub fn spawn_profiles(
    scope_root: PathBuf,
    profile_homes: ProfileHomes,
    interval: Duration,
    shutdown: CancellationToken,
    tick_for: ProfileTickFactory,
    gate: ProfileGate,
) -> JoinHandle<()> {
    spawn_profiles_with_hooks(
        scope_root,
        profile_homes,
        interval,
        shutdown,
        tick_for,
        gate,
        TickerHooks::default(),
    )
}

/// [`spawn_profiles`] with optional detached drain spawning and stale-code yield hooks.
#[allow(clippy::too_many_arguments)]
pub fn spawn_profiles_with_hooks(
    scope_root: PathBuf,
    profile_homes: ProfileHomes,
    interval: Duration,
    shutdown: CancellationToken,
    tick_for: ProfileTickFactory,
    gate: ProfileGate,
    hooks: TickerHooks,
) -> JoinHandle<()> {
    let Some(registration) = TickerRegistration::acquire(&scope_root) else {
        log_agent(
            &scope_root,
            "INFO",
            &format!(
                "Cron ticker already running for profile {}; duplicate spawn skipped",
                scope_root.display()
            ),
        );
        return tokio::spawn(async move {
            shutdown.cancelled().await;
        });
    };
    tokio::spawn(async move {
        let _registration = registration;
        let interval_secs = interval.as_secs_f64().max(1.0);
        let mut deadline = now_epoch();
        let mut queue_watch = DeliveryQueueWatch::from_roots(std::iter::empty());
        let mut consecutive_failures = 0_usize;
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let enumerated =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| profile_homes()));
            let homes = match enumerated {
                Ok(homes) => existing_profile_homes(homes),
                Err(_) => {
                    log_agent(
                        &scope_root,
                        "ERROR",
                        "Cron profile enumeration failed; skipping this cycle",
                    );
                    Vec::new()
                }
            };
            let mut cycle_homes: Vec<(String, PathBuf)> = Vec::new();
            for (name, home) in homes {
                if !home.is_dir() {
                    continue;
                }
                let allowed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    gate(&name, &home)
                }))
                .unwrap_or_else(|_| {
                    log_agent(
                        &scope_root,
                        "WARNING",
                        &format!(
                            "Cron profile gate failed for profile {name}; ticking it this cycle"
                        ),
                    );
                    true
                });
                if allowed {
                    cycle_homes.push((name, home));
                }
            }
            queue_watch.refresh_roots(cycle_homes.iter().map(|(_, home)| home.clone()));
            let _ = run_housekeeping_cycle(hooks.housekeeping.as_ref(), &cycle_homes);
            let mut cycle_fd_exhaustion = false;
            for (name, home) in &cycle_homes {
                if shutdown.is_cancelled() {
                    break;
                }
                let tick = tick_for(name, home);
                if let Err(error) = run_pass_with_stale_gate(
                    name,
                    home,
                    &shutdown,
                    &tick,
                    hooks.stale_code_gate.as_ref(),
                )
                .await
                    && is_fd_exhaustion(&error)
                {
                    cycle_fd_exhaustion = true;
                }
            }
            if shutdown.is_cancelled() {
                break;
            }
            if cycle_fd_exhaustion {
                consecutive_failures = consecutive_failures.saturating_add(1);
            } else {
                consecutive_failures = 0;
            }
            let wait_for = backoff_wait_seconds(interval_secs, consecutive_failures);
            let (next_deadline, wait) = schedule_next(deadline, now_epoch(), wait_for);
            deadline = next_deadline;
            let mut remaining = wait.max(0.01);
            while remaining > 0.0 {
                let step = remaining.min(DELIVERY_QUEUE_WATCH_SECONDS);
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_secs_f64(step)) => {}
                }
                remaining -= step;
                let changed = queue_watch.changed_roots();
                if changed.is_empty() || shutdown.is_cancelled() {
                    continue;
                }
                for (name, home) in &cycle_homes {
                    if shutdown.is_cancelled() {
                        break;
                    }
                    if changed.iter().any(|root| root == home) {
                        let tick = tick_for(name, home);
                        run_drain_dispatch(home, &shutdown, &tick, hooks.drain_spawner.as_ref())
                            .await;
                    }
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

    struct FakeDrainTick {
        ticks: AtomicUsize,
        drains: AtomicUsize,
        drain_result: Mutex<Result<Vec<String>, String>>,
    }

    impl FakeDrainTick {
        fn new() -> Self {
            Self {
                ticks: AtomicUsize::new(0),
                drains: AtomicUsize::new(0),
                drain_result: Mutex::new(Ok(Vec::new())),
            }
        }
    }

    impl CronTick for FakeDrainTick {
        fn tick(&self, _now: DateTime<Utc>, _shutdown: CancellationToken) -> TickFuture {
            self.ticks.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Vec::new()) })
        }

        fn drain(&self, _now: DateTime<Utc>, _shutdown: CancellationToken) -> TickFuture {
            self.drains.fetch_add(1, Ordering::SeqCst);
            let result = self
                .drain_result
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
        let log = fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("ERROR cron.scheduler: Cron tick failed: boom"),
            "{log}"
        );
        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_spawn_same_profile_is_skipped_until_the_first_stops() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let first = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(vec!["first".to_owned()])),
        });
        let second = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(vec!["second".to_owned()])),
        });
        let shutdown_first = CancellationToken::new();
        let first_handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown_first.clone(),
            first.clone(),
        );
        for _ in 0..1000 {
            if first.calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(first.calls.load(Ordering::SeqCst), 1);

        let shutdown_second = CancellationToken::new();
        let second_handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown_second.clone(),
            second.clone(),
        );
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            second.calls.load(Ordering::SeqCst),
            0,
            "duplicate spawn must not tick the same profile"
        );
        let log = fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("duplicate spawn skipped"),
            "dedup should be recorded in agent.log: {log}"
        );
        shutdown_second.cancel();
        second_handle.await.unwrap();
        shutdown_first.cancel();
        first_handle.await.unwrap();

        // Once the first loop exits, a new spawn owns the profile again.
        let shutdown_third = CancellationToken::new();
        let third_handle = spawn(
            root.clone(),
            Duration::from_secs(3600),
            shutdown_third.clone(),
            second.clone(),
        );
        for _ in 0..1000 {
            if second.calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(second.calls.load(Ordering::SeqCst), 1);
        shutdown_third.cancel();
        third_handle.await.unwrap();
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

    #[test]
    fn fd_exhaustion_backoff_doubles_and_caps() {
        assert_eq!(backoff_wait_seconds(60.0, 0), 60.0);
        assert_eq!(backoff_wait_seconds(60.0, 1), 60.0);
        assert_eq!(backoff_wait_seconds(60.0, 2), 120.0);
        assert_eq!(backoff_wait_seconds(60.0, 3), 240.0);
        assert_eq!(backoff_wait_seconds(60.0, 20), EMFILE_BACKOFF_MAX_SECONDS);
        assert!(is_fd_exhaustion("Too many open files (os error 24)"));
        assert!(is_fd_exhaustion("EMFILE: no file descriptors"));
        assert!(!is_fd_exhaustion("permission denied"));
    }

    #[test]
    fn existing_homes_filter_deleted_and_gate_respects_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let deleted = dir.path().join("deleted");
        fs::create_dir_all(&live).unwrap();
        let homes = existing_profile_homes(vec![
            ("live".to_owned(), live.clone()),
            ("deleted".to_owned(), deleted.clone()),
            ("live-again".to_owned(), live.clone()),
        ]);
        assert_eq!(homes.len(), 1);
        assert_eq!(homes[0].0, "live");
        assert!(!deleted.exists());

        // Our own gateway.pid record never stands this process down.
        hermes_config::gateway_pid::write(&live, std::process::id()).unwrap();
        assert!(profile_gate_allows(&live));

        // A different live gateway process owning a sibling profile stands it down.
        #[cfg(unix)]
        {
            let other = dir.path().join("other");
            fs::create_dir_all(&other).unwrap();
            let foreign_pid = 1_u32;
            if hermes_config::gateway_pid::is_alive(foreign_pid)
                && foreign_pid != std::process::id()
            {
                let mut record = serde_json::json!({
                    "pid": foreign_pid,
                    "kind": "hermes-gateway",
                });
                if let Some(start) = hermes_config::gateway_pid::process_start_time(foreign_pid) {
                    record["start_time"] = serde_json::json!(start);
                }
                fs::write(hermes_config::gateway_pid::path(&other), record.to_string()).unwrap();
                assert!(!profile_gate_allows(&other));
            }
        }
        // Missing/junk record fails open.
        let unowned = dir.path().join("unowned");
        fs::create_dir_all(&unowned).unwrap();
        assert!(profile_gate_allows(&unowned));
    }

    #[test]
    fn delivery_queue_watch_tracks_multiple_profiles_and_reports_changed_roots() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        for root in [&first, &second] {
            fs::create_dir_all(root.join("cron")).unwrap();
        }
        let mut watch = DeliveryQueueWatch::from_roots([first.clone(), second.clone()]);
        assert!(!watch.changed());
        fs::write(second.join("cron/deliveries.db"), b"queued").unwrap();
        assert_eq!(watch.changed_roots(), vec![second.clone()]);
        assert!(watch.changed_roots().is_empty());
        fs::write(first.join("cron/deliveries.db-wal"), b"wal").unwrap();
        assert_eq!(watch.changed_roots(), vec![first.clone()]);
        // Refreshing roots to a newly served profile with a queue file reports it once.
        let third = dir.path().join("third");
        fs::create_dir_all(third.join("cron")).unwrap();
        fs::write(third.join("cron/deliveries.db"), b"queued").unwrap();
        watch.refresh_roots([first.clone(), second.clone(), third.clone()]);
        assert_eq!(watch.changed_roots(), vec![third]);
        assert!(watch.changed_roots().is_empty());
    }

    #[tokio::test]
    async fn multiprofile_ticker_ticks_existing_profiles_isolates_failures_and_honors_gate() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("scope");
        let healthy = dir.path().join("profiles/healthy");
        let failing = dir.path().join("profiles/failing");
        let gated = dir.path().join("profiles/gated");
        let deleted = dir.path().join("profiles/deleted");
        for root in [&scope, &healthy, &failing, &gated] {
            fs::create_dir_all(root).unwrap();
        }
        let healthy_tick = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(vec!["healthy".to_owned()])),
        });
        let failing_tick = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Err("profile boom".to_owned())),
        });
        let gated_tick = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(vec![])),
        });
        let homes: ProfileHomes = Arc::new({
            let scope = scope.clone();
            let healthy = healthy.clone();
            let failing = failing.clone();
            let gated = gated.clone();
            let deleted = deleted.clone();
            move || {
                vec![
                    ("default".to_owned(), scope.clone()),
                    ("healthy".to_owned(), healthy.clone()),
                    ("failing".to_owned(), failing.clone()),
                    ("gated".to_owned(), gated.clone()),
                    ("deleted".to_owned(), deleted.clone()),
                ]
            }
        });
        let tick_for: ProfileTickFactory = Arc::new({
            let healthy = healthy.clone();
            let failing = failing.clone();
            let gated = gated.clone();
            let healthy_tick = healthy_tick.clone();
            let failing_tick = failing_tick.clone();
            let gated_tick = gated_tick.clone();
            move |name, home| {
                if name == "healthy" && home == healthy {
                    healthy_tick.clone()
                } else if name == "failing" && home == failing {
                    failing_tick.clone()
                } else if name == "gated" && home == gated {
                    gated_tick.clone()
                } else {
                    Arc::new(FakeTick {
                        calls: AtomicUsize::new(0),
                        result: Mutex::new(Ok(Vec::new())),
                    })
                }
            }
        });
        let gate: ProfileGate = Arc::new(|name, _| name != "gated");
        let shutdown = CancellationToken::new();
        let handle = spawn_profiles(
            scope.clone(),
            homes,
            Duration::from_secs(3600),
            shutdown.clone(),
            tick_for,
            gate,
        );
        for _ in 0..1000 {
            if healthy_tick.calls.load(Ordering::SeqCst) > 0
                && failing_tick.calls.load(Ordering::SeqCst) > 0
                && ticker_last_error(&failing).as_deref() == Some("profile boom")
                && ticker_success_age(&healthy, now_epoch()).is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(healthy_tick.calls.load(Ordering::SeqCst), 1);
        assert_eq!(failing_tick.calls.load(Ordering::SeqCst), 1);
        assert_eq!(gated_tick.calls.load(Ordering::SeqCst), 0);
        assert_eq!(ticker_last_error(&healthy), None);
        assert_eq!(ticker_last_error(&failing).as_deref(), Some("profile boom"));
        assert_eq!(ticker_success_age(&failing, now_epoch()), None);
        assert!(ticker_success_age(&healthy, now_epoch()).is_some());
        assert!(!ticker_heartbeat_age(&gated, now_epoch()).is_some());
        assert!(
            !deleted.exists(),
            "deleted profile home must not be recreated"
        );
        let log = fs::read_to_string(failing.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains("ERROR cron.scheduler: Cron tick failed: profile boom"),
            "{log}"
        );
        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn queue_drain_pass_drains_without_touching_tick_markers_or_ticking() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("cron")).unwrap();
        let fake = Arc::new(FakeDrainTick::new());
        let drain_tick: Arc<dyn CronTick> = fake.clone();
        let shutdown = CancellationToken::new();
        run_drain_pass(&root, &shutdown, &drain_tick).await;
        assert_eq!(fake.drains.load(Ordering::SeqCst), 1);
        assert_eq!(fake.ticks.load(Ordering::SeqCst), 0);
        assert!(ticker_heartbeat_age(&root, now_epoch()).is_none());
        assert!(ticker_success_age(&root, now_epoch()).is_none());

        let log = fs::read_to_string(root.join("logs").join("agent.log"));
        assert!(log.is_err() || !log.unwrap().contains("Cron tick failed"));

        *fake
            .drain_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Err("drain transport failed".to_owned());
        run_drain_pass(&root, &shutdown, &drain_tick).await;
        assert_eq!(fake.drains.load(Ordering::SeqCst), 2);
        let log = fs::read_to_string(root.join("logs").join("agent.log")).unwrap();
        assert!(
            log.contains(
                "ERROR cron.scheduler: Cron delivery queue drain failed: drain transport failed"
            ),
            "{log}"
        );

        fs::write(root.join("ESTOP"), "").unwrap();
        run_drain_pass(&root, &shutdown, &drain_tick).await;
        assert_eq!(
            fake.drains.load(Ordering::SeqCst),
            2,
            "ESTOP must hold the queue drain"
        );
        fs::remove_file(root.join("ESTOP")).unwrap();
        let lock = try_acquire_tick_lock(&root).unwrap();
        run_drain_pass(&root, &shutdown, &drain_tick).await;
        assert_eq!(
            fake.drains.load(Ordering::SeqCst),
            2,
            "a held profile lock must yield the drain"
        );
        drop(lock);
    }

    #[test]
    fn served_profiles_roster_gates_foreign_live_gateway_and_honors_own_records() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("home");
        let coder = state.join("profiles/coder");
        fs::create_dir_all(&coder).unwrap();
        let now = now_epoch();
        crate::continuity::write_runtime_status(
            &state,
            &serde_json::json!({
                "pid": 2_000_000_001_u64,
                "owner_pid": 2_000_000_001_u64,
                "hermes_home": state.to_string_lossy(),
                "served_profiles": ["default", "coder"],
                "updated_at": now,
                "last_heartbeat": now,
                "state": "running",
            }),
        )
        .unwrap();
        // Dead pid is not authoritative; fail open.
        assert!(profile_gate_allows_served("coder", &coder));

        // A live foreign record covering coder stands its tick down; a served set that omits it
        // does not (single-profile launch-home gate still covers the default home itself).
        if hermes_config::gateway_pid::is_alive(1) && std::process::id() != 1 {
            crate::continuity::write_runtime_status(
                &state,
                &serde_json::json!({
                    "pid": 1,
                    "hermes_home": state.to_string_lossy(),
                    "served_profiles": ["default", "coder"],
                    "updated_at": now,
                    "last_heartbeat": now,
                }),
            )
            .unwrap();
            assert!(!profile_gate_allows_served("coder", &coder));
            assert!(!profile_gate_allows_served("default", &state));

            crate::continuity::write_runtime_status(
                &state,
                &serde_json::json!({
                    "pid": 1,
                    "hermes_home": state.to_string_lossy(),
                    "served_profiles": ["default"],
                    "updated_at": now,
                    "last_heartbeat": now,
                }),
            )
            .unwrap();
            assert!(
                profile_gate_allows_served("coder", &coder),
                "coder is absent from the published roster"
            );
        }

        // This process's own published record never stands itself down.
        crate::continuity::write_runtime_status(
            &state,
            &serde_json::json!({
                "pid": std::process::id(),
                "hermes_home": state.to_string_lossy(),
                "served_profiles": ["default", "coder"],
                "updated_at": now,
                "last_heartbeat": now,
            }),
        )
        .unwrap();
        assert!(profile_gate_allows_served("coder", &coder));
    }

    #[test]
    fn profiles_run_elsewhere_markers_exclude_and_gate_ticker_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("home");
        let coder = state.join("profiles/coder");
        fs::create_dir_all(&coder).unwrap();
        fs::write(state.join("config.yaml"), "{}\n").unwrap();
        fs::write(coder.join("config.yaml"), "{}\n").unwrap();
        let names = |homes: Vec<(String, PathBuf)>| -> Vec<String> {
            homes.into_iter().map(|(name, _)| name).collect()
        };
        assert_eq!(
            names(enumerate_profile_homes(&state, "default", &state)),
            vec!["default", "coder"]
        );
        assert!(profile_gate_allows_served("coder", &coder));

        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            &state,
            "coder",
            "sandbox-plugin",
        )
        .unwrap();
        // Polled live by the enumerator, the existing-home filter and the served gate.
        assert_eq!(
            names(enumerate_profile_homes(&state, "default", &state)),
            vec!["default"]
        );
        assert!(
            existing_profile_homes(vec![
                ("default".to_owned(), state.clone()),
                ("coder".to_owned(), coder.clone()),
            ])
            .iter()
            .all(|(name, _)| name != "coder")
        );
        assert!(!profile_gate_allows_served("coder", &coder));
        // An unreadable marker folder fails closed for every profile.
        fs::remove_dir_all(state.join("profiles_run_elsewhere")).unwrap();
        fs::write(state.join("profiles_run_elsewhere"), "not a folder").unwrap();
        assert!(!profile_gate_allows_served("default", &state));
    }

    #[test]
    fn fresh_holder_requires_disk_sha_fresh_heartbeat_and_roster_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let coder = dir.path().join("profiles/coder");
        fs::create_dir_all(&coder).unwrap();
        let own_pid = std::process::id().wrapping_add(1);
        let record = serde_json::json!({
            "pid": std::process::id(),
            "hermes_home": dir.path().to_string_lossy(),
            "served_profiles": ["default", "coder"],
            "code_sha": "disk-sha",
            "last_heartbeat": 1000.0,
        });
        assert!(fresh_holder_covers(
            &record, "coder", &coder, "disk-sha", 1090.0, own_pid
        ));
        assert!(!fresh_holder_covers(
            &record, "coder", &coder, "disk-sha", 1121.0, own_pid
        ));
        assert!(!fresh_holder_covers(
            &record,
            "coder",
            &coder,
            "other-sha",
            1090.0,
            own_pid
        ));
        assert!(!fresh_holder_covers(
            &record,
            "coder",
            &coder,
            "disk-sha",
            1090.0,
            std::process::id()
        ));
        let mut other = record.clone();
        other["served_profiles"] = serde_json::json!(["default"]);
        assert!(!fresh_holder_covers(
            &other, "coder", &coder, "disk-sha", 1090.0, own_pid
        ));
        assert!(fresh_holder_covers(
            &record,
            "default",
            dir.path(),
            "disk-sha",
            1090.0,
            own_pid
        ));
    }

    #[test]
    fn stale_code_yield_labels_parse_persisted_error_shape() {
        let error = "CronTickYielded: Cron tick yielded to a fresh gateway process (stale code: booted on abcdefghij, disk is at 1234567890)";
        assert_eq!(
            stale_code_yield_labels(error),
            Some(("abcdefghij".to_owned(), "1234567890".to_owned()))
        );
        assert_eq!(stale_code_yield_labels("Cron tick failed: boom"), None);
        assert_eq!(stale_code_yield_labels("CronTickYielded: malformed"), None);
    }

    #[tokio::test]
    async fn stale_gate_hook_yields_only_matching_profile_with_markers() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("scope");
        let stale = dir.path().join("profiles/stale");
        let healthy = dir.path().join("profiles/healthy");
        for root in [&scope, &stale, &healthy] {
            fs::create_dir_all(root).unwrap();
        }
        let stale_tick = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(Vec::new())),
        });
        let healthy_tick = Arc::new(FakeTick {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(Vec::new())),
        });
        let homes: ProfileHomes = Arc::new({
            let scope = scope.clone();
            let stale = stale.clone();
            let healthy = healthy.clone();
            move || {
                vec![
                    ("default".to_owned(), scope.clone()),
                    ("stale".to_owned(), stale.clone()),
                    ("healthy".to_owned(), healthy.clone()),
                ]
            }
        });
        let tick_for: ProfileTickFactory = Arc::new({
            let stale = stale.clone();
            let healthy = healthy.clone();
            let stale_tick = stale_tick.clone();
            let healthy_tick = healthy_tick.clone();
            move |name, home| {
                if name == "stale" && home == stale.as_path() {
                    stale_tick.clone()
                } else if name == "healthy" && home == healthy.as_path() {
                    healthy_tick.clone()
                } else {
                    Arc::new(FakeTick {
                        calls: AtomicUsize::new(0),
                        result: Mutex::new(Ok(Vec::new())),
                    })
                }
            }
        });
        let stale_gate: StaleCodeGate = Arc::new(|name, _| {
            (name == "stale").then(|| ("bootrev".to_owned(), "diskrev".to_owned()))
        });
        let hooks = TickerHooks {
            drain_spawner: None,
            stale_code_gate: Some(stale_gate),
            housekeeping: None,
        };
        let shutdown = CancellationToken::new();
        let handle = spawn_profiles_with_hooks(
            scope,
            homes,
            Duration::from_secs(3600),
            shutdown.clone(),
            tick_for,
            Arc::new(|_, _| true),
            hooks,
        );
        for _ in 0..1000 {
            if healthy_tick.calls.load(Ordering::SeqCst) > 0 && ticker_last_error(&stale).is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(stale_tick.calls.load(Ordering::SeqCst), 0);
        assert_eq!(healthy_tick.calls.load(Ordering::SeqCst), 1);
        let error = ticker_last_error(&stale).unwrap();
        assert_eq!(
            stale_code_yield_labels(&error),
            Some(("bootrev".to_owned(), "diskrev".to_owned()))
        );
        assert!(ticker_heartbeat_age(&stale, now_epoch()).is_some());
        assert!(ticker_success_age(&stale, now_epoch()).is_none());
        let log = fs::read_to_string(stale.join("logs/agent.log")).unwrap();
        assert!(log.contains("Cron tick yielded"), "{log}");
        shutdown.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn detached_drain_spawner_hook_dispatches_and_falls_back_under_guards() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("cron")).unwrap();
        let fake = Arc::new(FakeDrainTick::new());
        let tick: Arc<dyn CronTick> = fake.clone();
        let shutdown = CancellationToken::new();
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let spawned_roots = spawned.clone();
        let spawner: DrainSpawner = Arc::new(move |home| {
            spawned_roots.lock().unwrap().push(home.to_path_buf());
            Ok(4242)
        });
        run_drain_dispatch(&root, &shutdown, &tick, Some(&spawner)).await;
        assert_eq!(
            spawned.lock().unwrap().as_slice(),
            std::slice::from_ref(&root)
        );
        assert_eq!(
            fake.drains.load(Ordering::SeqCst),
            0,
            "detached path skips inline drain"
        );
        let log = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(log.contains("drain spawned (pid 4242)"), "{log}");

        let failing: DrainSpawner = Arc::new(|_| Err("no executable".to_owned()));
        run_drain_dispatch(&root, &shutdown, &tick, Some(&failing)).await;
        assert_eq!(
            fake.drains.load(Ordering::SeqCst),
            1,
            "spawn failure drains inline"
        );
        let log = fs::read_to_string(root.join("logs/agent.log")).unwrap();
        assert!(
            log.contains("drain spawn failed: no executable; draining in-process"),
            "{log}"
        );

        fs::write(root.join("ESTOP"), "").unwrap();
        run_drain_dispatch(&root, &shutdown, &tick, Some(&spawner)).await;
        assert_eq!(fake.drains.load(Ordering::SeqCst), 1);
        assert_eq!(
            spawned.lock().unwrap().len(),
            1,
            "ESTOP must hold the drain spawn"
        );
        fs::remove_file(root.join("ESTOP")).unwrap();
        let lock = try_acquire_tick_lock(&root).unwrap();
        run_drain_dispatch(&root, &shutdown, &tick, Some(&spawner)).await;
        assert_eq!(
            spawned.lock().unwrap().len(),
            1,
            "a held profile lock must yield the drain spawn"
        );
        drop(lock);
    }
    #[test]
    fn housekeeping_cycle_runs_hook_isolates_panics_and_prunes_checkpoint_markers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("checkpoints")).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "checkpoints:\n  enabled: true\n  auto_prune: true\n  retention_days: 7\n  min_interval_hours: 24\n",
        )
        .unwrap();
        let lines = checkpoint_housekeeping("default", &root);
        assert!(lines.is_empty(), "{lines:?}");
        assert!(root.join("checkpoints/.last_prune").is_file());

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let hook: HousekeepingHook = Arc::new(move |name, home| {
            seen_clone
                .lock()
                .unwrap()
                .push((name.to_owned(), home.to_path_buf()));
            if name == "boom" {
                panic!("boom");
            }
            vec![format!("swept {name}")]
        });
        let other = tempfile::tempdir().unwrap();
        let homes = vec![
            ("default".to_owned(), root.clone()),
            ("boom".to_owned(), other.path().to_path_buf()),
        ];
        let results = run_housekeeping_cycle(Some(&hook), &homes);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].1, ["swept default"]);
        assert_eq!(results[1].1, ["housekeeping hook panicked"]);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(
            fs::read_to_string(other.path().join("logs/agent.log"))
                .unwrap_or_default()
                .contains("Housekeeping hook panicked")
        );
        assert!(run_housekeeping_cycle(None, &homes).is_empty());
    }
}
