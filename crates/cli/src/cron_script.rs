//! Cron pre-run / no-agent script execution and wake gate.
//!
//! Ports the security-relevant core of `cron/scheduler_script.py`: profile-confined script
//! resolution, extension/interpreter dispatch, bounded timeout, cancellation, lossy output
//! decoding, secret redaction and provider-env scrubbing. Process-tree escalation and managed
//! Python store bootstraps are gaps documented in the scheduler parity notes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Provider / messaging credentials stripped from cron script children (upstream
/// `_STATIC_PROVIDER_ENV_BLOCKLIST`, reduced to the stable identifiers relevant to this port).
const BLOCKED_ENV: &[&str] = &[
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
    let raw_name = expanded
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = raw_name.strip_suffix(".exe").unwrap_or(&raw_name);
    let not_python = !(name == "python"
        || name == "python3"
        || (name.starts_with("python3.") && name[8..].chars().all(|c| c.is_ascii_digit())));
    if not_python || name.starts_with("pythonw") {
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
    document
        .get("terminal")
        .and_then(|terminal| terminal.get("env_passthrough"))
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|name| {
                    !name.is_empty()
                        && !name.starts_with("HERMES_")
                        && !BLOCKED_ENV.contains(&name.to_ascii_uppercase().as_str())
                })
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn script_command(
    root: &Path,
    path: &Path,
    interpreter: Option<&str>,
) -> std::result::Result<Command, String> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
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
    } else {
        let python = python_executable(root, interpreter)?;
        let mut command = Command::new(python);
        command.arg(path);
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
        if !blocked_env(&key) {
            command.env(key, value);
        }
    }
    // Bridge the owning profile home and apply its explicit `terminal.env_passthrough` overlay
    // from the profile dotenv scope (values are resolved per profile, never another profile's).
    command.env("HERMES_HOME", root);
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    for name in passthrough_names(root) {
        if let Some(value) = profile_env
            .resolve(&name, |key| std::env::var(key).ok())
            .or_else(|| std::env::var(&name).ok())
        {
            command.env(name, value);
        }
    }
    Ok(command)
}

/// Kill the direct child and, on Unix, its whole process group so backgrounded grandchildren
/// cannot keep pipes open or keep running after a cancel/timeout.
async fn kill_script_group(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status()
            .await;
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
}
