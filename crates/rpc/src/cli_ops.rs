//! Non-interactive `hermes` CLI calls (`cli.exec`) and fire-only command observation
//! (`command.observe`).
//!
//! `cli.exec` refuses argv shapes that need an interactive terminal, then routes through an
//! injectable [`CliExecutor`] seam (local process execution by default, scrubbed environment,
//! bounded timeout). `command.observe` validates that the named command is one this gateway
//! recognizes, skips the running-turn escape hatches, and fires the `pre_command` hook in the
//! session's profile for every command the client executes itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::protocol::{RpcError, refusal, refusal_detail};

const E_ARGV: i32 = 4003;
const E_TIMEOUT: i32 = 5016;
const E_EXEC: i32 = 5017;
const DEFAULT_TIMEOUT_SECONDS: u64 = 240;
const MAX_TIMEOUT_SECONDS: u64 = 600;
const MAX_OUTPUT_CHARS: usize = 48_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliOutput {
    pub code: i32,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliExecError {
    Timeout,
    Failed(String),
}

/// Injectable `hermes` CLI runner seam (`cli.exec`).
pub trait CliExecutor: Send + Sync {
    fn run(
        &self,
        argv: &[String],
        timeout: Duration,
        profile_root: &Path,
    ) -> Result<CliOutput, CliExecError>;
}

pub(crate) struct LocalCliExecutor;

fn find_on_path(name: &str) -> Option<PathBuf> {
    if name.contains(std::path::MAIN_SEPARATOR) || name.contains('/') {
        let path = PathBuf::from(name);
        return path.is_file().then_some(path);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

impl CliExecutor for LocalCliExecutor {
    fn run(
        &self,
        argv: &[String],
        timeout: Duration,
        profile_root: &Path,
    ) -> Result<CliOutput, CliExecError> {
        let binary = std::env::var("HERMES_CLI_BIN")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .and_then(|value| find_on_path(&value))
            .or_else(|| find_on_path("hermes"))
            .ok_or_else(|| {
                CliExecError::Failed(
                    "hermes CLI executable not found (set HERMES_CLI_BIN or add `hermes` to PATH)"
                        .to_owned(),
                )
            })?;
        let env: BTreeMap<String, String> = hermes_exec::scrub_child_env(std::env::vars())
            .into_iter()
            .collect();
        let mut command = Command::new(binary);
        command
            .args(argv)
            .current_dir(profile_root)
            .env_clear()
            .envs(&env)
            .env("HERMES_HOME", profile_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| CliExecError::Failed(format!("failed to start hermes: {error}")))?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(CliExecError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(error) => {
                    let _ = child.kill();
                    return Err(CliExecError::Failed(format!(
                        "hermes execution failed: {error}"
                    )));
                }
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|error| CliExecError::Failed(format!("hermes execution failed: {error}")))?;
        let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }
        Ok(CliOutput {
            code: output.status.code().unwrap_or(-1),
            output: combined,
        })
    }
}

fn blocked_hint(argv: &[String]) -> Option<&'static str> {
    if argv.is_empty() {
        return Some(
            "bare `hermes` is interactive — use `/hermes chat -q …` or run `hermes` in another terminal",
        );
    }
    let lowered: Vec<String> = argv
        .iter()
        .take(2)
        .map(|arg| arg.to_ascii_lowercase())
        .collect();
    let pair = lowered
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\u{0}");
    let head = lowered[0].as_str();
    match (head, pair.as_str()) {
        ("setup", _) => Some("`hermes setup` needs a full terminal — run it outside the TUI"),
        ("gateway", _) => Some("`hermes gateway` is long-running — run it in another terminal"),
        ("sessions", "sessions\u{0}browse") => Some(
            "`hermes sessions browse` is interactive — use /resume here, or run browse in another terminal",
        ),
        ("config", "config\u{0}edit") => {
            Some("`hermes config edit` needs $EDITOR in a real terminal")
        }
        _ => None,
    }
}

pub(crate) async fn cli_exec(
    profile_root: &Path,
    params: &Map<String, Value>,
    executor: Option<std::sync::Arc<dyn CliExecutor>>,
) -> Result<Value, RpcError> {
    let argv_value = params.get("argv").cloned().unwrap_or_else(|| json!([]));
    let Some(items) = argv_value.as_array() else {
        return Err(RpcError::new(E_ARGV, "argv must be list[str]"));
    };
    let mut argv = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(RpcError::new(E_ARGV, "argv must be list[str]"));
        };
        argv.push(text.to_owned());
    }
    if let Some(hint) = blocked_hint(&argv) {
        return Ok(json!({
            "blocked": true,
            "hint": hint,
            "code": -1,
            "output": "",
        }));
    }
    let timeout_seconds = params
        .get("timeout")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS as i64)
        .clamp(1, MAX_TIMEOUT_SECONDS as i64) as u64;
    let timeout = Duration::from_secs(timeout_seconds);
    let root = profile_root.to_path_buf();
    let result = if let Some(executor) = executor {
        let argv_for_task = argv.clone();
        tokio::task::spawn_blocking(move || executor.run(&argv_for_task, timeout, &root))
            .await
            .map_err(|error| RpcError::new(E_EXEC, error.to_string()))?
    } else {
        let argv_for_task = argv.clone();
        tokio::task::spawn_blocking(move || LocalCliExecutor.run(&argv_for_task, timeout, &root))
            .await
            .map_err(|error| RpcError::new(E_EXEC, error.to_string()))?
    };
    match result {
        Ok(output) => {
            let trimmed = output.output.trim();
            let text: String = if trimmed.is_empty() {
                "(no output)".to_owned()
            } else {
                trimmed.chars().take(MAX_OUTPUT_CHARS).collect()
            };
            Ok(json!({
                "blocked": false,
                "code": output.code,
                "output": text,
            }))
        }
        Err(CliExecError::Timeout) => Err(RpcError::new(E_TIMEOUT, "cli.exec: timeout")),
        Err(CliExecError::Failed(message)) => Err(RpcError::new(E_EXEC, message)),
    }
}

