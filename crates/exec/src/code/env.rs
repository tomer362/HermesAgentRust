//! Child environment scrubbing and interpreter selection for `execute_code`
//! (upstream `tools/code_execution_env.py`).
//!
//! Rules, in order: explicit passthrough names (already filtered for provider credentials;
//! an explicit opt-in overrides the secret-substring block as upstream's `is_env_passthrough`
//! precedence does), secret-substring block, safe prefixes / local toolchain names / exact
//! operational `HERMES_*` allowlist / Windows OS-essential names. Delegated-child Kanban
//! identity is scrubbed while preserving the inheritance fence marker, DB/board location and
//! the upstream `HERMES_DELEGATED_CHILD_CONTEXT` marker.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use hermes_config::code_execution::ExecutionMode;

pub const SAFE_ENV_PREFIXES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_",
    "TERM",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SHELL",
    "LOGNAME",
    "XDG_",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "CONDA",
];
pub const SECRET_SUBSTRINGS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "PASSWD",
    "AUTH",
    "DSN",
    "WEBHOOK",
    "CREDS",
    "BEARER",
    "APIKEY",
    "COOKIE",
];
pub const HERMES_CHILD_ALLOWED: &[&str] = &[
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_DELEGATED_CHILD_CONTEXT",
];

/// Windows-only names the CRT and Winsock need before a child can even call
/// `socket.socket()` (`WinError 10106` when `SystemRoot`/`mswsock.dll` lookup is lost) or
/// start `cmd.exe` / resolve its own profile paths. The secret-substring block still runs
/// first so credential-shaped names can never ride the allowlist.
pub const WINDOWS_ESSENTIAL_ENV_VARS: &[&str] = &[
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "PUBLIC",
    "ALLUSERSPROFILE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    "USERDOMAIN",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "COMPUTERNAME",
];

const KANBAN_ENV_KEYS: &[&str] = &[
    "HERMES_KANBAN_TASK",
    "HERMES_KANBAN_RUN_ID",
    "HERMES_KANBAN_CLAIM_LOCK",
    "HERMES_KANBAN_GOAL_MODE",
    "HERMES_KANBAN_GOAL_MAX_TURNS",
];

/// Hermes-managed provider/messaging credentials refused even when named in
/// `terminal.env_passthrough` (upstream GHSA-rhgp-j443-p4rf, reduced static blocklist).
const PROVIDER_ENV_BLOCKLIST: &[&str] = &[
    "OPENAI_BASE_URL",
    "OPENAI_API_KEY",
    "OPENAI_API_BASE",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_TOKEN",
    "LLM_MODEL",
    "GOOGLE_API_KEY",
    "GEMINI_API_KEY",
    "GEMINI_BASE_URL",
    "DEEPSEEK_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "TOGETHER_API_KEY",
    "PERPLEXITY_API_KEY",
    "COHERE_API_KEY",
    "FIREWORKS_API_KEY",
    "XAI_API_KEY",
    "HELICONE_API_KEY",
    "PARALLEL_API_KEY",
    "FIRECRAWL_API_KEY",
    "TELEGRAM_HOME_CHANNEL",
    "TELEGRAM_BOT_TOKEN",
    "DISCORD_HOME_CHANNEL",
    "DISCORD_BOT_TOKEN",
    "SLACK_HOME_CHANNEL",
    "SLACK_BOT_TOKEN",
    "EMAIL_PASSWORD",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITHUB_APP_PRIVATE_KEY_PATH",
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "DAYTONA_API_KEY",
    "VERCEL_TOKEN",
    "NOUS_API_KEY",
    "QWEN_API_KEY",
    "HERMES_ANON_API_SECRET",
    "HERMES_DASHBOARD_SESSION_TOKEN",
    "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD",
    "HERMES_DASHBOARD_BASIC_AUTH_SECRET",
    "HERMES_DASHBOARD_DRAIN_SECRET",
    "HERMES_MEET_REALTIME_KEY",
    "HERMES_RUST_API_KEY",
];

/// Extra child-env policy supplied by the host/profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChildEnvPolicy {
    /// Explicitly declared passthrough names (`terminal.env_passthrough`, skill opt-ins).
    pub passthrough: BTreeSet<String>,
    /// Local session toolchain names that travel even when not covered by a safe prefix.
    pub toolchain: BTreeSet<String>,
}

