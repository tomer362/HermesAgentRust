//! Injectable shell-command seam used by user-configured command TTS/STT providers, the
//! local STT command path, Edge TTS command fallback and video frame extraction.
//!
//! Mirrors the bounded process runner in upstream `speech/command_provider.py`: child processes
//! get a scrubbed environment (safe OS variables plus explicit, non-managed `env_passthrough`
//! names resolved from the profile `.env` layers), a hard timeout, and bounded output capture.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::credentials::ProfileEnv;

pub const MAX_COMMAND_OUTPUT_CHARS: usize = 64 * 1024;

const SAFE_OS_VARS: [&str; 18] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SystemRoot",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMDRIVE",
    "APPDATA",
    "LOCALAPPDATA",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "SHELL",
    "USER",
];

/// Hermes/provider credentials that must never be smuggled into command-provider children
/// through `env_passthrough` (upstream GHSA-rhgp-j443-p4rf policy).
const MANAGED_CREDENTIAL_VARS: [&str; 26] = [
    "AUXILIARY_VISION_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPINFRA_API_KEY",
    "ELEVENLABS_API_KEY",
    "FAL_KEY",
    "GATEWAY_RELAY_SECRET",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GROQ_API_KEY",
    "KREA_API_KEY",
    "MINIMAX_API_KEY",
    "MINIMAX_CN_API_KEY",
    "MISTRAL_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "TOOL_GATEWAY_USER_TOKEN",
    "VOICE_TOOLS_OPENAI_KEY",
    "XAI_API_KEY",
    "HERMES_DASHBOARD_DRAIN_SECRET",
    "HERMES_DASHBOARD_SESSION_TOKEN",
    "HERMES_GATEWAY_RELAY_SECRET",
    "HERMES_API_KEY",
    "OPENAI_CODEX_TOKEN",
    "XAI_OAUTH_TOKEN",
    "NOUS_ACCESS_TOKEN",
    "AUTH_JSON_TOKEN",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    TimedOut {
        stdout: String,
        stderr: String,
    },
    Exit {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Spawn(String),
}

impl CommandError {
    pub fn message(&self) -> String {
        match self {
            Self::TimedOut { .. } => "command timed out".to_owned(),
            Self::Exit {
                code,
                stdout,
                stderr,
            } => {
                let mut parts = Vec::new();
                if !stderr.trim().is_empty() {
                    parts.push(format!("stderr: {}", truncate(stderr)));
                }
                if !stdout.trim().is_empty() {
                    parts.push(format!("stdout: {}", truncate(stdout)));
                }
                if parts.is_empty() {
                    format!("exited with code {code}: no command output")
                } else {
                    format!("exited with code {code}: {}", parts.join("; "))
                }
            }
            Self::Spawn(message) => message.clone(),
        }
    }
}

fn truncate(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    if chars.len() <= MAX_COMMAND_OUTPUT_CHARS {
        chars.into_iter().collect()
    } else {
        let head: String = chars.into_iter().take(MAX_COMMAND_OUTPUT_CHARS).collect();
        format!("{head}… [truncated]")
    }
}

/// Filter an `env_passthrough` list: trim names, drop empties and refuse Hermes-managed
/// provider credentials. Matches upstream `command_env_passthrough` acceptance.
pub fn sanitize_env_passthrough(names: &[String]) -> Vec<String> {
    let mut accepted = Vec::new();
    for raw in names {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let upper = name.to_ascii_uppercase();
        if MANAGED_CREDENTIAL_VARS.contains(&upper.as_str())
            || upper.starts_with("HERMES_")
            || upper.ends_with("_OAUTH_TOKEN")
        {
            continue;
        }
        if !accepted.iter().any(|existing: &String| existing == name) {
            accepted.push(name.to_owned());
        }
    }
    accepted
}

/// Build the scrubbed child environment: safe OS variables plus explicitly allowed
/// `env_passthrough` names resolved through the profile `.env` layers.
pub fn child_env(profile: &Path, passthrough: &[String]) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for name in SAFE_OS_VARS {
        if let Ok(value) = std::env::var(name)
            && !value.is_empty()
        {
            env.insert(name.to_owned(), value);
        }
    }
    let profile_env = ProfileEnv::load(profile);
    for name in sanitize_env_passthrough(passthrough) {
        if let Some(value) = profile_env.resolve(&name, |key| std::env::var(key).ok())
            && !value.is_empty()
        {
            env.insert(name, value);
        }
    }
    env
}

