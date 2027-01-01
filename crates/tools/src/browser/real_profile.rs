//! Real-profile local browsing seams (upstream `hermes_cli/browser_connect.py`,
//! `browser/session_real_profile.py` and `browser/real_profile_logins.py`).
//!
//! Consent-gated snapshot of the user's default Chromium profile into a Hermes-owned copy,
//! default-browser classification for Chromium-family products (stable vs pre-release
//! channels), profile selection (`browser.real_profile_pin` + `Local State` last_used),
//! lock-aware auth-file mirroring, owner-only permissions, cleanup on consent-off,
//! decryption-free saved-login metadata reads, per-platform executable resolution and Windows
//! default-ProgId parsing. The actual consented launch, `close-profile` process-tree kill and
//! `export-signins` cookie pipe live in `real_profile_lifecycle`; this module provides the
//! deterministic copy/consent/platform half with injectable lock detection.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const UNSUPPORTED_CHANNEL: &str = "__unsupported_channel__";
pub const PROFILE_LOCKED_PREFIX: &str = "[profile-locked] ";
pub const SNAPSHOT_DONE_MARKER: &str = ".hermes-snapshot-complete";

/// Budget for one auth DB's SQLite online backup (upstream `_AUTH_BACKUP_DEADLINE_S`).
pub const AUTH_BACKUP_DEADLINE: Duration = Duration::from_secs(5);
/// Short best-effort budget for non-session auth DBs (passwords/autofill, upstream
/// `_OPTIONAL_AUTH_BACKUP_DEADLINE_S`).
pub const OPTIONAL_AUTH_BACKUP_DEADLINE: Duration = Duration::from_millis(500);
/// Upstream `_AUTH_DB_LOCKED`: a held write lock makes every step fail with unchanged remaining.
pub const AUTH_DB_LOCKED: &str = "SQLite backup made no progress within five seconds — a running browser holds a write lock on it";
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const AUTH_BACKUP_STEP_PAGES: i32 = 256;
const AUTH_BACKUP_PAUSE: Duration = Duration::from_millis(10);

/// Files re-synced from the live profile on every consented launch (relative to a browser
/// profile dir; mirrored into the copy's `Default`).
pub const AUTH_REFRESH_PROFILE_FILES: &[&str] = &[
    "Cookies",
    "Network/Cookies",
    "Login Data",
    "Login Data For Account",
    "Web Data",
    "Preferences",
];

pub const SQLITE_AUTH_DBS: &[&str] = &[
    "Cookies",
    "Login Data",
    "Login Data For Account",
    "Web Data",
];
pub const SESSION_AUTH_DBS: &[&str] = &["Cookies"];

/// Caches, telemetry and replay-prone state excluded from a fresh profile snapshot.
pub const SNAPSHOT_IGNORES: &[&str] = &[
    "*Cache*",
    "Extensions",
    "Extension*",
    "Local Extension Settings",
    "Service Worker",
    "IndexedDB",
    "Crash Reports",
    "Crashpad",
    "BrowserMetrics*",
    "Snapshots",
    "OptimizationGuide*",
    "optimization_guide_model_store",
    "Safe Browsing",
    "SafetyTips",
    "OnDeviceHeadSuggestModel",
    "segmentation_platform",
    "Sync Data",
    "Shared Dictionary",
    "History*",
    "Favicons*",
    "Singleton*",
    "RunningChromeVersion",
    "SingletonSocket",
    "*.tmp",
    "*-journal",
    "*-wal",
    "*-shm",
    "BrowserMetrics-spare.pma",
];

pub const REAL_PROFILE_BROWSERS: [&str; 5] =
    ["chrome", "chromium", "brave", "brave-origin", "edge"];

pub fn is_real_profile_browser(browser: &str) -> bool {
    REAL_PROFILE_BROWSERS.contains(&browser)
}

/// Host platform key used by the real-profile platform tables (`darwin`/`win32`/`linux`).
pub fn host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

/// Stable native user-data-dir for `browser` on `platform` (`darwin`/`win32`/`linux`).
/// Linux tries native `$XDG_CONFIG_HOME`, snap and Flatpak locations (first existing wins,
/// else native so errors name the expected path).
#[derive(Clone, Debug, Default)]
pub struct RealProfileEnv {
    pub home: PathBuf,
    pub xdg_config_home: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub program_files_x86: Option<PathBuf>,
    pub path: Option<std::ffi::OsString>,
}

impl RealProfileEnv {
    pub fn from_process_env() -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            home,
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            local_appdata: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            program_files: std::env::var_os("PROGRAMFILES").map(PathBuf::from),
            program_files_x86: std::env::var_os("PROGRAMFILES(X86)").map(PathBuf::from),
            path: std::env::var_os("PATH"),
        }
    }
}

/// Extra flags on top of the launcher's base set for the user's real binary launched on a
/// profile copy: no hang monitor / popup blocking / repost prompts, and Chrome >= 158's
/// per-user-data-dir Keychain key protection disabled so the snapshot's cookies still decrypt.
pub const REAL_PROFILE_EXTRA_FLAGS: [&str; 4] = [
    "--disable-hang-monitor",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-features=KeychainKeyProviderUserDataDirProtection",
];

