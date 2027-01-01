//! Local browser launcher seams: packaged Chromium and Lightpanda process lifecycle.
//!
//! Bounded port of upstream `browser/launcher.py` and `browser/lightpanda.py`: pure argv
//! builders (base flags, packaged-only flags, `--disable-features=` merging, sandbox bypass
//! host policy), executable resolution, `DevToolsActivePort` parsing, readiness polling with a
//! bounded deadline, launch records under the profile cache, and parent-first stop/kill cleanup.
//!
//! Process spawning and readiness are injectable ([`ProcessSpawner`] / ready-check closures) so
//! tests drive deterministic fake processes with no wall-clock sleeps or real Chromium binary.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hermes_config::browser::BrowserSettings;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::browser::holders::{self, ProcessProbe, SystemProcessProbe};
use crate::browser::lightpanda::{
    HelpProbe, LIGHTPANDA_HTTP_CACHE_FLAG, SystemHelpProbe, binary_supports_http_cache,
};
use crate::media::profile_env;

pub const CHROMIUM_SANDBOX_BYPASS_ARGS: [&str; 2] = ["--no-sandbox", "--disable-dev-shm-usage"];
pub const LIGHTPANDA_INSTALL_HINT: &str = "Install Lightpanda from https://lightpanda.io/docs/run-locally/installation/one-liner and make sure `lightpanda` is on PATH";

const DEVTOOLS_FILE: &str = "DevToolsActivePort";
const LAUNCH_LOG: &str = "hermes-chromium.log";
const CHROMIUM_BASE_FLAGS: [&str; 7] = [
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-sync",
    "--disable-features=Translate",
];
const PACKAGED_ONLY_FLAGS: [&str; 1] = ["--password-store=basic"];
const MACOS_PACKAGED_ONLY_FLAGS: [&str; 1] = ["--use-mock-keychain"];
const READINESS_POLL: Duration = Duration::from_millis(20);

/// Injectable process handle. Production wraps `std::process::Child`; tests return a fake.
pub trait SpawnedProcess: Send + Sync {
    fn pid(&self) -> Option<u32>;
    fn try_wait(&self) -> Result<Option<i32>, String>;
    fn terminate(&self) -> Result<(), String>;
    fn kill(&self) -> Result<(), String>;

    fn is_running(&self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }
}

#[derive(Clone, Debug)]
pub struct SpawnRequest {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub log_path: PathBuf,
}

/// Injectable process spawner.
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, request: &SpawnRequest) -> Result<Arc<dyn SpawnedProcess>, String>;
}

/// Production spawner: detached process group on Unix, hidden process group on Windows, stdio
/// redirected to the per-profile launch log (never a pipe that can block a chatty child).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSpawner;

struct SystemProcess {
    pid: u32,
    child: Mutex<Child>,
}

impl SpawnedProcess for SystemProcess {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn try_wait(&self) -> Result<Option<i32>, String> {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        child
            .try_wait()
            .map(|status| status.map(|status| status.code().unwrap_or(-1)))
            .map_err(|error| format!("wait on browser process failed: {error}"))
    }

    fn terminate(&self) -> Result<(), String> {
        #[cfg(unix)]
        {
            let status = Command::new("kill")
                .arg("-TERM")
                .arg(self.pid.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|error| format!("could not signal browser pid {}: {error}", self.pid))?;
            if !status.success() {
                return Err(format!(
                    "could not signal browser pid {}: kill exited with {status}",
                    self.pid
                ));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            self.kill()
        }
    }

    fn kill(&self) -> Result<(), String> {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match child.kill() {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            Err(error) => Err(format!("could not kill browser pid {}: {error}", self.pid)),
        }
    }
}

impl ProcessSpawner for SystemSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Arc<dyn SpawnedProcess>, String> {
        let Some(program) = request.argv.first() else {
            return Err("browser launch argv is empty".to_owned());
        };
        if let Some(parent) = request.log_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&request.log_path)
            .map_err(|error| format!("could not open browser launch log: {error}"))?;
        let stderr = log
            .try_clone()
            .map_err(|error| format!("could not clone browser launch log: {error}"))?;
        let mut command = Command::new(program);
        command
            .args(&request.argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        for (key, value) in &request.env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("failed to spawn {}: {error}", request.argv[0]))?;
        let pid = child.id();
        Ok(Arc::new(SystemProcess {
            pid,
            child: Mutex::new(child),
        }))
    }
}

/// Read `<user-data-dir>/DevToolsActivePort`: `(port, "/devtools/browser/<id>")`.
pub fn read_devtools_active_port(user_data_dir: &Path) -> Option<(u16, String)> {
    let text = std::fs::read_to_string(user_data_dir.join(DEVTOOLS_FILE)).ok()?;
    let mut lines = text.lines().map(str::trim);
    let port: u16 = lines.next()?.parse().ok()?;
    let path = lines.next()?;
    (port > 0 && path.starts_with("/devtools/browser/")).then(|| (port, path.to_owned()))
}

/// A DevTools HTTP discovery endpoint harvested from an `DevToolsActivePort` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarvestedDevtools {
    pub url: String,
    pub source: String,
}

