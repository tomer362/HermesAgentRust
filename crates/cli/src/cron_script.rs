//! Cron pre-run / no-agent script execution and wake gate.
//!
//! Ports the security-relevant core of `cron/scheduler_script.py`: profile-confined script
//! resolution, extension/interpreter dispatch, bounded timeout, cancellation, lossy output
//! decoding, secret redaction and provider-env scrubbing. Managed-store POSIX installs run Python
//! scripts on the selected dependency venv interpreter through the `-c` bootstrap with the
//! lazy-install overlay and inherited Python path variables isolated. Process-tree escalation and
//! the Windows managed-store overlay remain gaps documented in the scheduler parity notes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Provider / messaging credentials stripped from cron script children (upstream
/// `_STATIC_PROVIDER_ENV_BLOCKLIST` plus the adapter/config key families).
const BLOCKED_ENV: &[&str] = &[
    "GATEWAY_STATUS_REPORT_URL",
    "GATEWAY_RELAY_SLEEP_URL",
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
    "VERTEX_CREDENTIALS_PATH",
    "GOOGLE_APPLICATION_CREDENTIALS",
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
    "FIRECRAWL_API_URL",
    "TELEGRAM_HOME_CHANNEL",
    "TELEGRAM_HOME_CHANNEL_NAME",
    "TELEGRAM_BOT_TOKEN",
    "TELEGRAM_ALLOWED_USERS",
    "DISCORD_HOME_CHANNEL",
    "DISCORD_HOME_CHANNEL_NAME",
    "DISCORD_BOT_TOKEN",
    "DISCORD_REQUIRE_MENTION",
    "DISCORD_FREE_RESPONSE_CHANNELS",
    "DISCORD_AUTO_THREAD",
    "SLACK_HOME_CHANNEL",
    "SLACK_HOME_CHANNEL_NAME",
    "SLACK_ALLOWED_USERS",
    "SLACK_BOT_TOKEN",
    "WHATSAPP_ENABLED",
    "WHATSAPP_MODE",
    "WHATSAPP_ALLOWED_USERS",
    "SIGNAL_HTTP_URL",
    "SIGNAL_ACCOUNT",
    "SIGNAL_ALLOWED_USERS",
    "SIGNAL_GROUP_ALLOWED_USERS",
    "SIGNAL_HOME_CHANNEL",
    "SIGNAL_HOME_CHANNEL_NAME",
    "SIGNAL_IGNORE_STORIES",
    "EMAIL_ADDRESS",
    "EMAIL_PASSWORD",
    "EMAIL_IMAP_HOST",
    "EMAIL_SMTP_HOST",
    "EMAIL_HOME_ADDRESS",
    "EMAIL_HOME_ADDRESS_NAME",
    "HERMES_DASHBOARD_SESSION_TOKEN",
    "HERMES_TUI_SIDECAR_URL",
    "HERMES_TUI_GATEWAY_URL",
    "OSC7577_TOKEN",
    "GATEWAY_ALLOWED_USERS",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITHUB_APP_ID",
    "GITHUB_APP_PRIVATE_KEY_PATH",
    "GITHUB_APP_INSTALLATION_ID",
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "DAYTONA_API_KEY",
    "GATEWAY_RELAY_ID",
    "GATEWAY_RELAY_SECRET",
    "GATEWAY_RELAY_DELIVERY_KEY",
    "VERCEL_OIDC_TOKEN",
    "VERCEL_TOKEN",
    "VERCEL_PROJECT_ID",
    "VERCEL_TEAM_ID",
    "NOUS_API_KEY",
    "QWEN_API_KEY",
    "HERMES_ANON_API_SECRET",
    "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD",
    "HERMES_DASHBOARD_BASIC_AUTH_SECRET",
    "HERMES_DASHBOARD_DRAIN_SECRET",
    "HERMES_DASHBOARD_OIDC_CLIENT_SECRET",
    "HERMES_MEET_REALTIME_KEY",
    "HERMES_RUST_API_KEY",
    "AWS_BEARER_TOKEN_BEDROCK",
    "BRV_API_KEY",
    "RETAINDB_API_KEY",
    "RETAINDB_BASE_URL",
    "MSGRAPH_CLIENT_SECRET",
    "MSGRAPH_WEBHOOK_CLIENT_STATE",
    "QQ_STT_API_KEY",
    "QQ_CLIENT_SECRET",
    "FEISHU_ENCRYPT_KEY",
    "FEISHU_VERIFICATION_TOKEN",
    "YUANBAO_APP_KEY",
    "BWS_ACCESS_TOKEN",
    "OP_SERVICE_ACCOUNT_TOKEN",
];

fn blocked_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    BLOCKED_ENV.contains(&upper.as_str())
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_BOT_TOKEN")
}

/// Resolve a job script confined to `<profile>/scripts/`.
pub fn resolve_script_path(root: &Path, script: &str) -> std::result::Result<PathBuf, String> {
    if script.contains('\0') {
        return Err(format!(
            "Blocked: script path contains a NUL byte: {script:?}"
        ));
    }
    let raw = script.trim();
    if raw.is_empty() {
        return Err("Script path is empty".to_owned());
    }
    let scripts_dir = root.join("scripts");
    let _ = std::fs::create_dir_all(&scripts_dir);
    let scripts_canonical = std::fs::canonicalize(&scripts_dir)
        .map_err(|error| format!("Unable to resolve scripts directory: {error}"))?;
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| "Unable to expand '~' in script path".to_owned())?;
        PathBuf::from(home).join(rest)
    } else if raw == "~" {
        return Err("Script path is not a file: ~".to_owned());
    } else {
        PathBuf::from(raw)
    };
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        scripts_dir.join(expanded)
    };
    let resolved = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    if !resolved.starts_with(&scripts_canonical) {
        return Err(format!(
            "Blocked: script path resolves outside the scripts directory ({}): {script:?}",
            scripts_canonical.display()
        ));
    }
    if !resolved.exists() {
        return Err(format!(
            "Script not found: {}. Cron scripts are looked up only in this profile's folder ({}); if the job was copied from another profile, copy the script there too, or edit the job with `hermes cron edit`.",
            resolved.display(),
            scripts_canonical.display()
        ));
    }
    let metadata = std::fs::symlink_metadata(&resolved)
        .map_err(|error| format!("Unable to inspect script: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!("Script path is not a file: {}", resolved.display()));
    }
    Ok(resolved)
}