/// Upstream `is_secret_env_name`: credential-shaped names blocked regardless of allowlists.
pub fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_SUBSTRINGS
        .iter()
        .any(|fragment| upper.contains(fragment))
}

/// Upstream `_is_hermes_provider_credential`: provider/messaging/internal credentials that
/// `env_passthrough` must never forward into sandbox children.
pub fn is_provider_credential(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if PROVIDER_ENV_BLOCKLIST.contains(&upper.as_str()) || upper.starts_with("HERMES_") {
        return true;
    }
    if upper.starts_with("BUZZ_") || upper.starts_with("GATEWAY_RELAY_") {
        return true;
    }
    upper.starts_with("AUXILIARY_") && (upper.ends_with("_API_KEY") || upper.ends_with("_BASE_URL"))
}

/// Filter raw configured passthrough names with the upstream security checks.
pub fn filter_env_passthrough<I>(names: I) -> BTreeSet<String>
where
    I: IntoIterator<Item = String>,
{
    names
        .into_iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && !is_provider_credential(name))
        .collect()
}

fn canonical_name(name: &str, is_windows: bool) -> String {
    if is_windows {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    }
}

fn delegated_scrub(scrubbed: &mut BTreeMap<String, String>) {
    let marker_present = scrubbed
        .get("HERMES_DELEGATED_CHILD_CONTEXT")
        .is_some_and(|value| !value.is_empty())
        || scrubbed.contains_key("HERMES_KANBAN_TASK")
        || scrubbed
            .get("HERMES_DELEGATED_CHILD_PROCESS_CONTEXT")
            .is_some_and(|value| !value.is_empty());
    if !marker_present {
        return;
    }
    let marker = scrubbed
        .get("HERMES_DELEGATED_CHILD_CONTEXT")
        .filter(|value| !value.is_empty() && value.as_str() != "1")
        .cloned()
        .unwrap_or_else(|| "1".to_owned());
    let db = scrubbed.get("HERMES_KANBAN_DB").cloned();
    let board = scrubbed.get("HERMES_KANBAN_BOARD").cloned();
    for key in KANBAN_ENV_KEYS {
        scrubbed.remove(*key);
    }
    if scrubbed.get("HERMES_SESSION_SOURCE").map(String::as_str) == Some("kanban") {
        scrubbed.remove("HERMES_SESSION_SOURCE");
    }
    scrubbed.insert("HERMES_DELEGATED_CHILD_CONTEXT".to_owned(), marker);
    if let Some(value) = db {
        scrubbed.insert("HERMES_KANBAN_DB".to_owned(), value);
    }
    if let Some(value) = board {
        scrubbed.insert("HERMES_KANBAN_BOARD".to_owned(), value);
    }
}

/// Scrub a child environment with the default policy for the current platform.
pub fn scrub_child_env<I>(source: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    scrub_child_env_for(source, cfg!(windows))
}

/// Platform-parameterised scrub used by tests to pin Windows behaviour on every host.
pub(crate) fn scrub_child_env_for<I>(source: I, is_windows: bool) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    scrub_child_env_with_policy(source, &ChildEnvPolicy::default(), is_windows)
}