/// Discover a running local browser's DevTools HTTP endpoint by harvesting `DevToolsActivePort`
/// files in deterministic order: configured `browser.user_data_dir`, existing Chromium launch
/// records (sorted by key), then real-profile snapshot directories under
/// `<profile>/browser-profile/` (sorted). Used by `hermes doctor --live` when no explicit CDP
/// endpoint is configured or overridden.
pub fn harvest_devtools_endpoint(profile: &Path) -> Option<HarvestedDevtools> {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let settings = BrowserSettings::parse(&source).unwrap_or_default();
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    if !settings.user_data_dir.trim().is_empty() {
        candidates.push((
            "browser.user_data_dir".to_owned(),
            expand_home(&settings.user_data_dir, profile),
        ));
    }
    let mut records = list_launch_records(profile);
    records.sort_by(|left, right| left.key.cmp(&right.key));
    for record in records {
        if !record.user_data_dir.trim().is_empty() {
            candidates.push((
                format!("launch record {}", record.key),
                PathBuf::from(record.user_data_dir),
            ));
        }
    }
    let snapshot_root = profile.join("browser-profile");
    if let Ok(entries) = std::fs::read_dir(&snapshot_root) {
        let mut directories: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        directories.sort();
        for directory in directories {
            let name = directory
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("snapshot")
                .to_owned();
            candidates.push((format!("real-profile snapshot {name}"), directory));
        }
    }
    for (source, directory) in candidates {
        if let Some((port, _path)) = read_devtools_active_port(&directory) {
            return Some(HarvestedDevtools {
                url: format!("http://127.0.0.1:{port}"),
                source,
            });
        }
    }
    None
}

pub fn log_tail(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(1500);
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}

/// Host policy for Chromium's sandbox: Docker (`/.dockerenv`), or Ubuntu AppArmor userns
/// restriction. The user's real browser binary never gets this bypass.
pub fn needs_chromium_sandbox_bypass() -> bool {
    if Path::new("/.dockerenv").exists() {
        return true;
    }
    std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .is_ok_and(|text| text.trim() == "1")
}

fn expand_home(raw: &str, profile: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) =
            profile_env(profile, "HOME").or_else(|| profile_env(profile, "USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        profile.join(path)
    }
}