fn executable_file(path: &Path) -> bool {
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

const DARWIN_EXECUTABLES: &[(&str, &str)] = &[
    (
        "chrome",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ),
    (
        "chromium",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ),
    (
        "brave",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ),
    (
        "brave-origin",
        "/Applications/Brave Origin.app/Contents/MacOS/Brave Origin",
    ),
    (
        "edge",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ),
];

const WINDOWS_EXECUTABLES: &[(&str, &[&[&str]])] = &[
    (
        "chrome",
        &[&["Google", "Chrome", "Application", "chrome.exe"]],
    ),
    (
        "chromium",
        &[
            &["Chromium", "Application", "chrome.exe"],
            &["Chromium", "Application", "chromium.exe"],
        ],
    ),
    (
        "brave",
        &[&["BraveSoftware", "Brave-Browser", "Application", "brave.exe"]],
    ),
    (
        "brave-origin",
        &[
            &["BraveSoftware", "Brave-Origin", "Application", "brave.exe"],
            &[
                "BraveSoftware",
                "Brave-Origin",
                "Application",
                "brave-origin.exe",
            ],
        ],
    ),
    (
        "edge",
        &[&["Microsoft", "Edge", "Application", "msedge.exe"]],
    ),
];

const LINUX_PATH_BINS: &[(&str, &str)] = &[
    ("chrome", "google-chrome"),
    ("chromium", "chromium"),
    ("brave", "brave-browser"),
    ("brave-origin", "brave-origin"),
    ("edge", "microsoft-edge"),
];

const LINUX_ABSOLUTE_EXECUTABLES: &[(&str, &[&str])] = &[
    (
        "chrome",
        &[
            "/opt/google/chrome/chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
        ],
    ),
    (
        "chromium",
        &["/usr/bin/chromium-browser", "/usr/bin/chromium"],
    ),
    (
        "brave",
        &[
            "/usr/bin/brave-browser",
            "/usr/bin/brave-browser-stable",
            "/usr/bin/brave",
            "/snap/bin/brave",
            "/opt/brave.com/brave/brave-browser",
            "/opt/brave.com/brave/brave",
            "/opt/brave-bin/brave",
        ],
    ),
    (
        "brave-origin",
        &[
            "/usr/bin/brave-origin",
            "/opt/brave.com/brave-origin/brave-origin",
            "/opt/brave.com/brave-origin-nightly/brave-origin",
        ],
    ),
    (
        "edge",
        &[
            "/usr/bin/microsoft-edge",
            "/usr/bin/microsoft-edge-stable",
            "/opt/microsoft/msedge/microsoft-edge",
            "/opt/microsoft/msedge/msedge",
        ],
    ),
];

/// Resolve the user's real browser binary for a canonical Chromium `browser` key on
/// `platform` (`darwin`/`win32`/`linux`). Linux searches PATH first, then known absolute
/// install paths; Darwin/Windows check the platform install locations.
pub fn chromium_executable(browser: &str, platform: &str, env: &RealProfileEnv) -> Option<PathBuf> {
    if !is_real_profile_browser(browser) {
        return None;
    }
    match platform {
        "darwin" => DARWIN_EXECUTABLES
            .iter()
            .find(|(key, _)| *key == browser)
            .map(|(_, path)| PathBuf::from(path))
            .filter(|path| executable_file(path)),
        "win32" | "windows" => {
            let bases: Vec<PathBuf> = vec![
                env.program_files
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(r"C:\Program Files")),
                env.program_files_x86
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)")),
                env.local_appdata
                    .clone()
                    .unwrap_or_else(|| env.home.join("AppData").join("Local")),
            ];
            let candidates = WINDOWS_EXECUTABLES
                .iter()
                .find(|(key, _)| *key == browser)
                .map(|(_, parts)| *parts)
                .unwrap_or(&[]);
            for base in bases {
                for parts in candidates {
                    let mut path = base.clone();
                    for part in *parts {
                        path.push(part);
                    }
                    if executable_file(&path) {
                        return Some(path);
                    }
                }
            }
            None
        }
        _ => {
            let bin = LINUX_PATH_BINS
                .iter()
                .find(|(key, _)| *key == browser)
                .map(|(_, bin)| *bin)?;
            if let Some(path_env) = &env.path {
                for directory in std::env::split_paths(path_env) {
                    let candidate = directory.join(bin);
                    if executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
            LINUX_ABSOLUTE_EXECUTABLES
                .iter()
                .find(|(key, _)| *key == browser)
                .and_then(|(_, paths)| {
                    paths
                        .iter()
                        .map(PathBuf::from)
                        .find(|path| executable_file(path))
                })
        }
    }
}

pub fn real_profile_data_dir(
    browser: &str,
    platform: &str,
    env: &RealProfileEnv,
) -> Option<PathBuf> {
    if !is_real_profile_browser(browser) {
        return None;
    }
    let mac_support: &[&str] = match browser {
        "chrome" => &["Google", "Chrome"],
        "chromium" => &["Chromium"],
        "brave" => &["BraveSoftware", "Brave-Browser"],
        "brave-origin" => &["BraveSoftware", "Brave-Origin"],
        "edge" => &["Microsoft Edge"],
        _ => return None,
    };
    let win_profile: &[&str] = match browser {
        "chrome" => &["Google", "Chrome", "User Data"],
        "chromium" => &["Chromium", "User Data"],
        "brave" => &["BraveSoftware", "Brave-Browser", "User Data"],
        "brave-origin" => &["BraveSoftware", "Brave-Origin", "User Data"],
        "edge" => &["Microsoft", "Edge", "User Data"],
        _ => return None,
    };
    let linux_config: &str = match browser {
        "chrome" => "google-chrome",
        "chromium" => "chromium",
        "brave" => "BraveSoftware/Brave-Browser",
        "brave-origin" => "BraveSoftware/Brave-Origin",
        "edge" => "microsoft-edge",
        _ => return None,
    };
    match platform {
        "darwin" => {
            let mut path = env.home.join("Library").join("Application Support");
            for part in mac_support {
                path.push(part);
            }
            Some(path)
        }
        "win32" | "windows" => {
            let local = env
                .local_appdata
                .clone()
                .unwrap_or_else(|| env.home.join("AppData").join("Local"));
            let mut path = local;
            for part in win_profile {
                path.push(part);
            }
            Some(path)
        }
        _ => {
            let config = env
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| env.home.join(".config"));
            let parts: Vec<&str> = linux_config.split('/').collect();
            let mut native = config.clone();
            for part in &parts {
                native.push(part);
            }
            let mut candidates = vec![native];
            match browser {
                "chromium" => candidates.push(
                    env.home
                        .join("snap")
                        .join("chromium")
                        .join("common")
                        .join("chromium"),
                ),
                "brave" => candidates.push(
                    env.home
                        .join("snap")
                        .join("brave")
                        .join("current")
                        .join(".config")
                        .join("BraveSoftware")
                        .join("Brave-Browser"),
                ),
                _ => {}
            }
            let flatpak = match browser {
                "chrome" => Some("com.google.Chrome"),
                "chromium" => Some("org.chromium.Chromium"),
                "brave" => Some("com.brave.Browser"),
                "edge" => Some("com.microsoft.Edge"),
                _ => None,
            };
            if let Some(app_id) = flatpak {
                let mut flatpak_path = env
                    .home
                    .join(".var")
                    .join("app")
                    .join(app_id)
                    .join("config");
                for part in &parts {
                    flatpak_path.push(part);
                }
                candidates.push(flatpak_path);
            }
            candidates
                .iter()
                .find(|candidate| candidate.is_dir())
                .cloned()
                .or_else(|| candidates.into_iter().next())
        }
    }
}

/// Hermes-owned snapshot dir for `browser`'s real profile under this profile.
pub fn real_profile_copy_dir(profile_root: &Path, browser: &str) -> PathBuf {
    profile_root.join("browser-profile").join(browser)
}

pub fn real_profile_key(profile_home_key: &str) -> String {
    format!("hermes-real-profile@{profile_home_key}")
}