fn validate_python_interpreter(raw: &str) -> std::result::Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("Interpreter is empty".to_owned());
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| "Unable to expand '~' in interpreter path".to_owned())?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() {
        return Err(format!(
            "Interpreter must be an absolute or ~-prefixed path (got {raw:?}). Bare names like 'python3' are not stable across PATH changes."
        ));
    }
    let metadata =
        std::fs::metadata(&expanded).map_err(|_| format!("Interpreter not found: {raw}"))?;
    if !metadata.is_file() {
        return Err(format!(
            "Interpreter path is not a file: {}",
            expanded.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "Interpreter is not executable: {}",
                expanded.display()
            ));
        }
    }
    let raw_name = expanded
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let resolved_name = std::fs::canonicalize(&expanded)
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let looks_python = |name: &str| {
        let name = name.strip_suffix(".exe").unwrap_or(name);
        !name.starts_with("pythonw")
            && (name == "python"
                || name == "python3"
                || (name.starts_with("python3.") && name[8..].chars().all(|c| c.is_ascii_digit())))
    };
    if !looks_python(&raw_name) || !resolved_name.is_empty() && !looks_python(&resolved_name) {
        return Err(format!(
            "Interpreter must be a Python executable (python, python3, python3.12, ...): {}",
            expanded.display()
        ));
    }
    Ok(expanded.display().to_string())
}

fn bash_executable() -> std::ffi::OsString {
    #[cfg(windows)]
    {
        for base in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Ok(dir) = std::env::var(base) {
                let candidate = Path::new(&dir).join("Git").join("bin").join("bash.exe");
                if candidate.is_file() {
                    return candidate.into_os_string();
                }
            }
        }
    }
    "bash".into()
}

fn script_working_dir(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    #[cfg(windows)]
    {
        let text = parent.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    }
    #[cfg(not(windows))]
    {
        parent.to_path_buf()
    }
}

/// Upstream `scheduler_script._posix_cron_script_argv`: run a cron `.py` script on the selected
/// dependency venv interpreter with the live checkout first while preserving `python script.py`
/// semantics (`sys.argv`, `__main__`, `sys.path[0]`, `PYTHONSAFEPATH`). The bootstrap lives in
/// `-c` so scripts that spawn foreign interpreters never inherit a `PYTHONPATH` pin.
const POSIX_CRON_SCRIPT_BOOTSTRAP: &str = r#"import importlib.machinery, os, sys, types
repo, script = sys.argv[1], sys.argv[2]
sys.argv = [script] + sys.argv[3:]
if sys.flags.safe_path:
    sys.path.insert(0, repo)
else:
    sys.path[0:1] = [os.path.dirname(script), repo]
main = types.ModuleType("__main__")
main.__file__ = script
main.__loader__ = importlib.machinery.SourceFileLoader("__main__", script)
main.__cached__ = None
main.__builtins__ = __builtins__
sys.modules["__main__"] = main
with open(script, "rb") as f:
    code = compile(f.read(), script, "exec")
exec(code, main.__dict__)
"#;

/// Managed-store env overlay disabling lazy source installs for the script's process tree
/// (upstream `_posix_cron_script_argv`).
const MANAGED_SCRIPT_ENV_OVERLAY: [(&str, &str); 1] = [("HERMES_DISABLE_LAZY_INSTALLS", "1")];

fn managed_install_key(repo_root: &Path) -> String {
    let canonical = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn managed_store_root(
    repo_root: &Path,
    dependency_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(runtime) = env("HERMES_RUNTIME_DIR")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(runtime);
    }
    let canonical = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    for directory in canonical.ancestors() {
        let stamp = directory.join("install-stamp.json");
        if !stamp.is_file() {
            continue;
        }
        let runtime_dir = std::fs::read_to_string(&stamp)
            .ok()
            .map(|text| text.trim_start_matches('\u{feff}').to_owned())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("runtimeDir")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        return match runtime_dir {
            Some(value) => {
                let path = PathBuf::from(value);
                if path.is_absolute() {
                    path
                } else {
                    stamp.parent().unwrap_or(directory).join(path)
                }
            }
            None => dependency_root.join("tools"),
        };
    }
    dependency_root.join("tools")
}

fn store_python_from_root(store: &Path) -> Option<PathBuf> {
    let source = std::fs::read_to_string(store.join("facts.json")).ok()?;
    let facts: Value = serde_json::from_str(source.trim_start_matches('\u{feff}')).ok()?;
    let entry = facts
        .get("packages")
        .and_then(|packages| packages.get("python"))
        .and_then(|python| python.get("entry"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())?;
    let relative = if cfg!(windows) {
        "python.exe"
    } else {
        "bin/python3"
    };
    let candidate = store.join(entry).join(relative);
    candidate.is_file().then_some(candidate)
}

fn resolve_store_python(
    repo_root: &Path,
    dependency_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let store = managed_store_root(repo_root, dependency_root, env);
    store_python_from_root(&store)
}

fn managed_install_state_dir(
    repo_root: &Path,
    dependency_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(named) = env("HERMES_INSTALL_STATE_DIR")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return named;
    }
    dependency_root
        .join("installs")
        .join(managed_install_key(repo_root))
}

