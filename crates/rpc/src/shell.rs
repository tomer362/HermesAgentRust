//! Shell execution, background-process views and `runtime.describe`.
//!
//! `shell.exec` refuses hardline/dangerous commands through the shared terminal guard, runs a
//! scrubbed child environment with a 30 s timeout, and force-redacts captured stdout/stderr.
//! `process.list` / `process.kill` / `process.stop` project the profile's shared background
//! process registry through the [`TurnRunner`] seam. `runtime.describe` reports the canonical
//! owner identity, capabilities, create descriptor and resolved skin.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hermes_tools::redact::{RedactOptions, redact_sensitive_text_full};
use hermes_tools::terminal::guard;
use serde_json::{Map, Value, json};

use crate::backend::TurnRunner;
use crate::protocol::RpcError;

pub const SHELL_TIMEOUT_SECONDS: u64 = 30;
const SHELL_TIMEOUT: Duration = Duration::from_secs(SHELL_TIMEOUT_SECONDS);
const E_EMPTY_COMMAND: i32 = 4004;
const E_BLOCKED: i32 = 4005;
const E_TIMEOUT: i32 = 5002;
const E_EXEC_FAILED: i32 = 5003;
const E_PROCESS_REQUIRED: i32 = 4012;
const E_NO_PROCESS: i32 = 4044;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// Injectable shell executor seam for `shell.exec` (tests/hosts substitute deterministic output).
pub trait ShellExecutor: Send + Sync {
    fn run(&self, command: &str, cwd: &Path) -> Result<ShellOutput, String>;
}

pub(crate) struct LocalShellExecutor;

impl ShellExecutor for LocalShellExecutor {
    fn run(&self, command: &str, cwd: &Path) -> Result<ShellOutput, String> {
        let scrubbed = hermes_exec::scrub_child_env(std::env::vars());
        #[cfg(unix)]
        let mut process = {
            let shell = if Path::new("/bin/bash").is_file() {
                "/bin/bash"
            } else {
                "/bin/sh"
            };
            let mut command_builder = std::process::Command::new(shell);
            command_builder.arg("-c").arg(command);
            command_builder
        };
        #[cfg(windows)]
        let mut process = {
            let mut command_builder = std::process::Command::new("cmd");
            command_builder.arg("/C").arg(command);
            command_builder
        };
        process
            .current_dir(cwd)
            .env_clear()
            .envs(&scrubbed)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process
            .spawn()
            .map_err(|error| format!("failed to start command: {error}"))?;
        let deadline = std::time::Instant::now() + SHELL_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("command timed out ({SHELL_TIMEOUT_SECONDS}s)"));
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(error) => return Err(format!("command failed: {error}")),
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("command failed: {error}"))?;
        Ok(ShellOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output
                .status
                .code()
                .unwrap_or_else(|| if output.status.success() { 0 } else { -1 }),
        })
    }
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn redact_output(text: &str) -> String {
    redact_sensitive_text_full(
        text,
        RedactOptions {
            force: true,
            redact_url_credentials: true,
            ..RedactOptions::default()
        },
    )
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    chars[chars.len() - max_chars..].iter().collect()
}

pub(crate) async fn shell_exec(
    profile_root: &Path,
    params: &Map<String, Value>,
    executor: Option<&std::sync::Arc<dyn ShellExecutor>>,
) -> Result<Value, RpcError> {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default();
    if command.trim().is_empty() {
        return Err(RpcError::new(E_EMPTY_COMMAND, "empty command"));
    }
    if let Some(description) = guard::hardline(&command) {
        return Err(RpcError::new(
            E_BLOCKED,
            format!("blocked (hardline): {description}. Use the agent for dangerous commands."),
        ));
    }
    let dangerous = guard::dangerous(&command);
    if let Some(description) = dangerous.first() {
        return Err(RpcError::new(
            E_BLOCKED,
            format!("blocked: {description}. Use the agent for dangerous commands."),
        ));
    }
    let cwd = profile_root.to_path_buf();
    let executor = executor.cloned();
    let result = if let Some(executor) = executor {
        let command_clone = command.clone();
        tokio::task::spawn_blocking(move || executor.run(&command_clone, &cwd))
            .await
            .map_err(|error| RpcError::new(E_EXEC_FAILED, error.to_string()))?
    } else {
        let command_clone = command.clone();
        tokio::task::spawn_blocking(move || LocalShellExecutor.run(&command_clone, &cwd))
            .await
            .map_err(|error| RpcError::new(E_EXEC_FAILED, error.to_string()))?
    };
    match result {
        Ok(output) => Ok(json!({
            "stdout": tail_chars(&redact_output(&output.stdout), 4000),
            "stderr": tail_chars(&redact_output(&output.stderr), 2000),
            "code": output.code,
        })),
        Err(error) if error.starts_with("command timed out") => {
            Err(RpcError::new(E_TIMEOUT, error))
        }
        Err(error) => Err(RpcError::new(E_EXEC_FAILED, error)),
    }
}

