//! `command` secret source: resolve a KEY=VALUE blob from a user-configured helper (upstream
//! `agent/secret_sources/command.py`).
//!
//! The helper command is the user's own configuration and runs via `/bin/sh -c` on POSIX only.
//! The requested key travels as `HERMES_SECRET_KEY` data (never interpolated), stdout/stderr are
//! piped (stderr captured and discarded), output is capped at 1 MiB, the run has a hard timeout
//! (default 3s), and failure messages contain structured fields only — never the command, the
//! helper's stderr, or any value.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{ErrorKind, FetchContext, FetchResult, SecretSource, SourceShape, is_valid_env_name};

/// One child invocation request for the injectable executable seam.
#[derive(Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub label: String,
    /// Optional stdin bytes (secret prompts/passwords; never logged, never placed in argv).
    pub stdin: Option<Vec<u8>>,
}

impl std::fmt::Debug for CommandRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CommandRequest")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("timeout", &self.timeout)
            .field("label", &self.label)
            .field("has_stdin", &self.stdin.is_some())
            .finish()
    }
}

/// Captured child outcome. `spawn_error` is a short structured description (never includes env).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub stdout_capped: bool,
    pub stderr_capped: bool,
    pub spawn_error: Option<String>,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.spawn_error.is_none() && !self.timed_out && self.status == 0
    }

    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Injectable executable seam used by every CLI-driven secret source.
pub trait CommandRunner: Send + Sync {
    fn run(&self, request: &CommandRequest) -> CommandOutput;
}

/// Default runner using `std::process::Command` (never a shell except where the caller passes
/// `/bin/sh` explicitly). Enforces a wall-clock timeout, caps captured output, and kills the child
/// process group on POSIX so helpers that fork children cannot keep pipes open.
#[derive(Clone, Debug, Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, request: &CommandRequest) -> CommandOutput {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .env_clear()
            .envs(&request.env)
            .stdin(if request.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return CommandOutput {
                    status: -1,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: Some(format!("spawn failed: {}", error.kind())),
                };
            }
        };
        if let Some(input) = request.stdin.as_ref()
            && let Some(mut child_stdin) = child.stdin.take()
        {
            let input = input.clone();
            std::thread::spawn(move || {
                let _ = child_stdin.write_all(&input);
            });
        }
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let cap = request.max_output_bytes;
        let stdout_reader = std::thread::spawn(move || read_capped(stdout_pipe, cap));
        let stderr_reader = std::thread::spawn(move || read_capped(stderr_pipe, cap));
        let deadline = Instant::now() + request.timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        kill_child_tree(&mut child);
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    kill_child_tree(&mut child);
                    break None;
                }
            }
        };
        let (stdout, stdout_capped) = stdout_reader.join().unwrap_or((Vec::new(), false));
        let (stderr, stderr_capped) = stderr_reader.join().unwrap_or((Vec::new(), false));
        CommandOutput {
            status: status.and_then(|status| status.code()).unwrap_or(-1),
            stdout,
            stderr,
            timed_out,
            stdout_capped,
            stderr_capped,
            spawn_error: None,
        }
    }
}

fn read_capped<R: std::io::Read>(pipe: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let Some(mut pipe) = pipe else {
        return (Vec::new(), false);
    };
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut capped = false;
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if buffer.len() < cap {
                    let room = cap - buffer.len();
                    let take = count.min(room);
                    buffer.extend_from_slice(&chunk[..take]);
                    if take < count {
                        capped = true;
                    }
                } else {
                    capped = true;
                }
                if capped {
                    // Keep draining so the child does not block on a full pipe while we wait.
                }
            }
        }
    }
    (buffer, capped)
}

fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if let Some(pid) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    let _ = child.kill();
}

pub fn scrub_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Allowlisted environment for vault helper CLIs: process basics, locale, proxy/TLS, plus explicit
/// per-caller allow names. Never a broad `*_TOKEN`/`*_API_KEY` pattern.
const PROVIDER_ENV_BASE: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "SystemRoot",
    "APPDATA",
    "LOCALAPPDATA",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

pub fn build_minimal_provider_env(
    source_env: &BTreeMap<String, String>,
    allow_env: &[&str],
    extra_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in PROVIDER_ENV_BASE.iter().chain(allow_env.iter()) {
        if let Some(value) = source_env.get(*key) {
            env.insert((*key).to_owned(), value.clone());
        }
    }
    for (key, value) in extra_env {
        env.insert(key.clone(), value.clone());
    }
    env.insert("NO_COLOR".to_owned(), "1".to_owned());
    env
}

/// Run a secret-manager helper CLI with an allowlisted env, scrubbing ANSI from stderr.
pub fn run_secret_cli(
    runner: &dyn CommandRunner,
    argv: &[String],
    source_env: &BTreeMap<String, String>,
    allow_env: &[&str],
    extra_env: &BTreeMap<String, String>,
    timeout: Duration,
) -> CommandOutput {
    let program = argv.first().cloned().unwrap_or_default();
    let label = std::path::Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&program)
        .to_owned();
    let env = build_minimal_provider_env(source_env, allow_env, extra_env);
    let mut output = runner.run(&CommandRequest {
        program,
        args: argv[1..].to_vec(),
        env,
        timeout,
        max_output_bytes: 4 * 1024 * 1024,
        label,
        stdin: None,
    });
    output.stderr = scrub_ansi(&output.stderr_lossy()).into_bytes();
    output
}

