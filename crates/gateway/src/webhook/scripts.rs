//! Route script resolution, execution and payload transforms for the webhook adapter, ported
//! from upstream `gateway/platforms/webhook_filters.py` (`_resolve_script_path`,
//! `WebhookRouteProcessor.run_route_script`).
//!
//! Route scripts live under `<profile>/scripts/`, receive the JSON payload on stdin, and return
//! either a JSON object that replaces the payload, plain text attached as `script_output`, or a
//! veto (non-zero exit, empty/`[SILENT]` stdout, or a `[SILENT]`/`__hermes_ignore__` flag).
//! Subprocesses get a scrubbed environment and a bounded timeout; output is redacted before use.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

pub const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = 30;

/// Result of running a route filter/transform script.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptOutcome {
    /// Continue the webhook pipeline with the (possibly transformed) payload.
    Continue(Value),
    /// Drop the webhook event.
    Ignore { reason: String },
}

impl ScriptOutcome {
    pub fn ignored(&self) -> bool {
        matches!(self, Self::Ignore { .. })
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&base.join(path))
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Resolve a route script confined to `<profile_root>/scripts/`.
///
/// `~/.hermes/...` maps to the profile home (as upstream's `_resolve_profile_path`), relative
/// paths resolve under `scripts/`, and symlinks escaping `scripts/` are rejected.
pub fn resolve_script_path(profile_root: &Path, script_value: &str) -> Result<PathBuf, String> {
    if script_value.contains('\0') {
        return Err("script path contains a NUL byte".to_owned());
    }
    let raw = script_value.trim();
    if raw.is_empty() {
        return Err("script path is empty".to_owned());
    }
    let expanded = super::filters::expand_env_vars(raw);
    let profile_root = absolute_lexical(profile_root);
    let scripts_dir = profile_root.join("scripts");
    let scripts_canonical =
        std::fs::canonicalize(&scripts_dir).unwrap_or_else(|_| scripts_dir.clone());
    let candidate = if expanded == "~/.hermes" {
        profile_root.clone()
    } else if let Some(rest) = expanded.strip_prefix("~/.hermes/") {
        profile_root.join(rest)
    } else {
        let path = expand_tilde(&expanded);
        if path.is_absolute() {
            path
        } else {
            scripts_dir.join(path)
        }
    };
    let lexical = absolute_lexical(&candidate);
    if !lexical.starts_with(&scripts_dir) && !lexical.starts_with(&scripts_canonical) {
        return Err(format!(
            "script path resolves outside {}",
            scripts_dir.display()
        ));
    }
    if !lexical.exists() {
        return Err(format!("script not found: {}", lexical.display()));
    }
    let resolved = std::fs::canonicalize(&lexical)
        .map_err(|error| format!("script resolve failed: {error}"))?;
    if !resolved.starts_with(&scripts_canonical) {
        return Err(format!(
            "script path resolves outside {}",
            scripts_dir.display()
        ));
    }
    let metadata = std::fs::symlink_metadata(&resolved)
        .map_err(|error| format!("script inspect failed: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!("script path is not a file: {}", resolved.display()));
    }
    Ok(resolved)
}

fn blocked_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "GH_TOKEN"
            | "GITHUB_TOKEN"
            | "HERMES_DASHBOARD_SESSION_TOKEN"
            | "HERMES_DASHBOARD_DRAIN_SECRET"
            | "OP_SERVICE_ACCOUNT_TOKEN"
            | "BWS_ACCESS_TOKEN"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GATEWAY_RELAY_SECRET"
    ) || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_TOKEN")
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

fn python_looks_valid(path: &Path) -> bool {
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

fn python_executable(profile_root: &Path) -> String {
    let env = hermes_config::credentials::ProfileEnv::load(profile_root);
    for name in ["HERMES_MANAGED_PYTHON", "HERMES_PYTHON"] {
        if let Some(raw) = env
            .resolve(name, |key| std::env::var(key).ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            let path = PathBuf::from(&raw);
            if path.is_absolute() && path.is_file() && python_looks_valid(&path) {
                return raw;
            }
        }
    }
    let candidates = if cfg!(windows) {
        vec![
            profile_root.join("venv/Scripts/python.exe"),
            profile_root.join(".venv/Scripts/python.exe"),
            profile_root.join("python/python.exe"),
        ]
    } else {
        vec![
            profile_root.join("venv/bin/python"),
            profile_root.join(".venv/bin/python"),
            profile_root.join("python/bin/python3"),
        ]
    };
    for candidate in candidates {
        if candidate.is_file() && python_looks_valid(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    if cfg!(windows) {
        "python".to_owned()
    } else {
        "python3".to_owned()
    }
}

fn shell_script_arg(path: &Path) -> String {
    #[cfg(windows)]
    {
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
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn clean_script_path(path: &Path) -> String {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn script_working_dir(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let text = parent.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    }
    #[cfg(not(windows))]
    {
        path.parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    }
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn refused_passthrough(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    hermes_exec::is_provider_credential(name)
        || upper.starts_with("HERMES_")
        || matches!(
            upper.as_str(),
            "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "BWS_ACCESS_TOKEN"
                | "OP_SERVICE_ACCOUNT_TOKEN"
        )
}

/// `terminal.env_passthrough` overlay from the profile config, resolved through the profile's
/// dotenv scope. Provider/Hermes-managed credentials stay refused even when listed.
pub fn profile_env_passthrough(root: &Path) -> Vec<(String, String)> {
    let Ok(source) = hermes_config::profile_config::read_config(root) else {
        return Vec::new();
    };
    let Ok(document) = hermes_config::document::parse_document(&source) else {
        return Vec::new();
    };
    let names: Vec<String> = match document
        .get("terminal")
        .and_then(|terminal| terminal.get("env_passthrough"))
    {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|name| name.trim().to_owned())
            .collect(),
        Some(Value::String(text)) => text
            .split([',', ' '])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    let mut overlay = Vec::new();
    for name in names {
        if !valid_env_name(&name) || refused_passthrough(&name) {
            continue;
        }
        let value = profile_env
            .resolve(&name, |key| std::env::var(key).ok())
            .or_else(|| std::env::var(&name).ok())
            .filter(|value| !value.is_empty());
        if let Some(value) = value {
            overlay.push((name, value));
        }
    }
    overlay
}

/// Upstream Windows uv-venv launcher seam: `pythonw.exe` discards captured output and uv venv
/// shims re-exec the base interpreter. Return the real interpreter plus the venv env overlay.
pub fn windows_python_invocation(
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

/// Upstream Windows bootstrap argv: process venv `.pth` files through `site.addsitedir` while
/// preserving `python script.py`'s `sys.path[0]` and `runpy.run_path` semantics.
pub fn windows_bootstrap_argv(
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

fn script_command(profile_root: &Path, path: &Path) -> Result<Command, String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut python_overlay: Vec<(String, String)> = Vec::new();
    let mut command = if matches!(extension.as_str(), "sh" | "bash") {
        let mut command = Command::new(bash_executable());
        command.arg(shell_script_arg(path));
        command
    } else {
        let python = python_executable(profile_root);
        let clean_path = clean_script_path(path);
        let existing_pythonpath = std::env::var("PYTHONPATH").ok();
        let (python, overlay) = if cfg!(windows) {
            windows_python_invocation(&python, existing_pythonpath.as_deref())
        } else {
            (python, Vec::new())
        };
        python_overlay = overlay.clone();
        if cfg!(windows) && !overlay.is_empty() {
            let mut argv = windows_bootstrap_argv(&python, &overlay, &clean_path);
            let executable = argv.remove(0);
            let mut command = Command::new(executable);
            command.args(argv);
            command
        } else {
            let mut command = Command::new(python);
            command.arg(clean_path);
            command
        }
    };
    command.current_dir(script_working_dir(path));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command.env_clear();
    for (key, value) in std::env::vars() {
        if !blocked_env_name(&key) {
            command.env(key, value);
        }
    }
    for (key, value) in python_overlay {
        command.env(key, value);
    }
    // Bridge the owning profile home and apply its explicit `terminal.env_passthrough`
    // overlay resolved from the profile dotenv scope.
    command.env("HERMES_HOME", profile_root);
    for (name, value) in profile_env_passthrough(profile_root) {
        command.env(name, value);
    }
    Ok(command)
}

async fn kill_child(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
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

/// Run a route script with the configured timeout and decode its outcome.
pub async fn run_route_script(
    profile_root: Option<&Path>,
    script_value: &str,
    payload: &Value,
    timeout_seconds: u64,
) -> ScriptOutcome {
    let Some(profile_root) = profile_root else {
        eprintln!("[webhook] script ignored webhook: no profile home configured");
        return ScriptOutcome::Ignore {
            reason: "script path is unavailable without a profile home".to_owned(),
        };
    };
    let path = match resolve_script_path(profile_root, script_value) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("[webhook] script ignored webhook: {error}");
            return ScriptOutcome::Ignore { reason: error };
        }
    };
    let mut input_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script input capture failed: {error}"),
            };
        }
    };
    if let Err(error) = std::io::Write::write_all(
        &mut input_file,
        &serde_json::to_vec(payload).unwrap_or_default(),
    ) {
        return ScriptOutcome::Ignore {
            reason: format!("script input write failed: {error}"),
        };
    }
    let stdin_handle = match input_file.reopen() {
        Ok(handle) => handle,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script input open failed: {error}"),
            };
        }
    };
    let stdout_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script capture failed: {error}"),
            };
        }
    };
    let stderr_file = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script capture failed: {error}"),
            };
        }
    };
    let stdout_handle = match stdout_file.reopen() {
        Ok(handle) => handle,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script capture failed: {error}"),
            };
        }
    };
    let stderr_handle = match stderr_file.reopen() {
        Ok(handle) => handle,
        Err(error) => {
            return ScriptOutcome::Ignore {
                reason: format!("script capture failed: {error}"),
            };
        }
    };
    let mut command = match script_command(profile_root, &path) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("[webhook] script ignored webhook: {error}");
            return ScriptOutcome::Ignore { reason: error };
        }
    };
    command
        .stdin(Stdio::from(stdin_handle))
        .stdout(Stdio::from(stdout_handle))
        .stderr(Stdio::from(stderr_handle));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("[webhook] script execution failed: {error}");
            return ScriptOutcome::Ignore {
                reason: format!("script execution failed: {error}"),
            };
        }
    };
    let timeout = Duration::from_secs(timeout_seconds.max(1));
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            eprintln!("[webhook] script execution failed: {error}");
            return ScriptOutcome::Ignore {
                reason: format!("script execution failed: {error}"),
            };
        }
        Err(_) => {
            kill_child(&mut child).await;
            let _ = child.wait().await;
            eprintln!("[webhook] script timed out: {}", path.display());
            return ScriptOutcome::Ignore {
                reason: format!("script timed out: {}", path.display()),
            };
        }
    };
    let stdout = String::from_utf8_lossy(&std::fs::read(stdout_file.path()).unwrap_or_default())
        .trim()
        .to_owned();
    let stderr = String::from_utf8_lossy(&std::fs::read(stderr_file.path()).unwrap_or_default())
        .trim()
        .to_owned();
    let stdout = hermes_tools::redact::redact_sensitive_text(&stdout, true);
    let stderr = hermes_tools::redact::redact_sensitive_text(&stderr, true);
    let code = status.code().unwrap_or(-1);
    if code != 0 {
        let level = if stdout.is_empty() && stderr.is_empty() {
            "warning"
        } else {
            "info"
        };
        eprintln!(
            "[webhook] {level}: script ignored webhook path={} code={code} stderr={}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("script"),
            stderr.chars().take(200).collect::<String>()
        );
        return ScriptOutcome::Ignore {
            reason: format!("script exited with code {code}"),
        };
    }
    if stdout.is_empty() || stdout == "[SILENT]" {
        return ScriptOutcome::Ignore {
            reason: "script produced no output".to_owned(),
        };
    }
    let transformed = match serde_json::from_str::<Value>(&stdout) {
        Ok(Value::Object(_)) => serde_json::from_str::<Value>(&stdout).unwrap_or(Value::Null),
        Ok(_) => {
            eprintln!("[webhook] script stdout must be a JSON object or text");
            return ScriptOutcome::Ignore {
                reason: "script stdout must be a JSON object or text".to_owned(),
            };
        }
        Err(_) => {
            let mut object = payload.as_object().cloned().unwrap_or_default();
            object.insert("script_output".to_owned(), Value::String(stdout));
            Value::Object(object)
        }
    };
    let silenced = transformed.get("[SILENT]") == Some(&Value::Bool(true))
        || transformed.get("__hermes_ignore__") == Some(&Value::Bool(true));
    if silenced {
        return ScriptOutcome::Ignore {
            reason: "script requested silence".to_owned(),
        };
    }
    ScriptOutcome::Continue(transformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolution_confines_scripts_to_profile_home() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("profile");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/ok.sh"), "echo ok\n").unwrap();
        std::fs::write(directory.path().join("outside.sh"), "echo nope\n").unwrap();
        assert!(resolve_script_path(&root, "ok.sh").is_ok());
        assert!(resolve_script_path(&root, "~/.hermes/scripts/ok.sh").is_ok());
        let escaped = resolve_script_path(&root, "../outside.sh").unwrap_err();
        assert!(escaped.contains("outside"), "{escaped}");
        let absolute =
            resolve_script_path(&root, directory.path().join("outside.sh").to_str().unwrap())
                .unwrap_err();
        assert!(absolute.contains("outside"), "{absolute}");
        assert!(resolve_script_path(&root, "missing.py").is_err());
        assert!(resolve_script_path(&root, "   ").is_err());
        let nul = resolve_script_path(&root, "bad\0.sh").unwrap_err();
        assert!(nul.contains("NUL"), "{nul}");
    }

    #[test]
    #[cfg(unix)]
    fn symlink_escape_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("profile");
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        let outside = directory.path().join("outside.sh");
        std::fs::write(&outside, "echo nope\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("scripts/link.sh")).unwrap();
        let error = resolve_script_path(&root, "link.sh").unwrap_err();
        assert!(error.contains("outside"), "{error}");
    }

    #[test]
    fn env_expansion_and_transform_shape() {
        let path = std::env::var("PATH").unwrap();
        assert_eq!(
            super::super::filters::expand_env_vars("$PATH/x"),
            format!("{path}/x")
        );
        assert_eq!(
            super::super::filters::expand_env_vars("${PATH}/x"),
            format!("{path}/x")
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn shell_script_transforms_payload_and_vetoes() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(
            root.join("scripts/upper.sh"),
            "python3 -c 'import json,sys; p=json.load(sys.stdin); p[\"body\"]=p[\"body\"].upper(); print(json.dumps(p))'\n",
        )
        .unwrap();
        let payload = json!({"body": "hello"});
        let outcome = run_route_script(Some(root), "upper.sh", &payload, 5).await;
        assert_eq!(outcome, ScriptOutcome::Continue(json!({"body": "HELLO"})));
        std::fs::write(root.join("scripts/veto.sh"), "exit 3\n").unwrap();
        assert!(
            run_route_script(Some(root), "veto.sh", &payload, 5)
                .await
                .ignored()
        );
        std::fs::write(root.join("scripts/silent.sh"), "echo '[SILENT]'\n").unwrap();
        assert!(
            run_route_script(Some(root), "silent.sh", &payload, 5)
                .await
                .ignored()
        );
        std::fs::write(
            root.join("scripts/flag.sh"),
            "printf '%s' '{\"__hermes_ignore__\": true}'\n",
        )
        .unwrap();
        assert!(
            run_route_script(Some(root), "flag.sh", &payload, 5)
                .await
                .ignored()
        );
        std::fs::write(root.join("scripts/text.sh"), "printf 'plain output'\n").unwrap();
        assert_eq!(
            run_route_script(Some(root), "text.sh", &payload, 5).await,
            ScriptOutcome::Continue(json!({"body": "hello", "script_output": "plain output"}))
        );
        std::fs::write(root.join("scripts/array.sh"), "printf '%s' '[1,2]'\n").unwrap();
        assert!(
            run_route_script(Some(root), "array.sh", &payload, 5)
                .await
                .ignored()
        );
    }

    #[tokio::test]
    async fn missing_profile_or_script_ignores_fail_closed() {
        assert!(
            run_route_script(None, "x.sh", &json!({}), 5)
                .await
                .ignored()
        );
        let directory = tempfile::tempdir().unwrap();
        assert!(
            run_route_script(Some(directory.path()), "missing.sh", &json!({}), 5)
                .await
                .ignored()
        );
    }

    #[test]
    fn env_passthrough_overlay_reads_profile_scope_and_refuses_provider_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("config.yaml"),
            "terminal:\n  env_passthrough: [WEBHOOK_PASSTHROUGH_TEST, OPENAI_API_KEY, HERMES_PROFILE, BAD-NAME]\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".env"),
            "WEBHOOK_PASSTHROUGH_TEST=from-profile\nOPENAI_API_KEY=sk-never\n",
        )
        .unwrap();
        let overlay = profile_env_passthrough(root);
        assert_eq!(
            overlay,
            vec![(
                "WEBHOOK_PASSTHROUGH_TEST".to_owned(),
                "from-profile".to_owned()
            )]
        );
    }

    #[test]
    fn windows_uv_venv_bootstrap_seam_preserves_site_packages() {
        let directory = tempfile::tempdir().unwrap();
        let venv = directory.path().join("venv");
        let scripts = venv.join("Scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let site_packages = venv.join("Lib").join("site-packages");
        std::fs::create_dir_all(&site_packages).unwrap();
        let base = directory.path().join("base").join("python.exe");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::write(&base, b"fake").unwrap();
        std::fs::write(
            venv.join("pyvenv.cfg"),
            format!("home = {}\nuv = 0.5\n", base.parent().unwrap().display()),
        )
        .unwrap();
        let launcher = scripts.join("pythonw.exe");
        std::fs::write(&launcher, b"fake").unwrap();
        std::fs::write(scripts.join("python.exe"), b"fake").unwrap();
        let (python, overlay) =
            windows_python_invocation(launcher.to_str().unwrap(), Some("/existing/pythonpath"));
        assert_eq!(python, base.to_string_lossy());
        assert_eq!(
            overlay
                .iter()
                .find(|(key, _)| key == "VIRTUAL_ENV")
                .map(|(_, value)| value.as_str()),
            Some(venv.to_string_lossy().as_ref())
        );
        let pythonpath = overlay
            .iter()
            .find(|(key, _)| key == "PYTHONPATH")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(pythonpath.contains(&site_packages.to_string_lossy().to_string()));
        assert!(pythonpath.contains("/existing/pythonpath"));
        let argv = windows_bootstrap_argv(&python, &overlay, "C:/scripts/run.py");
        assert_eq!(argv[0], python);
        assert_eq!(argv[1], "-c");
        assert!(argv[2].contains("site.addsitedir"));
        assert_eq!(argv[3], "C:/scripts/run.py");
        // Missing site-packages falls back to a plain invocation.
        let plain = windows_bootstrap_argv(&python, &[], "run.py");
        assert_eq!(plain, vec![python, "run.py".to_owned()]);
    }

}