fn committed_managed_venv(state: &Path) -> Result<Option<PathBuf>, String> {
    let facts_path = state.join("facts.json");
    if !facts_path.is_file() {
        return Ok(None);
    }
    let source = std::fs::read_to_string(&facts_path).map_err(|_| {
        format!(
            "cannot read dependency environment: {}",
            facts_path.display()
        )
    })?;
    let facts: Value =
        serde_json::from_str(source.trim_start_matches('\u{feff}')).map_err(|_| {
            format!(
                "cannot read dependency environment: {}",
                facts_path.display()
            )
        })?;
    let Some(value) = facts
        .get("packages")
        .and_then(|packages| packages.get("venv"))
        .and_then(|venv| venv.get("environment"))
    else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err("invalid dependency environment path".to_owned());
    };
    let environment = PathBuf::from(value);
    let environment = environment.canonicalize().map_err(|_| {
        format!(
            "dependency environment is missing or outside this install: {}",
            environment.display()
        )
    })?;
    let generations = state.join("environments").canonicalize().map_err(|_| {
        format!(
            "dependency environment is missing or outside this install: {}",
            environment.display()
        )
    })?;
    if !environment.starts_with(&generations) || !environment.join("pyvenv.cfg").is_file() {
        return Err(format!(
            "dependency environment is missing or outside this install: {}",
            environment.display()
        ));
    }
    Ok(Some(environment))
}

fn base_managed_venv(repo_root: &Path) -> PathBuf {
    let canonical = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    for name in ["venv", ".venv"] {
        let candidate = canonical.join(name);
        if candidate.is_dir() {
            return candidate;
        }
    }
    canonical.join("venv")
}

fn selected_managed_venv(
    repo_root: &Path,
    dependency_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let state = managed_install_state_dir(repo_root, dependency_root, env);
    Ok(committed_managed_venv(&state)?.unwrap_or_else(|| base_managed_venv(repo_root)))
}