const COMMAND_TIMEOUT_SECONDS: f64 = 3.0;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

pub fn unquote_dotenv_value(raw: &str) -> String {
    let text = raw.trim();
    if text.len() >= 2 {
        let bytes = text.as_bytes();
        let first = bytes[0] as char;
        let last = bytes[bytes.len() - 1] as char;
        if first == last && (first == '"' || first == '\'') {
            return text[1..text.len() - 1].to_owned();
        }
    }
    text.to_owned()
}

/// Parse a KEY=VALUE blob; comments and non-env-shaped lines are skipped.
pub fn parse_dotenv_map(stdout: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for raw in stdout.replace("\r\n", "\n").split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if is_valid_env_name(name) {
            out.insert(name.to_owned(), unquote_dotenv_value(value));
        }
    }
    out
}

/// User-configured helper command as a **bulk** source.
pub struct CommandSource {
    runner: Arc<dyn CommandRunner>,
    native_posix_only: bool,
}

impl Default for CommandSource {
    fn default() -> Self {
        Self {
            runner: Arc::new(SystemCommandRunner),
            native_posix_only: true,
        }
    }
}

impl std::fmt::Debug for CommandSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CommandSource").finish()
    }
}

impl CommandSource {
    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            native_posix_only: false,
        }
    }

    fn run_helper(&self, cfg: &Value, key: &str, ctx: &FetchContext) -> Result<String, String> {
        if cfg!(windows) && self.native_posix_only {
            return Err("the 'command' provider is POSIX-only (needs /bin/sh)".to_owned());
        }
        let command = cfg
            .as_object()
            .and_then(|map| map.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if command.is_empty() {
            return Err("helper command is empty".to_owned());
        }
        let timeout = cfg
            .as_object()
            .and_then(|map| map.get("helper_timeout_seconds"))
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(COMMAND_TIMEOUT_SECONDS);
        let mut env = ctx.env.clone();
        env.insert("HERMES_SECRET_KEY".to_owned(), key.to_owned());
        env.insert("NO_COLOR".to_owned(), "1".to_owned());
        let output = self.runner.run(&CommandRequest {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), command.to_owned()],
            env,
            timeout: Duration::from_secs_f64(timeout),
            max_output_bytes: MAX_OUTPUT_BYTES + 1,
            label: "sh".to_owned(),
            stdin: None,
        });
        if output.timed_out {
            // Structured field only: never the command or helper stderr.
            return Err(format!(
                "helper timed out after {timeout}s; resolving no value"
            ));
        }
        if let Some(error) = output.spawn_error {
            return Err(format!("helper failed to spawn; errno class: {error}"));
        }
        if output.status != 0 {
            let signal = if output.status < 0 { "nonzero" } else { "none" };
            return Err(format!(
                "helper failed; resolving no value: code={} signal={signal}",
                output.status
            ));
        }
        if output.stdout_capped || output.stdout.len() > MAX_OUTPUT_BYTES {
            return Err(format!(
                "helper output exceeded the {MAX_OUTPUT_BYTES}-byte cap; resolving no value"
            ));
        }
        Ok(output.stdout_lossy())
    }
}

impl SecretSource for CommandSource {
    fn name(&self) -> &str {
        "command"
    }

    fn label(&self) -> String {
        "Command helper".to_owned()
    }

    fn shape(&self) -> SourceShape {
        SourceShape::Bulk
    }

