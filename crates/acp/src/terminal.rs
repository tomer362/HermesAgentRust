//! Client-side ACP terminal capability bridge (`terminal/*`).
//!
//! ACP editors advertise `clientCapabilities.terminal` and may delegate command execution to
//! the client through `terminal/create`, `terminal/output`, `terminal/wait_for_exit`,
//! `terminal/kill` and `terminal/release`. This bridge is deliberately bounded:
//!
//! - every command runs directly (no shell) in a canonical `cwd` confined to the session root;
//! - the child inherits only a small safe environment allowlist; editor-supplied env entries
//!   cannot install dynamic-loader preloads;
//! - output is captured into a bounded UTF-8 buffer (`outputByteLimit` clamped to a hard cap)
//!   and readers keep draining so a chatty child cannot deadlock;
//! - at most [`MAX_TERMINALS`] live terminals exist, ids are opaque, and waits are bounded;
//! - `terminal/release` removes state and reaps/kills the child (registry drop cleans up too).

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::protocol::{
    ERROR_KIND_TERMINAL_TIMEOUT, RpcError, acp_client_method_not_found, acp_invalid_params,
    acp_typed_error,
};

pub const TERMINAL_CREATE_METHOD: &str = "terminal/create";
pub const TERMINAL_OUTPUT_METHOD: &str = "terminal/output";
pub const TERMINAL_WAIT_FOR_EXIT_METHOD: &str = "terminal/wait_for_exit";
pub const TERMINAL_KILL_METHOD: &str = "terminal/kill";
pub const TERMINAL_RELEASE_METHOD: &str = "terminal/release";

pub const MAX_TERMINALS: usize = 16;
pub const MAX_TERMINAL_COMMAND_BYTES: usize = 4 * 1024;
pub const MAX_TERMINAL_ARGS: usize = 128;
pub const MAX_TERMINAL_ARGS_BYTES: usize = 64 * 1024;
pub const MAX_TERMINAL_ENV_VARS: usize = 64;
pub const MAX_TERMINAL_ENV_BYTES: usize = 32 * 1024;
pub const DEFAULT_OUTPUT_BYTE_LIMIT: usize = 1024 * 1024;
pub const MAX_OUTPUT_BYTE_LIMIT: usize = 4 * 1024 * 1024;
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Environment variables inherited by terminal children (credentials and loader hooks excluded).
const SAFE_INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "NUMBER_OF_PROCESSORS",
];

/// Loader/runtime hooks an editor-supplied env entry must never install into a child process.
const DENIED_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_"];
const DENIED_ENV_NAMES: &[&str] = &[
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "RUSTC_WRAPPER",
    "BASH_ENV",
    "ENV",
];