/// Resolve the Chromium executable: configured `browser.executable_path`, legacy
/// `BROWSER_EXECUTABLE_PATH` / `AGENT_BROWSER_EXECUTABLE_PATH`, known platform bundle paths,
/// then common command names on PATH.
pub fn find_chromium_executable(profile: &Path, settings: &BrowserSettings) -> Option<PathBuf> {
    let configured = if !settings.executable_path.trim().is_empty() {
        Some(settings.executable_path.trim().to_owned())
    } else {
        profile_env(profile, "BROWSER_EXECUTABLE_PATH")
            .or_else(|| profile_env(profile, "AGENT_BROWSER_EXECUTABLE_PATH"))
    };
    if let Some(configured) = configured {
        let candidate = expand_home(&configured, profile);
        return is_executable(&candidate).then_some(candidate);
    }
    for known in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ] {
        let path = PathBuf::from(known);
        if is_executable(&path) {
            return Some(path);
        }
    }
    for candidate in [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ] {
        let path = PathBuf::from(candidate);
        if is_executable(&path) {
            return Some(path);
        }
    }
    for command in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "chrome.exe",
        "msedge",
        "msedge.exe",
    ] {
        if let Some(found) =
            crate::post_setup::resolve_executable(command, &|name| profile_env(profile, name))
        {
            return Some(found);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

/// Resolve Lightpanda (no Windows build): PATH, `~/.lightpanda/lightpanda`,
/// `~/.local/bin/lightpanda`, then `<profile>/bin/lightpanda`.
pub fn find_lightpanda_binary(profile: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    let env = |name: &str| profile_env(profile, name);
    if let Some(found) = crate::post_setup::resolve_executable("lightpanda", &env) {
        return Some(found);
    }
    let mut candidates = Vec::new();
    if let Some(home) = profile_env(profile, "HOME").or_else(|| profile_env(profile, "USERPROFILE"))
    {
        candidates.push(PathBuf::from(&home).join(".lightpanda/lightpanda"));
        candidates.push(PathBuf::from(&home).join(".local/bin/lightpanda"));
    }
    candidates.push(profile.join("bin").join("lightpanda"));
    candidates.into_iter().find(|path| is_executable(path))
}

/// Fold every `--disable-features=` switch into one (Chromium honours only the last).
pub fn merge_disable_features(argv: Vec<String>) -> Vec<String> {
    let switch = "--disable-features=";
    let mut features: Vec<String> = Vec::new();
    let mut saw_switch = false;
    for arg in &argv {
        if let Some(rest) = arg.strip_prefix(switch) {
            saw_switch = true;
            for feature in rest.split(',').filter(|feature| !feature.is_empty()) {
                if !features.iter().any(|existing| existing == feature) {
                    features.push(feature.to_owned());
                }
            }
        }
    }
    if !saw_switch {
        return argv;
    }
    let mut merged: Vec<String> = argv
        .into_iter()
        .filter(|arg| !arg.starts_with(switch))
        .collect();
    merged.push(format!("{switch}{}", features.join(",")));
    merged
}

/// Build the Chromium argv (pure over its inputs + platform string).
#[allow(clippy::too_many_arguments)]
pub fn build_chromium_argv(
    executable: &str,
    user_data_dir: &str,
    packaged: bool,
    headed: bool,
    sandbox_bypass: bool,
    extra_args: &[String],
    chromium_args: &[String],
    platform: &str,
) -> Vec<String> {
    let mut argv = vec![
        executable.to_owned(),
        "--remote-debugging-port=0".to_owned(),
        format!("--user-data-dir={user_data_dir}"),
    ];
    argv.extend(CHROMIUM_BASE_FLAGS.iter().map(|flag| (*flag).to_owned()));
    if packaged {
        argv.extend(PACKAGED_ONLY_FLAGS.iter().map(|flag| (*flag).to_owned()));
        if platform == "darwin" {
            argv.extend(
                MACOS_PACKAGED_ONLY_FLAGS
                    .iter()
                    .map(|flag| (*flag).to_owned()),
            );
        }
    }
    if !headed {
        argv.push("--headless=new".to_owned());
    }
    if sandbox_bypass && needs_chromium_sandbox_bypass() {
        for flag in CHROMIUM_SANDBOX_BYPASS_ARGS {
            if !chromium_args.iter().any(|configured| configured == flag) {
                argv.push(flag.to_owned());
            }
        }
    }
    argv.extend(extra_args.iter().cloned());
    argv.extend(chromium_args.iter().cloned());
    merge_disable_features(argv)
}

#[derive(Clone, Debug)]
pub struct ChromiumLaunchOptions {
    pub key: String,
    pub executable: Option<PathBuf>,
    pub user_data_dir: Option<PathBuf>,
    pub ephemeral: bool,
    pub headed: Option<bool>,
    pub timeout: Duration,
    pub extra_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub sandbox_bypass: bool,
}

impl ChromiumLaunchOptions {
    pub fn for_key(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            executable: None,
            user_data_dir: None,
            ephemeral: true,
            headed: None,
            timeout: Duration::from_secs(120),
            extra_args: Vec::new(),
            env: Vec::new(),
            sandbox_bypass: true,
        }
    }
}

pub type ReadyCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct LightpandaLaunchOptions {
    pub session: String,
    pub binary: Option<PathBuf>,
    pub timeout: Duration,
    pub block_private_networks: bool,
    pub ready_check: Option<ReadyCheck>,
    pub help_probe: Option<Arc<dyn HelpProbe>>,
}

impl LightpandaLaunchOptions {
    pub fn for_session(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            binary: None,
            timeout: Duration::from_secs(10),
            block_private_networks: false,
            ready_check: None,
            help_probe: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchRecord {
    pub key: String,
    pub engine: String,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_start_time: Option<u64>,
    pub cdp_url: String,
    pub http_url: String,
    pub user_data_dir: String,
    pub log_path: String,
    pub owned: bool,
}

/// What [`LaunchedBrowser::stop_with_probe`] did with a shared profile's browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    /// No other live holder remained; the process was stopped and the record removed.
    Stopped,
    /// Another live process still holds the browser; the record was handed to it instead of
    /// stopping the process.
    HandedOver { successor_pid: u32 },
}

pub struct LaunchedBrowser {
    pub key: String,
    pub engine: String,
    pub pid: Option<u32>,
    pub start_time: Option<u64>,
    pub cdp_url: String,
    pub http_url: String,
    pub user_data_dir: PathBuf,
    pub log_path: PathBuf,
    pub record_path: PathBuf,
    pub owned: bool,
    process: Arc<dyn SpawnedProcess>,
}

impl LaunchedBrowser {
    pub fn is_running(&self) -> bool {
        self.process.is_running()
    }

    /// Parent-first stop: SIGTERM (or terminate), bounded wait, SIGKILL fallback, then remove
    /// the launch record. When another live Hermes process holds a lease on this shared-profile
    /// browser, hand the record to it instead of stopping the process (the last holder out
    /// stops it). Idempotent.
    pub fn stop(&self) {
        let _ = self.stop_with_probe(&SystemProcessProbe);
    }

    /// Deterministic holder-aware stop with an injectable process probe.
    pub fn stop_with_probe(&self, probe: &dyn ProcessProbe) -> Result<StopOutcome, String> {
        let records = self.record_path.parent().map(Path::to_path_buf);
        let _lock = match &records {
            Some(directory) => holders::lock_records(directory).ok(),
            None => None,
        };
        holders::drop_lease(&self.record_path);
        let record_start_time = std::fs::read_to_string(&self.record_path)
            .ok()
            .and_then(|text| serde_json::from_str::<LaunchRecord>(&text).ok())
            .and_then(|record| record.start_time)
            .or(self.start_time);
        if self.process.is_running() {
            let holders = holders::other_live_holders(&self.record_path, record_start_time, probe);
            if let Some(next) = holders::successor(&holders)
                && self.record_path.exists()
            {
                holders::hand_over_record(&self.record_path, next)?;
                return Ok(StopOutcome::HandedOver {
                    successor_pid: next.holder_pid,
                });
            }
            let _ = self.process.terminate();
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.process.is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if self.process.is_running() {
                let _ = self.process.kill();
            }
        }
        let _ = std::fs::remove_file(&self.record_path);
        Ok(StopOutcome::Stopped)
    }
}

fn safe_component(raw: &str) -> String {
    let safe: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        "default".to_owned()
    } else {
        safe
    }
}

fn digest_hex(text: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn write_record(path: &Path, record: &LaunchRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let rendered = serde_json::to_string_pretty(record).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, rendered).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

fn prepare_user_data_dir(path: &Path, ephemeral: bool) -> Result<(), String> {
    if ephemeral {
        let _ = std::fs::remove_dir_all(path);
    }
    std::fs::create_dir_all(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(path.join(DEVTOOLS_FILE));
    Ok(())
}

fn stop_process(process: &Arc<dyn SpawnedProcess>) {
    if process.is_running() {
        let _ = process.terminate();
        if process.is_running() {
            let _ = process.kill();
        }
    }
}

fn headed_enabled(headed: Option<bool>, settings: &BrowserSettings) -> bool {
    let wanted = headed.unwrap_or(settings.headed);
    if !wanted {
        return false;
    }
    if cfg!(target_os = "linux") {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    } else {
        true
    }
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

/// Launch Chromium (or an explicit executable) into a fresh or persistent profile, waiting for
/// `DevToolsActivePort` within `options.timeout`. Cleans up the child on failure.
pub async fn launch_chromium(
    profile: &Path,
    settings: &BrowserSettings,
    options: &ChromiumLaunchOptions,
    spawner: &dyn ProcessSpawner,
) -> Result<LaunchedBrowser, String> {
    let executable = match &options.executable {
        Some(path) => path.clone(),
        None => find_chromium_executable(profile, settings).ok_or_else(|| {
            if !settings.executable_path.trim().is_empty() {
                format!(
                    "browser.executable_path is set to {}, which is not a browser on this machine: fix the path, or clear it to use a detected Chromium.",
                    settings.executable_path
                )
            } else {
                "Chromium is not installed: install Chromium or set browser.executable_path.".to_owned()
            }
        })?,
    };
    if !is_executable(&executable) {
        return Err(format!(
            "Chromium executable is not runnable: {}",
            executable.display()
        ));
    }
    let key = safe_component(&options.key);
    let user_data_dir = match &options.user_data_dir {
        Some(path) => path.clone(),
        None if !settings.user_data_dir.trim().is_empty() && !options.ephemeral => {
            expand_home(&settings.user_data_dir, profile)
        }
        None => profile
            .join("cache")
            .join("browser")
            .join("chromium")
            .join(format!("{key}-{}", std::process::id())),
    };
    prepare_user_data_dir(&user_data_dir, options.ephemeral)?;
    let log_path = user_data_dir.join(LAUNCH_LOG);
    let packaged = options.executable.is_none();
    let argv = build_chromium_argv(
        &executable.to_string_lossy(),
        &user_data_dir.to_string_lossy(),
        packaged,
        headed_enabled(options.headed, settings),
        options.sandbox_bypass,
        &options.extra_args,
        &settings.chromium_args,
        platform_name(),
    );
    let process = spawner
        .spawn(&SpawnRequest {
            argv,
            env: options.env.clone(),
            log_path: log_path.clone(),
        })
        .map_err(|error| format!("failed to launch Chromium: {error}"))?;
    let pid = process.pid();
    let start_time = pid.and_then(|pid| SystemProcessProbe.start_time(pid));
    let deadline = Instant::now() + options.timeout;
    let found = loop {
        if let Some(found) = read_devtools_active_port(&user_data_dir) {
            break Ok(found);
        }
        match process.try_wait() {
            Ok(Some(code)) => {
                let tail = log_tail(&log_path);
                break Err(format!(
                    "Chromium exited with code {code} during startup.{}",
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!("\n{tail}")
                    }
                ));
            }
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        if Instant::now() >= deadline {
            break Err("Chromium did not expose a DevTools endpoint in time.".to_owned());
        }
        tokio::time::sleep(READINESS_POLL).await;
    };
    let (port, path) = match found {
        Ok(found) => found,
        Err(error) => {
            stop_process(&process);
            return Err(error);
        }
    };
    let cdp_url = format!("ws://127.0.0.1:{port}{path}");
    let http_url = format!("http://127.0.0.1:{port}");
    let user_data_dir_string = user_data_dir.to_string_lossy().into_owned();
    let record_path = profile
        .join("cache")
        .join("browser")
        .join("chromium-records")
        .join(format!(
            "{key}-{}.json",
            digest_hex(&options.key)[..16].to_owned()
        ));
    let record = LaunchRecord {
        key: options.key.clone(),
        engine: "chromium".to_owned(),
        pid,
        start_time,
        owner_pid: Some(std::process::id()),
        owner_start_time: SystemProcessProbe.start_time(std::process::id()),
        cdp_url: cdp_url.clone(),
        http_url: http_url.clone(),
        user_data_dir: user_data_dir_string.clone(),
        log_path: log_path.to_string_lossy().into_owned(),
        owned: true,
    };
    if let Some(directory) = record_path.parent()
        && let Ok(_lock) = holders::lock_records(directory)
    {
        let _ = write_record(&record_path, &record);
        let _ = holders::write_lease(
            &record_path,
            pid,
            start_time,
            &user_data_dir_string,
            &SystemProcessProbe,
        );
    }
    Ok(LaunchedBrowser {
        key: options.key.clone(),
        engine: "chromium".to_owned(),
        pid,
        start_time,
        cdp_url,
        http_url,
        user_data_dir,
        log_path,
        record_path,
        owned: true,
        process,
    })
}

/// Free loopback port picked by binding `127.0.0.1:0`.
pub fn pick_free_loopback_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| format!("could not bind a loopback port: {error}"))?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| error.to_string())
}

pub fn build_lightpanda_argv(
    binary: &Path,
    port: u16,
    http_cache_dir: Option<&Path>,
    block_private_networks: bool,
) -> Vec<String> {
    let mut argv = vec![
        binary.to_string_lossy().into_owned(),
        "serve".to_owned(),
        "--host".to_owned(),
        "127.0.0.1".to_owned(),
        "--port".to_owned(),
        port.to_string(),
    ];
    if let Some(cache) = http_cache_dir {
        argv.push(LIGHTPANDA_HTTP_CACHE_FLAG.to_owned());
        argv.push(cache.to_string_lossy().into_owned());
    }
    if block_private_networks {
        argv.push("--block-private-networks".to_owned());
    }
    argv
}

/// Blocking minimal `/json/version` probe for Lightpanda readiness (bounded by a short timeout).
pub fn lightpanda_ready(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let Ok(addresses) = std::net::ToSocketAddrs::to_socket_addrs(&authority) else {
        return false;
    };
    let Some(address) = addresses.into_iter().next() else {
        return false;
    };
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    use std::io::{Read as _, Write as _};
    let request =
        format!("GET /json/version HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut response = [0u8; 256];
    let Ok(read) = stream.read(&mut response) else {
        return false;
    };
    let text = String::from_utf8_lossy(&response[..read]);
    text.lines()
        .next()
        .is_some_and(|line| line.contains(" 200 "))
}

/// Launch `lightpanda serve` on a free loopback port and wait for `/json/version`.
pub async fn launch_lightpanda(
    profile: &Path,
    options: &LightpandaLaunchOptions,
    spawner: &dyn ProcessSpawner,
) -> Result<LaunchedBrowser, String> {
    let binary = match &options.binary {
        Some(path) => path.clone(),
        None => {
            if cfg!(windows) {
                return Err("browser.engine is 'lightpanda' but Lightpanda has no Windows build. Set browser.engine to auto (or run Hermes under WSL2).".to_owned());
            }
            find_lightpanda_binary(profile).ok_or_else(|| {
                format!(
                    "browser.engine is 'lightpanda' but no lightpanda binary was found on PATH, ~/.lightpanda or ~/.local/bin. {LIGHTPANDA_INSTALL_HINT}, or set browser.engine to auto."
                )
            })?
        }
    };
    let session = safe_component(&options.session);
    let port = pick_free_loopback_port()?;
    let state_dir = crate::browser::lightpanda::state_dir(profile);
    std::fs::create_dir_all(&state_dir).map_err(|error| error.to_string())?;
    let probe: Arc<dyn HelpProbe> = options
        .help_probe
        .clone()
        .unwrap_or_else(|| Arc::new(SystemHelpProbe));
    let cache_dir = if binary_supports_http_cache(&binary, probe.as_ref()) {
        let directory = crate::browser::lightpanda::http_cache_dir(profile);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        Some(directory)
    } else {
        None
    };
    let log_path = state_dir.join(format!("{session}.log"));
    let argv = build_lightpanda_argv(
        &binary,
        port,
        cache_dir.as_deref(),
        options.block_private_networks,
    );
    let process = spawner
        .spawn(&SpawnRequest {
            argv,
            env: Vec::new(),
            log_path: log_path.clone(),
        })
        .map_err(|error| {
            format!(
                "Failed to launch lightpanda serve ({}): {error}",
                binary.display()
            )
        })?;
    let pid = process.pid();
    let start_time = pid.and_then(|pid| SystemProcessProbe.start_time(pid));
    let http_url = format!("http://127.0.0.1:{port}");
    let ready = options
        .ready_check
        .clone()
        .unwrap_or_else(|| Arc::new(|url: &str| lightpanda_ready(url)));
    let deadline = Instant::now() + options.timeout;
    let outcome = loop {
        if ready(&http_url) {
            break Ok(());
        }
        match process.try_wait() {
            Ok(Some(code)) => {
                let tail = log_tail(&log_path);
                break Err(format!(
                    "lightpanda serve exited with code {code} before {http_url}/json/version answered{}",
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {tail}")
                    }
                ));
            }
            Ok(None) => {}
            Err(error) => break Err(error),
        }
        if Instant::now() >= deadline {
            let tail = log_tail(&log_path);
            break Err(format!(
                "lightpanda serve did not expose {http_url}/json/version within {}s{}",
                options.timeout.as_secs(),
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(" (last stderr line: {tail})")
                }
            ));
        }
        tokio::time::sleep(READINESS_POLL).await;
    };
    if let Err(error) = outcome {
        stop_process(&process);
        return Err(error);
    }
    let record_path = state_dir.join(format!("{session}.json"));
    let user_data_dir_string = state_dir.to_string_lossy().into_owned();
    let record = LaunchRecord {
        key: options.session.clone(),
        engine: "lightpanda".to_owned(),
        pid,
        start_time,
        owner_pid: Some(std::process::id()),
        owner_start_time: SystemProcessProbe.start_time(std::process::id()),
        cdp_url: http_url.clone(),
        http_url: http_url.clone(),
        user_data_dir: user_data_dir_string.clone(),
        log_path: log_path.to_string_lossy().into_owned(),
        owned: true,
    };
    if let Some(directory) = record_path.parent()
        && let Ok(_lock) = holders::lock_records(directory)
    {
        let _ = write_record(&record_path, &record);
        let _ = holders::write_lease(
            &record_path,
            pid,
            start_time,
            &user_data_dir_string,
            &SystemProcessProbe,
        );
    }
    Ok(LaunchedBrowser {
        key: options.session.clone(),
        engine: "lightpanda".to_owned(),
        pid,
        start_time,
        cdp_url: http_url.clone(),
        http_url,
        user_data_dir: state_dir,
        log_path,
        record_path,
        owned: true,
        process,
    })
}