fn venv_python_path(venv: &Path, windows: bool) -> PathBuf {
    if windows {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

fn resolve_script_project_root() -> PathBuf {
    for key in ["HERMES_PROJECT_ROOT", "HERMES_INSTALL_ROOT"] {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            return PathBuf::from(value);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for directory in exe.ancestors().skip(1) {
            if directory.join("install-stamp.json").is_file()
                || directory.join("pyproject.toml").is_file()
                || directory.join("pm").join("environments.py").is_file()
            {
                return directory.to_path_buf();
            }
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn dependency_root_for_profile(root: &Path) -> PathBuf {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        return root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.to_path_buf());
    }
    root.to_path_buf()
}

type ManagedScriptInvocation = Option<(Vec<String>, Vec<(String, String)>)>;

/// Upstream `_posix_cron_script_argv`: `Ok(None)` when this install has no managed store.
fn managed_posix_script_invocation(
    repo_root: &Path,
    dependency_root: &Path,
    script: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ManagedScriptInvocation, String> {
    if resolve_store_python(repo_root, dependency_root, env).is_none() {
        return Ok(None);
    }
    let venv = selected_managed_venv(repo_root, dependency_root, env)?;
    let python = venv_python_path(&venv, false);
    if !python.is_file() {
        return Err(format!(
            "dependency environment interpreter is missing: {}",
            python.display()
        ));
    }
    let repo = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let argv = vec![
        python.to_string_lossy().into_owned(),
        "-c".to_owned(),
        POSIX_CRON_SCRIPT_BOOTSTRAP.to_owned(),
        repo.to_string_lossy().into_owned(),
        script.to_string_lossy().into_owned(),
    ];
    let overlay = MANAGED_SCRIPT_ENV_OVERLAY
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    Ok(Some((argv, overlay)))
}

fn env_python_override(root: &Path) -> Option<String> {
    let env = hermes_config::credentials::ProfileEnv::load(root);
    for name in ["HERMES_MANAGED_PYTHON", "HERMES_PYTHON"] {
        let Some(raw) = env
            .resolve(name, |key| std::env::var(key).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if let Ok(validated) = validate_python_interpreter(&raw) {
            return Some(validated);
        }
    }
    None
}

fn python_name_ok(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name == "python"
        || name == "python3"
        || (name.starts_with("python3.") && name[8..].chars().all(|c| c.is_ascii_digit()))
        || name == "python.exe"
        || name == "python3.exe"
}

/// Bounded managed-Python selection: explicit job interpreter wins; then operator env
/// (`HERMES_MANAGED_PYTHON` / `HERMES_PYTHON`); then profile-local virtualenv candidates. Only a
/// regular file whose name looks like CPython is accepted, so a stray file cannot become the
/// script runner. Falls back to PATH `python3` on Unix / `python` on Windows.
fn python_executable(
    root: &Path,
    interpreter: Option<&str>,
) -> std::result::Result<String, String> {
    if let Some(interpreter) = interpreter.filter(|value| !value.trim().is_empty()) {
        return validate_python_interpreter(interpreter);
    }
    let env = hermes_config::credentials::ProfileEnv::load(root);
    for name in ["HERMES_MANAGED_PYTHON", "HERMES_PYTHON"] {
        let Some(raw) = env
            .resolve(name, |key| std::env::var(key).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if let Ok(validated) = validate_python_interpreter(&raw) {
            return Ok(validated);
        }
    }
    let candidates = if cfg!(windows) {
        vec![
            root.join("venv").join("Scripts").join("python.exe"),
            root.join(".venv").join("Scripts").join("python.exe"),
            root.join("python").join("python.exe"),
        ]
    } else {
        vec![
            root.join("venv").join("bin").join("python"),
            root.join(".venv").join("bin").join("python"),
            root.join("python").join("bin").join("python3"),
        ]
    };
    for candidate in candidates {
        if candidate.is_file()
            && python_name_ok(&candidate)
            && let Ok(validated) = validate_python_interpreter(&candidate.to_string_lossy())
        {
            return Ok(validated);
        }
    }
    Ok(if cfg!(windows) { "python" } else { "python3" }.to_owned())
}

/// `terminal.env_passthrough`: operator-listed names forwarded even when the default child-env
/// scrub would drop them. Hermes provider credentials stay refused (fail closed) as upstream's
/// `_is_hermes_provider_credential`.
fn passthrough_names(root: &Path) -> Vec<String> {
    let Ok(source) = hermes_config::profile_config::read_config(root) else {
        return Vec::new();
    };
    let Ok(document) = hermes_config::document::parse_document(&source) else {
        return Vec::new();
    };
    let items: Vec<String> = match document
        .get("terminal")
        .and_then(|terminal| terminal.get("env_passthrough"))
    {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(serde_json::Value::String(text)) => text
            .split([',', ' '])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter(|name| {
            valid_env_name(name)
                && !name.to_ascii_uppercase().starts_with("HERMES_")
                && !blocked_env(name)
        })
        .collect()
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Upstream `_windows_cron_python_invocation`: `pythonw.exe` discards captured output and uv venv
/// shims re-exec the base interpreter; return the real interpreter plus the venv env overlay.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_python_invocation(
    python_exe: &str,
    existing_pythonpath: Option<&str>,
) -> (String, Vec<(String, String)>) {
    let mut interpreter = PathBuf::from(python_exe);
    let venv_dir = interpreter
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let mut overlay = Vec::new();
    if interpreter
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("pythonw.exe"))
    {
        let sibling = interpreter.with_file_name("python.exe");
        if sibling.exists() {
            interpreter = sibling;
        }
    }
    let cfg = read_pyvenv_cfg(&venv_dir);
    let home = cfg.get("home").map(String::as_str).unwrap_or("");
    let site_packages = venv_dir.join("Lib").join("site-packages");
    if cfg.contains_key("uv") && !home.is_empty() {
        let base_python = Path::new(home).join("python.exe");
        if base_python.exists() && site_packages.exists() {
            interpreter = base_python;
            overlay.push((
                "VIRTUAL_ENV".to_owned(),
                venv_dir.to_string_lossy().into_owned(),
            ));
            let mut entries = vec![site_packages.to_string_lossy().into_owned()];
            if let Some(existing) = existing_pythonpath.filter(|value| !value.is_empty()) {
                entries.push(existing.to_owned());
            }
            overlay.push((
                "PYTHONPATH".to_owned(),
                std::env::join_paths(entries)
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ));
        }
    }
    (interpreter.to_string_lossy().into_owned(), overlay)
}

fn read_pyvenv_cfg(venv_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(venv_dir.join("pyvenv.cfg")) else {
        return std::collections::BTreeMap::new();
    };
    let text = text.trim_start_matches('\u{feff}');
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect()
}

/// Upstream `_windows_cron_bootstrap_argv`: process venv `.pth` files through `site.addsitedir`
/// while preserving `python script.py`'s `sys.path[0]` and `runpy.run_path` semantics.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_cron_bootstrap_argv(
    python_exe: &str,
    overlay: &[(String, String)],
    script_path: &str,
) -> Vec<String> {
    let site_packages = overlay
        .iter()
        .find(|(key, _)| key == "PYTHONPATH")
        .and_then(|(_, value)| {
            std::env::split_paths(value)
                .find(|path| path.file_name().is_some_and(|name| name == "site-packages"))
        })
        .or_else(|| {
            overlay
                .iter()
                .find(|(key, _)| key == "VIRTUAL_ENV")
                .map(|(_, value)| Path::new(value).join("Lib").join("site-packages"))
        });
    let Some(site_packages) = site_packages.filter(|path| path.is_dir()) else {
        return vec![python_exe.to_owned(), script_path.to_owned()];
    };
    let site = site_packages
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    let bootstrap = format!(
        "import os, runpy, site, sys;site.addsitedir('{site}');script = sys.argv[1];sys.argv = [script] + sys.argv[2:];sys.path.insert(0, os.path.dirname(os.path.abspath(script)));runpy.run_path(script, run_name='__main__')"
    );
    vec![
        python_exe.to_owned(),
        "-c".to_owned(),
        bootstrap,
        script_path.to_owned(),
    ]
}

fn collect_json_string_values(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.trim().to_owned()),
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_string_values(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values() {
                collect_json_string_values(item, out);
            }
        }
        _ => {}
    }
}

/// Env names the profile's `config.yaml` points a credential at (`key_env` / `api_key_env`
/// pointers and `${VAR}` refs in credential fields, excluding `mcp_servers`). Upstream
/// `_home_declared_key_env`: a custom endpoint's key can use an operator-chosen name that no
/// static provider registry knows, so scrub it by name from child processes.
fn config_declared_key_envs(root: &Path) -> Vec<String> {
    let Ok(source) = hermes_config::profile_config::read_config(root) else {
        return Vec::new();
    };
    let Ok(mut document) = hermes_config::document::parse_document(&source) else {
        return Vec::new();
    };
    if let Some(map) = document.as_object_mut() {
        map.remove("mcp_servers");
    }
    let mut names = Vec::new();
    fn env_refs_from_text(text: &str, names: &mut Vec<String>) {
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                break;
            };
            let name = after[..end]
                .trim()
                .strip_prefix("env:")
                .unwrap_or(after[..end].trim());
            if valid_env_name(name) {
                names.push(name.to_ascii_uppercase());
            }
            rest = &after[end + 1..];
        }
    }
    fn walk(value: &serde_json::Value, names: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    if matches!(key.as_str(), "key_env" | "api_key_env") {
                        let mut values = Vec::new();
                        collect_json_string_values(item, &mut values);
                        for value in values {
                            if valid_env_name(&value) {
                                names.push(value.to_ascii_uppercase());
                            }
                        }
                    }
                    let lower = key.to_ascii_lowercase();
                    if lower.contains("key")
                        || lower.contains("token")
                        || lower.contains("secret")
                        || lower.contains("password")
                        || lower.contains("credential")
                        || lower.contains("auth")
                    {
                        let mut values = Vec::new();
                        collect_json_string_values(item, &mut values);
                        for value in values {
                            env_refs_from_text(&value, names);
                        }
                    }
                    walk(item, names);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, names);
                }
            }
            _ => {}
        }
    }
    walk(&document, &mut names);
    names
}

fn script_command(
    root: &Path,
    path: &Path,
    interpreter: Option<&str>,
) -> std::result::Result<Command, String> {
    let repo_root = resolve_script_project_root();
    let dependency_root = dependency_root_for_profile(root);
    script_command_with_store(
        root,
        path,
        interpreter,
        &repo_root,
        &dependency_root,
        &|key| std::env::var(key).ok(),
    )
}