#[derive(Clone)]
struct TerminalOutput {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl TerminalOutput {
    fn append(&mut self, chunk: &[u8]) {
        if self.bytes.len() >= self.limit {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let remaining = self.limit - self.bytes.len();
        if chunk.len() > remaining {
            self.bytes.extend_from_slice(&chunk[..remaining]);
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(chunk);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExitInfo {
    exit_code: Option<i32>,
    signal: Option<String>,
}

impl ExitInfo {
    fn to_json(&self) -> Value {
        let mut object = Map::new();
        if let Some(code) = self.exit_code {
            object.insert("exitCode".to_owned(), json!(code));
        }
        if let Some(signal) = &self.signal {
            object.insert("signal".to_owned(), json!(signal));
        }
        Value::Object(object)
    }
}

struct TerminalProcess {
    output: Arc<Mutex<TerminalOutput>>,
    child: Mutex<Option<Child>>,
    exit: Mutex<Option<ExitInfo>>,
    readers: Mutex<Vec<JoinHandle<()>>>,
    /// Child process id. On Unix the child is spawned as its own process-group leader, so its
    /// pid is also the process-group id used to reap descendants that outlive the leader.
    pid: u32,
}

impl TerminalProcess {
    fn join_readers(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut readers = lock(&self.readers);
            std::mem::take(&mut *readers)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn poll_exit(&self) -> Option<ExitInfo> {
        if let Some(info) = lock(&self.exit).clone() {
            self.join_readers();
            return Some(info);
        }
        let found = {
            let mut child_guard = lock(&self.child);
            if let Some(child) = child_guard.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let info = exit_info(status);
                        *lock(&self.exit) = Some(info.clone());
                        *child_guard = None;
                        Some(info)
                    }
                    Ok(None) => None,
                    Err(_) => {
                        let info = ExitInfo {
                            exit_code: None,
                            signal: None,
                        };
                        *lock(&self.exit) = Some(info.clone());
                        *child_guard = None;
                        Some(info)
                    }
                }
            } else {
                lock(&self.exit).clone()
            }
        };
        if found.is_some() {
            self.join_readers();
        }
        found
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        use nix::unistd::Pid;
        let pgid = self.pid as i32;
        if pgid > 0 {
            // The group may already be gone when only the reaped leader existed; ESRCH is benign.
            let _ = nix::sys::signal::killpg(Pid::from_raw(pgid), signal);
        }
    }

    #[cfg(windows)]
    fn kill_windows_tree(&self) {
        let pid = self.pid.to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn kill(&self) {
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGTERM);
        let mut child_guard = lock(&self.child);
        if let Some(child) = child_guard.as_mut() {
            #[cfg(windows)]
            self.kill_windows_tree();
            let _ = child.kill();
        }
        #[cfg(windows)]
        if child_guard.is_none() {
            self.kill_windows_tree();
        }
        #[cfg(unix)]
        {
            drop(child_guard);
            self.signal_group(nix::sys::signal::Signal::SIGKILL);
        }
    }

    fn terminate_and_reap(&self) {
        // Kill the whole process group first so grandchildren started by the terminal command
        // cannot survive a release/registry drop after the direct child is reaped.
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGKILL);
        let mut child_guard = lock(&self.child);
        if let Some(mut child) = child_guard.take() {
            #[cfg(windows)]
            self.kill_windows_tree();
            let _ = child.kill();
            let status = child.wait();
            if let Ok(status) = status {
                *lock(&self.exit) = Some(exit_info(status));
            }
        } else {
            #[cfg(windows)]
            self.kill_windows_tree();
        }
        drop(child_guard);
        // A descendant may have forked between the first signal and the leader's wait.
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGKILL);
        self.join_readers();
    }
}

struct TerminalRegistry {
    next_id: u64,
    terminals: HashMap<String, Arc<TerminalProcess>>,
}

impl Drop for TerminalRegistry {
    fn drop(&mut self) {
        for (_, terminal) in self.terminals.drain() {
            terminal.terminate_and_reap();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn exit_info(status: ExitStatus) -> ExitInfo {
    if let Some(code) = status.code() {
        return ExitInfo {
            exit_code: Some(code),
            signal: None,
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ExitInfo {
                exit_code: None,
                signal: Some(signal_name(signal)),
            };
        }
    }
    ExitInfo {
        exit_code: None,
        signal: None,
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        3 => "SIGQUIT".to_owned(),
        6 => "SIGABRT".to_owned(),
        9 => "SIGKILL".to_owned(),
        11 => "SIGSEGV".to_owned(),
        13 => "SIGPIPE".to_owned(),
        14 => "SIGALRM".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

struct CreateRequest {
    cwd: PathBuf,
    command: String,
    args: Vec<String>,
    env: Vec<(OsString, OsString)>,
    output_limit: usize,
}

/// Bounded client-side terminal capability rooted at one session `cwd`.
#[derive(Clone)]
pub struct TerminalBridge {
    root: PathBuf,
    max_output_bytes: usize,
    max_terminals: usize,
    registry: Arc<Mutex<TerminalRegistry>>,
}

impl TerminalBridge {
    pub fn new(cwd: &Path) -> io::Result<Self> {
        let root = cwd.canonicalize()?;
        if !root.is_dir() {
            return Err(io::Error::other("session cwd is not a directory"));
        }
        Ok(Self {
            root,
            max_output_bytes: MAX_OUTPUT_BYTE_LIMIT,
            max_terminals: MAX_TERMINALS,
            registry: Arc::new(Mutex::new(TerminalRegistry {
                next_id: 1,
                terminals: HashMap::new(),
            })),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes.clamp(1, MAX_OUTPUT_BYTE_LIMIT);
        self
    }

    pub fn with_max_terminals(mut self, terminals: usize) -> Self {
        self.max_terminals = terminals.clamp(1, MAX_TERMINALS);
        self
    }

    /// Number of currently tracked (including exited, not yet released) terminals.
    pub fn len(&self) -> usize {
        lock(&self.registry).terminals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn resolve_cwd(&self, params: &Map<String, Value>) -> Result<PathBuf, RpcError> {
        let Some(raw) = params.get("cwd").filter(|value| !value.is_null()) else {
            return Ok(self.root.clone());
        };
        let Some(raw) = raw.as_str() else {
            return Err(acp_invalid_params("invalid params: cwd must be a string"));
        };
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(self.root.clone());
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(acp_invalid_params(
                "invalid params: terminal cwd must be an absolute path",
            ));
        }
        let canonical = path
            .canonicalize()
            .map_err(|_| acp_invalid_params("invalid params: terminal cwd is not accessible"))?;
        if !canonical.is_dir() {
            return Err(acp_invalid_params(
                "invalid params: terminal cwd is not a directory",
            ));
        }
        if !canonical.starts_with(&self.root) {
            return Err(acp_invalid_params(
                "invalid params: terminal cwd is outside the session cwd",
            ));
        }
        Ok(canonical)
    }

    fn safe_env(&self, params: &Map<String, Value>) -> Result<Vec<(OsString, OsString)>, RpcError> {
        let mut env: Vec<(OsString, OsString)> = Vec::new();
        for (key, value) in std::env::vars_os() {
            let Some(key_text) = key.to_str() else {
                continue;
            };
            let upper = key_text.to_ascii_uppercase();
            if SAFE_INHERITED_ENV.contains(&upper.as_str()) {
                env.push((key, value));
            }
        }
        let Some(raw) = params.get("env").filter(|value| !value.is_null()) else {
            return Ok(env);
        };
        let Some(entries) = raw.as_array() else {
            return Err(acp_invalid_params(
                "invalid params: terminal env must be a list of {name, value} objects",
            ));
        };
        if entries.len() > MAX_TERMINAL_ENV_VARS {
            return Err(acp_invalid_params(format!(
                "invalid params: terminal env exceeds {MAX_TERMINAL_ENV_VARS} variables"
            )));
        }
        let mut seen = std::collections::HashSet::new();
        let mut total_bytes = 0usize;
        let mut overrides = Vec::new();
        for entry in entries {
            let Some(object) = entry.as_object() else {
                return Err(acp_invalid_params(
                    "invalid params: terminal env entries must be objects",
                ));
            };
            let Some(name) = object.get("name").and_then(Value::as_str) else {
                return Err(acp_invalid_params(
                    "invalid params: terminal env name must be a string",
                ));
            };
            let Some(value) = object.get("value").and_then(Value::as_str) else {
                return Err(acp_invalid_params(
                    "invalid params: terminal env value must be a string",
                ));
            };
            if name.is_empty()
                || name.contains(['=', '\0'])
                || value.contains('\0')
                || name.chars().any(char::is_control)
            {
                return Err(acp_invalid_params(
                    "invalid params: terminal env entry is invalid",
                ));
            }
            let upper = name.to_ascii_uppercase();
            if DENIED_ENV_PREFIXES
                .iter()
                .any(|prefix| upper.starts_with(prefix))
                || DENIED_ENV_NAMES.contains(&upper.as_str())
            {
                return Err(acp_invalid_params(format!(
                    "invalid params: terminal env variable {name} is not allowed"
                )));
            }
            total_bytes = total_bytes
                .saturating_add(name.len())
                .saturating_add(value.len());
            if total_bytes > MAX_TERMINAL_ENV_BYTES {
                return Err(acp_invalid_params(format!(
                    "invalid params: terminal env exceeds {MAX_TERMINAL_ENV_BYTES} bytes"
                )));
            }
            let key = name.to_owned();
            if seen.insert(key.clone()) {
                overrides.push((key, value.to_owned()));
            } else if let Some((_, slot)) = overrides.iter_mut().find(|(key, _)| *key == name) {
                *slot = value.to_owned();
            }
        }
        for (name, value) in overrides {
            env.retain(|(key, _)| key != std::ffi::OsStr::new(&name));
            env.push((OsString::from(name), OsString::from(value)));
        }
        Ok(env)
    }

    fn parse_create(&self, params: &Map<String, Value>) -> Result<CreateRequest, RpcError> {
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| {
                acp_invalid_params("invalid params: terminal/create requires a command")
            })?;
        if command.contains('\0')
            || command.len() > MAX_TERMINAL_COMMAND_BYTES
            || command.chars().any(char::is_control)
        {
            return Err(acp_invalid_params(
                "invalid params: terminal command is invalid",
            ));
        }
        let mut args = Vec::new();
        if let Some(raw_args) = params.get("args").filter(|value| !value.is_null()) {
            let Some(items) = raw_args.as_array() else {
                return Err(acp_invalid_params(
                    "invalid params: terminal args must be a list of strings",
                ));
            };
            if items.len() > MAX_TERMINAL_ARGS {
                return Err(acp_invalid_params(format!(
                    "invalid params: terminal args exceed {MAX_TERMINAL_ARGS} entries"
                )));
            }
            let mut total = 0usize;
            for item in items {
                let Some(arg) = item.as_str() else {
                    return Err(acp_invalid_params(
                        "invalid params: terminal args must be strings",
                    ));
                };
                if arg.contains('\0') {
                    return Err(acp_invalid_params(
                        "invalid params: terminal arg contains a NUL byte",
                    ));
                }
                total = total.saturating_add(arg.len());
                if total > MAX_TERMINAL_ARGS_BYTES {
                    return Err(acp_invalid_params(format!(
                        "invalid params: terminal args exceed {MAX_TERMINAL_ARGS_BYTES} bytes"
                    )));
                }
                args.push(arg.to_owned());
            }
        }
        let output_limit = match params
            .get("outputByteLimit")
            .filter(|value| !value.is_null())
        {
            None => DEFAULT_OUTPUT_BYTE_LIMIT.min(self.max_output_bytes),
            Some(value) => {
                let Some(limit) = value.as_u64() else {
                    return Err(acp_invalid_params(
                        "invalid params: outputByteLimit must be a non-negative integer",
                    ));
                };
                if limit == 0 {
                    DEFAULT_OUTPUT_BYTE_LIMIT.min(self.max_output_bytes)
                } else {
                    usize::try_from(limit)
                        .unwrap_or(usize::MAX)
                        .min(self.max_output_bytes)
                }
            }
        };
        let cwd = self.resolve_cwd(params)?;
        let env = self.safe_env(params)?;
        Ok(CreateRequest {
            cwd,
            command: command.to_owned(),
            args,
            env,
            output_limit,
        })
    }

    fn create(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let CreateRequest {
            cwd,
            command,
            args,
            env,
            output_limit,
        } = self.parse_create(params)?;
        {
            let registry = lock(&self.registry);
            if registry.terminals.len() >= self.max_terminals {
                return Err(acp_typed_error(
                    -32000,
                    "terminal_limit_reached",
                    format!(
                        "terminal/create refused: at most {} terminals may be open",
                        self.max_terminals
                    ),
                ));
            }
        }
        let mut process = Command::new(&command);
        process
            .args(&args)
            .current_dir(&cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group: a later kill/release can signal the leader and every descendant.
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|error| {
            acp_invalid_params(format!("terminal/create failed to start command: {error}"))
        })?;
        let pid = child.id();
        let output = Arc::new(Mutex::new(TerminalOutput {
            bytes: Vec::new(),
            limit: output_limit,
            truncated: false,
        }));
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(spawn_reader(stdout, Arc::clone(&output)));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(spawn_reader(stderr, Arc::clone(&output)));
        }
        finish_create(self, child, pid, output, readers)
    }

    fn terminal(&self, params: &Map<String, Value>) -> Result<Arc<TerminalProcess>, RpcError> {
        let terminal_id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                acp_invalid_params("invalid params: terminalId must be a non-empty string")
            })?;
        lock(&self.registry)
            .terminals
            .get(terminal_id)
            .cloned()
            .ok_or_else(|| acp_invalid_params("invalid params: unknown terminalId"))
    }

    fn output(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let terminal = self.terminal(params)?;
        let exit = terminal.poll_exit();
        let snapshot = lock(&terminal.output).clone();
        let text = String::from_utf8_lossy(&snapshot.bytes).into_owned();
        let mut result = Map::new();
        result.insert("output".to_owned(), json!(text));
        result.insert("truncated".to_owned(), json!(snapshot.truncated));
        if let Some(exit) = exit {
            result.insert("exitStatus".to_owned(), exit.to_json());
        }
        Ok(Value::Object(result))
    }

    fn wait_for_exit(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let terminal = self.terminal(params)?;
        let timeout = match params.get("timeoutMs").filter(|value| !value.is_null()) {
            Some(value) => value
                .as_u64()
                .map(|millis| Duration::from_millis(millis.min(30_000)))
                .ok_or_else(|| {
                    acp_invalid_params("invalid params: timeoutMs must be a non-negative integer")
                })?,
            None => DEFAULT_WAIT_TIMEOUT,
        };
        let deadline = Instant::now() + timeout.max(Duration::from_millis(1));
        loop {
            if let Some(exit) = terminal.poll_exit() {
                return Ok(exit.to_json());
            }
            if Instant::now() >= deadline {
                return Err(acp_typed_error(
                    -32000,
                    ERROR_KIND_TERMINAL_TIMEOUT,
                    "terminal/wait_for_exit timed out waiting for the process",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn kill(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let terminal = self.terminal(params)?;
        terminal.kill();
        Ok(Value::Null)
    }

    fn release(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let terminal_id = params
            .get("terminalId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                acp_invalid_params("invalid params: terminalId must be a non-empty string")
            })?;
        let terminal = lock(&self.registry).terminals.remove(terminal_id);
        if let Some(terminal) = terminal {
            terminal.terminate_and_reap();
        }
        Ok(Value::Null)
    }

    /// Dispatch one `terminal/*` server request against this bridge.
    pub fn handle_request(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let Some(params) = params.as_object() else {
            return Err(acp_invalid_params("invalid params: expected an object"));
        };
        match method {
            TERMINAL_CREATE_METHOD => self.create(params),
            TERMINAL_OUTPUT_METHOD => self.output(params),
            TERMINAL_WAIT_FOR_EXIT_METHOD => self.wait_for_exit(params),
            TERMINAL_KILL_METHOD => self.kill(params),
            TERMINAL_RELEASE_METHOD => self.release(params),
            other => Err(acp_client_method_not_found(other)),
        }
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    output: Arc<Mutex<TerminalOutput>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => lock(&output).append(&buffer[..read]),
            }
        }
    })
}

fn finish_create(
    bridge: &TerminalBridge,
    child: Child,
    pid: u32,
    output: Arc<Mutex<TerminalOutput>>,
    readers: Vec<JoinHandle<()>>,
) -> Result<Value, RpcError> {
    let mut registry = lock(&bridge.registry);
    let terminal_id = format!("term-{}", registry.next_id);
    registry.next_id = registry.next_id.saturating_add(1);
    registry.terminals.insert(
        terminal_id.clone(),
        Arc::new(TerminalProcess {
            output,
            child: Mutex::new(Some(child)),
            exit: Mutex::new(None),
            readers: Mutex::new(readers),
            pid,
        }),
    );
    Ok(json!({ "terminalId": terminal_id }))
}