/// Shell command executor seam. Tests inject deterministic fakes; production runs a child
/// process through `/bin/sh -c` (POSIX) or `cmd /C` (Windows).
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(
        &self,
        command: &str,
        timeout: Duration,
        env: &HashMap<String, String>,
    ) -> Result<CommandOutput, CommandError>;
}

/// Default runner: spawn a shell command with scrubbed environment and bounded timeout.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessCommandRunner;

#[async_trait]
impl CommandRunner for ProcessCommandRunner {
    async fn run(
        &self,
        command: &str,
        timeout: Duration,
        env: &HashMap<String, String>,
    ) -> Result<CommandOutput, CommandError> {
        let mut process = if cfg!(windows) {
            let mut process = tokio::process::Command::new("cmd");
            process.arg("/C").arg(command);
            process
        } else {
            let mut process = tokio::process::Command::new("sh");
            process.arg("-c").arg(command);
            process
        };
        process
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        process.env_clear();
        for (name, value) in env {
            process.env(name, value);
        }
        let child = process
            .spawn()
            .map_err(|error| CommandError::Spawn(format!("failed to start command: {error}")))?;
        let output = tokio::time::timeout(timeout, child.wait_with_output()).await;
        let output = match output {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Err(CommandError::Spawn(format!(
                    "command execution failed: {error}"
                )));
            }
            Err(_) => {
                return Err(CommandError::TimedOut {
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
        };
        let stdout = truncate(&String::from_utf8_lossy(&output.stdout));
        let stderr = truncate(&String::from_utf8_lossy(&output.stderr));
        let status_code = output.status.code().unwrap_or(-1);
        if status_code != 0 {
            return Err(CommandError::Exit {
                code: status_code,
                stdout,
                stderr,
            });
        }
        Ok(CommandOutput {
            status_code,
            stdout,
            stderr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_drops_managed_credentials_and_keeps_safe_names() {
        let accepted = sanitize_env_passthrough(&[
            " MY_SAFE_TTS_VAR ".to_owned(),
            "OPENAI_API_KEY".to_owned(),
            "TOOL_GATEWAY_USER_TOKEN".to_owned(),
            "GATEWAY_RELAY_SECRET".to_owned(),
            "HERMES_INTERNAL".to_owned(),
            "".to_owned(),
            "MY_SAFE_TTS_VAR".to_owned(),
        ]);
        assert_eq!(accepted, vec!["MY_SAFE_TTS_VAR"]);
    }

    #[test]
    fn command_error_messages_are_bounded_and_include_streams() {
        let error = CommandError::Exit {
            code: 3,
            stdout: "out".to_owned(),
            stderr: "bad\n".to_owned(),
        };
        let message = error.message();
        assert!(message.contains("code 3"), "{message}");
        assert!(message.contains("stderr: bad"), "{message}");
        assert!(
            CommandError::TimedOut {
                stdout: String::new(),
                stderr: String::new()
            }
            .message()
            .contains("timed out")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_runner_reports_exit_and_scrubs_environment() {
        let mut env = HashMap::new();
        env.insert("PATH".to_owned(), std::env::var("PATH").unwrap_or_default());
        let output = ProcessCommandRunner
            .run("printf safe", Duration::from_secs(5), &env)
            .await
            .unwrap();
        assert_eq!(output.stdout, "safe");
        // POSIX shell command that prints an unset secret variable must stay empty.
        #[cfg(unix)]
        {
            let output = ProcessCommandRunner
                .run(
                    "printf '%s' \"$OPENAI_API_KEY\"",
                    Duration::from_secs(5),
                    &env,
                )
                .await
                .unwrap();
            assert_eq!(output.stdout, "");
            let error = ProcessCommandRunner
                .run("exit 7", Duration::from_secs(5), &env)
                .await
                .unwrap_err();
            assert!(matches!(error, CommandError::Exit { code: 7, .. }));
        }
    }
}
