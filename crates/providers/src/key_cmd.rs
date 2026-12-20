//! `key_cmd`: mint a provider API key by running a helper command.
//!
//! Mirrors upstream `agent/command_token_source.py`: helpers that print short-lived bearers
//! (SSO/OIDC brokers, cloud IAM, internal auth proxies) are run with a timeout, their token is
//! cached until shortly before expiry (or a bounded 15-minute window when no TTL is advertised),
//! and failures never echo the command or its output.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

pub const TOKEN_REFRESH_LEEWAY_SECONDS: f64 = 60.0;
pub const MINT_TIMEOUT_SECONDS: u64 = 15;
pub const NO_TTL_REFRESH_SECONDS: f64 = 900.0;

/// A `key_cmd` failed to produce a usable token. The message never includes the command or the
/// helper's output (either can carry a credential).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandTokenError(pub String);

impl std::fmt::Display for CommandTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CommandTokenError {}

fn expired_while_minting(label: &str) -> CommandTokenError {
    CommandTokenError(format!(
        "key_cmd for provider '{label}' returned a token that expired while it was being minted"
    ))
}

/// An ISO-8601 deadline (naive values are UTC) as Unix seconds.
fn parse_iso_timestamp(value: &Value) -> Option<f64> {
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = text.strip_suffix('Z') {
        format!("{rest}+00:00")
    } else {
        text.to_owned()
    };
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return Some(parsed.timestamp_millis() as f64 / 1000.0);
    }
    if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
    {
        return Some(parsed.and_utc().timestamp_millis() as f64 / 1000.0);
    }
    None
}

fn run_with_timeout(
    mut child: std::process::Child,
) -> Result<std::process::Output, CommandTokenError> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = read(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = read(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + Duration::from_secs(MINT_TIMEOUT_SECONDS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = stdout.join().unwrap_or_default();
                let err = stderr.join().unwrap_or_default();
                return Ok(std::process::Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(CommandTokenError(format!(
                    "timed out after {MINT_TIMEOUT_SECONDS}s"
                )));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout.join();
                let _ = stderr.join();
                return Err(CommandTokenError(format!("could not be executed: {error}")));
            }
        }
    }
}

