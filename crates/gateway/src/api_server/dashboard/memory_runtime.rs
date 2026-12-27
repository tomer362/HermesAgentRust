//! Injectable runtime seams for dashboard memory-provider setup and OAuth routes.
//!
//! The native port does not execute Python provider plugins. Hosts and tests can supply a
//! [`MemorySetupRunner`] (declared external dependency check/install commands) and a
//! [`MemoryProviderOAuthFlow`] (provider OAuth status/start) instead of the fail-closed defaults.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Bound on captured setup command output, matching upstream `_trim_setup_output`.
pub const MAX_SETUP_OUTPUT_CHARS: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCommandRequest {
    pub command: String,
    /// Run through the platform shell (`sh -c` / `cmd /C`); check commands use direct argv.
    pub shell: bool,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCommandOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Executes one declared setup command. Injectable so tests are deterministic and never spawn
/// real processes.
pub trait MemorySetupRunner: Send + Sync {
    fn run(&self, request: &SetupCommandRequest) -> Result<SetupCommandOutput, String>;
}

#[derive(Default, Clone, Copy)]
pub struct DefaultMemorySetupRunner;

impl MemorySetupRunner for DefaultMemorySetupRunner {
    fn run(&self, request: &SetupCommandRequest) -> Result<SetupCommandOutput, String> {
        let mut process = if request.shell {
            shell_command(&request.command)
        } else {
            let parts = split_command(&request.command)?;
            let Some((program, args)) = parts.split_first() else {
                return Err("empty setup command".to_owned());
            };
            let mut command = Command::new(program);
            command.args(args);
            command
        };
        process
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process
            .spawn()
            .map_err(|error| format!("spawn {:?}: {error}", request.command))?;
        let stdout = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                buffer
            })
        });
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                buffer
            })
        });
        let timeout = Duration::from_secs(request.timeout_secs.max(1));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout.map(|handle| handle.join());
                        let _ = stderr.map(|handle| handle.join());
                        return Err(format!(
                            "setup command timed out after {}s",
                            request.timeout_secs.max(1)
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout.map(|handle| handle.join());
                    let _ = stderr.map(|handle| handle.join());
                    return Err(format!("wait for setup command: {error}"));
                }
            }
        };
        let stdout = stdout
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr = stderr
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        Ok(SetupCommandOutput {
            returncode: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut process = Command::new("cmd");
        process.arg("/C").arg(command);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = Command::new("sh");
        process.arg("-c").arg(command);
        process
    }
}