const WINDOWS_PROGID_MAP: &[(&str, &str)] = &[
    ("chromehtml", "chrome"),
    ("msedgehtm", "edge"),
    ("braveohtml", "brave-origin"),
    ("bravehtml", "brave"),
    ("chromiumhtm", "chromium"),
];
const WINDOWS_CHANNEL_PROGIDS: &[&str] = &[
    "chromebhtml",
    "chromedhtml",
    "chromesshtml",
    "chromecanaryhtml",
    "msedgebhtml",
    "msedgedhtml",
    "msedgechtml",
    "bravebetahtml",
    "bravenightlyhtml",
    "braveobhtml",
    "braveodhtml",
    "braveoshtm",
];
const LINUX_DESKTOP_MAP: &[(&str, &str)] = &[
    ("google-chrome", "chrome"),
    ("com.google.chrome", "chrome"),
    ("chromium", "chromium"),
    ("brave-origin", "brave-origin"),
    ("brave", "brave"),
    ("microsoft-edge", "edge"),
    ("com.microsoft.edge", "edge"),
    ("msedge", "edge"),
];
const LINUX_CHANNEL_FRAGMENTS: &[&str] = &[
    "google-chrome-beta",
    "google-chrome-unstable",
    "google-chrome-canary",
    "com.google.chrome.beta",
    "com.google.chrome.dev",
    "com.google.chrome.canary",
    "microsoft-edge-beta",
    "microsoft-edge-dev",
    "microsoft-edge-canary",
    "brave-browser-beta",
    "brave-browser-nightly",
    "brave-browser-dev",
    "brave-origin-beta",
    "brave-origin-nightly",
    "brave-origin-dev",
];
const DARWIN_BUNDLE_MAP: &[(&str, &str)] = &[
    ("com.google.chrome", "chrome"),
    ("com.microsoft.edgemac", "edge"),
    ("com.brave.browser", "brave"),
    ("com.brave.browser.origin", "brave-origin"),
    ("org.chromium.chromium", "chromium"),
];
const DARWIN_CHANNEL_BUNDLES: &[&str] = &[
    "com.google.chrome.beta",
    "com.google.chrome.dev",
    "com.google.chrome.canary",
    "com.microsoft.edgemac.beta",
    "com.microsoft.edgemac.dev",
    "com.microsoft.edgemac.canary",
    "com.brave.browser.beta",
    "com.brave.browser.nightly",
    "com.brave.browser.origin.beta",
    "com.brave.browser.origin.dev",
    "com.brave.browser.origin.nightly",
];

/// Classify an OS default-browser identifier into a stable Chromium key, the
/// `UNSUPPORTED_CHANNEL` sentinel for Beta/Dev/Canary/Nightly channels (checked FIRST so a
/// channel is never confused with its stable family), or `None` for non-Chromium defaults.
pub fn classify_default_browser(identifier: &str, platform: &str) -> Option<&'static str> {
    let value = identifier.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    match platform {
        "win32" | "windows" => {
            if WINDOWS_CHANNEL_PROGIDS
                .iter()
                .any(|prefix| value.starts_with(prefix))
            {
                return Some(UNSUPPORTED_CHANNEL);
            }
            WINDOWS_PROGID_MAP
                .iter()
                .find(|(prefix, _)| value.starts_with(prefix))
                .map(|(_, key)| *key)
        }
        "darwin" => {
            if DARWIN_CHANNEL_BUNDLES.iter().any(|bundle| value == *bundle) {
                return Some(UNSUPPORTED_CHANNEL);
            }
            DARWIN_BUNDLE_MAP
                .iter()
                .find(|(bundle, _)| value == *bundle)
                .map(|(_, key)| *key)
        }
        _ => {
            if LINUX_CHANNEL_FRAGMENTS
                .iter()
                .any(|fragment| value.contains(fragment))
            {
                return Some(UNSUPPORTED_CHANNEL);
            }
            LINUX_DESKTOP_MAP
                .iter()
                .find(|(fragment, _)| value.contains(fragment))
                .map(|(_, key)| *key)
        }
    }
}