/// Read all launch records under the profile's Chromium/lightpanda state dirs.
pub fn list_launch_records(profile: &Path) -> Vec<LaunchRecord> {
    let mut records = Vec::new();
    for directory in [
        profile.join("cache/browser/chromium-records"),
        profile.join("cache/browser-use/lightpanda"),
    ] {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(record) = serde_json::from_str::<LaunchRecord>(&text)
            {
                records.push(record);
            }
        }
    }
    records.sort_by(|left, right| left.key.cmp(&right.key));
    records
}

/// Find a live launch record for `key` using an injectable process probe: the recorded PID
/// must still be alive and its start-time fingerprint must match (when available). Stale or
/// recycled records are ignored so callers can fall through to a fresh launch.
pub fn live_launch_record(
    profile: &Path,
    key: &str,
    probe: &dyn ProcessProbe,
) -> Option<LaunchRecord> {
    for record in list_launch_records(profile) {
        if record.key != key {
            continue;
        }
        let Some(pid) = record.pid else {
            continue;
        };
        if !probe.is_alive(pid) {
            continue;
        }
        let matches = match (record.start_time, probe.start_time(pid)) {
            (None, _) => true,
            (Some(wanted), Some(actual)) => wanted == actual,
            (Some(_), None) => false,
        };
        if matches {
            return Some(record);
        }
    }
    None
}