/// Full scrub matching upstream `_scrub_child_env` (passthrough precedence, toolchain names,
/// secret block, safe prefixes, operational HERMES_* exact allowlist, Windows essentials, and
/// delegated-child Kanban scrubbing).
pub fn scrub_child_env_with_policy<I>(
    source: I,
    policy: &ChildEnvPolicy,
    is_windows: bool,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let source: BTreeMap<String, String> = source.into_iter().collect();
    let passthrough_upper: BTreeSet<String> = policy
        .passthrough
        .iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    let toolchain_upper: BTreeSet<String> = policy
        .toolchain
        .iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    let source_delegated_marker = source
        .get("HERMES_DELEGATED_CHILD_CONTEXT")
        .filter(|value| !value.is_empty())
        .cloned();
    let source_has_delegated = source_delegated_marker.is_some()
        || source.contains_key("HERMES_KANBAN_TASK")
        || source
            .get("HERMES_DELEGATED_CHILD_PROCESS_CONTEXT")
            .is_some_and(|value| !value.is_empty());
    let preserved_db = source_has_delegated
        .then(|| source.get("HERMES_KANBAN_DB").cloned())
        .flatten();
    let preserved_board = source_has_delegated
        .then(|| source.get("HERMES_KANBAN_BOARD").cloned())
        .flatten();

    let mut scrubbed = BTreeMap::new();
    for (name, value) in source {
        let upper = name.to_ascii_uppercase();
        let is_passthrough = policy.passthrough.contains(&name)
            || (is_windows && passthrough_upper.contains(&upper));
        if is_passthrough && !is_provider_credential(&name) {
            scrubbed.insert(canonical_name(&name, is_windows), value);
            continue;
        }
        if is_secret_env_name(&name) {
            continue;
        }
        let safe_prefix = SAFE_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix) || (is_windows && upper.starts_with(prefix)));
        let toolchain =
            policy.toolchain.contains(&name) || (is_windows && toolchain_upper.contains(&upper));
        let hermes_allowed = HERMES_CHILD_ALLOWED.contains(&name.as_str())
            || (is_windows && HERMES_CHILD_ALLOWED.contains(&upper.as_str()));
        let windows_essential = is_windows && WINDOWS_ESSENTIAL_ENV_VARS.contains(&upper.as_str());
        let tz = name == "TZ" || (is_windows && upper == "TZ");
        if safe_prefix || toolchain || hermes_allowed || windows_essential || tz {
            scrubbed.insert(canonical_name(&name, is_windows), value);
        }
    }
    if source_has_delegated {
        if let Some(value) = source_delegated_marker {
            scrubbed.insert("HERMES_DELEGATED_CHILD_CONTEXT".to_owned(), value);
        }
        if let Some(value) = preserved_db {
            scrubbed.insert("HERMES_KANBAN_DB".to_owned(), value);
        }
        if let Some(value) = preserved_board {
            scrubbed.insert("HERMES_KANBAN_BOARD".to_owned(), value);
        }
    }
    delegated_scrub(&mut scrubbed);
    scrubbed
}

fn find_on_path_in(names: &[&str], path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path = path_var?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if executable_file(&candidate) {
                return Some(candidate);
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{name}.exe"));
                if executable_file(&exe) {
                    return Some(exe);
                }
            }
        }
    }
    None
}

pub(crate) fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    find_on_path_in(names, std::env::var_os("PATH").as_deref())
}

fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !path.is_file() {
            return false;
        }
        path.metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Upstream's Python 3.8+ interpreter probe (the RPC stubs need 3.8+).
const PYTHON_VERSION_PROBE: &str = "import sys; sys.exit(0 if sys.version_info >= (3, 8) else 1)";
const PYTHON_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

static PYTHON_PROBE_CACHE: LazyLock<Mutex<HashMap<PathBuf, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run `python -c` with a bounded wait. `None` means the interpreter could not be
/// spawned or timed out (transient; retried next call); `Some(false)` is a real
/// compatibility verdict.
fn spawn_python_probe(path: &Path) -> Option<bool> {
    let mut command = std::process::Command::new(path);
    command
        .arg("-c")
        .arg(PYTHON_VERSION_PROBE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + PYTHON_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                // Production-only bounded wait; tests inject a deterministic probe.
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn probe_cached_with(
    cache: &Mutex<HashMap<PathBuf, bool>>,
    path: &Path,
    probe: &dyn Fn(&Path) -> Option<bool>,
) -> Option<bool> {
    if let Some(value) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(path)
        .copied()
    {
        return Some(value);
    }
    let outcome = probe(path)?;
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf(), outcome);
    Some(outcome)
}

fn python_probe(path: &Path) -> Option<bool> {
    probe_cached_with(&PYTHON_PROBE_CACHE, path, &spawn_python_probe)
}

fn project_interpreter_with(
    env: &dyn Fn(&str) -> Option<String>,
    probe: &dyn Fn(&Path) -> Option<bool>,
) -> Option<PathBuf> {
    for variable in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        let Some(raw) = env(variable) else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let prefix = PathBuf::from(raw);
        let candidates = if cfg!(windows) {
            vec![
                prefix.join("Scripts").join("python.exe"),
                prefix.join("Scripts").join("python3.exe"),
            ]
        } else {
            vec![
                prefix.join("bin").join("python"),
                prefix.join("bin").join("python3"),
            ]
        };
        for candidate in candidates {
            if !executable_file(&candidate) {
                continue;
            }
            if probe(&candidate).unwrap_or(false) {
                return Some(candidate);
            }
            // A broken or Python < 3.8 project interpreter falls back immediately;
            // an unrelated CONDA_PREFIX must not replace it.
            return None;
        }
    }
    None
}