/// Parse the `https` handler bundle id from macOS `defaults read ... LSHandlers` output.
/// Only `LSHandlerURLScheme = https` entries count; the nested `LSHandlerPreferredVersions`
/// block is stripped first so its version number is not mistaken for the bundle id.
pub fn launchservices_https_handler(dump: &str) -> Option<String> {
    let mut entries: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut buffer = String::new();
    for ch in dump.chars() {
        if ch == '{' {
            if depth > 0 {
                buffer.push(ch);
            }
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth <= 0 {
                depth = 0;
                entries.push(std::mem::take(&mut buffer));
            } else {
                buffer.push(ch);
            }
        } else if depth >= 1 {
            buffer.push(ch);
        }
    }
    let preferred =
        regex::Regex::new(r"(?is)lshandlerpreferredversions\s*=\s*\{[^}]*\}\s*;").ok()?;
    let scheme = regex::Regex::new(r#"(?is)lshandlerurlscheme\s*=\s*"?https"?\s*;"#).ok()?;
    let role =
        regex::Regex::new(r#"(?is)lshandlerrole(?:all|viewer)\s*=\s*"?([a-z0-9.\-]+)"?\s*;"#)
            .ok()?;
    for entry in entries {
        let lower = entry.to_ascii_lowercase();
        if !scheme.is_match(&lower) {
            continue;
        }
        let stripped = preferred.replace_all(&lower, "");
        for capture in role.captures_iter(&stripped) {
            let role_value = capture.get(1).map(|match_| match_.as_str()).unwrap_or("");
            if !role_value.is_empty() && role_value != "-" {
                return Some(role_value.to_owned());
            }
        }
        return None;
    }
    None
}

/// Detect the default Chromium key using the platform's user preference command. Returns
/// `UNSUPPORTED_CHANNEL` for a recognized pre-release channel or `None` when unsupported.
/// Parse the `ProgId` value out of `reg query ... /v ProgId` output (`ProgId  REG_SZ  ChromeHTML`).
pub fn parse_reg_progid(dump: &str) -> Option<String> {
    for line in dump.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if !name.eq_ignore_ascii_case("progid") {
            continue;
        }
        let _kind = parts.next();
        let value = parts.collect::<Vec<_>>().join(" ");
        let value = value.trim().trim_matches('"').trim();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

fn detect_default_windows() -> Option<String> {
    const BASE: &str = r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https";
    for sub in ["UserChoiceLatest", "UserChoice"] {
        let key = format!("{BASE}\\{sub}");
        if let Some(prog_id) = command_stdout("reg", &["query", &key, "/v", "ProgId"])
            .and_then(|output| parse_reg_progid(&output))
        {
            return Some(prog_id);
        }
    }
    None
}

pub fn detect_default_chromium(platform: &str) -> Option<String> {
    let output = match platform {
        "darwin" => command_stdout(
            "defaults",
            &[
                "read",
                "com.apple.LaunchServices/com.apple.launchservices.secure",
                "LSHandlers",
            ],
        )
        .and_then(|dump| launchservices_https_handler(&dump)),
        "win32" | "windows" => detect_default_windows(),
        _ => command_stdout("xdg-settings", &["get", "default-web-browser"]),
    };
    output
        .and_then(|identifier| classify_default_browser(&identifier, platform))
        .map(str::to_owned)
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn real_profile_fallback_note(err: &str) -> String {
    format!(
        "{err} Using a fresh browser without the user's logins for this session instead; tell the user if the task needs their accounts."
    )
}

pub fn unsupported_reason(browser: Option<&str>) -> Option<String> {
    let prefix = "browser.use_real_profile is on, but ";
    match browser {
        None => Some(format!(
            "{prefix}your default browser is not a supported Chromium browser (Chrome, Edge, Brave, Brave Origin, Chromium). Real-profile browsing requires a Chromium default; set one or turn the toggle off."
        )),
        Some(UNSUPPORTED_CHANNEL) => Some(format!(
            "{prefix}your default browser is a pre-release Chromium channel (Beta / Dev / Canary), which real-profile browsing does not support. Set your default to a stable Chrome / Edge / Brave / Brave Origin / Chromium, or turn the toggle off."
        )),
        Some(_) => None,
    }
}

pub fn locked_profile_error(browser: &str, autoclose: bool) -> String {
    let message = if autoclose {
        format!(
            "{browser} is running and has its profile locked, so its login data can't be copied yet. Hermes can close it for you (this quits the browser — you'll lose unsaved tabs). Ask the user to confirm, then close it and retry; if it's still locked after that, they must fully quit it (including any background/tray instance)."
        )
    } else {
        format!(
            "{browser} is running and has its profile locked, so its login data can't be copied. Fully quit the browser (including any background/tray instance) and retry, or turn browser.use_real_profile off. (Enable browser.real_profile_autoclose to let Hermes offer to close it for you.)"
        )
    };
    format!("{PROFILE_LOCKED_PREFIX}{message}")
}

pub fn snapshot_error(err: &str) -> String {
    if let Some(rest) = err.strip_prefix(PROFILE_LOCKED_PREFIX) {
        return format!(
            "{rest} To close it (only after the user approves — it quits their browser and loses unsaved tabs), run: `hermes browser close-profile`; the next browser session then uses the profile."
        );
    }
    format!("browser.use_real_profile is on, but {err}")
}

fn unavailable_auth_dbs_error(browser: &str, failed: &[(String, String)]) -> String {
    let names = failed
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if failed.iter().all(|(_, reason)| reason == AUTH_DB_LOCKED) {
        return format!(
            "{browser} is running and holds the profile's {names} with a write lock, so their SQLite backup made no progress within five seconds. Hermes does not fall back to a raw file copy (it could lose committed logins). Fully quit {browser} (including any background instance) and retry, or turn browser.use_real_profile off."
        );
    }
    let details = failed
        .iter()
        .map(|(name, reason)| format!("{name}: {reason}"))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "could not read the '{browser}' profile's login data ({details}). Close {browser} and retry, or turn browser.use_real_profile off."
    )
}

fn looks_like_sqlite_database(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    file.read_exact(&mut header).is_ok() && header == *SQLITE_HEADER
}

/// Copy one auth file using SQLite's online-backup API for SQLite databases and a private
/// atomic file copy for plain files (e.g. `Preferences`). A failed backup never falls back to a
/// raw database copy. `clock` and `pause` are injectable so deadline behavior is deterministic.
pub fn copy_auth_file_with(
    source: &Path,
    destination: &Path,
    deadline: Duration,
    clock: &dyn Fn() -> Instant,
    pause: &dyn Fn(Duration),
) -> Result<(), String> {
    let base = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if !SQLITE_AUTH_DBS.contains(&base) || !looks_like_sqlite_database(source) {
        return copy_file_private(source, destination);
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        set_private_dir(parent);
    }
    let temporary = destination.with_extension("hermes-tmp");
    let _ = std::fs::remove_file(&temporary);
    let _ = std::fs::remove_file(format!("{}-wal", temporary.display()));
    let _ = std::fs::remove_file(format!("{}-shm", temporary.display()));
    let result = (|| -> Result<(), String> {
        let connection = rusqlite::Connection::open_with_flags(
            source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())?;
        let mut output =
            rusqlite::Connection::open(&temporary).map_err(|error| error.to_string())?;
        let backup = rusqlite::backup::Backup::new(&connection, &mut output)
            .map_err(|error| error.to_string())?;
        let started = clock();
        let mut last_remaining: Option<i32> = None;
        loop {
            let step = backup
                .step(AUTH_BACKUP_STEP_PAGES)
                .map_err(|error| error.to_string())?;
            let progress = backup.progress();
            let before = last_remaining.unwrap_or(progress.pagecount);
            last_remaining = Some(progress.remaining);
            match step {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More
                | rusqlite::backup::StepResult::Busy
                | rusqlite::backup::StepResult::Locked => {
                    let now = clock();
                    if now.saturating_duration_since(started) >= deadline {
                        if progress.remaining < before {
                            return Err(format!(
                                "SQLite backup exceeded {}s while still making progress",
                                deadline.as_secs_f64()
                            ));
                        }
                        return Err(AUTH_DB_LOCKED.to_owned());
                    }
                    if matches!(
                        step,
                        rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked
                    ) {
                        pause(AUTH_BACKUP_PAUSE);
                    }
                }
                _ => return Err(format!("SQLite backup step returned {step:?}")),
            }
        }
        drop(backup);
        output
            .execute_batch("PRAGMA journal_mode=DELETE;")
            .map_err(|error| error.to_string())?;
        drop(output);
        drop(connection);
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    set_private_file(&temporary);
    let destination_wal = format!("{}-wal", destination.display());
    let destination_shm = format!("{}-shm", destination.display());
    let _ = std::fs::remove_file(&destination_wal);
    let _ = std::fs::remove_file(&destination_shm);
    std::fs::rename(&temporary, destination).map_err(|error| error.to_string())?;
    set_private_file(destination);
    Ok(())
}

/// Production [`copy_auth_file_with`] using the real monotonic clock and a short retry pause.
pub fn copy_auth_file(source: &Path, destination: &Path, deadline: Duration) -> Result<(), String> {
    copy_auth_file_with(
        source,
        destination,
        deadline,
        &Instant::now,
        &std::thread::sleep,
    )
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Whether an entry name is excluded from a fresh profile tree copy.
pub fn should_ignore_snapshot_entry(name: &str) -> bool {
    SNAPSHOT_IGNORES
        .iter()
        .any(|pattern| glob_match(pattern, name))
        || SQLITE_AUTH_DBS.contains(&name)
}

/// Read `<source_root>/Local State` `profile.last_used` if that profile dir exists, else
/// `Default`.
pub fn last_used_profile(source_root: &Path) -> String {
    let fallback = || "Default".to_owned();
    let text = match std::fs::read_to_string(source_root.join("Local State")) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(_) => return fallback(),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return fallback();
    };
    let candidate = value
        .pointer("/profile/last_used")
        .and_then(Value::as_str)
        .unwrap_or("Default");
    if source_root.join(candidate).is_dir() {
        candidate.to_owned()
    } else {
        fallback()
    }
}

/// Resolve the active source profile dir name: an explicit `browser.real_profile_pin`
/// fails closed when missing (wrong-principal guard); otherwise `Local State` last_used.
pub fn resolve_source_profile(source_root: &Path, pin: Option<&str>) -> Result<String, String> {
    if let Some(pin) = pin.map(str::trim).filter(|value| !value.is_empty()) {
        if source_root.join(pin).is_dir() {
            return Ok(pin.to_owned());
        }
        return Err(format!(
            "browser.real_profile_pin is set to '{pin}' but that profile directory does not exist under {source_root:?}. Profile directories are named like 'Default' or 'Profile 2' — list them with: ls {source_root:?}. Fix the pin, or remove it to fall back to the last-used profile."
        ));
    }
    Ok(last_used_profile(source_root))
}

/// Default Windows-style lock probe: a cookie DB that cannot be opened for reading counts as
/// locked (POSIX browsers keep read access while running, so this stays false there).
pub fn cookie_db_locked(source_root: &Path, source_profile: &str) -> bool {
    for relative in ["Network/Cookies", "Cookies"] {
        let path = source_root.join(source_profile).join(relative);
        if !path.is_file() {
            continue;
        }
        return std::fs::File::open(&path).is_err();
    }
    false
}

fn set_private_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn set_private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn copy_file_private(source: &Path, destination: &Path) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        set_private_dir(parent);
    }
    let bytes = std::fs::read(source).map_err(|error| error.to_string())?;
    let temporary = destination.with_extension("hermes-tmp");
    std::fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;
    set_private_file(&temporary);
    std::fs::rename(&temporary, destination).map_err(|error| error.to_string())?;
    Ok(())
}

fn copy_profile_tree(
    source_default: &Path,
    destination_default: &Path,
    copied: &mut usize,
) -> Result<(), String> {
    std::fs::create_dir_all(destination_default).map_err(|error| error.to_string())?;
    set_private_dir(destination_default);
    let entries = match std::fs::read_dir(source_default) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if should_ignore_snapshot_entry(name_text) {
            continue;
        }
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let destination = destination_default.join(&name);
        if metadata.is_dir() {
            copy_profile_tree(&path, &destination, copied)?;
        } else if metadata.is_file() {
            copy_file_private(&path, &destination)?;
            *copied += 1;
        }
    }
    Ok(())
}

fn sync_local_state(
    source_root: &Path,
    copy_dir: &Path,
    source_profile: &str,
) -> Result<(), String> {
    let source = source_root.join("Local State");
    if !source.is_file() {
        return Ok(());
    }
    let destination = copy_dir.join("Local State");
    copy_file_private(&source, &destination)?;
    let text = match std::fs::read_to_string(&source) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(_) => return Ok(()),
    };
    let Ok(mut state) = serde_json::from_str::<Value>(&text) else {
        return Ok(());
    };
    if let Some(profile) = state.get_mut("profile").and_then(Value::as_object_mut) {
        if let Some(cache) = profile.get("info_cache").and_then(Value::as_object) {
            let source_entry = cache
                .get(source_profile)
                .or_else(|| cache.get("Default"))
                .cloned();
            if let Some(entry) = source_entry {
                let mut normalized = serde_json::Map::new();
                normalized.insert("Default".to_owned(), entry);
                profile.insert("info_cache".to_owned(), Value::Object(normalized));
            }
        }
        profile.insert("last_used".to_owned(), json!("Default"));
        profile.insert("last_active_profiles".to_owned(), json!(["Default"]));
    }
    std::fs::write(
        &destination,
        serde_json::to_string(&state).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    set_private_file(&destination);
    Ok(())
}

fn drop_singleton_leftovers(copy_dir: &Path) {
    for leftover in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let _ = std::fs::remove_file(copy_dir.join(leftover));
    }
}

fn snapshot_source(marker: &Path) -> Option<String> {
    std::fs::read_to_string(marker)
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

#[derive(Clone, Debug, Default)]
pub struct SnapshotOptions {
    pub pin: Option<String>,
    pub autoclose: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotReport {
    pub copy_dir: PathBuf,
    pub source_profile: String,
    /// True when a completed snapshot of the same source was reused because the live profile
    /// was locked by a running browser.
    pub reused: bool,
    pub copied_files: usize,
}

/// Snapshot the active Chromium profile into `copy_dir` (`Default/`, `Local State`,
/// completion marker). `locked` is an injectable probe (normally [`cookie_db_locked`]).
/// A locked live profile reuses a completed snapshot of the same source, otherwise fails
/// with the `[profile-locked]` prefix; a partial first copy is rebuilt from scratch.
pub fn snapshot_real_profile(
    source_root: &Path,
    copy_dir: &Path,
    browser: &str,
    options: &SnapshotOptions,
    locked: &dyn Fn(&Path) -> bool,
) -> Result<SnapshotReport, String> {
    if !source_root.is_dir() {
        return Err(format!(
            "profile directory for '{browser}' was not found ({source_root:?}). Launch that browser at least once, or turn browser.use_real_profile off."
        ));
    }
    let source_profile = resolve_source_profile(source_root, options.pin.as_deref())?;
    let marker = copy_dir.join(SNAPSHOT_DONE_MARKER);
    let populated = marker.is_file();
    let same_source =
        populated && snapshot_source(&marker).as_deref() == Some(source_profile.as_str());
    if locked(&source_root.join(&source_profile)) {
        if same_source {
            drop_singleton_leftovers(copy_dir);
            return Ok(SnapshotReport {
                copy_dir: copy_dir.to_path_buf(),
                source_profile,
                reused: true,
                copied_files: 0,
            });
        }
        return Err(locked_profile_error(browser, options.autoclose));
    }
    if populated && !same_source {
        let _ = std::fs::remove_file(&marker);
    }
    std::fs::create_dir_all(copy_dir).map_err(|error| error.to_string())?;
    if let Some(parent) = copy_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        set_private_dir(parent);
    }
    set_private_dir(copy_dir);
    sync_local_state(source_root, copy_dir, &source_profile)?;
    let source_default = source_root.join(&source_profile);
    let destination_default = copy_dir.join("Default");
    let mut copied_files = 0;
    if !populated {
        copy_profile_tree(&source_default, &destination_default, &mut copied_files)?;
    }
    let mut failed: Vec<(String, String)> = Vec::new();
    for relative in AUTH_REFRESH_PROFILE_FILES {
        let source = source_default.join(relative);
        if !source.is_file() {
            continue;
        }
        let destination = destination_default.join(relative);
        let base = Path::new(relative)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(relative);
        let session_db = SESSION_AUTH_DBS.contains(&base);
        let deadline = if session_db {
            AUTH_BACKUP_DEADLINE
        } else {
            OPTIONAL_AUTH_BACKUP_DEADLINE
        };
        if let Err(reason) = copy_auth_file(&source, &destination, deadline) {
            if session_db {
                failed.push(((*relative).to_owned(), reason));
            } else if SQLITE_AUTH_DBS.contains(&base) {
                // Locked password/autofill DBs are skipped so session cookies still copy.
                continue;
            }
        }
    }
    if !failed.is_empty() {
        return Err(unavailable_auth_dbs_error(browser, &failed));
    }
    drop_singleton_leftovers(copy_dir);
    let marker_temp = marker.with_extension("tmp");
    std::fs::write(&marker_temp, &source_profile).map_err(|error| error.to_string())?;
    set_private_file(&marker_temp);
    std::fs::rename(&marker_temp, &marker).map_err(|error| error.to_string())?;
    Ok(SnapshotReport {
        copy_dir: copy_dir.to_path_buf(),
        source_profile,
        reused: false,
        copied_files,
    })
}

/// Status summary for the profile's consented real-profile snapshot store.
pub fn real_profile_status(profile_root: &Path, browser: Option<&str>) -> Value {
    let browser = browser.filter(|value| is_real_profile_browser(value));
    let mut payload = json!({
        "supported_browsers": REAL_PROFILE_BROWSERS,
        "browser": browser,
        "snapshots": [],
    });
    let mut snapshots = Vec::new();
    for candidate in REAL_PROFILE_BROWSERS {
        let copy = real_profile_copy_dir(profile_root, candidate);
        if !copy.exists() {
            continue;
        }
        let marker = copy.join(SNAPSHOT_DONE_MARKER);
        snapshots.push(json!({
            "browser": candidate,
            "copy_dir": copy.display().to_string(),
            "snapshot_present": marker.is_file(),
            "source_profile": snapshot_source(&marker),
            "login_data_present": login_data_present(&copy),
        }));
    }
    payload["snapshots"] = Value::Array(snapshots);
    payload
}

/// Delete the real-profile snapshot store when consent is turned off (idempotent).
pub fn cleanup_real_profile_snapshots(profile_root: &Path) -> Result<bool, String> {
    let root = profile_root.join("browser-profile");
    if !root.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&root).map_err(|error| error.to_string())?;
    Ok(true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RealProfileLogin {
    pub origin_url: String,
    pub username: String,
}

pub fn login_data_present(copy_dir: &Path) -> bool {
    let base = copy_dir.join("Default");
    ["Login Data", "Login Data For Account"]
        .iter()
        .any(|name| base.join(name).is_file())
}

/// Read plaintext login metadata (`origin_url`, `username_value`) from the snapshot's
/// `Login Data` stores, skipping blocklisted entries and deduping on `(origin, username)`.
/// Only these columns are queried; the encrypted `password_value` is never read.
pub fn read_login_metadata(copy_dir: &Path) -> Result<Vec<RealProfileLogin>, String> {
    let base = copy_dir.join("Default");
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut out = Vec::new();
    for name in ["Login Data", "Login Data For Account"] {
        let path = base.join(name);
        if !path.is_file() {
            continue;
        }
        let Ok(connection) = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        let Ok(mut statement) = connection.prepare(
            "SELECT origin_url, username_value FROM logins WHERE blacklisted_by_user = 0 AND origin_url <> ''",
        ) else {
            continue;
        };
        let Ok(rows) = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            continue;
        };
        for row in rows.flatten() {
            let origin = row.0;
            let username = row.1;
            if origin.is_empty() {
                continue;
            }
            let key = (origin.clone(), username.clone());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(RealProfileLogin {
                origin_url: origin,
                username,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_profile(root: &Path) -> PathBuf {
        let chrome = root.join("Google").join("Chrome");
        let default = chrome.join("Profile 2");
        std::fs::create_dir_all(default.join("Network")).unwrap();
        std::fs::write(
            chrome.join("Local State"),
            json!({
                "profile": {
                    "last_used": "Profile 2",
                    "info_cache": {"Profile 2": {"name": "Work"}, "Default": {"name": "Other"}},
                    "last_active_profiles": ["Profile 2"]
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(default.join("Network/Cookies"), b"cookie-bytes").unwrap();
        std::fs::write(
            default.join("Preferences"),
            b"{\"homepage\":\"https://example.com\"}",
        )
        .unwrap();
        std::fs::write(default.join("History"), b"history").unwrap();
        std::fs::write(default.join("Login Data-wal"), b"wal").unwrap();
        std::fs::create_dir_all(default.join("Service Worker")).unwrap();
        std::fs::write(default.join("Service Worker/sw.js"), b"sw").unwrap();
        std::fs::create_dir_all(default.join("Extensions")).unwrap();
        std::fs::write(default.join("Extensions/ext.js"), b"ext").unwrap();
        let connection = rusqlite::Connection::open(default.join("Login Data")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE logins (origin_url TEXT, username_value TEXT, password_value BLOB, blacklisted_by_user INTEGER);
                 INSERT INTO logins VALUES ('https://example.com/login', 'me@example.com', x'deadbeef', 0);
                 INSERT INTO logins VALUES ('https://example.com/login', 'me@example.com', x'deadbeef', 0);
                 INSERT INTO logins VALUES ('https://blocked.example/', 'x', x'', 1);",
            )
            .unwrap();
        drop(connection);
        std::fs::write(chrome.join("SingletonLock"), b"lock").unwrap();
        chrome
    }

    #[test]
    fn default_browser_classification_checks_channels_first() {
        assert_eq!(
            classify_default_browser("ChromeHTML.ABC123", "win32"),
            Some("chrome")
        );
        assert_eq!(
            classify_default_browser("ChromeBHTML.X", "win32"),
            Some(UNSUPPORTED_CHANNEL)
        );
        assert_eq!(
            classify_default_browser("BraveOHTML", "win32"),
            Some("brave-origin")
        );
        assert_eq!(
            classify_default_browser("BraveHTML", "win32"),
            Some("brave")
        );
        assert_eq!(classify_default_browser("FirefoxURL", "win32"), None);
        assert_eq!(
            classify_default_browser("google-chrome.desktop", "linux"),
            Some("chrome")
        );
        assert_eq!(
            classify_default_browser("com.google.Chrome.desktop", "linux"),
            Some("chrome")
        );
        assert_eq!(
            classify_default_browser("google-chrome-beta.desktop", "linux"),
            Some(UNSUPPORTED_CHANNEL)
        );
        assert_eq!(
            classify_default_browser("brave-origin.desktop", "linux"),
            Some("brave-origin")
        );
        assert_eq!(
            classify_default_browser("brave-browser.desktop", "linux"),
            Some("brave")
        );
        assert_eq!(
            classify_default_browser("com.google.chrome", "darwin"),
            Some("chrome")
        );
        assert_eq!(
            classify_default_browser("com.google.chrome.beta", "darwin"),
            Some(UNSUPPORTED_CHANNEL)
        );
        assert_eq!(
            classify_default_browser("com.brave.browser.origin", "darwin"),
            Some("brave-origin")
        );
        assert_eq!(classify_default_browser("com.apple.Safari", "darwin"), None);
        assert!(
            unsupported_reason(None)
                .unwrap()
                .contains("not a supported Chromium")
        );
        assert!(
            unsupported_reason(Some(UNSUPPORTED_CHANNEL))
                .unwrap()
                .contains("pre-release")
        );
        assert!(unsupported_reason(Some("chrome")).is_none());
    }

    #[test]
    fn launchservices_parser_reads_https_handler_and_ignores_versions() {
        let dump = r#"
(
    {
        LSHandlerPreferredVersions = {
            LSHandlerRoleAll = "7559.97";
        };
        LSHandlerRoleAll = "com.google.Chrome";
        LSHandlerURLScheme = https;
    };
    {
        LSHandlerRoleAll = "com.apple.Safari";
        LSHandlerURLScheme = http;
    };
)"#;
        assert_eq!(
            launchservices_https_handler(dump).as_deref(),
            Some("com.google.chrome")
        );
        let safari = r#"
(
    {
        LSHandlerRoleAll = "com.apple.Safari";
        LSHandlerURLScheme = https;
    };
)"#;
        assert_eq!(
            launchservices_https_handler(safari).as_deref(),
            Some("com.apple.safari")
        );
    }

    #[test]
    fn chromium_executables_resolve_per_platform_tables() {
        let temp = tempfile::tempdir().unwrap();
        let bin_dir = temp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let linux_bin = bin_dir.join("google-chrome");
        fake_executable(&linux_bin);
        let env = RealProfileEnv {
            home: temp.path().join("home"),
            path: Some(std::ffi::OsString::from(
                bin_dir.to_string_lossy().into_owned(),
            )),
            ..RealProfileEnv::default()
        };
        assert_eq!(
            chromium_executable("chrome", "linux", &env),
            Some(linux_bin)
        );
        assert!(chromium_executable("firefox", "linux", &env).is_none());

        let local = temp.path().join("local");
        let win_bin = local
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe");
        std::fs::create_dir_all(win_bin.parent().unwrap()).unwrap();
        fake_executable(&win_bin);
        let win_env = RealProfileEnv {
            home: temp.path().join("home"),
            local_appdata: Some(local),
            program_files: Some(temp.path().join("pf")),
            program_files_x86: Some(temp.path().join("pf86")),
            path: None,
            ..RealProfileEnv::default()
        };
        assert_eq!(
            chromium_executable("edge", "win32", &win_env),
            Some(win_bin)
        );
        assert!(chromium_executable("brave-origin", "win32", &win_env).is_none());
        assert!(chromium_executable("firefox", "darwin", &env).is_none());
    }

    fn fake_executable(path: &Path) {
        std::fs::write(path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn windows_progid_parser_reads_reg_query_shapes() {
        assert_eq!(
            parse_reg_progid(
                "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\https\\UserChoice\\ProgId\r\n    ProgId    REG_SZ    ChromeHTML\r\n"
            )
            .as_deref(),
            Some("ChromeHTML")
        );
        assert_eq!(
            parse_reg_progid("    ProgId    REG_SZ    \"MSEdgeHTM\"\n").as_deref(),
            Some("MSEdgeHTM")
        );
        assert!(
            parse_reg_progid("ERROR: The system was unable to find the specified registry key")
                .is_none()
        );
    }

    #[test]
    fn profile_data_dirs_follow_platform_tables() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let env = RealProfileEnv {
            home: home.clone(),
            ..RealProfileEnv::default()
        };
        assert_eq!(
            real_profile_data_dir("chrome", "darwin", &env).unwrap(),
            home.join("Library")
                .join("Application Support")
                .join("Google")
                .join("Chrome")
        );
        assert_eq!(
            real_profile_data_dir("edge", "win32", &env).unwrap(),
            home.join("AppData")
                .join("Local")
                .join("Microsoft")
                .join("Edge")
                .join("User Data")
        );
        // Linux falls back to the native location when none exists.
        assert_eq!(
            real_profile_data_dir("brave-origin", "linux", &env).unwrap(),
            home.join(".config")
                .join("BraveSoftware")
                .join("Brave-Origin")
        );
        let snap = home
            .join("snap")
            .join("chromium")
            .join("common")
            .join("chromium");
        std::fs::create_dir_all(&snap).unwrap();
        assert_eq!(
            real_profile_data_dir("chromium", "linux", &env).unwrap(),
            snap
        );
        assert!(real_profile_data_dir("firefox", "linux", &env).is_none());
    }

    #[test]
    fn snapshot_copies_auth_files_prunes_caches_and_normalizes_local_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        let source = fixture_profile(&root);
        let copy = temp
            .path()
            .join("profile")
            .join("browser-profile")
            .join("chrome");
        let report = snapshot_real_profile(
            &source,
            &copy,
            "chrome",
            &SnapshotOptions::default(),
            &|_| false,
        )
        .unwrap();
        assert_eq!(report.source_profile, "Profile 2");
        assert!(!report.reused);
        assert!(copy.join("Default/Network/Cookies").is_file());
        assert!(copy.join("Default/Preferences").is_file());
        assert!(copy.join("Default/Login Data").is_file());
        assert!(!copy.join("Default/History").exists());
        assert!(!copy.join("Default/Login Data-wal").exists());
        assert!(!copy.join("Default/Service Worker").exists());
        assert!(!copy.join("Default/Extensions").exists());
        assert!(!copy.join("SingletonLock").exists());
        let marker = std::fs::read_to_string(copy.join(SNAPSHOT_DONE_MARKER)).unwrap();
        assert_eq!(marker, "Profile 2");
        let local: Value =
            serde_json::from_str(&std::fs::read_to_string(copy.join("Local State")).unwrap())
                .unwrap();
        assert_eq!(local["profile"]["last_used"], "Default");
        assert_eq!(local["profile"]["last_active_profiles"], json!(["Default"]));
        assert_eq!(local["profile"]["info_cache"]["Default"]["name"], "Work");
        assert!(local["profile"]["info_cache"].get("Profile 2").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(copy.join("Default/Network/Cookies"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let logins = read_login_metadata(&copy).unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].origin_url, "https://example.com/login");
        assert_eq!(logins[0].username, "me@example.com");
        assert!(login_data_present(&copy));
    }

    #[test]
    fn sqlite_online_backup_preserves_committed_wal_rows_and_no_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let default = temp.path().join("source/Default");
        std::fs::create_dir_all(default.join("Network")).unwrap();
        let source = default.join("Network/Cookies");
        let writer = rusqlite::Connection::open(&source).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE cookies (host_key TEXT, name TEXT);
                 INSERT INTO cookies VALUES ('example.test', 'sid');
                 INSERT INTO cookies VALUES ('example.test', 'theme');",
            )
            .unwrap();
        // Keep the writer connection open so the committed rows still live in the WAL.
        let destination = temp.path().join("copy/Default/Network/Cookies");
        copy_auth_file(&source, &destination, AUTH_BACKUP_DEADLINE).unwrap();
        drop(writer);
        assert!(
            !temp
                .path()
                .join("copy/Default/Network/Cookies-wal")
                .exists()
        );
        assert!(
            !temp
                .path()
                .join("copy/Default/Network/Cookies-shm")
                .exists()
        );
        let connection = rusqlite::Connection::open(&destination).unwrap();
        let count: i64 = connection
            .query_row("SELECT count(*) FROM cookies", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn sqlite_online_backup_times_out_with_locked_reason_and_never_raw_copies() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("Default/Cookies");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        {
            let connection = rusqlite::Connection::open(&source).unwrap();
            connection
                .execute_batch(
                    "PRAGMA journal_mode=DELETE;
                     CREATE TABLE cookies (name TEXT);
                     INSERT INTO cookies VALUES ('sid');",
                )
                .unwrap();
        }
        let locker = rusqlite::Connection::open(&source).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let destination = temp.path().join("copy/Default/Cookies");
        let base = Instant::now();
        let ticks = std::cell::Cell::new(0u32);
        let clock = || {
            let tick = ticks.get();
            ticks.set(tick + 1);
            base + Duration::from_secs(u64::from(tick) * 10)
        };
        let no_pause = |_duration: Duration| {};
        let error = copy_auth_file_with(
            &source,
            &destination,
            Duration::from_secs(5),
            &clock,
            &no_pause,
        )
        .unwrap_err();
        assert_eq!(error, AUTH_DB_LOCKED, "{error}");
        assert!(!destination.exists());
        assert!(!temp.path().join("copy/Default/Cookies.hermes-tmp").exists());
        locker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn auth_backup_failure_messages_name_session_db_and_reason() {
        let locked = unavailable_auth_dbs_error(
            "chrome",
            &[("Network/Cookies".to_owned(), AUTH_DB_LOCKED.to_owned())],
        );
        assert!(locked.contains("Network/Cookies"), "{locked}");
        assert!(
            locked.contains("does not fall back to a raw file copy"),
            "{locked}"
        );
        let unreadable = unavailable_auth_dbs_error(
            "brave",
            &[(
                "Network/Cookies".to_owned(),
                "database is locked".to_owned(),
            )],
        );
        assert!(
            unreadable.contains("Network/Cookies: database is locked"),
            "{unreadable}"
        );
        assert!(unreadable.contains("Close brave"), "{unreadable}");
    }

    #[test]
    fn locked_profile_reuses_same_snapshot_and_fails_closed_otherwise() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        let source = fixture_profile(&root);
        let copy = temp
            .path()
            .join("profile")
            .join("browser-profile")
            .join("chrome");
        let locked_err = snapshot_real_profile(
            &source,
            &copy,
            "chrome",
            &SnapshotOptions::default(),
            &|_| true,
        )
        .unwrap_err();
        assert!(
            locked_err.starts_with(PROFILE_LOCKED_PREFIX),
            "{locked_err}"
        );
        assert!(snapshot_error(&locked_err).contains("hermes browser close-profile"));
        // Complete a snapshot, then lock: the same source copy is reused.
        snapshot_real_profile(
            &source,
            &copy,
            "chrome",
            &SnapshotOptions::default(),
            &|_| false,
        )
        .unwrap();
        let reused = snapshot_real_profile(
            &source,
            &copy,
            "chrome",
            &SnapshotOptions::default(),
            &|_| true,
        )
        .unwrap();
        assert!(reused.reused);
        // A pin naming a different, missing profile fails closed before the snapshot.
        let pin_error = snapshot_real_profile(
            &source,
            &copy,
            "chrome",
            &SnapshotOptions {
                pin: Some("Profile 9".into()),
                autoclose: true,
            },
            &|_| false,
        )
        .unwrap_err();
        assert!(pin_error.contains("real_profile_pin"), "{pin_error}");
        // Cleanup removes the whole store.
        assert!(cleanup_real_profile_snapshots(&temp.path().join("profile")).unwrap());
        assert!(!copy.exists());
        assert!(!cleanup_real_profile_snapshots(&temp.path().join("profile")).unwrap());
    }

    #[test]
    fn pick_and_fallback_notes_helpers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        let source = fixture_profile(&root);
        assert_eq!(last_used_profile(&source), "Profile 2");
        assert_eq!(
            resolve_source_profile(&source, Some("Profile 2")).unwrap(),
            "Profile 2"
        );
        assert!(resolve_source_profile(&source, Some("Missing")).is_err());
        std::fs::write(
            source.join("Local State"),
            r#"{"profile":{"last_used":"Missing"}}"#,
        )
        .unwrap();
        assert_eq!(last_used_profile(&source), "Default");
        let note = real_profile_fallback_note("failed");
        assert!(note.contains("fresh browser without the user's logins"));
        assert!(should_ignore_snapshot_entry("GPUCache"));
        assert!(should_ignore_snapshot_entry("Cookies"));
        assert!(!should_ignore_snapshot_entry("Preferences"));
    }
}