/// Run `command`, returning `(token, ttl_seconds_or_None)`.
pub fn mint(command: &str, label: &str) -> Result<(String, Option<f64>), CommandTokenError> {
    let mut shell = if cfg!(windows) {
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        let mut shell = Command::new("cmd");
        shell.arg("/C");
        #[cfg(windows)]
        shell.raw_arg(command);
        #[cfg(not(windows))]
        shell.arg(command);
        shell
    } else {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", command]);
        shell
    };
    let child = shell
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            CommandTokenError(format!(
                "key_cmd for provider '{label}' could not be executed: {error}"
            ))
        })?;
    let output = run_with_timeout(child).map_err(|error| {
        CommandTokenError(format!("key_cmd for provider '{label}' {}", error.0))
    })?;
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        return Err(CommandTokenError(format!(
            "key_cmd for provider '{label}' exited {code}. Run that provider's key_cmd manually to see why (e.g. `databricks auth login` if its OAuth session expired)."
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Err(CommandTokenError(format!(
            "key_cmd for provider '{label}' produced no output"
        )));
    }
    if stdout.trim_start().starts_with('{')
        && let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(stdout.trim())
    {
        let token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if token.is_empty() {
            return Err(CommandTokenError(format!(
                "key_cmd for provider '{label}' returned JSON without an 'access_token' field"
            )));
        }
        if let Some(ttl) = payload.get("expires_in").and_then(Value::as_f64)
            && ttl > 0.0
        {
            return Ok((token, Some(ttl)));
        }
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        for field in ["expiry", "expiresOn"] {
            if let Some(deadline) = payload.get(field).and_then(parse_iso_timestamp) {
                let remaining = deadline - now;
                if remaining > 0.0 {
                    return Ok((token, Some(remaining)));
                }
            }
        }
        return Ok((token, None));
    }
    let token = stdout.trim();
    if token.contains('\n') {
        return Err(CommandTokenError(format!(
            "key_cmd for provider '{label}' printed multiple lines; it must print only the token (or JSON with an 'access_token' field)"
        )));
    }
    Ok((token.to_owned(), None))
}

struct Cache {
    token: String,
    expires_at: Option<Instant>,
}

/// A per-request bearer token source backed by a `key_cmd` helper, cached until shortly before
/// expiry (or a bounded window when the helper advertises none).
pub struct CommandTokenSource {
    command: String,
    label: String,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for CommandTokenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandTokenSource")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl CommandTokenSource {
    pub fn new(command: impl Into<String>, label: impl Into<String>) -> Self {
        let label = label.into();
        let label = if label.trim().is_empty() {
            "custom".to_owned()
        } else {
            label
        };
        Self {
            command: command.into(),
            label,
            cache: Mutex::new(Cache {
                token: String::new(),
                expires_at: None,
            }),
        }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Stable catalog identity; token rotation never changes it.
    pub fn cache_identity(&self) -> String {
        format!("cmd:{}", self.command)
    }

    /// The token requests carry, minting it when the cache is empty or expired.
    pub fn token(&self) -> Result<String, CommandTokenError> {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !cache.token.is_empty() && cache.expires_at.is_some_and(|at| Instant::now() < at) {
            return Ok(cache.token.clone());
        }
        let started = Instant::now();
        let (token, ttl) = mint(&self.command, &self.label)?;
        let lifetime = match ttl {
            Some(ttl) => (ttl - TOKEN_REFRESH_LEEWAY_SECONDS).max(5.0),
            None => NO_TTL_REFRESH_SECONDS,
        };
        let expires_at = started + Duration::from_secs_f64(lifetime);
        if Instant::now() >= expires_at {
            return Err(expired_while_minting(&self.label));
        }
        cache.token = token.clone();
        cache.expires_at = Some(expires_at);
        Ok(token)
    }

    /// Test seam: force the cache past expiry.
    #[doc(hidden)]
    pub fn force_expire(&self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.expires_at = Some(Instant::now() - Duration::from_secs(1));
    }
}

/// A per-request token provider for `key_cmd`, or `None` when unset/blank.
pub fn build_command_token_provider(
    key_cmd: &str,
    label: &str,
) -> Option<std::sync::Arc<CommandTokenSource>> {
    let command = key_cmd.trim();
    (!command.is_empty()).then(|| std::sync::Arc::new(CommandTokenSource::new(command, label)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that prints `contents` verbatim on the current platform, paired with the
    /// temporary directory that owns the payload file.
    fn emitting(contents: &str) -> (tempfile::TempDir, String) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.txt");
        std::fs::write(&path, contents).unwrap();
        let quoted = format!("\"{}\"", path.display());
        let command = if cfg!(windows) {
            format!("type {quoted}")
        } else {
            format!("cat {quoted}")
        };
        (directory, command)
    }

    #[test]
    fn mints_bare_json_and_ttl_shapes() {
        let (_plain, plain) = emitting("tok-abc\n");
        assert_eq!(
            CommandTokenSource::new(plain, "dbx").token().unwrap(),
            "tok-abc"
        );
        let (_json, json) = emitting("{\"access_token\":\"tok-json\",\"expires_in\":3600}\n");
        assert_eq!(
            CommandTokenSource::new(json, "dbx").token().unwrap(),
            "tok-json"
        );
        let source = CommandTokenSource::new("echo tok-nl", "dbx");
        assert_eq!(source.token().unwrap(), "tok-nl");
    }

    #[test]
    fn rejects_bad_outputs_without_leaking_output_or_command() {
        let (multiline_dir, multiline) = emitting("banner\ntok-real\n");
        let (no_token_dir, no_token) = emitting("{\"nope\":1}\n");
        let (empty_dir, empty) = emitting("");
        let cases = [
            (multiline, "multiple lines"),
            (no_token, "access_token"),
            (empty, "no output"),
            ("exit 3".to_owned(), "exited 3"),
        ];
        for (command, expected) in cases {
            let error = CommandTokenSource::new(command.clone(), "dbx")
                .token()
                .unwrap_err();
            assert!(error.0.contains(expected), "{command}: {error}");
            assert!(!error.0.contains(&command), "{error}");
        }
        drop((multiline_dir, no_token_dir, empty_dir));
        let failing = if cfg!(windows) {
            "echo SENTINEL-SECRET & exit 1"
        } else {
            "printf 'SENTINEL-SECRET'; exit 1"
        };
        let error = CommandTokenSource::new(failing, "dbx").token().unwrap_err();
        assert!(!error.0.contains("SENTINEL-SECRET"));
        assert!(!error.0.contains(failing));
        assert!(error.0.contains("dbx"));
    }

    #[test]
    fn caches_and_re_mints_after_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.txt");
        std::fs::write(&path, "tok-one\n").unwrap();
        let quoted = format!("\"{}\"", path.display());
        let command = if cfg!(windows) {
            format!("type {quoted}")
        } else {
            format!("cat {quoted}")
        };
        let source = CommandTokenSource::new(command, "dbx");
        let first = source.token().unwrap();
        assert_eq!(source.token().unwrap(), first);
        std::fs::write(&path, "tok-two\n").unwrap();
        source.force_expire();
        assert_ne!(source.token().unwrap(), first);
    }

    #[test]
    fn absolute_expiry_yields_a_ttl() {
        let deadline = (chrono::Utc::now() + chrono::TimeDelta::seconds(1800))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let (_dir, absolute) = emitting(&format!(
            "{{\"access_token\":\"t\",\"expiresOn\":\"{deadline}\"}}"
        ));
        let (_, ttl) = mint(&absolute, "p").unwrap();
        assert!(
            ttl.is_some_and(|ttl| (1700.0..=1800.0).contains(&ttl)),
            "{ttl:?}"
        );
        let (_dir, expires_in) =
            emitting("{\"access_token\":\"t\",\"expires_in\":120,\"expiry\":\"bad\"}");
        let (_, ttl) = mint(&expires_in, "p").unwrap();
        assert_eq!(ttl, Some(120.0));
        let (_dir, junk) = emitting("{\"access_token\":\"t\",\"expiry\":\"whenever\"}");
        let (_, ttl) = mint(&junk, "p").unwrap();
        assert_eq!(ttl, None);
    }
}
