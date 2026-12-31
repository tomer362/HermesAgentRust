//! Real-profile browser lifecycle: launch the user's real Chromium binary on the consented
//! snapshot copy, close the browser holding a profile, and export sign-in cookies for the
//! Desktop in-app browser.
//!
//! Mirrors upstream `browser/session_real_profile.py`,
//! `hermes_cli/browser_connect.py`'s `close_browser_holding_profile`,
//! `hermes_cli/browser_preview_signins.py` and `browser/real_profile_logins.py`'s
//! decryption-free cookie path. Everything is behind injectable seams: a
//! [`RealProfileRuntime`] (browser detection, executable resolution, lock probe, live-cookie
//! probe), a [`ProcessSpawner`] for the real binary, and a [`ProfileProcessSystem`] for the
//! profile-holder process table/signals. Tests stay deterministic with tempdirs, fake
//! processes/probes and loopback fake CDP servers.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hermes_config::browser::BrowserSettings;
use serde_json::{Value, json};

use crate::browser::cdp::CdpClient;
use crate::browser::holders::{ProcessProbe, SystemProcessProbe};
use crate::browser::launch::{
    ChromiumLaunchOptions, LaunchedBrowser, ProcessSpawner, SystemSpawner, launch_chromium,
    live_launch_record,
};
use crate::browser::real_profile::{
    REAL_PROFILE_EXTRA_FLAGS, RealProfileEnv, SNAPSHOT_DONE_MARKER, SnapshotOptions,
    UNSUPPORTED_CHANNEL, chromium_executable, cleanup_real_profile_snapshots, cookie_db_locked,
    detect_default_chromium, host_platform, real_profile_copy_dir, real_profile_data_dir,
    real_profile_key, resolve_source_profile, snapshot_error, snapshot_real_profile,
    unsupported_reason,
};

const CHROME_EPOCH_OFFSET_S: i64 = 11_644_473_600;
const MIN_SURVIVING_COOKIE_SHARE: f64 = 0.1;
const REAL_PROFILE_LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const COOKIE_READ_TIMEOUT: Duration = Duration::from_secs(20);
const LOCK_POLL_TIMEOUT: Duration = Duration::from_secs(15);

/// Fields Electron's `cookies.set` can carry; CDP-only fields (`size`, `priority`,
/// `sourcePort`, ...) have no partition-side equivalent.
pub const SIGNIN_COOKIE_FIELDS: [&str; 9] = [
    "name", "value", "domain", "path", "expires", "httpOnly", "secure", "session", "sameSite",
];

fn profile_home_key(profile: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    let canonical = std::fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hex: String = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("profile-{hex}")
}

/// Injectable runtime seams for the consented real-profile browser.
#[async_trait]
pub trait RealProfileRuntime: Send + Sync {
    /// `darwin`/`win32`/`linux`.
    fn platform(&self) -> &str;
    /// Stable per-Hermes-home key used for the shared real-profile browser record.
    fn home_key(&self) -> &str;
    /// Current wall clock for snapshot cookie expiry counting.
    fn now_unix(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0)
    }
    /// Canonical default Chromium key, [`UNSUPPORTED_CHANNEL`] for a pre-release channel, or
    /// `None` for a non-Chromium default.
    fn detect_default(&self) -> Option<String>;
    /// The user's live profile root (`user-data-dir`) for `browser`.
    fn source_root(&self, browser: &str) -> Option<PathBuf>;
    /// The user's REAL browser executable for `browser` (not the packaged Chromium).
    fn executable(&self, browser: &str) -> Option<PathBuf>;
    /// Whether the active source profile's cookie DB cannot be opened (locked).
    fn active_profile_locked(&self, active_profile_dir: &Path) -> bool;
    /// Cookie count reported by the launched browser over CDP (`Storage.getCookies`).
    async fn live_cookie_count(&self, cdp_url: &str) -> Option<usize>;
}

/// Production runtime backed by process environment and the real CDP cookie jar.
pub struct SystemRealProfileRuntime {
    env: RealProfileEnv,
    platform: &'static str,
    home_key: String,
    cookie_timeout: Duration,
}

impl SystemRealProfileRuntime {
    pub fn new(profile: &Path) -> Self {
        Self {
            env: RealProfileEnv::from_process_env(),
            platform: host_platform(),
            home_key: profile_home_key(profile),
            cookie_timeout: COOKIE_READ_TIMEOUT,
        }
    }

    pub fn with_env(
        profile: &Path,
        platform: &'static str,
        env: RealProfileEnv,
        cookie_timeout: Duration,
    ) -> Self {
        Self {
            env,
            platform,
            home_key: profile_home_key(profile),
            cookie_timeout,
        }
    }
}

#[async_trait]
impl RealProfileRuntime for SystemRealProfileRuntime {
    fn platform(&self) -> &str {
        self.platform
    }

    fn home_key(&self) -> &str {
        &self.home_key
    }

    fn detect_default(&self) -> Option<String> {
        detect_default_chromium(self.platform)
    }

    fn source_root(&self, browser: &str) -> Option<PathBuf> {
        real_profile_data_dir(browser, self.platform, &self.env)
    }

    fn executable(&self, browser: &str) -> Option<PathBuf> {
        chromium_executable(browser, self.platform, &self.env)
    }

    fn active_profile_locked(&self, active_profile_dir: &Path) -> bool {
        let source_profile = active_profile_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Default");
        let source_root = active_profile_dir.parent().unwrap_or(active_profile_dir);
        cookie_db_locked(source_root, source_profile)
    }

    async fn live_cookie_count(&self, cdp_url: &str) -> Option<usize> {
        fetch_live_cookie_count(cdp_url, self.cookie_timeout).await
    }
}

/// Read the launched browser's actual cookie count over CDP. `None` when the browser cannot
/// be asked (never treated as "zero" by the purge check).
pub async fn fetch_live_cookie_count(cdp_url: &str, timeout: Duration) -> Option<usize> {
    let client = CdpClient::connect(cdp_url, timeout).await.ok()?;
    let result = client
        .request("Storage.getCookies", json!({}), None, timeout, None)
        .await
        .ok()?;
    result
        .get("cookies")
        .and_then(Value::as_array)
        .map(Vec::len)
}

/// A ready real-profile browser session. `launched` is `Some` when this process owns the
/// browser (and must stop it when done) or `None` when attached to a surviving earlier launch.
pub struct RealProfileSession {
    pub cdp_url: String,
    pub browser: String,
    pub copy_dir: PathBuf,
    pub launched: Option<LaunchedBrowser>,
}