fn managed_env_is_isolated(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "PYTHONPATH" | "PYTHONHOME" | "VIRTUAL_ENV"
    )
}

fn script_command_with_store(
    root: &Path,
    path: &Path,
    interpreter: Option<&str>,
    repo_root: &Path,
    dependency_root: &Path,
    store_env: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<Command, String> {
    let declared_keys = config_declared_key_envs(root);
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut managed_isolation = false;
    let mut overlay: Vec<(String, String)> = Vec::new();
    let mut command = if matches!(ext.as_str(), "sh" | "bash") {
        let mut command = Command::new(bash_executable());
        let script_arg = if cfg!(windows) {
            let text = path.to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            let normalized = text.replace('\\', "/");
            let bytes = normalized.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let drive = (bytes[0] as char).to_ascii_lowercase();
                format!("/{drive}{}", &normalized[2..])
            } else {
                normalized
            }
        } else {
            path.to_string_lossy().into_owned()
        };
        command.arg(script_arg);
        command
    } else if interpreter.is_some_and(|value| !value.trim().is_empty()) {
        let python = python_executable(root, interpreter)?;
        let mut command = Command::new(python);
        command.arg(path);
        command
    } else if env_python_override(root).is_none() && !cfg!(windows) {
        match managed_posix_script_invocation(repo_root, dependency_root, path, store_env)? {
            Some((argv, managed_overlay)) => {
                managed_isolation = true;
                overlay = managed_overlay;
                let mut argv = argv.into_iter();
                let executable = argv.next().unwrap_or_default();
                let mut command = Command::new(executable);
                command.args(argv);
                command
            }
            None => {
                let python = python_executable(root, interpreter)?;
                let mut command = Command::new(python);
                command.arg(path);
                command
            }
        }
    } else {
        let python = python_executable(root, interpreter)?;
        let existing_pythonpath = std::env::var("PYTHONPATH").ok();
        let (python, windows_overlay) = if cfg!(windows) {
            windows_python_invocation(&python, existing_pythonpath.as_deref())
        } else {
            (python, Vec::new())
        };
        overlay = windows_overlay;
        let mut command = if cfg!(windows) && !overlay.is_empty() {
            let mut argv = windows_cron_bootstrap_argv(&python, &overlay, &path.to_string_lossy());
            let executable = argv.remove(0);
            let mut command = Command::new(executable);
            command.args(argv);
            command
        } else {
            let mut command = Command::new(python);
            command.arg(path);
            command
        };
        for (key, value) in &overlay {
            command.env(key, value);
        }
        command
    };
    command.current_dir(script_working_dir(path));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command.env_clear();
    for (key, value) in std::env::vars() {
        if managed_isolation && managed_env_is_isolated(&key) {
            continue;
        }
        if !blocked_env(&key) && !declared_keys.contains(&key.to_ascii_uppercase()) {
            command.env(key, value);
        }
    }
    // Bridge the owning profile home and apply its explicit `terminal.env_passthrough` overlay
    // from the profile dotenv scope (values are resolved per profile, never another profile's).
    command.env("HERMES_HOME", root);
    for (key, value) in &overlay {
        command.env(key, value);
    }
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    for name in passthrough_names(root) {
        if declared_keys.contains(&name.to_ascii_uppercase()) || blocked_env(&name) {
            continue;
        }
        if let Some(value) = profile_env
            .resolve(&name, |key| std::env::var(key).ok())
            .or_else(|| std::env::var(&name).ok())
        {
            command.env(name, value);
        }
    }
    Ok(command)
}

/// Kill the direct child and, on Unix, its whole process tree so backgrounded setsid
/// grandchildren cannot keep pipes open or keep running after a cancel/timeout.
async fn kill_script_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let descendants = descendant_pids(pid).await;
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        for descendant in descendants.into_iter().rev() {
            let _ = Command::new("kill")
                .arg("-KILL")
                .arg(descendant.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // `Child::kill` only terminates the direct bash.exe process on Windows; grandchildren
        // (for example `sleep`) survive while inheriting stdout/stderr pipes, which can keep
        // the parent runtime alive. Terminate the whole tree first.
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
}

/// Snapshot descendant pids via `ps` (POSIX); best-effort and bounded to the process tree.
#[cfg(unix)]
async fn descendant_pids(root: u32) -> Vec<u32> {
    let Ok(output) = Command::new("ps")
        .args(["-ax", "-o", "pid=,ppid="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
    else {
        return Vec::new();
    };
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        if pid != root && pid > 1 {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(parent) = stack.pop() {
        if let Some(next) = children.get(&parent) {
            for pid in next {
                out.push(*pid);
                stack.push(*pid);
            }
        }
    }
    out
}

/// Wake gate: false only if the last non-empty stdout line is JSON `{"wakeAgent": false}`.
pub fn parse_wake_gate(output: &str) -> bool {
    let Some(last) = output.lines().rev().find(|line| !line.trim().is_empty()) else {
        return true;
    };
    match serde_json::from_str::<serde_json::Value>(last.trim()) {
        Ok(serde_json::Value::Object(object)) => !matches!(
            object.get("wakeAgent"),
            Some(serde_json::Value::Bool(false))
        ),
        _ => true,
    }
}

/// Execute a cron script, returning `(success, output)`. Non-zero exits include stderr/stdout;
/// cancellation and timeout kill the direct child (descendant tree-kill is a documented gap).
pub async fn run_script(
    root: &Path,
    script: &str,
    workdir: Option<&str>,
    interpreter: Option<&str>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> (bool, String) {
    if let Some(entry) = hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(root) {
        return (false, entry.message());
    }
    let path = match resolve_script_path(root, script) {
        Ok(path) => path,
        Err(error) => return (false, error),
    };
    let mut command = match script_command(root, &path, interpreter) {
        Ok(command) => command,
        Err(error) => return (false, error),
    };
    if let Some(workdir) = workdir.filter(|value| !value.trim().is_empty()) {
        let candidate = PathBuf::from(workdir);
        if candidate.is_absolute() && candidate.is_dir() {
            command.current_dir(candidate);
        }
    }
    // Capture to temp files instead of pipes: on Windows, Tokio pipe reads are blocking
    // background tasks, and a surviving grandchild can keep the pipe open after a cancelled
    // direct child exits, delaying runtime shutdown until that grandchild finishes.
    let stdout_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => return (false, format!("Script capture failed: {error}")),
    };
    let stderr_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => return (false, format!("Script capture failed: {error}")),
    };
    let stdout_handle = match stdout_file.reopen() {
        Ok(handle) => handle,
        Err(error) => return (false, format!("Script capture failed: {error}")),
    };
    let stderr_handle = match stderr_file.reopen() {
        Ok(handle) => handle,
        Err(error) => return (false, format!("Script capture failed: {error}")),
    };
    command
        .stdout(Stdio::from(stdout_handle))
        .stderr(Stdio::from(stderr_handle));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (false, format!("Script execution failed: {error}")),
    };

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let (status, timed_out, cancelled) = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            kill_script_group(&mut child).await;
            (child.wait().await.ok(), false, true)
        }
        () = &mut deadline => {
            kill_script_group(&mut child).await;
            (child.wait().await.ok(), true, false)
        }
        status = child.wait() => (status.ok(), false, false),
    };
    let (stdout, stderr) = if cancelled || timed_out {
        (String::new(), String::new())
    } else {
        (
            String::from_utf8_lossy(&std::fs::read(stdout_file.path()).unwrap_or_default())
                .into_owned(),
            String::from_utf8_lossy(&std::fs::read(stderr_file.path()).unwrap_or_default())
                .into_owned(),
        )
    };
    let stdout = hermes_tools::redact::redact_sensitive_text(stdout.trim(), true);
    let stderr = hermes_tools::redact::redact_sensitive_text(stderr.trim(), true);

    if cancelled {
        return (false, "Script cancelled".to_owned());
    }
    if timed_out {
        return (
            false,
            format!(
                "Script timed out after {}s: {}",
                timeout.as_secs(),
                path.display()
            ),
        );
    }
    let code = status.and_then(|status| status.code()).unwrap_or(-1);
    if code != 0 {
        let mut parts = vec![format!("Script exited with code {code}")];
        if !stderr.is_empty() {
            parts.push(format!("stderr:\n{stderr}"));
        }
        if !stdout.is_empty() {
            parts.push(format!("stdout:\n{stdout}"));
        }
        return (false, parts.join("\n"));
    }
    (true, stdout)
}