/// JSON snapshot of launch records for status endpoints.
pub fn launch_records_json(profile: &Path) -> serde_json::Value {
    serde_json::to_value(list_launch_records(profile)).unwrap_or_else(|_| json!([]))
}

pub type SpawnFactory =
    Box<dyn Fn(&SpawnRequest) -> Result<Arc<dyn SpawnedProcess>, String> + Send + Sync>;

/// Test-only deterministic spawner: records requests and runs a caller-supplied factory.
pub struct FakeSpawner {
    requests: Mutex<Vec<SpawnRequest>>,
    factory: SpawnFactory,
}

impl FakeSpawner {
    pub fn new(
        factory: impl Fn(&SpawnRequest) -> Result<Arc<dyn SpawnedProcess>, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            factory: Box::new(factory),
        }
    }

    pub fn requests(&self) -> Vec<SpawnRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ProcessSpawner for FakeSpawner {
    fn spawn(&self, request: &SpawnRequest) -> Result<Arc<dyn SpawnedProcess>, String> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        (self.factory)(request)
    }
}

#[derive(Default)]
pub struct FakeProcess {
    exited: AtomicBool,
    terminated: AtomicBool,
    killed: AtomicBool,
    pid: Option<u32>,
}

impl FakeProcess {
    pub fn new(pid: u32) -> Self {
        Self {
            pid: Some(pid),
            ..Self::default()
        }
    }