impl RealProfileSession {
    pub fn owned(&self) -> bool {
        self.launched.is_some()
    }

    /// Stop only this process's hold on the browser (idempotent; attached sessions are left
    /// running).
    pub fn terminate(&self) {
        if let Some(launched) = &self.launched {
            launched.stop();
        }
    }
}

/// Count unexpired persistent cookies in the snapshot's `Cookies` DB (session cookies with
/// expiry 0 are excluded). Returns 0 when the DB is absent, unreadable or has no cookies table.
pub fn count_snapshot_cookies(copy_dir: &Path, now_unix: f64) -> usize {
    let default = copy_dir.join("Default");
    let Some(db) = ["Network/Cookies", "Cookies"]
        .iter()
        .map(|relative| default.join(relative))
        .find(|path| path.is_file())
    else {
        return 0;
    };
    let Ok(connection) = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return 0;
    };
    let now = ((now_unix + CHROME_EPOCH_OFFSET_S as f64) * 1_000_000.0) as i64;
    connection
        .query_row(
            "SELECT count(*) FROM cookies WHERE expires_utc > ?1",
            [now],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .unwrap_or(0)
        .max(0) as usize
}

fn purged_copy_error(browser: &str, copy_dir: &Path, copied: usize, live: usize) -> String {
    let _ = std::fs::remove_file(copy_dir.join(SNAPSHOT_DONE_MARKER));
    format!(
        "browser.use_real_profile is on, but {browser} deleted the copied cookies when it started on the copy ({live} of {copied} left): it could not decrypt them, because the copy's encryption key differs from your own profile's (Chrome's app-bound cookie encryption on Windows does this). The copy would be signed out of every site. To browse signed in, start your browser with a debugging port and attach it with /browser connect, or turn the toggle off."
    )
}

/// `Ok(None)` when consent is off (snapshots cleaned up), `Ok(Some(session))` when a
/// real-profile browser is ready, or `Err(message)` when it cannot load.
pub async fn real_profile_cdp(
    profile: &Path,
    settings: &BrowserSettings,
) -> Result<Option<RealProfileSession>, String> {
    let runtime = SystemRealProfileRuntime::new(profile);
    let spawner = SystemSpawner;
    real_profile_cdp_with(profile, settings, &runtime, &spawner, &SystemProcessProbe).await
}

/// Launch (or attach to) the consented real-profile browser using an injectable runtime,
/// process spawner and liveness probe.
pub async fn real_profile_cdp_with(
    profile: &Path,
    settings: &BrowserSettings,
    runtime: &dyn RealProfileRuntime,
    spawner: &dyn ProcessSpawner,
    probe: &dyn ProcessProbe,
) -> Result<Option<RealProfileSession>, String> {
    if !settings.use_real_profile {
        let _ = cleanup_real_profile_snapshots(profile);
        return Ok(None);
    }
    if settings.engine.eq_ignore_ascii_case("lightpanda") {
        return Err(
            "browser.use_real_profile is on, but browser.engine is set to 'lightpanda', which cannot load a real Chromium profile. Set browser.engine to 'auto' to use real-profile browsing, or turn the toggle off."
                .to_owned(),
        );
    }
    let key = real_profile_key(runtime.home_key());
    let lock_path = profile
        .join("cache")
        .join("browser")
        .join("real-profile.lock");
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let _lock = hermes_config::file_lock::FileLock::acquire(&lock_path)
        .map_err(|error| format!("could not lock the real-profile launch: {error}"))?;

    if let Some(record) = live_launch_record(profile, &key, probe) {
        let copy_dir = PathBuf::from(&record.user_data_dir);
        let browser = copy_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        return Ok(Some(RealProfileSession {
            cdp_url: record.cdp_url,
            browser,
            copy_dir,
            launched: None,
        }));
    }

    let detected = runtime.detect_default();
    if let Some(reason) = unsupported_reason(detected.as_deref()) {
        return Err(reason);
    }
    let browser = detected
        .filter(|value| *value != UNSUPPORTED_CHANNEL)
        .ok_or_else(|| unsupported_reason(None).unwrap_or_default())?;
    let source_root = runtime.source_root(&browser).ok_or_else(|| {
        format!(
            "profile directory for '{browser}' was not found. Launch that browser at least once, or turn browser.use_real_profile off."
        )
    })?;
    let executable = runtime.executable(&browser).ok_or_else(|| {
        format!(
            "browser.use_real_profile is on, but the real browser binary for '{browser}' could not be found. Reinstall it or turn the toggle off."
        )
    })?;
    let copy_dir = real_profile_copy_dir(profile, &browser);
    let snapshot_options = SnapshotOptions {
        pin: (!settings.real_profile_pin.trim().is_empty())
            .then(|| settings.real_profile_pin.trim().to_owned()),
        autoclose: settings.real_profile_autoclose,
    };
    let locked = |active_profile_dir: &Path| runtime.active_profile_locked(active_profile_dir);
    let report = snapshot_real_profile(
        &source_root,
        &copy_dir,
        &browser,
        &snapshot_options,
        &locked,
    )
    .map_err(|error| snapshot_error(&error))?;
    let copied_cookies = count_snapshot_cookies(&report.copy_dir, runtime.now_unix());

    let mut options = ChromiumLaunchOptions::for_key(&key);
    options.executable = Some(executable);
    options.user_data_dir = Some(report.copy_dir.clone());
    options.ephemeral = false;
    options.headed = Some(false);
    options.timeout = REAL_PROFILE_LAUNCH_TIMEOUT;
    options.extra_args = REAL_PROFILE_EXTRA_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    options.sandbox_bypass = false;
    let launched = launch_chromium(profile, settings, &options, spawner)
        .await
        .map_err(|error| {
            format!("browser.use_real_profile is on, but the real-profile browser failed to start: {error}")
        })?;

    if copied_cookies > 0 {
        let live = runtime.live_cookie_count(&launched.cdp_url).await;
        if let Some(live) = live
            && (live as f64) < copied_cookies as f64 * MIN_SURVIVING_COOKIE_SHARE
        {
            let message = purged_copy_error(&browser, &report.copy_dir, copied_cookies, live);
            launched.stop();
            return Err(message);
        }
    }
    Ok(Some(RealProfileSession {
        cdp_url: launched.cdp_url.clone(),
        browser,
        copy_dir: report.copy_dir,
        launched: Some(launched),
    }))
}