pub fn validate_workdir(workdir: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(workdir) = workdir.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(workdir);
    if !path.is_absolute() {
        bail!("Cron workdir must be an absolute path (got '{workdir}')");
    }
    if !path.is_dir() {
        bail!("Cron workdir does not exist: {}", path.display());
    }
    Path::new(&path)
        .canonicalize()
        .map(Some)
        .context("resolve cron workdir")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_gate_uses_last_non_empty_json_line() {
        assert!(parse_wake_gate(""));
        assert!(!parse_wake_gate("hello\n{\"wakeAgent\": false}\n"));
        assert!(!parse_wake_gate("hello\n{\"wakeAgent\": false}\n\n"));
        assert!(parse_wake_gate(
            "{\"wakeAgent\": true}\n{\"wakeAgent\": false}\n{\"x\":1}"
        ));
        assert!(parse_wake_gate("not json"));
    }

    #[test]
    fn script_resolution_is_confined_to_profile_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/ok.sh"), "echo ok\n").unwrap();
        std::fs::write(dir.path().join("outside.sh"), "echo nope\n").unwrap();
        assert!(resolve_script_path(&root, "ok.sh").is_ok());
        let escaped = resolve_script_path(&root, "../outside.sh").unwrap_err();
        assert!(
            escaped.contains("outside") || escaped.contains("not found"),
            "{escaped}"
        );
        let absolute = resolve_script_path(&root, dir.path().join("outside.sh").to_str().unwrap())
            .unwrap_err();
        assert!(
            absolute.contains("outside the scripts directory"),
            "{absolute}"
        );
        let null = resolve_script_path(&root, "bad\0.sh").unwrap_err();
        assert!(null.contains("NUL"), "{null}");
    }

    #[tokio::test]
    async fn shell_scripts_return_lossy_redacted_output_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/hello.sh"), "echo hello\n").unwrap();
        std::fs::write(
            root.join("scripts/fail.sh"),
            "echo out; echo err >&2; exit 3\n",
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let (ok, output) = run_script(
            root,
            "hello.sh",
            None,
            None,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        if !ok {
            // Intermittent on Windows CI with an empty stderr: record which bash ran and
            // whether it starts at all, so the next failure identifies the cause.
            let bash = bash_executable();
            let probe = std::process::Command::new(&bash).arg("--version").output();
            panic!("{output}; bash={bash:?}; probe={probe:?}");
        }
        assert_eq!(output, "hello");
        let (ok, output) =
            run_script(root, "fail.sh", None, None, Duration::from_secs(5), &cancel).await;
        assert!(!ok);
        assert!(output.contains("code 3"), "{output}");
        assert!(output.contains("stderr"), "{output}");
    }

    #[tokio::test]
    async fn profile_env_passthrough_forwards_lists_and_refuses_provider_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "terminal:\n  env_passthrough: [CRON_TEST_PASSTHROUGH, OPENAI_API_KEY]\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".env"),
            "CRON_TEST_PASSTHROUGH=allowed-value\nOPENAI_API_KEY=sk-secret\n",
        )
        .unwrap();
        std::fs::write(
            root.join("scripts/env.sh"),
            "echo \"${CRON_TEST_PASSTHROUGH:-}:${OPENAI_API_KEY:-}:${HERMES_HOME:-}\"\n",
        )
        .unwrap();
        let (ok, output) = run_script(
            root,
            "env.sh",
            None,
            None,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert!(ok, "{output}");
        let expected_home = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let prefix = "allowed-value::";
        assert!(
            output.starts_with(prefix)
                && (output.contains(&expected_home.display().to_string())
                    || output.contains(&root.display().to_string())),
            "{output}"
        );
        assert!(!output.contains("sk-secret"), "{output}");
    }

    #[test]
    fn managed_python_selection_prefers_profile_candidate_then_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            python_executable(root, None).unwrap(),
            if cfg!(windows) { "python" } else { "python3" }
        );
        let candidate = if cfg!(windows) {
            root.join("venv").join("Scripts").join("python.exe")
        } else {
            root.join("venv").join("bin").join("python")
        };
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        std::fs::write(&candidate, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&candidate).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&candidate, permissions).unwrap();
        }
        assert_eq!(
            python_executable(root, None).unwrap(),
            candidate.display().to_string()
        );
        assert!(python_executable(root, Some("python3")).is_err());
    }

    #[test]
    fn configured_interpreter_validation_rejects_non_python_and_non_executable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plain = root.join("not_executable");
        std::fs::write(&plain, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            let error = validate_python_interpreter(plain.to_str().unwrap()).unwrap_err();
            assert!(error.contains("not executable"), "{error}");
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&plain).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&plain, permissions).unwrap();
        }
        let error = validate_python_interpreter(plain.to_str().unwrap()).unwrap_err();
        assert!(error.contains("must be a Python executable"), "{error}");

        let python = root.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        std::fs::write(&python, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&python).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&python, permissions).unwrap();
        }
        assert!(validate_python_interpreter(python.to_str().unwrap()).is_ok());

        let pythonw = root.join(if cfg!(windows) {
            "pythonw.exe"
        } else {
            "pythonw"
        });
        std::fs::write(&pythonw, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&pythonw).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&pythonw, permissions).unwrap();
        }
        let error = validate_python_interpreter(pythonw.to_str().unwrap()).unwrap_err();
        assert!(error.contains("must be a Python executable"), "{error}");
        #[cfg(unix)]
        {
            let bash_link = root.join("python3");
            std::os::unix::fs::symlink("/bin/sh", &bash_link).unwrap();
            let error = validate_python_interpreter(bash_link.to_str().unwrap()).unwrap_err();
            assert!(error.contains("must be a Python executable"), "{error}");
        }
    }

    #[test]
    fn windows_uv_venv_disables_launcher_and_builds_site_packages_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let venv = root.join("venv");
        let scripts_dir = venv.join("Scripts");
        let site_packages = venv.join("Lib").join("site-packages");
        let base = root.join("base");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::create_dir_all(&site_packages).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        let venv_python = scripts_dir.join("python.exe");
        let base_python = base.join("python.exe");
        std::fs::write(&venv_python, b"").unwrap();
        std::fs::write(&base_python, b"").unwrap();
        std::fs::write(
            venv.join("pyvenv.cfg"),
            format!("home = {}\nuv = true\n", base.display()),
        )
        .unwrap();
        let (interpreter, overlay) =
            windows_python_invocation(venv_python.to_str().unwrap(), Some("/existing/pythonpath"));
        assert_eq!(interpreter, base_python.to_string_lossy());
        assert!(
            overlay
                .iter()
                .any(|(key, value)| key == "VIRTUAL_ENV" && value == &venv.to_string_lossy())
        );
        let pythonpath = overlay
            .iter()
            .find(|(key, _)| key == "PYTHONPATH")
            .map(|(_, value)| value.as_str())
            .unwrap();
        assert!(pythonpath.contains(&site_packages.to_string_lossy().to_string()));
        assert!(pythonpath.contains("/existing/pythonpath"));
        let argv = windows_cron_bootstrap_argv(&interpreter, &overlay, "/scripts/probe.py");
        assert_eq!(argv[0], interpreter);
        assert_eq!(argv[1], "-c");
        assert!(argv[2].contains("site.addsitedir"));
        assert!(argv[2].contains("runpy.run_path"));
        assert_eq!(argv[3], "/scripts/probe.py");
        // Missing site-packages falls back to a plain invocation.
        let plain = windows_cron_bootstrap_argv("python.exe", &[], "/scripts/probe.py");
        assert_eq!(plain, vec!["python.exe", "/scripts/probe.py"]);
    }

    #[tokio::test]
    async fn provider_blocklist_and_profile_dotenv_values_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "terminal:\n  env_passthrough: [CUSTOM_PROFILE_ONLY]\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".env"),
            "CUSTOM_PROFILE_ONLY=from-profile\nOPENAI_API_KEY=sk-leak\n",
        )
        .unwrap();
        std::fs::write(
            root.join("scripts/probe.sh"),
            "echo \"${CUSTOM_PROFILE_ONLY:-unset}:${OPENAI_API_KEY:-unset}:${HERMES_TUI_GATEWAY_URL:-unset}\"\n",
        )
        .unwrap();
        let (ok, output) = run_script(
            root,
            "probe.sh",
            None,
            None,
            Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        assert!(ok, "{output}");
        assert_eq!(output, "from-profile:unset:unset");
    }

    #[cfg(unix)]
    #[test]
    fn managed_store_posix_bootstrap_uses_committed_venv_and_env_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let dependency = dir.path().join("home");
        let repo = dir.path().join("repo");
        let script = dir.path().join("scripts/probe.py");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "print('hi')\n").unwrap();

        // No store facts: no managed invocation (existing profile/PATH selection stays in charge).
        let none = managed_posix_script_invocation(&repo, &dependency, &script, &|_| None).unwrap();
        assert!(none.is_none());

        let store = dependency.join("tools");
        std::fs::create_dir_all(store.join("python/bin")).unwrap();
        std::fs::write(
            store.join("facts.json"),
            r#"{"packages":{"python":{"entry":"python"}}}"#,
        )
        .unwrap();
        let store_python = store.join("python/bin/python3");
        std::fs::write(&store_python, b"#!/bin/sh\n").unwrap();

        // Managed store but no dependency venv interpreter yet -> explicit error, not fallback.
        let missing =
            managed_posix_script_invocation(&repo, &dependency, &script, &|_| None).unwrap_err();
        assert!(
            missing.contains("dependency environment interpreter is missing"),
            "{missing}"
        );

        let state = dependency.join("installs").join(managed_install_key(&repo));
        let generation = state.join("environments/gen-1");
        std::fs::create_dir_all(generation.join("bin")).unwrap();
        std::fs::write(generation.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let venv_python = generation.join("bin/python");
        std::fs::write(&venv_python, b"#!/bin/sh\n").unwrap();
        std::fs::write(
            state.join("facts.json"),
            format!(
                "{{\"packages\":{{\"venv\":{{\"environment\":\"{}\"}}}}}}",
                generation.display()
            ),
        )
        .unwrap();

        let (argv, overlay) =
            managed_posix_script_invocation(&repo, &dependency, &script, &|_| None)
                .unwrap()
                .expect("managed invocation");
        assert_eq!(
            argv[0],
            venv_python.canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(argv[1], "-c");
        assert!(argv[2].contains("importlib.machinery, os, sys, types"));
        assert!(argv[2].contains("sys.flags.safe_path"));
        assert!(argv[2].contains("SourceFileLoader(\"__main__\", script)"));
        assert!(argv[2].contains("exec(code, main.__dict__)"));
        assert_eq!(argv[3], repo.canonicalize().unwrap().to_string_lossy());
        assert_eq!(argv[4], script.to_string_lossy());
        assert_eq!(
            overlay,
            vec![("HERMES_DISABLE_LAZY_INSTALLS".to_owned(), "1".to_owned())]
        );

        // The named launch-state directory overrides installs/<key>, and a legacy base venv works
        // when no committed generation is recorded.
        let named = dir.path().join("named-state");
        let named_generation = named.join("environments/gen-2");
        std::fs::create_dir_all(named_generation.join("bin")).unwrap();
        std::fs::write(named_generation.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        std::fs::write(named_generation.join("bin/python"), b"#!/bin/sh\n").unwrap();
        std::fs::write(
            named.join("facts.json"),
            format!(
                "{{\"packages\":{{\"venv\":{{\"environment\":\"{}\"}}}}}}",
                named_generation.display()
            ),
        )
        .unwrap();
        let named_env = |key: &str| {
            (key == "HERMES_INSTALL_STATE_DIR").then(|| named.to_string_lossy().into_owned())
        };
        let (named_argv, _) =
            managed_posix_script_invocation(&repo, &dependency, &script, &named_env)
                .unwrap()
                .unwrap();
        assert_eq!(
            named_argv[0],
            named_generation
                .join("bin/python")
                .canonicalize()
                .unwrap()
                .to_string_lossy()
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_store_script_command_applies_bootstrap_overlay_and_removes_inherited_python_env() {
        let dir = tempfile::tempdir().unwrap();
        let dependency = dir.path().join("home");
        let repo = dir.path().join("repo");
        let root = dir.path().join("profile");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("config.yaml"), "").unwrap();
        let script = root.join("scripts/probe.py");
        std::fs::write(&script, "print('hi')\n").unwrap();

        let store = dependency.join("tools");
        std::fs::create_dir_all(store.join("python/bin")).unwrap();
        std::fs::write(
            store.join("facts.json"),
            r#"{"packages":{"python":{"entry":"python"}}}"#,
        )
        .unwrap();
        std::fs::write(store.join("python/bin/python3"), b"#!/bin/sh\n").unwrap();
        let state = dependency.join("installs").join(managed_install_key(&repo));
        let generation = state.join("environments/gen-1");
        std::fs::create_dir_all(generation.join("bin")).unwrap();
        std::fs::write(generation.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let venv_python = generation.join("bin/python");
        std::fs::write(&venv_python, b"#!/bin/sh\n").unwrap();
        std::fs::write(
            state.join("facts.json"),
            format!(
                "{{\"packages\":{{\"venv\":{{\"environment\":\"{}\"}}}}}}",
                generation.display()
            ),
        )
        .unwrap();

        let command =
            script_command_with_store(&root, &script, None, &repo, &dependency, &|_| None).unwrap();
        let command = command.as_std();
        let program = command.get_program().to_string_lossy().into_owned();
        assert_eq!(
            program,
            venv_python.canonicalize().unwrap().to_string_lossy()
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "-c");
        assert!(args[1].contains("sys.path[0:1]"));
        assert_eq!(args[2], repo.canonicalize().unwrap().to_string_lossy());
        assert_eq!(args[3], script.to_string_lossy());
        let envs: std::collections::HashMap<String, String> = command
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        assert_eq!(
            envs.get("HERMES_DISABLE_LAZY_INSTALLS").map(String::as_str),
            Some("1")
        );
        for removed in ["PYTHONPATH", "PYTHONHOME", "VIRTUAL_ENV"] {
            assert!(!envs.contains_key(removed), "{removed} survived: {envs:?}");
            assert!(managed_env_is_isolated(removed));
        }
        assert_eq!(
            envs.get("HERMES_HOME").map(String::as_str),
            Some(root.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn timed_out_script_reports_the_timeout_instead_of_an_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/slow.sh"), "sleep 30\n").unwrap();
        let (ok, output) = run_script(
            root,
            "slow.sh",
            None,
            None,
            Duration::from_secs(1),
            &CancellationToken::new(),
        )
        .await;
        assert!(!ok);
        let path = resolve_script_path(root, "slow.sh").unwrap();
        assert_eq!(
            output,
            format!("Script timed out after 1s: {}", path.display())
        );
    }

    #[tokio::test]
    async fn marked_profile_cron_script_refuses_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        let marker = root.join("script-ran");
        std::fs::write(
            root.join("scripts/probe.sh"),
            format!("echo ran > {}\n", marker.display()),
        )
        .unwrap();
        hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
            root,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let (ok, output) = run_script(
            root,
            "probe.sh",
            None,
            None,
            Duration::from_secs(5),
            &cancel,
        )
        .await;
        assert!(!ok);
        assert!(output.contains("runs elsewhere"), "{output}");
        assert!(output.contains("sandbox-plugin"), "{output}");
        assert!(!marker.exists());
    }
}