pub(crate) fn agents_list(
    runner: &dyn TurnRunner,
    _params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let processes = runner.process_summary().unwrap_or_default();
    Ok(json!({"processes": processes}))
}

pub(crate) fn process_list(
    runner: &dyn TurnRunner,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(RpcError::new(E_PROCESS_REQUIRED, "session_id required"));
    }
    match runner.process_list(&session_id) {
        Some(value) => Ok(value),
        None => Ok(json!({"processes": []})),
    }
}

pub(crate) async fn process_kill(
    runner: &dyn TurnRunner,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(RpcError::new(E_PROCESS_REQUIRED, "session_id required"));
    }
    let process_id = param_string(params, "process_id");
    if process_id.is_empty() {
        return Err(RpcError::new(E_PROCESS_REQUIRED, "process_id required"));
    }
    match runner.process_kill(&session_id, &process_id).await {
        Some(value) => {
            if value.get("status").and_then(Value::as_str) == Some("not_found") {
                return Err(RpcError::new(
                    E_NO_PROCESS,
                    format!("no such process: {process_id}"),
                ));
            }
            Ok(value)
        }
        None => Err(RpcError::new(
            E_NO_PROCESS,
            format!("no such process: {process_id}"),
        )),
    }
}

pub(crate) fn process_stop(
    runner: &dyn TurnRunner,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(RpcError::new(E_PROCESS_REQUIRED, "session_id required"));
    }
    let killed = runner.process_stop(&session_id).unwrap_or(0);
    Ok(json!({"killed": killed, "delegations": 0}))
}

pub(crate) fn runtime_describe(
    profile_root: &Path,
    instance_id: &str,
    authority_epoch: u64,
) -> Value {
    let profile_id = profile_root.to_string_lossy().into_owned();
    let mut parameters = vec![
        "request_id",
        "source",
        "cwd",
        "model",
        "toolsets",
        "provider",
        "base_url",
        "reasoning",
        "max_turns",
        "ignore_rules",
        "api_key",
        "editor",
        "yolo",
        "safe_mode",
        "ignore_user_config",
        "skills",
        "checkpoints",
        "accept_hooks",
        "pass_session_id",
        "follow_profile_config",
        "service_tier",
        "cwd_explicit",
        "run_budget",
        "verbose",
        "row_cwd",
        "client_env",
        "client",
        "title",
    ];
    parameters.sort_unstable();
    json!({
        "instance_id": instance_id,
        "profile_id": profile_id,
        "authority_epoch": authority_epoch,
        "capabilities": [
            "durable-admission-v1",
            "event-replay-v1",
            "local-cli-create-v1",
            "acp-editor-policy-v1",
            "acp-session-mcp-v1",
            "clarify-batch-v1",
            "plugin-rpc-v1",
            "session-client-v1",
            "session-transcript-v1",
            "session-list-picker-v1",
            "session-list-cursor-v1",
            "client-identity-v1",
            "client-activity-v1",
        ],
        "session_create": {
            "sources": ["acp", "cli", "gui", "oneshot", "tool", "tui"],
            "parameters": parameters,
        },
        "skin": crate::skin::resolve_skin(profile_root),
    })
}