// ── close-profile process tree ──────────────────────────────────────────────────────────────

/// One OS process entry used by the profile-holder matcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub cmdline: Vec<String>,
}

const BROWSER_BINARY_MARKERS: [&str; 7] = [
    "chrome",
    "chromium",
    "brave",
    "msedge",
    "microsoft edge",
    "google chrome",
    "chrome_crashpad",
];

fn looks_like_browser_entry(entry: &ProcessEntry) -> bool {
    let name = entry.name.to_ascii_lowercase();
    let argv0 = entry
        .cmdline
        .first()
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    BROWSER_BINARY_MARKERS
        .iter()
        .any(|marker| name.contains(marker) || argv0.contains(marker))
}

fn normalize_profile_path(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Whether `entry` is a Chromium-family browser process whose command line names `src` as its
/// exact `--user-data-dir` (normalized path/substring), never an unrelated same-PID process.
fn contains_path_boundary(haystack: &str, target: &str) -> bool {
    let mut offset = 0usize;
    while let Some(index) = haystack[offset..].find(target) {
        let start = offset + index;
        let end = start + target.len();
        let after = haystack[end..].chars().next();
        if after.is_none_or(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | ';' | ',')) {
            return true;
        }
        offset = end;
    }
    false
}

/// Whether `entry` is a Chromium-family browser process whose command line names `src` as its
/// exact `--user-data-dir` (normalized path with a boundary), never an unrelated same-PID
/// process or a directory sharing only a prefix.
pub fn process_holds_profile(entry: &ProcessEntry, src: &Path) -> bool {
    if !looks_like_browser_entry(entry) {
        return false;
    }
    let target = normalize_profile_path(&src.to_string_lossy());
    if target.is_empty() {
        return false;
    }
    let joined = normalize_profile_path(&entry.cmdline.join(" "));
    contains_path_boundary(&joined, &target)
}

/// PIDs of browser processes holding `src`.
pub fn processes_holding_profile(entries: &[ProcessEntry], src: &Path) -> Vec<u32> {
    entries
        .iter()
        .filter(|entry| process_holds_profile(entry, src))
        .map(|entry| entry.pid)
        .collect()
}

/// Expand root PIDs to include all descendants found in the process table (unique, sorted).
pub fn process_tree_pids(entries: &[ProcessEntry], roots: &[u32]) -> Vec<u32> {
    let mut seen: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = roots.iter().copied().collect();
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        for entry in entries {
            if entry.parent_pid == Some(pid) {
                queue.push_back(entry.pid);
            }
        }
    }
    let mut pids: Vec<u32> = seen.into_iter().collect();
    pids.sort_unstable();
    pids
}

/// Inject able process table/signalling/waits for `close-profile`.
pub trait ProfileProcessSystem: Send + Sync {
    fn list_processes(&self) -> Vec<ProcessEntry>;
    fn terminate(&self, pid: u32) -> Result<(), String>;
    fn kill(&self, pid: u32) -> Result<(), String>;
    /// Wait up to `timeout` for `pids` to exit; returns the ones still alive.
    fn wait_exit(&self, pids: &[u32], timeout: Duration) -> Vec<u32>;
    /// Wait up to `timeout` for `locked(src)` to become false.
    fn wait_lock_released(
        &self,
        src: &Path,
        timeout: Duration,
        locked: &dyn Fn(&Path) -> bool,
    ) -> bool;
}

/// Terminate the browser process tree holding `src` and wait for the profile lock to release.
/// CONSENTED, DESTRUCTIVE: callers run this only after the user agrees to close their browser.
pub fn close_browser_holding_profile_with(
    src: &Path,
    timeout: Duration,
    system: &dyn ProfileProcessSystem,
    locked: &dyn Fn(&Path) -> bool,
) -> Result<String, String> {
    let entries = system.list_processes();
    let roots = processes_holding_profile(&entries, src);
    if roots.is_empty() {
        return Err("no matching browser process found holding the profile.".to_owned());
    }
    let targets = process_tree_pids(&entries, &roots);
    for &pid in &targets {
        let _ = system.terminate(pid);
    }
    let alive = system.wait_exit(&targets, timeout.min(Duration::from_secs(8)));
    for &pid in &alive {
        let _ = system.kill(pid);
    }
    let _ = system.wait_exit(&alive, Duration::from_secs(3));
    if system.wait_lock_released(src, timeout, locked) {
        Ok("closed the browser and the profile lock released.".to_owned())
    } else {
        Err(
            "closed the browser processes but the profile is still locked — another instance may have relaunched (background/tray mode)."
                .to_owned(),
        )
    }
}

/// Default `close-profile` path: system process table + `kill`/`taskkill` + the configured
/// real-profile pin for the active lock probe.
pub fn close_browser_holding_profile(
    src: &Path,
    timeout: Duration,
    pin: Option<&str>,
) -> Result<String, String> {
    let locked = |root: &Path| {
        let source_profile =
            resolve_source_profile(root, pin).unwrap_or_else(|_| "Default".to_owned());
        cookie_db_locked(root, &source_profile)
    };
    close_browser_holding_profile_with(src, timeout, &SystemProfileProcessSystem, &locked)
}

/// Default timeout used by `close-profile`.
pub fn close_profile_timeout() -> Duration {
    LOCK_POLL_TIMEOUT
}