fn resolve_python_with(
    mode: ExecutionMode,
    override_path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    path_lookup: &dyn Fn(&[&str]) -> Option<PathBuf>,
    probe: &dyn Fn(&Path) -> Option<bool>,
) -> Result<PathBuf, String> {
    if let Some(path) = override_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "Python 3 is not available at the configured interpreter {}.",
            path.display()
        ));
    }
    let interpreter = if mode == ExecutionMode::Project {
        project_interpreter_with(env, probe)
    } else {
        None
    }
    .or_else(|| path_lookup(&["python3", "python"]));
    interpreter.ok_or_else(|| {
        "Python 3 is not available in the local terminal environment. Install Python to use execute_code.".to_owned()
    })
}

pub(crate) fn resolve_python(
    mode: ExecutionMode,
    override_path: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_python_with(
        mode,
        override_path,
        &|name| std::env::var(name).ok(),
        &find_on_path,
        &python_probe,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_scrubbing_blocks_credentials_and_keeps_safe_names() {
        let source = [
            ("OPENAI_API_KEY", "secret"),
            ("MY_TOKEN", "secret"),
            ("DB_PASSWORD", "secret"),
            ("HERMES_BASE_URL", "dropped"),
            ("HERMES_PROFILE", "kept"),
            ("PATH", "/usr/bin"),
            ("TZ", "UTC"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env(source);
        assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
        assert!(!scrubbed.contains_key("MY_TOKEN"));
        assert!(!scrubbed.contains_key("DB_PASSWORD"));
        assert!(!scrubbed.contains_key("HERMES_BASE_URL"));
        assert_eq!(
            scrubbed.get("HERMES_PROFILE").map(String::as_str),
            Some("kept")
        );
        assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(scrubbed.get("TZ").map(String::as_str), Some("UTC"));
    }

    #[test]
    fn windows_essential_env_survives_scrubbing_without_leaking_credentials() {
        let source = [
            ("SystemRoot", r"C:\Windows"),
            ("Path", r"C:\Windows\System32;C:\Python"),
            ("ComSpec", r"C:\Windows\System32\cmd.exe"),
            ("USERPROFILE", r"C:\Users\runner"),
            ("APPDATA", r"C:\Users\runner\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\runner\AppData\Local"),
            ("PROGRAMFILES(X86)", r"C:\Program Files (x86)"),
            ("TEMP", r"C:\Users\runner\AppData\Local\Temp"),
            ("OPENAI_API_KEY", "secret"),
            ("SYSTEMROOT_KEY", "secret"),
            ("USERPROFILE_TOKEN", "secret"),
            ("HERMES_BASE_URL", "dropped"),
            ("hermes_profile", "kept"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env_for(source, true);
        assert_eq!(
            scrubbed.get("SYSTEMROOT").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert_eq!(
            scrubbed.get("PATH").map(String::as_str),
            Some(r"C:\Windows\System32;C:\Python")
        );
        assert_eq!(
            scrubbed.get("COMSPEC").map(String::as_str),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        assert!(scrubbed.contains_key("USERPROFILE"));
        assert!(scrubbed.contains_key("APPDATA"));
        assert!(scrubbed.contains_key("LOCALAPPDATA"));
        assert!(scrubbed.contains_key("PROGRAMFILES(X86)"));
        assert!(scrubbed.contains_key("TEMP"));
        assert_eq!(
            scrubbed.get("HERMES_PROFILE").map(String::as_str),
            Some("kept")
        );
        for blocked in [
            "OPENAI_API_KEY",
            "SYSTEMROOT_KEY",
            "USERPROFILE_TOKEN",
            "HERMES_BASE_URL",
        ] {
            assert!(!scrubbed.contains_key(blocked), "{blocked}");
        }
        let unix_source = [("SystemRoot", r"C:\Windows"), ("Path", "/usr/bin")]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let unix = scrub_child_env_for(unix_source, false);
        assert!(!unix.contains_key("SystemRoot"));
        assert!(!unix.contains_key("Path"));
    }

    #[test]
    fn env_scrub_delegated_child_strips_kanban_identity_but_keeps_fence_and_location() {
        let source = [
            ("HERMES_DELEGATED_CHILD_CONTEXT", "/fenced/board"),
            ("HERMES_KANBAN_TASK", "t_parent"),
            ("HERMES_KANBAN_RUN_ID", "run-1"),
            ("HERMES_KANBAN_CLAIM_LOCK", "lock"),
            ("HERMES_KANBAN_DB", "/fenced/board/kanban.db"),
            ("HERMES_KANBAN_BOARD", "board-a"),
            ("HERMES_SESSION_SOURCE", "kanban"),
            ("HERMES_KANBAN_GOAL_MODE", "1"),
            ("HERMES_KANBAN_GOAL_MAX_TURNS", "3"),
            ("HERMES_BASE_URL", "https://x"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env_for(source, false);
        assert_eq!(
            scrubbed
                .get("HERMES_DELEGATED_CHILD_CONTEXT")
                .map(String::as_str),
            Some("/fenced/board")
        );
        assert_eq!(
            scrubbed.get("HERMES_KANBAN_DB").map(String::as_str),
            Some("/fenced/board/kanban.db")
        );
        assert_eq!(
            scrubbed.get("HERMES_KANBAN_BOARD").map(String::as_str),
            Some("board-a")
        );
        for removed in [
            "HERMES_KANBAN_TASK",
            "HERMES_KANBAN_RUN_ID",
            "HERMES_KANBAN_CLAIM_LOCK",
            "HERMES_KANBAN_GOAL_MODE",
            "HERMES_KANBAN_GOAL_MAX_TURNS",
            "HERMES_SESSION_SOURCE",
            "HERMES_BASE_URL",
        ] {
            assert!(!scrubbed.contains_key(removed), "{removed}");
        }
    }

    #[test]
    fn env_scrub_passthrough_precedence_and_provider_credential_refusal() {
        let policy = ChildEnvPolicy {
            passthrough: filter_env_passthrough(
                [
                    "MY_SERVICE_DSN",
                    "TENOR_API_KEY",
                    "OPENAI_API_KEY",
                    "BUZZ_PRIVATE_KEY",
                    "HERMES_PROFILE",
                    " RANDOM_X ",
                ]
                .into_iter()
                .map(str::to_owned),
            ),
            ..ChildEnvPolicy::default()
        };
        assert!(policy.passthrough.contains("MY_SERVICE_DSN"));
        assert!(policy.passthrough.contains("TENOR_API_KEY"));
        assert!(!policy.passthrough.contains("OPENAI_API_KEY"));
        assert!(!policy.passthrough.contains("BUZZ_PRIVATE_KEY"));
        assert!(!policy.passthrough.contains("HERMES_PROFILE"));
        let source = [
            ("MY_SERVICE_DSN", "dsn-value"),
            ("TENOR_API_KEY", "tenor-value"),
            ("OPENAI_API_KEY", "openai-secret"),
            ("BUZZ_PRIVATE_KEY", "buzz-secret"),
            ("RANDOM_X", "unknown"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env_with_policy(source, &policy, false);
        assert_eq!(
            scrubbed.get("MY_SERVICE_DSN").map(String::as_str),
            Some("dsn-value")
        );
        assert_eq!(
            scrubbed.get("TENOR_API_KEY").map(String::as_str),
            Some("tenor-value")
        );
        assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
        assert!(!scrubbed.contains_key("BUZZ_PRIVATE_KEY"));
        assert_eq!(
            scrubbed.get("RANDOM_X").map(String::as_str),
            Some("unknown")
        );
        assert!(scrubbed.contains_key("PATH"));
    }

    #[test]
    fn toolchain_names_pass_without_becoming_a_blanket_prefix() {
        let mut policy = ChildEnvPolicy::default();
        policy.toolchain.insert("GOPATH".to_owned());
        let source = [
            ("GOPATH", "/go"),
            ("GOROOT", "/usr/local/go"),
            ("NODE_AUTH_TOKEN", "x"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env_with_policy(source, &policy, false);
        assert_eq!(scrubbed.get("GOPATH").map(String::as_str), Some("/go"));
        assert!(!scrubbed.contains_key("GOROOT"));
        assert!(!scrubbed.contains_key("NODE_AUTH_TOKEN"));
    }

    fn fake_python(root: &Path) -> PathBuf {
        let path = if cfg!(windows) {
            root.join("Scripts").join("python.exe")
        } else {
            root.join("bin").join("python")
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn project_interpreter_uses_a_passing_python38_probe_and_falls_back_otherwise() {
        let temporary = tempfile::tempdir().unwrap();
        let venv = temporary.path().join("venv");
        let candidate = fake_python(&venv);
        let fallback = PathBuf::from("/system/python3");
        let env = |name: &str| (name == "VIRTUAL_ENV").then(|| venv.to_string_lossy().into_owned());
        let lookup = |_: &[&str]| Some(fallback.clone());

        let usable = |_: &Path| Some(true);
        assert_eq!(
            resolve_python_with(ExecutionMode::Project, None, &env, &lookup, &usable).unwrap(),
            candidate
        );
        assert_eq!(
            resolve_python_with(ExecutionMode::Strict, None, &env, &lookup, &usable).unwrap(),
            fallback,
            "strict mode ignores the project interpreter"
        );

        let incompatible = |_: &Path| Some(false);
        assert_eq!(
            resolve_python_with(ExecutionMode::Project, None, &env, &lookup, &incompatible)
                .unwrap(),
            fallback
        );
        let broken = |_: &Path| None;
        assert_eq!(
            resolve_python_with(ExecutionMode::Project, None, &env, &lookup, &broken).unwrap(),
            fallback
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o644)).unwrap();
            let uncalled = |_: &Path| panic!("non-executable candidates must not be probed");
            assert_eq!(
                resolve_python_with(ExecutionMode::Project, None, &env, &lookup, &uncalled)
                    .unwrap(),
                fallback
            );
        }
    }

    #[test]
    fn broken_venv_does_not_fall_through_to_conda_and_override_error_is_unchanged() {
        let temporary = tempfile::tempdir().unwrap();
        let venv = temporary.path().join("venv");
        let conda = temporary.path().join("conda");
        let _ = fake_python(&venv);
        let conda_python = fake_python(&conda);
        let fallback = PathBuf::from("/system/python3");
        let env = |name: &str| match name {
            "VIRTUAL_ENV" => Some(venv.to_string_lossy().into_owned()),
            "CONDA_PREFIX" => Some(conda.to_string_lossy().into_owned()),
            _ => None,
        };
        let lookup = |_: &[&str]| Some(fallback.clone());
        let rejected = |path: &Path| {
            assert_ne!(
                path, conda_python,
                "CONDA_PREFIX must not replace a broken venv"
            );
            Some(false)
        };
        assert_eq!(
            resolve_python_with(ExecutionMode::Project, None, &env, &lookup, &rejected).unwrap(),
            fallback
        );
        let error = resolve_python_with(
            ExecutionMode::Project,
            Some(Path::new("/missing/python")),
            &env,
            &lookup,
            &|_| Some(true),
        )
        .unwrap_err();
        assert!(error.contains("Python 3 is not available at the configured interpreter"));
    }

    #[test]
    fn python_probe_retries_transient_failure_and_caches_real_verdicts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = Mutex::new(HashMap::new());
        let calls = AtomicUsize::new(0);
        let path = Path::new("/opt/venv/bin/python");
        let transient_then_usable = |_: &Path| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            match call {
                0 => None,
                _ => Some(true),
            }
        };
        assert_eq!(
            probe_cached_with(&cache, path, &transient_then_usable),
            None
        );
        assert_eq!(
            probe_cached_with(&cache, path, &transient_then_usable),
            Some(true)
        );
        assert_eq!(
            probe_cached_with(&cache, path, &transient_then_usable),
            Some(true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let calls = AtomicUsize::new(0);
        let old = |_: &Path| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(false)
        };
        let other = Path::new("/usr/bin/python3");
        assert_eq!(probe_cached_with(&cache, other, &old), Some(false));
        assert_eq!(probe_cached_with(&cache, other, &old), Some(false));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