    fn fetch(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult {
        let mut result = FetchResult::default();
        let command = cfg
            .as_object()
            .and_then(|map| map.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if command.is_empty() {
            return result.fail(
                "secrets.command.enabled is true but secrets.command.command is empty.  Set the helper command in config.yaml.",
                ErrorKind::NotConfigured,
            );
        }
        if cfg!(windows) && self.native_posix_only {
            return result.fail(
                "the 'command' secret source is POSIX-only (needs /bin/sh); skipping on Windows",
                ErrorKind::NotConfigured,
            );
        }
        let stdout = match self.run_helper(cfg, "", ctx) {
            Ok(stdout) => stdout,
            Err(error) => {
                let kind = if error.contains("timed out") {
                    ErrorKind::Timeout
                } else {
                    ErrorKind::Internal
                };
                result.fail(error, kind);
                return result;
            }
        };
        let secrets = parse_dotenv_map(&stdout);
        if secrets.is_empty() {
            result
                .warnings
                .push("helper output was not a KEY=VALUE map; nothing to apply".to_owned());
            return result;
        }
        result.secrets = secrets;
        result
    }

    fn remediation(&self, kind: Option<ErrorKind>, cfg: &Value) -> String {
        match kind {
            Some(ErrorKind::NotConfigured) => {
                "Set secrets.command.command in config.yaml to a fast, non-interactive helper that prints KEY=VALUE lines.".to_owned()
            }
            Some(ErrorKind::Internal) => {
                "Run the helper manually in a shell to see its real error — Hermes discards helper stderr so diagnostics can't leak secret material.".to_owned()
            }
            _ => super::SecretSource::remediation_default(self, kind, cfg),
        }
    }

    fn diagnose(&self, cfg: &Value, _ctx: &FetchContext) -> Vec<String> {
        if !self.is_enabled(cfg) {
            return Vec::new();
        }
        let mut messages = Vec::new();
        let command = cfg
            .as_object()
            .and_then(|map| map.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if command.is_empty() {
            messages.push("secrets.command.command is empty".to_owned());
        }
        if cfg!(windows) {
            messages.push("the command secret source is POSIX-only (needs /bin/sh)".to_owned());
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRunner {
        replies: std::sync::Mutex<std::collections::VecDeque<CommandOutput>>,
        seen: std::sync::Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                replies: std::sync::Mutex::new(replies.into()),
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> CommandOutput {
            self.seen.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(CommandOutput {
                    status: 1,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: None,
                })
        }
    }

    fn ok(stdout: &str) -> CommandOutput {
        CommandOutput {
            status: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }
    }

    #[test]
    fn unquote_and_parse_dotenv_map() {
        assert_eq!(unquote_dotenv_value("\"abc\""), "abc");
        assert_eq!(unquote_dotenv_value("'abc'"), "abc");
        assert_eq!(unquote_dotenv_value("\"\""), "");
        assert_eq!(unquote_dotenv_value("\""), "\"");
        assert_eq!(unquote_dotenv_value("  plain  "), "plain");
        let parsed = parse_dotenv_map("# comment\nA=1\nB=\"two\"\nbad-line\n1BAD=x\nC=''\n");
        assert_eq!(parsed.get("A").map(String::as_str), Some("1"));
        assert_eq!(parsed.get("B").map(String::as_str), Some("two"));
        assert_eq!(parsed.get("C").map(String::as_str), Some(""));
        assert!(!parsed.contains_key("1BAD"));
    }

    #[test]
    fn fetch_uses_runner_seam_and_never_interpolates_key() {
        let runner = FakeRunner::new(vec![ok("CMDTEST_API_KEY=sk-applied\nCMDTEST_TOKEN=tok\n")]);
        let source = CommandSource::with_runner(runner.clone());
        let ctx = FetchContext::new(
            "/tmp/profile",
            BTreeMap::from([("PROFILE_ONLY".to_owned(), "profile-value".to_owned())]),
            1.0,
        );
        let result = source.fetch(
            &serde_json::json!({"enabled": true, "command": "helper"}),
            &ctx,
        );
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.secrets["CMDTEST_API_KEY"], "sk-applied");
        assert_eq!(result.secrets["CMDTEST_TOKEN"], "tok");
        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen[0].program, "/bin/sh");
        assert_eq!(seen[0].args, vec!["-c".to_owned(), "helper".to_owned()]);
        assert_eq!(seen[0].env["HERMES_SECRET_KEY"], "");
        assert_eq!(seen[0].env["PROFILE_ONLY"], "profile-value");
        assert_eq!(seen[0].env["NO_COLOR"], "1");
    }

    #[test]
    fn failures_degrade_safely_without_command_or_stderr() {
        let secret = "sk-super-secret-value-do-not-log";
        let runner = FakeRunner::new(vec![CommandOutput {
            status: 7,
            stdout: Vec::new(),
            stderr: format!("helper name and {secret}").into_bytes(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }]);
        let source = CommandSource::with_runner(runner);
        let ctx = FetchContext::new("/tmp/profile", BTreeMap::new(), 1.0);
        let result = source.fetch(
            &serde_json::json!({"enabled": true, "command": "distinct-helper-name"}),
            &ctx,
        );
        assert!(!result.ok());
        let rendered = format!("{result:?}");
        assert!(!rendered.contains(secret));
        assert!(!rendered.contains("distinct-helper-name"));
        assert!(result.error.unwrap().contains("code=7"));

        let runner = FakeRunner::new(vec![CommandOutput {
            status: -1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            timed_out: true,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }]);
        let source = CommandSource::with_runner(runner);
        let result = source.fetch(
            &serde_json::json!({"enabled": true, "command": "sleep 30"}),
            &ctx,
        );
        assert_eq!(result.error_kind, Some(ErrorKind::Timeout));
    }

    #[cfg(unix)]
    #[test]
    fn real_helper_runs_with_allowlisted_env_and_never_inherits_global() {
        // A real shell script using only POSIX sh, gated to unix; no sleeps.
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("helper.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf 'REALTEST_KEY=from-helper\\n'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let source = CommandSource::default();
        let ctx = FetchContext::new(
            temp.path(),
            BTreeMap::from([(
                "PATH".to_owned(),
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned()),
            )]),
            1.0,
        );
        let result = source.fetch(
            &serde_json::json!({
                "enabled": true,
                "command": format!("{}", script.display()),
                "helper_timeout_seconds": 5
            }),
            &ctx,
        );
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.secrets["REALTEST_KEY"], "from-helper");
    }
}