/// Parse `ps -axo pid=,ppid=,args=` output into process entries (command line preserved raw
/// beyond the numeric pid/ppid so paths containing spaces still match).
pub fn parse_ps_output(text: &str) -> Vec<ProcessEntry> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((pid_text, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_text.parse::<u32>() else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((ppid_text, command)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(ppid) = ppid_text.parse::<u32>() else {
            continue;
        };
        let command = command.trim();
        if command.is_empty() {
            continue;
        }
        let argv0 = command.split_whitespace().next().unwrap_or(command);
        let name = Path::new(argv0)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(argv0)
            .to_ascii_lowercase();
        entries.push(ProcessEntry {
            pid,
            parent_pid: (ppid > 0).then_some(ppid),
            name,
            cmdline: vec![command.to_owned()],
        });
    }
    entries
}

/// Production process table and signaler. Unix uses `ps`/`kill`; Windows uses
/// PowerShell `Get-CimInstance` + `taskkill`; other targets report no processes (fail closed).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProfileProcessSystem;

impl SystemProfileProcessSystem {
    pub fn new() -> Self {
        Self
    }
}

impl ProfileProcessSystem for SystemProfileProcessSystem {
    fn list_processes(&self) -> Vec<ProcessEntry> {
        #[cfg(unix)]
        {
            use std::process::Command;
            let output = Command::new("ps")
                .args(["-axo", "pid=,ppid=,args="])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output();
            match output {
                Ok(output) if output.status.success() => {
                    parse_ps_output(&String::from_utf8_lossy(&output.stdout))
                }
                _ => Vec::new(),
            }
        }
        #[cfg(windows)]
        {
            use std::process::Command;
            let script = "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CommandLine | ConvertTo-Json -Compress";
            let output = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output();
            let Ok(output) = output else {
                return Vec::new();
            };
            if !output.status.success() {
                return Vec::new();
            }
            let Ok(value) = serde_json::from_slice::<Value>(&output.stdout) else {
                return Vec::new();
            };
            let items = match value {
                Value::Array(items) => items,
                Value::Object(_) => vec![value],
                _ => Vec::new(),
            };
            let mut entries = Vec::new();
            for item in items {
                let Some(pid) = item.get("ProcessId").and_then(Value::as_u64) else {
                    continue;
                };
                let ppid = item
                    .get("ParentProcessId")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let name = item
                    .get("Name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let cmdline: Vec<String> = item
                    .get("CommandLine")
                    .and_then(Value::as_str)
                    .map(|text| text.split_whitespace().map(str::to_owned).collect())
                    .unwrap_or_default();
                entries.push(ProcessEntry {
                    pid: pid as u32,
                    parent_pid: (ppid > 0).then_some(ppid as u32),
                    name,
                    cmdline,
                });
            }
            entries
        }
        #[cfg(not(any(unix, windows)))]
        {
            Vec::new()
        }
    }

    fn terminate(&self, pid: u32) -> Result<(), String> {
        signal_process(pid, false)
    }

    fn kill(&self, pid: u32) -> Result<(), String> {
        signal_process(pid, true)
    }

    fn wait_exit(&self, pids: &[u32], timeout: Duration) -> Vec<u32> {
        if pids.is_empty() {
            return Vec::new();
        }
        let probe = SystemProcessProbe;
        let deadline = Instant::now() + timeout;
        loop {
            let alive: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|pid| probe.is_alive(*pid))
                .collect();
            if alive.is_empty() || Instant::now() >= deadline {
                return alive;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_lock_released(
        &self,
        src: &Path,
        timeout: Duration,
        locked: &dyn Fn(&Path) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !locked(src) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn signal_process(pid: u32, force: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};
        let program = if Path::new("/bin/kill").exists() {
            "/bin/kill"
        } else {
            "kill"
        };
        let signal = if force { "-KILL" } else { "-TERM" };
        let status = Command::new(program)
            .args([signal, &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| format!("could not signal process {pid}: {error}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "could not signal process {pid}: {program} exited with {status}"
            ))
        }
    }
    #[cfg(windows)]
    {
        use std::process::{Command, Stdio};
        let mut args = vec!["/PID".to_owned(), pid.to_string()];
        if force {
            args.push("/F".to_owned());
        }
        let status = Command::new("taskkill")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| format!("could not signal process {pid}: {error}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "could not signal process {pid}: taskkill exited with {status}"
            ))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, force);
        Err("process signalling is not supported on this platform".to_owned())
    }
}

// ── export-signins ──────────────────────────────────────────────────────────────────────────

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Keep only the fields Electron's partition can carry. Partitioned (CHIPS) cookies are
/// skipped: set unpartitioned they would be sent in every top-level context, a wider scope
/// than the site gave them.
pub fn portable_signing_cookie(cookie: &Value) -> Option<Value> {
    let object = cookie.as_object()?;
    if object.get("partitionKey").is_some_and(json_truthy) {
        return None;
    }
    let name = object.get("name").and_then(Value::as_str).unwrap_or("");
    let domain = object.get("domain").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() || domain.is_empty() {
        return None;
    }
    let mut portable = serde_json::Map::new();
    for field in SIGNIN_COOKIE_FIELDS {
        if let Some(value) = object.get(field) {
            portable.insert(field.to_owned(), value.clone());
        }
    }
    Some(Value::Object(portable))
}

/// Read every cookie from the real-profile browser over CDP (`Storage.getCookies`).
pub async fn read_browser_cookies(cdp_url: &str, timeout: Duration) -> Result<Vec<Value>, String> {
    let client = CdpClient::connect(cdp_url, timeout)
        .await
        .map_err(|error| format!("could not connect to the real-profile browser: {error}"))?;
    let result = client
        .request("Storage.getCookies", json!({}), None, timeout, None)
        .await
        .map_err(|error| format!("Storage.getCookies failed: {error}"))?;
    Ok(result
        .get("cookies")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Export the real-profile browser's cookies for Desktop's pipe. Consent is re-checked per
/// call; the launched browser is terminated before returning (attached browsers are left
/// running).
pub async fn export_signins_for_profile(profile: &Path) -> Value {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = BrowserSettings::parse(&source).unwrap_or_default();
    let runtime = SystemRealProfileRuntime::new(profile);
    let spawner = SystemSpawner;
    export_signins_with(profile, &settings, &runtime, &spawner, &SystemProcessProbe).await
}

/// Injectable export-signins seam returning the upstream JSON envelope:
/// `{"status":"disabled"}`, `{"status":"error","error":...}` or
/// `{"status":"ok","cookies":[...],"skipped":n}`.
pub async fn export_signins_with(
    profile: &Path,
    settings: &BrowserSettings,
    runtime: &dyn RealProfileRuntime,
    spawner: &dyn ProcessSpawner,
    probe: &dyn ProcessProbe,
) -> Value {
    let session = match real_profile_cdp_with(profile, settings, runtime, spawner, probe).await {
        Ok(Some(session)) => session,
        Ok(None) => return json!({"status": "disabled"}),
        Err(error) => return json!({"status": "error", "error": error}),
    };
    let raw = read_browser_cookies(&session.cdp_url, COOKIE_READ_TIMEOUT).await;
    session.terminate();
    match raw {
        Ok(raw) => {
            let cookies: Vec<Value> = raw.iter().filter_map(portable_signing_cookie).collect();
            let skipped = raw.len().saturating_sub(cookies.len());
            json!({"status": "ok", "cookies": cookies, "skipped": skipped})
        }
        Err(error) => {
            let message = crate::redact::redact_sensitive_text(
                &format!("could not read cookies from the real-profile browser: {error}"),
                true,
            );
            json!({"status": "error", "error": message})
        }
    }
}

/// Compact JSON line for `hermes browser export-signins --json` (the only supported output).
pub fn render_export_signins(result: &Value) -> String {
    serde_json::to_string(result).unwrap_or_else(|_| "{\"status\":\"error\"}".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::browser::cdp;
    use crate::browser::holders::ProcessProbe;
    use crate::browser::launch::{
        FakeProcess, FakeSpawner, SpawnRequest, SpawnedProcess, list_launch_records,
    };

    fn fake_executable(path: &Path) {
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn fixture_source(root: &Path, expiries: &[i64]) {
        std::fs::create_dir_all(root.join("Default/Network")).unwrap();
        std::fs::write(
            root.join("Local State"),
            r#"{"profile":{"last_used":"Default"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("Default/Preferences"), "{}").unwrap();
        let connection = rusqlite::Connection::open(root.join("Default/Network/Cookies")).unwrap();
        connection
            .execute_batch("CREATE TABLE cookies (host_key TEXT, name TEXT, expires_utc INTEGER)")
            .unwrap();
        for expiry in expiries {
            connection
                .execute(
                    "INSERT INTO cookies VALUES ('example.test', 'sid', ?1)",
                    [expiry],
                )
                .unwrap();
        }
    }

    fn future_expiry(now_unix: f64) -> i64 {
        ((now_unix + CHROME_EPOCH_OFFSET_S as f64 + 3600.0) * 1_000_000.0) as i64
    }

    struct FakeRuntime {
        platform: String,
        home_key: String,
        detect: Option<String>,
        source_root: Option<PathBuf>,
        executable: Option<PathBuf>,
        locked: bool,
        now: f64,
        live_cookies: Option<usize>,
        detect_calls: AtomicUsize,
        live_calls: AtomicUsize,
        cookie_urls: Mutex<Vec<String>>,
    }

    impl FakeRuntime {
        fn new(source_root: PathBuf, executable: PathBuf) -> Self {
            Self {
                platform: "linux".to_owned(),
                home_key: "test-home".to_owned(),
                detect: Some("chrome".to_owned()),
                source_root: Some(source_root),
                executable: Some(executable),
                locked: false,
                now: 1_700_000_000.0,
                live_cookies: Some(10),
                detect_calls: AtomicUsize::new(0),
                live_calls: AtomicUsize::new(0),
                cookie_urls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl RealProfileRuntime for FakeRuntime {
        fn platform(&self) -> &str {
            &self.platform
        }

        fn home_key(&self) -> &str {
            &self.home_key
        }

        fn now_unix(&self) -> f64 {
            self.now
        }

        fn detect_default(&self) -> Option<String> {
            self.detect_calls.fetch_add(1, Ordering::SeqCst);
            self.detect.clone()
        }

        fn source_root(&self, _browser: &str) -> Option<PathBuf> {
            self.source_root.clone()
        }

        fn executable(&self, _browser: &str) -> Option<PathBuf> {
            self.executable.clone()
        }

        fn active_profile_locked(&self, _active_profile_dir: &Path) -> bool {
            self.locked
        }

        async fn live_cookie_count(&self, cdp_url: &str) -> Option<usize> {
            self.live_calls.fetch_add(1, Ordering::SeqCst);
            self.cookie_urls.lock().unwrap().push(cdp_url.to_owned());
            self.live_cookies
        }
    }

    struct KnownProbe {
        pid: u32,
        start: Option<u64>,
    }

    impl ProcessProbe for KnownProbe {
        fn is_alive(&self, pid: u32) -> bool {
            pid == self.pid
        }

        fn start_time(&self, pid: u32) -> Option<u64> {
            (pid == self.pid).then_some(self.start).flatten()
        }
    }

    fn launch_spawner(process: Arc<FakeProcess>) -> FakeSpawner {
        FakeSpawner::new(move |request: &SpawnRequest| {
            let user_data_dir = request
                .argv
                .iter()
                .find_map(|arg| arg.strip_prefix("--user-data-dir="))
                .map(PathBuf::from)
                .ok_or_else(|| "missing --user-data-dir".to_owned())?;
            std::fs::write(
                user_data_dir.join("DevToolsActivePort"),
                "9311\n/devtools/browser/browser-id\n",
            )
            .map_err(|error| error.to_string())?;
            Ok(process.clone() as Arc<dyn SpawnedProcess>)
        })
    }

    fn settings() -> BrowserSettings {
        BrowserSettings {
            use_real_profile: true,
            ..BrowserSettings::default()
        }
    }

    #[tokio::test]
    async fn real_profile_launch_uses_real_binary_on_copy_and_verifies_cookie_survival() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        fixture_source(&source, &[future_expiry(1_700_000_000.0)]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable.clone());
        runtime.live_cookies = Some(1);
        let process = Arc::new(FakeProcess::new(4242));
        let spawner = launch_spawner(Arc::clone(&process));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let session = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .unwrap()
            .unwrap();
        assert!(session.owned());
        assert_eq!(session.browser, "chrome");
        assert_eq!(
            session.cdp_url,
            "ws://127.0.0.1:9311/devtools/browser/browser-id"
        );
        assert_eq!(session.copy_dir, real_profile_copy_dir(&profile, "chrome"));
        assert!(session.copy_dir.join("Default/Network/Cookies").is_file());
        assert!(session.copy_dir.join(SNAPSHOT_DONE_MARKER).is_file());
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.live_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *runtime.cookie_urls.lock().unwrap(),
            vec![session.cdp_url.clone()]
        );
        let requests = spawner.requests();
        assert_eq!(requests.len(), 1);
        let argv = &requests[0].argv;
        assert_eq!(argv[0], executable.to_string_lossy());
        assert!(argv.contains(&format!("--user-data-dir={}", session.copy_dir.display())));
        assert!(argv.contains(&"--headless=new".to_owned()));
        assert!(!argv.contains(&"--password-store=basic".to_owned()));
        assert!(!argv.contains(&"--use-mock-keychain".to_owned()));
        assert!(!argv.contains(&"--no-sandbox".to_owned()));
        assert!(!argv.contains(&"--disable-dev-shm-usage".to_owned()));
        let features: Vec<&String> = argv
            .iter()
            .filter(|arg| arg.starts_with("--disable-features="))
            .collect();
        assert_eq!(features.len(), 1);
        assert!(features[0].contains("Translate"));
        assert!(features[0].contains("KeychainKeyProviderUserDataDirProtection"));
        assert_eq!(list_launch_records(&profile).len(), 1);
        session.terminate();
        assert!(process.was_terminated());
        assert!(list_launch_records(&profile).is_empty());
    }

    #[tokio::test]
    async fn purged_copy_fails_closed_and_drops_snapshot_marker() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        let expiry = future_expiry(1_700_000_000.0);
        fixture_source(&source, &[expiry; 20]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable);
        runtime.live_cookies = Some(0);
        let process = Arc::new(FakeProcess::new(4343));
        let spawner = launch_spawner(Arc::clone(&process));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let error = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .err()
            .unwrap();
        assert!(error.contains("deleted the copied cookies"), "{error}");
        assert!(error.contains("0 of 20 left"), "{error}");
        assert!(process.was_terminated());
        let copy_dir = real_profile_copy_dir(&profile, "chrome");
        assert!(!copy_dir.join(SNAPSHOT_DONE_MARKER).exists());
        assert!(list_launch_records(&profile).is_empty());
    }

    #[tokio::test]
    async fn snapshot_without_persistent_cookies_skips_live_jar_probe() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        fixture_source(&source, &[0, 1]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable);
        runtime.live_cookies = Some(0);
        let process = Arc::new(FakeProcess::new(4444));
        let spawner = launch_spawner(Arc::clone(&process));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let session = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runtime.live_calls.load(Ordering::SeqCst), 0);
        assert!(session.owned());
        session.terminate();
    }

    #[tokio::test]
    async fn attaches_to_live_launch_record_without_snapshot_or_spawn() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let key = real_profile_key("test-home");
        let records = profile.join("cache/browser/chromium-records");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(
            records.join("record.json"),
            json!({
                "key": key,
                "engine": "chromium",
                "pid": 555,
                "start_time": 77,
                "cdp_url": "ws://127.0.0.1:9251/devtools/browser/rp",
                "http_url": "http://127.0.0.1:9251",
                "user_data_dir": temp.path().join("browser-profile/chrome").display().to_string(),
                "log_path": "/tmp/log",
                "owned": true
            })
            .to_string(),
        )
        .unwrap();
        let mut runtime = FakeRuntime::new(PathBuf::new(), PathBuf::new());
        runtime.detect = None;
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 555,
            start: Some(77),
        };
        let session = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .unwrap()
            .unwrap();
        assert!(!session.owned());
        assert_eq!(session.cdp_url, "ws://127.0.0.1:9251/devtools/browser/rp");
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 0);
        assert!(spawner.requests().is_empty());
        session.terminate();
        assert_eq!(list_launch_records(&profile).len(), 1);
    }

    #[tokio::test]
    async fn stale_recycled_launch_record_falls_through_to_detection() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let key = real_profile_key("test-home");
        let records = profile.join("cache/browser/chromium-records");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(
            records.join("record.json"),
            json!({
                "key": key,
                "engine": "chromium",
                "pid": 555,
                "start_time": 77,
                "cdp_url": "ws://127.0.0.1:9251/devtools/browser/rp",
                "http_url": "http://127.0.0.1:9251",
                "user_data_dir": "/tmp/copy",
                "log_path": "/tmp/log",
                "owned": true
            })
            .to_string(),
        )
        .unwrap();
        let mut runtime = FakeRuntime::new(PathBuf::new(), PathBuf::new());
        runtime.detect = None;
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 555,
            start: Some(999),
        };
        let error = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .err()
            .unwrap();
        assert!(error.contains("not a supported Chromium"), "{error}");
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 1);
        assert!(spawner.requests().is_empty());
    }

    #[tokio::test]
    async fn consent_off_cleans_snapshot_store_and_never_detects_or_spawns() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let copy = profile.join("browser-profile/chrome/Default");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("Cookies"), b"secret").unwrap();
        let runtime = FakeRuntime::new(PathBuf::new(), PathBuf::new());
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let result = real_profile_cdp_with(
            &profile,
            &BrowserSettings::default(),
            &runtime,
            &spawner,
            &probe,
        )
        .await
        .unwrap();
        assert!(result.is_none());
        assert!(!profile.join("browser-profile").exists());
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 0);
        assert!(spawner.requests().is_empty());
    }

    #[tokio::test]
    async fn engine_conflict_and_unsupported_channel_fail_closed_before_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let mut runtime = FakeRuntime::new(PathBuf::new(), PathBuf::new());
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let lightpanda = BrowserSettings {
            use_real_profile: true,
            engine: "lightpanda".to_owned(),
            ..BrowserSettings::default()
        };
        let error = real_profile_cdp_with(&profile, &lightpanda, &runtime, &spawner, &probe)
            .await
            .err()
            .unwrap();
        assert!(error.contains("lightpanda") && error.contains("browser.engine"));
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 0);

        runtime.detect = Some(UNSUPPORTED_CHANNEL.to_owned());
        let error = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .err()
            .unwrap();
        assert!(error.contains("pre-release"), "{error}");
        assert_eq!(runtime.detect_calls.load(Ordering::SeqCst), 1);
        assert!(spawner.requests().is_empty());
    }

    #[tokio::test]
    async fn locked_live_profile_returns_close_profile_hint_without_spawning() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        fixture_source(&source, &[future_expiry(1_700_000_000.0)]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable);
        runtime.locked = true;
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let error = real_profile_cdp_with(&profile, &settings(), &runtime, &spawner, &probe)
            .await
            .err()
            .unwrap();
        assert!(error.contains("hermes browser close-profile"), "{error}");
        assert!(spawner.requests().is_empty());
    }

    #[test]
    fn snapshot_cookie_count_uses_persistent_chrome_epoch_rows() {
        let temp = tempfile::tempdir().unwrap();
        let copy = temp.path().join("copy");
        let now = 1_700_000_000.0;
        fixture_source(&copy, &[future_expiry(now), 0, 1]);
        assert_eq!(count_snapshot_cookies(&copy, now), 1);
        assert_eq!(count_snapshot_cookies(&temp.path().join("missing"), now), 0);
    }

    struct FakeProcessSystem {
        entries: Vec<ProcessEntry>,
        alive: Mutex<HashSet<u32>>,
        terminated: Mutex<Vec<u32>>,
        killed: Mutex<Vec<u32>>,
        stubborn: Vec<u32>,
        root_pid: u32,
        locked: Arc<AtomicBool>,
    }

    impl FakeProcessSystem {
        fn new(
            entries: Vec<ProcessEntry>,
            stubborn: &[u32],
            root_pid: u32,
            locked: Arc<AtomicBool>,
        ) -> Self {
            let alive = entries.iter().map(|entry| entry.pid).collect();
            Self {
                entries,
                alive: Mutex::new(alive),
                terminated: Mutex::new(Vec::new()),
                killed: Mutex::new(Vec::new()),
                stubborn: stubborn.to_vec(),
                root_pid,
                locked,
            }
        }
    }

    impl ProfileProcessSystem for FakeProcessSystem {
        fn list_processes(&self) -> Vec<ProcessEntry> {
            self.entries.clone()
        }

        fn terminate(&self, pid: u32) -> Result<(), String> {
            self.terminated.lock().unwrap().push(pid);
            if pid == self.root_pid {
                self.locked.store(false, Ordering::SeqCst);
            }
            if !self.stubborn.contains(&pid) {
                self.alive.lock().unwrap().remove(&pid);
            }
            Ok(())
        }

        fn kill(&self, pid: u32) -> Result<(), String> {
            self.killed.lock().unwrap().push(pid);
            self.alive.lock().unwrap().remove(&pid);
            Ok(())
        }

        fn wait_exit(&self, pids: &[u32], _timeout: Duration) -> Vec<u32> {
            let alive = self.alive.lock().unwrap();
            let mut remaining: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|pid| alive.contains(pid))
                .collect();
            remaining.sort_unstable();
            remaining
        }

        fn wait_lock_released(
            &self,
            src: &Path,
            _timeout: Duration,
            locked: &dyn Fn(&Path) -> bool,
        ) -> bool {
            !locked(src)
        }
    }

    fn entry(pid: u32, parent: Option<u32>, name: &str, argv: &[&str]) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid: parent,
            name: name.to_owned(),
            cmdline: argv.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn profile_holder_matcher_binds_browser_binary_and_exact_user_data_dir() {
        let ud = Path::new("/tmp/ud");
        let entries = vec![
            entry(
                100,
                Some(1),
                "chrome.exe",
                &["chrome.exe", "--user-data-dir=/tmp/ud"],
            ),
            entry(
                101,
                Some(1),
                "chrome.exe",
                &["chrome.exe", "--user-data-dir=/tmp/ud-other"],
            ),
            entry(
                102,
                Some(1),
                "python.exe",
                &["python.exe", "--user-data-dir=/tmp/ud"],
            ),
            entry(
                103,
                Some(1),
                "Brave Browser",
                &[
                    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                    "--user-data-dir=/tmp/ud",
                ],
            ),
        ];
        let roots = processes_holding_profile(&entries, ud);
        assert_eq!(roots, vec![100, 103]);
        let ud_other = Path::new("/tmp/ud-other");
        assert_eq!(processes_holding_profile(&entries, ud_other), vec![101]);
    }

    #[test]
    fn parse_ps_preserves_command_lines_with_spaces() {
        let entries = parse_ps_output(
            "  100     1 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/tmp/ud\n\
             101   100 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --type=renderer\n\
             bad line\n",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].pid, 100);
        assert_eq!(entries[0].parent_pid, Some(1));
        assert_eq!(entries[1].parent_pid, Some(100));
        assert_eq!(
            processes_holding_profile(&entries, Path::new("/tmp/ud")),
            vec![100]
        );
    }

    #[test]
    fn close_profile_kills_tree_with_kill_fallback_and_waits_for_lock_release() {
        let root = 100;
        let locked = Arc::new(AtomicBool::new(true));
        let entries = vec![
            entry(
                100,
                Some(1),
                "chrome",
                &["chrome", "--user-data-dir=/tmp/ud"],
            ),
            entry(101, Some(100), "chrome", &["chrome", "--type=renderer"]),
            entry(102, Some(101), "chrome", &["chrome", "--type=gpu"]),
            entry(
                200,
                Some(1),
                "python",
                &["python", "--user-data-dir=/tmp/ud"],
            ),
        ];
        let system = FakeProcessSystem::new(entries, &[101], root, Arc::clone(&locked));
        let message = close_browser_holding_profile_with(
            Path::new("/tmp/ud"),
            Duration::from_secs(1),
            &system,
            &|_| locked.load(Ordering::SeqCst),
        )
        .unwrap();
        assert!(message.contains("profile lock released"), "{message}");
        let terminated = system.terminated.lock().unwrap().clone();
        assert_eq!(terminated, vec![100, 101, 102]);
        assert_eq!(*system.killed.lock().unwrap(), vec![101]);
        assert!(!terminated.contains(&200));
    }

    #[test]
    fn close_profile_reports_missing_holder_and_lingering_lock() {
        let locked = Arc::new(AtomicBool::new(true));
        let empty = FakeProcessSystem::new(
            vec![entry(
                200,
                Some(1),
                "python",
                &["python", "--user-data-dir=/tmp/ud"],
            )],
            &[],
            0,
            Arc::clone(&locked),
        );
        let error = close_browser_holding_profile_with(
            Path::new("/tmp/ud"),
            Duration::from_secs(1),
            &empty,
            &|_| locked.load(Ordering::SeqCst),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "no matching browser process found holding the profile."
        );
        let system = FakeProcessSystem::new(
            vec![entry(
                100,
                Some(1),
                "chrome",
                &["chrome", "--user-data-dir=/tmp/ud"],
            )],
            &[],
            0,
            Arc::clone(&locked),
        );
        let error = close_browser_holding_profile_with(
            Path::new("/tmp/ud"),
            Duration::from_secs(1),
            &system,
            &|_| locked.load(Ordering::SeqCst),
        )
        .unwrap_err();
        assert!(error.contains("still locked"), "{error}");
    }

    #[test]
    fn portable_cookies_drop_partitioned_and_unknown_fields() {
        let raw = json!([
            {
                "name": "sid",
                "value": "s3cret",
                "domain": "app.test",
                "path": "/",
                "httpOnly": true,
                "secure": true,
                "session": false,
                "expires": 2e9,
                "sameSite": "Lax",
                "size": 9,
                "priority": "Medium"
            },
            {
                "name": "chips",
                "value": "x",
                "domain": "embed.test",
                "path": "/",
                "partitionKey": {"topLevelSite": "https://top.test"}
            },
            {"value": "no-name", "domain": "app.test"}
        ]);
        let portable = portable_signing_cookie(&raw[0]).unwrap();
        let object = portable.as_object().unwrap();
        assert_eq!(object["name"], json!("sid"));
        assert_eq!(object["value"], json!("s3cret"));
        assert_eq!(object["sameSite"], json!("Lax"));
        assert!(!object.contains_key("size"));
        assert!(!object.contains_key("priority"));
        assert!(portable_signing_cookie(&raw[1]).is_none());
        assert!(portable_signing_cookie(&raw[2]).is_none());
    }

    type Handler = Arc<dyn Fn(&Value) -> (Value, Vec<Value>) + Send + Sync>;

    async fn spawn_cdp(handler: Handler) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") {
                        if stream.read_exact(&mut byte).await.is_err() {
                            return;
                        }
                        request.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&request);
                    let Some(key) = text.lines().find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| value.trim().to_owned())
                        })
                    }) else {
                        return;
                    };
                    let response = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                        cdp::accept_key(&key)
                    );
                    if stream.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Ok(Some(frame)) = cdp::read_frame(&mut stream).await {
                        if frame.opcode == 0x8 {
                            break;
                        }
                        if frame.opcode != 0x1 {
                            continue;
                        }
                        let Ok(message) = serde_json::from_slice::<Value>(&frame.payload) else {
                            continue;
                        };
                        let id = message.get("id").cloned().unwrap_or(Value::Null);
                        let (mut reply, events) = handler(&message);
                        reply["id"] = id;
                        for event in events {
                            let _ = stream
                                .write_all(&cdp::encode_frame(
                                    0x1,
                                    event.to_string().as_bytes(),
                                    false,
                                ))
                                .await;
                        }
                        let _ = stream
                            .write_all(&cdp::encode_frame(0x1, reply.to_string().as_bytes(), false))
                            .await;
                    }
                });
            }
        });
        (format!("ws://{address}/devtools/browser/test"), task)
    }

    fn spawner_for_endpoint(endpoint: &str, process: Arc<FakeProcess>) -> FakeSpawner {
        let after_ws = endpoint.trim_start_matches("ws://");
        let (authority, path) = after_ws.split_once("/devtools/").unwrap();
        let port = authority.rsplit_once(':').unwrap().1.to_owned();
        let devtools_path = format!("/devtools/{path}");
        FakeSpawner::new(move |request: &SpawnRequest| {
            let user_data_dir = request
                .argv
                .iter()
                .find_map(|arg| arg.strip_prefix("--user-data-dir="))
                .map(PathBuf::from)
                .ok_or_else(|| "missing --user-data-dir".to_owned())?;
            std::fs::write(
                user_data_dir.join("DevToolsActivePort"),
                format!("{port}\n{devtools_path}\n"),
            )
            .map_err(|error| error.to_string())?;
            Ok(process.clone() as Arc<dyn SpawnedProcess>)
        })
    }

    #[tokio::test]
    async fn export_signins_reads_cookies_over_cdp_and_skips_partitioned() {
        let endpoint = spawn_cdp(Arc::new(|message| {
            let method = message["method"].as_str().unwrap_or("");
            if method == "Storage.getCookies" {
                return (
                    json!({"result": {"cookies": [
                        {
                            "name": "sid",
                            "value": "s3cret",
                            "domain": "app.test",
                            "path": "/",
                            "httpOnly": true,
                            "secure": true,
                            "session": false,
                            "expires": 2e9,
                            "sameSite": "Lax",
                            "size": 9
                        },
                        {
                            "name": "chips",
                            "value": "x",
                            "domain": "embed.test",
                            "path": "/",
                            "partitionKey": {"topLevelSite": "https://top.test"}
                        }
                    ]}}),
                    vec![json!({"method": "Target.targetCreated", "params": {}})],
                );
            }
            (json!({"result": {}}), Vec::new())
        }))
        .await;
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        fixture_source(&source, &[future_expiry(1_700_000_000.0)]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable);
        runtime.live_cookies = Some(1);
        let process = Arc::new(FakeProcess::new(4545));
        let spawner = spawner_for_endpoint(&endpoint.0, Arc::clone(&process));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let verdict = export_signins_with(&profile, &settings(), &runtime, &spawner, &probe).await;
        assert_eq!(verdict["status"], "ok", "{verdict}");
        assert_eq!(verdict["skipped"], 1);
        let cookies = verdict["cookies"].as_array().unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0]["name"], "sid");
        assert_eq!(cookies[0]["value"], "s3cret");
        assert!(cookies[0].get("size").is_none());
        assert!(process.was_terminated());
        assert!(list_launch_records(&profile).is_empty());
        let rendered = render_export_signins(&verdict);
        assert!(!rendered.contains('\n'));
        assert_eq!(rendered.matches("status").count(), 1);
        endpoint.1.abort();
    }

    #[tokio::test]
    async fn export_signins_consent_off_and_launch_error_envelopes() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let mut runtime = FakeRuntime::new(PathBuf::new(), PathBuf::new());
        let spawner = FakeSpawner::new(|_| Err("must not spawn".to_owned()));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let verdict = export_signins_with(
            &profile,
            &BrowserSettings::default(),
            &runtime,
            &spawner,
            &probe,
        )
        .await;
        assert_eq!(verdict, json!({"status": "disabled"}));

        runtime.detect = None;
        let verdict = export_signins_with(&profile, &settings(), &runtime, &spawner, &probe).await;
        assert_eq!(verdict["status"], "error");
        assert!(
            verdict["error"]
                .as_str()
                .unwrap()
                .contains("not a supported Chromium")
        );
    }

    #[tokio::test]
    async fn export_signins_reports_cdp_read_error_and_still_stops_browser() {
        let endpoint = spawn_cdp(Arc::new(|_message| {
            (
                json!({"error": {"code": -32000, "message": "cookies unavailable"}}),
                Vec::new(),
            )
        }))
        .await;
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let source = temp.path().join("real");
        fixture_source(&source, &[future_expiry(1_700_000_000.0)]);
        let executable = temp.path().join("real-chrome");
        fake_executable(&executable);
        let mut runtime = FakeRuntime::new(source, executable);
        runtime.live_cookies = Some(1);
        let process = Arc::new(FakeProcess::new(4646));
        let spawner = spawner_for_endpoint(&endpoint.0, Arc::clone(&process));
        let probe = KnownProbe {
            pid: 0,
            start: None,
        };
        let verdict = export_signins_with(&profile, &settings(), &runtime, &spawner, &probe).await;
        assert_eq!(verdict["status"], "error", "{verdict}");
        assert!(
            verdict["error"]
                .as_str()
                .unwrap()
                .contains("could not read cookies from the real-profile browser")
        );
        assert!(process.was_terminated());
        endpoint.1.abort();
    }
}