    pub fn exit(&self) {
        self.exited.store(true, Ordering::SeqCst);
    }

    pub fn was_terminated(&self) -> bool {
        self.terminated.load(Ordering::SeqCst)
    }

    pub fn was_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
}

impl SpawnedProcess for FakeProcess {
    fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn try_wait(&self) -> Result<Option<i32>, String> {
        if self.exited.load(Ordering::SeqCst) || self.terminated.load(Ordering::SeqCst) {
            Ok(Some(0))
        } else {
            Ok(None)
        }
    }

    fn terminate(&self) -> Result<(), String> {
        self.terminated.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn kill(&self) -> Result<(), String> {
        self.killed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chromium_argv_matches_upstream_flags_and_merges_disable_features() {
        let argv = build_chromium_argv(
            "/bin/chromium",
            "/tmp/profile",
            true,
            false,
            false,
            &["--extra=1".to_owned()],
            &[
                "--disable-features=Foo".to_owned(),
                "--disable-features=Translate,Bar".to_owned(),
            ],
            "darwin",
        );
        assert_eq!(argv[0], "/bin/chromium");
        assert!(argv.contains(&"--remote-debugging-port=0".to_owned()));
        assert!(argv.contains(&"--user-data-dir=/tmp/profile".to_owned()));
        assert!(argv.contains(&"--headless=new".to_owned()));
        assert!(argv.contains(&"--password-store=basic".to_owned()));
        assert!(argv.contains(&"--use-mock-keychain".to_owned()));
        assert!(argv.contains(&"--extra=1".to_owned()));
        let feature_args: Vec<&String> = argv
            .iter()
            .filter(|arg| arg.starts_with("--disable-features="))
            .collect();
        assert_eq!(feature_args.len(), 1);
        assert!(feature_args[0].contains("Translate"));
        assert!(feature_args[0].contains("Foo"));
        assert!(feature_args[0].contains("Bar"));
        let headed = build_chromium_argv("chrome", "/tmp/p", false, true, false, &[], &[], "linux");
        assert!(!headed.contains(&"--headless=new".to_owned()));
        assert!(!headed.contains(&"--password-store=basic".to_owned()));
    }

    #[tokio::test]
    async fn chromium_launch_reads_devtools_file_and_stop_cleans_record() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fake = Arc::new(FakeProcess::new(4242));
        let spawned = Arc::clone(&fake);
        let spawner = FakeSpawner::new(move |request| {
            let user_data_dir = request
                .argv
                .iter()
                .find_map(|arg| arg.strip_prefix("--user-data-dir="))
                .map(PathBuf::from)
                .ok_or_else(|| "missing --user-data-dir".to_owned())?;
            std::fs::write(
                user_data_dir.join(DEVTOOLS_FILE),
                "9311\n/devtools/browser/browser-id\n",
            )
            .map_err(|error| error.to_string())?;
            Ok(spawned.clone() as Arc<dyn SpawnedProcess>)
        });
        let settings = BrowserSettings::default();
        let mut options = ChromiumLaunchOptions::for_key("test-key");
        options.executable = Some(PathBuf::from("/bin/true"));
        // Bypass is_executable check deterministically with a fixture binary path.
        let binary = temp.path().join("fake-chromium");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        options.executable = Some(binary);
        let launched = launch_chromium(&profile, &settings, &options, &spawner)
            .await
            .unwrap();
        assert_eq!(
            launched.cdp_url,
            "ws://127.0.0.1:9311/devtools/browser/browser-id"
        );
        assert_eq!(launched.http_url, "http://127.0.0.1:9311");
        assert!(launched.record_path.exists());
        assert_eq!(list_launch_records(&profile).len(), 1);
        assert!(launched.is_running());
        launched.stop();
        assert!(fake.was_terminated());
        assert!(!launched.record_path.exists());
        assert_eq!(spawner.requests().len(), 1);
        assert!(
            spawner.requests()[0]
                .argv
                .contains(&"--headless=new".to_owned())
        );
    }

    #[tokio::test]
    async fn chromium_launch_reports_early_exit_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let binary = temp.path().join("fake-chromium");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let spawner = FakeSpawner::new(|request| {
            std::fs::write(&request.log_path, "sandbox failure").unwrap();
            let process = Arc::new(FakeProcess::new(7));
            process.exit();
            Ok(process as Arc<dyn SpawnedProcess>)
        });
        let mut options = ChromiumLaunchOptions::for_key("exit-key");
        options.executable = Some(binary);
        let error = launch_chromium(&profile, &BrowserSettings::default(), &options, &spawner)
            .await
            .err()
            .unwrap();
        assert!(error.contains("exited with code 0"), "{error}");
        assert!(error.contains("sandbox failure"), "{error}");
        assert!(list_launch_records(&profile).is_empty());
    }