/// POSIX-ish command splitting for direct-argv check commands: whitespace splits tokens, single
/// quotes preserve text literally, double quotes honor `\"`/`\\` escapes, and backslash escapes
/// the next character outside quotes.
pub fn split_command(command: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => match chars.next() {
                    Some('"') => current.push('"'),
                    Some('\\') => current.push('\\'),
                    Some(other) => {
                        current.push('\\');
                        current.push(other);
                    }
                    None => return Err("unterminated escape in setup command".to_owned()),
                },
                other => current.push(other),
            },
            _ => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err("unterminated escape in setup command".to_owned());
                    };
                    current.push(escaped);
                    has_token = true;
                }
                ch if ch.is_whitespace() => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                other => {
                    current.push(other);
                    has_token = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in setup command".to_owned());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Trim long command output to the upstream 4000-character bound.
pub fn trim_setup_output(value: &str) -> String {
    if value.chars().count() <= MAX_SETUP_OUTPUT_CHARS {
        return value.to_owned();
    }
    let head: String = value.chars().take(MAX_SETUP_OUTPUT_CHARS).collect();
    format!("{head}\n... truncated ...")
}

pub(super) fn command_result(
    kind: &str,
    name: &str,
    status: &str,
    command: &str,
    output: Option<&SetupCommandOutput>,
    error: Option<&str>,
) -> Value {
    json!({
        "kind": kind,
        "name": name,
        "status": status,
        "command": command,
        "returncode": output.map(|output| output.returncode),
        "stdout": output.map(|output| trim_setup_output(&output.stdout)).unwrap_or_default(),
        "stderr": trim_setup_output(error.unwrap_or_else(|| output.map(|output| output.stderr.as_str()).unwrap_or_default())),
    })
}

/// Run one setup command through *runner*, append its result row, and return its return code
/// (`None` when the runner reported an error). Sets `*executed` whenever the runner was invoked.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_setup_step(
    results: &mut Vec<Value>,
    runner: &dyn MemorySetupRunner,
    executed: &mut bool,
    kind: &str,
    name: &str,
    command: &str,
    shell: bool,
    timeout_secs: u64,
    status_of: impl Fn(bool) -> &'static str,
) -> Option<i32> {
    *executed = true;
    let request = SetupCommandRequest {
        command: command.to_owned(),
        shell,
        timeout_secs,
    };
    match runner.run(&request) {
        Ok(output) => {
            let ok = output.returncode == 0;
            results.push(command_result(
                kind,
                name,
                status_of(ok),
                command,
                Some(&output),
                None,
            ));
            Some(output.returncode)
        }
        Err(error) => {
            results.push(command_result(
                kind,
                name,
                status_of(false),
                command,
                None,
                Some(&error),
            ));
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryOAuthFlowError {
    NotFound(String),
    Unsupported(String),
    Internal(String),
}

impl MemoryOAuthFlowError {
    pub fn detail(&self) -> &str {
        match self {
            Self::NotFound(detail) | Self::Unsupported(detail) | Self::Internal(detail) => detail,
        }
    }
}

/// Provider OAuth status/start seam. Provider code is not loaded natively; the default driver
/// reports every valid provider as not supporting OAuth connect (HTTP 404).
pub trait MemoryProviderOAuthFlow: Send + Sync {
    fn status(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError>;
    fn start(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError>;
}

fn default_oauth_result(provider: &str) -> Result<Value, MemoryOAuthFlowError> {
    let name = provider.trim();
    if name.is_empty() {
        return Err(MemoryOAuthFlowError::Internal(
            "memory provider name is required".to_owned(),
        ));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(MemoryOAuthFlowError::NotFound(format!(
            "unknown memory provider '{provider}'"
        )));
    }
    Err(MemoryOAuthFlowError::Unsupported(format!(
        "{provider} does not support OAuth connect"
    )))
}

#[derive(Default, Clone, Copy)]
pub struct DefaultMemoryOAuthFlow;

impl MemoryProviderOAuthFlow for DefaultMemoryOAuthFlow {
    fn status(&self, _profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        default_oauth_result(provider)
    }

    fn start(&self, _profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        default_oauth_result(provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_handles_quotes_escapes_and_errors() {
        assert_eq!(
            split_command("tool --flag \"two words\" 'single value'").unwrap(),
            vec!["tool", "--flag", "two words", "single value"]
        );
        assert_eq!(
            split_command(r#"tool "say \"hi\"""#).unwrap(),
            vec!["tool", "say \"hi\""]
        );
        assert_eq!(split_command("   ").unwrap(), Vec::<String>::new());
        assert!(split_command("tool \"unterminated").is_err());
        assert!(split_command("tool trailing\\").is_err());
    }

    #[test]
    fn trim_setup_output_bounds_long_output() {
        let short = "ok";
        assert_eq!(trim_setup_output(short), short);
        let long = "x".repeat(MAX_SETUP_OUTPUT_CHARS + 5);
        let trimmed = trim_setup_output(&long);
        assert!(trimmed.ends_with("\n... truncated ..."));
        assert_eq!(
            trimmed.chars().take(MAX_SETUP_OUTPUT_CHARS).count(),
            MAX_SETUP_OUTPUT_CHARS
        );
    }

    #[test]
    fn default_runner_reports_spawn_errors_and_runs_shell_commands() {
        let runner = DefaultMemorySetupRunner;
        let missing = runner.run(&SetupCommandRequest {
            command: "hermes-definitely-missing-setup-command --flag".to_owned(),
            shell: false,
            timeout_secs: 2,
        });
        assert!(missing.is_err());
        let echoed = runner
            .run(&SetupCommandRequest {
                command: "echo setup-ok".to_owned(),
                shell: true,
                timeout_secs: 5,
            })
            .unwrap();
        assert_eq!(echoed.returncode, 0);
        assert_eq!(echoed.stdout.trim(), "setup-ok");
    }

    #[test]
    fn default_oauth_driver_is_fail_closed() {
        let driver = DefaultMemoryOAuthFlow;
        let profile = tempfile::tempdir().unwrap();
        let error = driver.status(profile.path(), "fake").unwrap_err();
        assert!(matches!(error, MemoryOAuthFlowError::Unsupported(_)));
        assert!(error.detail().contains("does not support OAuth connect"));
    }
}