const OBSERVED_EXTRA_COMMANDS: &[&str] = &[
    "version",
    "footer",
    "busy",
    "reload",
    "handoff",
    "platforms",
    "plugins",
    "suggestions",
    "logs",
    "insights",
    "journey",
    "learning",
    "improve",
    "doctor",
    "paths",
    "setup",
    "gateway",
    "update",
    "backup",
    "mcp",
    "pair",
    "kanban",
    "billing",
    "credits",
    "topup",
];

fn canonical_observed(name: &str) -> Option<(&'static str, String)> {
    let word = name.trim().trim_start_matches('/').to_ascii_lowercase();
    if word.is_empty() {
        return None;
    }
    if let Some(definition) = crate::commands::resolve(&word) {
        return Some((definition.name, word));
    }
    OBSERVED_EXTRA_COMMANDS
        .iter()
        .find(|candidate| **candidate == word)
        .map(|candidate| (*candidate, word))
}

fn profile_matches_root(profile: &str, root: &Path) -> bool {
    let requested = profile.trim().trim_start_matches('/');
    if requested.is_empty() {
        return true;
    }
    if requested == "default" {
        return root
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            != Some("profiles");
    }
    root.file_name().and_then(|name| name.to_str()) == Some(requested)
        && root
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("profiles")
}

/// `command.observe`: validate a client-run command and fire `pre_command` for it.
pub(crate) async fn command_observe(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if session_id.is_empty() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("session_id"),
            None,
        ));
    }
    for key in ["name", "arg", "profile"] {
        if let Some(value) = params.get(key)
            && !value.is_null()
            && !value.is_string()
        {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some(key),
                None,
            ));
        }
    }
    if let Some(profile) = params.get("profile").and_then(Value::as_str)
        && !profile_matches_root(profile, server.profile_root())
    {
        return Err(refusal("profile_mismatch"));
    }
    let Some(session) = server.live_session(session_id) else {
        return Err(refusal("not_found"));
    };
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let Some((canonical, alias_used)) = canonical_observed(name) else {
        return Err(refusal_detail(
            "unsupported_command",
            "unsupported_command",
            None,
            Some(&format!("unknown command: {name}")),
        ));
    };
    let arg = params
        .get("arg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let running = server
        .live_session(&session.id)
        .is_some_and(|live| crate::server::live_running(&live));
    if running && matches!(canonical, "stop" | "approve" | "deny") {
        return Ok(json!({"queued": false}));
    }
    let home = std::fs::canonicalize(server.profile_root())
        .unwrap_or_else(|_| server.profile_root().to_path_buf());
    let payload = json!({
        "surface": "cli",
        "platform": "cli",
        "command": canonical,
        "alias_used": alias_used,
        "args_raw": arg,
        "session_key": session.id,
        "home": home.to_string_lossy(),
    });
    let _ = server.invoke_plugin_hook("pre_command", payload).await;
    Ok(json!({"queued": true}))
}

/// Helper used by tests/embedders to build a synthetic executor result.
impl CliOutput {
    pub fn new(code: i32, output: impl Into<String>) -> Self {
        Self {
            code,
            output: output.into(),
        }
    }
}