    struct FakeHelpProbe(bool);

    impl HelpProbe for FakeHelpProbe {
        fn help(&self, _binary: &Path) -> Result<String, String> {
            Ok(if self.0 {
                "Usage: lightpanda serve --http-cache-dir <dir>\n".to_owned()
            } else {
                "Usage: lightpanda serve --host --port\n".to_owned()
            })
        }
    }

    #[tokio::test]
    async fn lightpanda_launch_builds_argv_writes_record_and_stops() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fake = Arc::new(FakeProcess::new(5151));
        let spawned = Arc::clone(&fake);
        let spawner =
            FakeSpawner::new(move |_request| Ok(spawned.clone() as Arc<dyn SpawnedProcess>));
        let mut options = LightpandaLaunchOptions::for_session("sess-1");
        options.binary = Some(PathBuf::from("/usr/local/bin/lightpanda"));
        options.block_private_networks = true;
        options.ready_check = Some(Arc::new(|_url| true));
        options.help_probe = Some(Arc::new(FakeHelpProbe(true)));
        let launched = launch_lightpanda(&profile, &options, &spawner)
            .await
            .unwrap();
        assert_eq!(launched.engine, "lightpanda");
        assert!(launched.record_path.exists());
        let request = &spawner.requests()[0];
        assert_eq!(request.argv[0], "/usr/local/bin/lightpanda");
        assert_eq!(request.argv[1], "serve");
        assert!(
            request
                .argv
                .contains(&"--block-private-networks".to_owned())
        );
        assert!(request.argv.contains(&"--http-cache-dir".to_owned()));
        assert!(
            crate::browser::lightpanda::http_cache_dir(&profile).is_dir(),
            "supported binary gets the shared http cache dir"
        );
        launched.stop();
        assert!(fake.was_terminated());
        assert!(!launched.record_path.exists());
    }

    #[tokio::test]
    async fn lightpanda_launch_omits_http_cache_flag_when_help_probe_rejects_it() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fake = Arc::new(FakeProcess::new(6161));
        let spawned = Arc::clone(&fake);
        let spawner =
            FakeSpawner::new(move |_request| Ok(spawned.clone() as Arc<dyn SpawnedProcess>));
        let mut options = LightpandaLaunchOptions::for_session("sess-2");
        options.binary = Some(PathBuf::from("/usr/local/bin/lightpanda"));
        options.ready_check = Some(Arc::new(|_url| true));
        options.help_probe = Some(Arc::new(FakeHelpProbe(false)));
        let launched = launch_lightpanda(&profile, &options, &spawner)
            .await
            .unwrap();
        let request = &spawner.requests()[0];
        assert!(!request.argv.contains(&"--http-cache-dir".to_owned()));
        assert!(
            !crate::browser::lightpanda::http_cache_dir(&profile).exists(),
            "unsupported binary must not get a cache dir"
        );
        launched.stop();
    }

    #[test]
    fn harvest_devtools_endpoint_walks_configured_records_and_real_profile_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let configured = temp.path().join("configured-profile");
        let record_dir = temp.path().join("record-profile");
        let snapshot = profile.join("browser-profile/chrome");
        for (dir, port) in [(&configured, 9321), (&record_dir, 9322), (&snapshot, 9323)] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join(DEVTOOLS_FILE),
                format!("{port}\n/devtools/browser/id-{port}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            profile.join("config.yaml"),
            format!("browser:\n  user_data_dir: {}\n", configured.display()),
        )
        .unwrap();
        // Configured dir wins first.
        let harvested = harvest_devtools_endpoint(&profile).unwrap();
        assert_eq!(harvested.url, "http://127.0.0.1:9321");
        assert_eq!(harvested.source, "browser.user_data_dir");

        // Without the configured dir, launch records come next.
        std::fs::remove_file(configured.join(DEVTOOLS_FILE)).unwrap();
        let record = LaunchRecord {
            key: "k-record".to_owned(),
            engine: "chromium".to_owned(),
            pid: Some(1),
            start_time: Some(10),
            owner_pid: Some(std::process::id()),
            owner_start_time: Some(11),
            cdp_url: "ws://127.0.0.1:9322/devtools/browser/id".to_owned(),
            http_url: "http://127.0.0.1:9322".to_owned(),
            user_data_dir: record_dir.display().to_string(),
            log_path: String::new(),
            owned: true,
        };
        write_record(
            &profile.join("cache/browser/chromium-records/k-record.json"),
            &record,
        )
        .unwrap();
        let harvested = harvest_devtools_endpoint(&profile).unwrap();
        assert_eq!(harvested.url, "http://127.0.0.1:9322");
        assert_eq!(harvested.source, "launch record k-record");

        // Malformed record files fall through to the real-profile snapshot.
        std::fs::remove_file(record_dir.join(DEVTOOLS_FILE)).unwrap();
        let harvested = harvest_devtools_endpoint(&profile).unwrap();
        assert_eq!(harvested.url, "http://127.0.0.1:9323");
        assert_eq!(harvested.source, "real-profile snapshot chrome");

        // Nothing valid anywhere -> None.
        std::fs::write(snapshot.join(DEVTOOLS_FILE), "not-a-port\n").unwrap();
        assert!(harvest_devtools_endpoint(&profile).is_none());
    }

    #[test]
    fn reads_devtools_active_port_only_for_browser_paths() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(DEVTOOLS_FILE),
            "9222\n/devtools/browser/id\n",
        )
        .unwrap();
        assert_eq!(
            read_devtools_active_port(temp.path()),
            Some((9222, "/devtools/browser/id".to_owned()))
        );
        std::fs::write(temp.path().join(DEVTOOLS_FILE), "9222\n/elsewhere\n").unwrap();
        assert!(read_devtools_active_port(temp.path()).is_none());
    }

    #[test]
    fn launch_records_roundtrip_json() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let record = LaunchRecord {
            key: "k".to_owned(),
            engine: "chromium".to_owned(),
            pid: Some(1),
            start_time: Some(10),
            owner_pid: Some(std::process::id()),
            owner_start_time: Some(11),
            cdp_url: "ws://127.0.0.1:1/devtools/browser/x".to_owned(),
            http_url: "http://127.0.0.1:1".to_owned(),
            user_data_dir: "/tmp/udd".to_owned(),
            log_path: "/tmp/udd/log".to_owned(),
            owned: true,
        };
        let path = profile.join("cache/browser/chromium-records/k.json");
        write_record(&path, &record).unwrap();
        let loaded = list_launch_records(&profile);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].key, "k");
        assert!(launch_records_json(&profile).is_array());
    }

    struct LiveProbe;
    impl ProcessProbe for LiveProbe {
        fn is_alive(&self, pid: u32) -> bool {
            pid == 9001 || pid == std::process::id()
        }

        fn start_time(&self, pid: u32) -> Option<u64> {
            match pid {
                9001 => Some(11),
                _ => Some(1),
            }
        }
    }

    #[tokio::test]
    async fn stop_hands_record_to_live_successor_instead_of_killing_shared_browser() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fake = Arc::new(FakeProcess::new(4242));
        let spawned = Arc::clone(&fake);
        let spawner = FakeSpawner::new(move |request| {
            let user_data_dir = request
                .argv
                .iter()
                .find_map(|arg| arg.strip_prefix("--user-data-dir="))
                .map(PathBuf::from)
                .ok_or_else(|| "missing --user-data-dir".to_owned())?;
            std::fs::write(
                user_data_dir.join(DEVTOOLS_FILE),
                "9311\n/devtools/browser/browser-id\n",
            )
            .map_err(|error| error.to_string())?;
            Ok(spawned.clone() as Arc<dyn SpawnedProcess>)
        });
        let binary = temp.path().join("fake-chromium");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut options = ChromiumLaunchOptions::for_key("shared");
        options.executable = Some(binary);
        let launched = launch_chromium(&profile, &BrowserSettings::default(), &options, &spawner)
            .await
            .unwrap();
        // Stamp a deterministic browser start time and a live successor lease from another PID.
        let mut record: LaunchRecord =
            serde_json::from_str(&std::fs::read_to_string(&launched.record_path).unwrap()).unwrap();
        record.start_time = Some(77);
        write_record(&launched.record_path, &record).unwrap();
        let lease = holders::Lease {
            holder_pid: 9001,
            holder_start_time: Some(11),
            pid: Some(4242),
            start_time: Some(77),
            user_data_dir: record.user_data_dir.clone(),
            ns: holders::ns_identity().map(str::to_owned),
        };
        std::fs::write(
            holders::lease_path(&launched.record_path, 9001),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();
        let outcome = launched.stop_with_probe(&LiveProbe).unwrap();
        assert_eq!(
            outcome,
            StopOutcome::HandedOver {
                successor_pid: 9001
            }
        );
        assert!(!fake.was_terminated());
        assert!(launched.record_path.exists());
        let handed: LaunchRecord =
            serde_json::from_str(&std::fs::read_to_string(&launched.record_path).unwrap()).unwrap();
        assert_eq!(handed.owner_pid, Some(9001));
        assert_eq!(handed.owner_start_time, Some(11));
        // The successor lease remains beside the handed-over record for the last holder.
        let holders = holders::other_live_holders(&launched.record_path, Some(77), &LiveProbe);
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].holder_pid, 9001);
    }
}
