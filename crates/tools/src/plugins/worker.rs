//! Bounded external Python worker subprocess bridge for the plugin host.
//!
//! The wire protocol is newline-delimited JSON request/response frames, capped at
//! [`MAX_WORKER_FRAME_BYTES`], over stdin/stdout. The host always speaks first with `hello`
//! and rejects a wrong protocol or a worker that does not answer before the start timeout.
//! Requests have a wall-clock timeout and an optional [`CancellationToken`]; on cancellation the
//! host sends a `cancel` notification, and on timeout or a dead/stalled worker the host kills
//! the child so a wedged plugin cannot hold the host forever. Restarts are bounded per rolling
//! window (mirroring upstream `PluginHost._RESTART_BUDGET` / `_RESTART_WINDOW_SECS`).
//!
//! Worker environments are fail-closed: the child starts from an empty environment and gets
//! only safe OS variables, `HERMES_HOME` / host markers, and the variables a plugin manifest or
//! secret config schema explicitly declares (resolved from the profile `.env` layers with
//! ambient fallback). Ambient credentials are never inherited wholesale and values never
//! appear in errors or diagnostics.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use hermes_config::credentials::ProfileEnv;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::manifest::PluginManifest;

/// Protocol version spoken by the host and embedded worker.
pub const PLUGIN_WORKER_PROTOCOL: i64 = 1;
/// Maximum size of one wire frame in either direction.
pub const MAX_WORKER_FRAME_BYTES: usize = 1024 * 1024;
/// Where plugin code runs (`plugins.isolation`). Only `host` enables the external Python
/// worker; the default `in_process` leaves the native Rust runtime Python-free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationMode {
    InProcess,
    Host,
}

impl IsolationMode {
    pub fn parse(value: Option<&str>) -> Self {
        match value
            .map(str::trim)
            .map(|text| text.to_ascii_lowercase().replace('-', "_"))
            .as_deref()
        {
            Some("host") => Self::Host,
            _ => Self::InProcess,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::Host => "host",
        }
    }
}

/// Default handshake deadline.
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);
/// Default tool call deadline.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Default hook callback deadline (`plugins.hook_callback_timeout` default 30s).
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(30);
/// Default plugin load deadline (`plugins.load_timeout_seconds` default 10s).
pub const DEFAULT_LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest accepted plugin load deadline.
pub const MAX_LOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// Longest accepted hook deadline.
pub const MAX_HOOK_TIMEOUT: Duration = Duration::from_secs(600);
/// Default bounded restart budget per rolling window.
pub const DEFAULT_RESTART_BUDGET: usize = 3;
/// Default rolling restart window.
pub const DEFAULT_RESTART_WINDOW: Duration = Duration::from_secs(600);

const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;
const WORKER_ENTRY_SCRIPT: &str = include_str!("worker_entry.py");

const SAFE_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR",
];
const SAFE_ENV_KEYS_CASE_INSENSITIVE: &[&str] = &[
    "PATH",
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

/// Why a worker request failed. `Display` is intentionally bounded and never includes
/// environment values or raw stderr.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkerError {
    Config(String),
    Spawn(String),
    Protocol(String),
    Closed(String),
    Timeout { method: String, timeout: Duration },
    Cancelled { method: String },
    Remote { type_name: String, message: String },
    RestartRefused { deaths: usize, window: Duration },
    PayloadTooLarge { bytes: usize },
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) | Self::Spawn(message) | Self::Protocol(message) => {
                formatter.write_str(message)
            }
            Self::Closed(message) => write!(formatter, "plugin host is unavailable: {message}"),
            Self::Timeout { method, timeout } => write!(
                formatter,
                "plugin host request '{method}' timed out after {:.1}s; the worker was terminated",
                timeout.as_secs_f64()
            ),
            Self::Cancelled { method } => {
                write!(formatter, "plugin host request '{method}' was cancelled")
            }
            Self::Remote { type_name, message } => {
                if type_name.is_empty() {
                    write!(formatter, "{message}")
                } else {
                    write!(formatter, "{type_name}: {message}")
                }
            }
            Self::RestartRefused { deaths, window } => write!(
                formatter,
                "plugin host process died {deaths} times in {:.0}s; not restarting it again",
                window.as_secs_f64()
            ),
            Self::PayloadTooLarge { bytes } => write!(
                formatter,
                "plugin host frame exceeds limit ({bytes} bytes > {MAX_WORKER_FRAME_BYTES})"
            ),
        }
    }
}

impl std::error::Error for WorkerError {}

impl WorkerError {
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed(_))
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    pub fn is_restart_refused(&self) -> bool {
        matches!(self, Self::RestartRefused { .. })
    }
}

/// Host-side request handler for nested worker->host requests (`ctx.dispatch_tool`, config
/// facade). The worker protocol allows a plugin callback to call back into the host while the
/// host waits for its own response; the host serves those requests concurrently on the same
/// connection. Implementations must be bounded and fail closed.
#[async_trait]
pub trait HostRequestHandler: Send + Sync {
    async fn handle_host_request(&self, method: &str, params: Value) -> Result<Value, WorkerError>;
}

/// Configuration for the external worker process.
#[derive(Clone)]
pub struct WorkerConfig {
    /// Complete worker command excluding [`Self::launcher`] (e.g. `python3 -I -u -c ...`).
    /// `None` uses the embedded Python worker through the platform Python executable.
    pub command: Option<Vec<String>>,
    /// `plugins.host.launcher` argv prefix (sandbox runner) prepended to the command.
    pub launcher: Vec<String>,
    /// Profile root: worker cwd and `HERMES_HOME`.
    pub profile: PathBuf,
    /// Ambient environment source. Production uses `std::env::vars`; tests can provide a map
    /// without mutating the process environment.
    pub ambient_env: BTreeMap<String, String>,
    /// Profile `.env` layers used to resolve declared plugin credentials.
    pub profile_env: ProfileEnv,
    /// Explicitly declared environment variable names that may be forwarded to the worker.
    pub allowed_env: BTreeSet<String>,
    pub start_timeout: Duration,
    pub max_restarts: usize,
    pub restart_window: Duration,
}

impl WorkerConfig {
    pub fn new(profile: PathBuf) -> Self {
        let profile_env = ProfileEnv::load(&profile);
        Self {
            command: None,
            launcher: Vec::new(),
            profile,
            ambient_env: std::env::vars().collect(),
            profile_env,
            allowed_env: BTreeSet::new(),
            start_timeout: DEFAULT_START_TIMEOUT,
            max_restarts: DEFAULT_RESTART_BUDGET,
            restart_window: DEFAULT_RESTART_WINDOW,
        }
    }

    pub fn for_profile(profile: &Path) -> Self {
        Self {
            command: None,
            launcher: Vec::new(),
            profile: profile.to_path_buf(),
            ambient_env: std::env::vars().collect(),
            profile_env: ProfileEnv::load(profile),
            allowed_env: BTreeSet::new(),
            start_timeout: DEFAULT_START_TIMEOUT,
            max_restarts: DEFAULT_RESTART_BUDGET,
            restart_window: DEFAULT_RESTART_WINDOW,
        }
    }

    pub fn with_declared_envs(mut self, manifests: &[PluginManifest]) -> Self {
        let mut names = BTreeSet::new();
        for manifest in manifests {
            names.extend(manifest.scoped_env_names());
        }
        self.allowed_env = names;
        self
    }

    /// Materialize the embedded worker entry script in the profile cache (the script is too
    /// large to pass via `-c` on Windows) and return its path.
    fn worker_script_path(&self) -> Result<PathBuf, WorkerError> {
        let dir = self.profile.join("cache").join("plugins");
        std::fs::create_dir_all(&dir).map_err(|error| {
            WorkerError::Config(format!("create plugin worker cache dir failed: {error}"))
        })?;
        let path = dir.join("worker_entry.py");
        let current = std::fs::read_to_string(&path).ok();
        if current.as_deref() != Some(WORKER_ENTRY_SCRIPT) {
            let temporary = dir.join(format!(
                ".worker_entry.{}.{}.tmp",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos())
            ));
            std::fs::write(&temporary, WORKER_ENTRY_SCRIPT).map_err(|error| {
                WorkerError::Config(format!("write plugin worker script failed: {error}"))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
            }
            if let Err(error) = std::fs::rename(&temporary, &path)
                && !path.exists()
            {
                let _ = std::fs::remove_file(&temporary);
                return Err(WorkerError::Config(format!(
                    "publish plugin worker script failed: {error}"
                )));
            }
            let _ = std::fs::remove_file(&temporary);
        }
        Ok(path)
    }

    /// Spawn argv: launcher prefix plus configured/embedded worker command.
    pub fn argv(&self) -> Result<Vec<String>, WorkerError> {
        let base = match &self.command {
            Some(command) if !command.is_empty() => command.clone(),
            Some(_) => return Err(WorkerError::Config("worker command is empty".to_owned())),
            None => {
                let script = self.worker_script_path()?;
                // Prefer the profile-local PM environment when the bounded package manager has
                // created one, so admitted plugin dependencies are importable.
                let pm_python = super::pm::pm_venv_python(&self.profile);
                let python = if pm_python.is_file() {
                    pm_python
                } else if cfg!(windows) {
                    PathBuf::from("python")
                } else {
                    PathBuf::from("python3")
                };
                vec![
                    python.to_string_lossy().into_owned(),
                    "-I".to_owned(),
                    "-u".to_owned(),
                    script.to_string_lossy().into_owned(),
                ]
            }
        };
        let mut argv = self.launcher.clone();
        argv.extend(base);
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err(WorkerError::Config(
                "worker command has no executable".to_owned(),
            ));
        }
        if argv.iter().any(|part| part.contains('\0')) {
            return Err(WorkerError::Config(
                "worker command contains a NUL byte".to_owned(),
            ));
        }
        Ok(argv)
    }
}

fn is_safe_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SAFE_ENV_KEYS.contains(&key)
        || SAFE_ENV_KEYS_CASE_INSENSITIVE
            .iter()
            .any(|safe| *safe == upper)
        || key.starts_with("XDG_")
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Build the fail-closed worker environment. Public for direct unit tests.
pub fn build_worker_env(config: &WorkerConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in &config.ambient_env {
        if is_safe_env_key(key) && value.len() <= 64 * 1024 {
            env.insert(key.clone(), value.clone());
        }
    }
    env.insert(
        "HERMES_HOME".to_owned(),
        config.profile.to_string_lossy().into_owned(),
    );
    env.insert("HERMES_PLUGIN_HOST_PROCESS".to_owned(), "1".to_owned());
    env.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
    for name in &config.allowed_env {
        if !valid_env_name(name) {
            continue;
        }
        if let Some(value) = config
            .profile_env
            .resolve(name, |key| config.ambient_env.get(key).cloned())
            && !value.is_empty()
            && !value.contains('\0')
        {
            env.insert(name.clone(), value);
        }
    }
    env
}

/// Read one newline-delimited frame with a hard byte cap.
async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut frame: Vec<u8> = Vec::new();
    loop {
        let mut complete = false;
        let consumed;
        {
            let available = reader
                .fill_buf()
                .await
                .map_err(|error| format!("read plugin worker stdout failed: {error}"))?;
            if available.is_empty() {
                if frame.is_empty() {
                    return Ok(None);
                }
                return Err("plugin worker closed stdout mid-frame".to_owned());
            }
            if let Some(position) = available.iter().position(|&byte| byte == b'\n') {
                if frame.len() + position > max_bytes {
                    return Err(format!("plugin worker frame exceeds {max_bytes} bytes"));
                }
                frame.extend_from_slice(&available[..position]);
                consumed = position + 1;
                complete = true;
            } else {
                if frame.len() + available.len() > max_bytes {
                    return Err(format!("plugin worker frame exceeds {max_bytes} bytes"));
                }
                frame.extend_from_slice(available);
                consumed = available.len();
            }
        }
        reader.consume(consumed);
        if complete {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}

type Pending = StdMutex<HashMap<u64, oneshot::Sender<Result<Value, WorkerError>>>>;

fn fail_pending(pending: &Pending, closed: &StdMutex<Option<WorkerError>>, error: WorkerError) {
    {
        let mut slot = closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(error.clone());
        }
    }
    let mut map = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (_, sender) in map.drain() {
        let _ = sender.send(Err(error.clone()));
    }
}

/// One live worker subprocess and its request multiplexer.
pub(crate) struct WorkerConnection {
    pid: Option<u32>,
    stdin: Arc<AsyncMutex<ChildStdin>>,
    child: AsyncMutex<Child>,
    pending: Arc<Pending>,
    closed: Arc<StdMutex<Option<WorkerError>>>,
    next_id: AtomicU64,
    death_recorded: AtomicBool,
    reader_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

async fn write_worker_message(
    stdin: &Arc<AsyncMutex<ChildStdin>>,
    pending: &Pending,
    closed: &StdMutex<Option<WorkerError>>,
    message: &Value,
) -> Result<(), WorkerError> {
    if closed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
    {
        return Err(closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| WorkerError::Closed("plugin worker is not running".to_owned())));
    }
    let mut line = serde_json::to_vec(message)
        .map_err(|error| WorkerError::Protocol(format!("encode worker frame: {error}")))?;
    line.push(b'\n');
    if line.len() > MAX_WORKER_FRAME_BYTES {
        return Err(WorkerError::PayloadTooLarge { bytes: line.len() });
    }
    let mut stdin = stdin.lock().await;
    if let Err(error) = stdin.write_all(&line).await {
        fail_pending(
            pending,
            closed,
            WorkerError::Closed(format!("plugin worker stdin write failed: {error}")),
        );
        return Err(WorkerError::Closed(
            "plugin worker stdin write failed".to_owned(),
        ));
    }
    if let Err(error) = stdin.flush().await {
        fail_pending(
            pending,
            closed,
            WorkerError::Closed(format!("plugin worker stdin flush failed: {error}")),
        );
        return Err(WorkerError::Closed(
            "plugin worker stdin flush failed".to_owned(),
        ));
    }
    Ok(())
}

impl WorkerConnection {
    async fn spawn(
        config: &WorkerConfig,
        host_handler: Arc<StdMutex<Option<Arc<dyn HostRequestHandler>>>>,
    ) -> Result<Arc<Self>, WorkerError> {
        let argv = config.argv()?;
        let env = build_worker_env(config);
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        command.env_clear();
        for (key, value) in &env {
            command.env(key, value);
        }
        if config.profile.is_dir() {
            command.current_dir(&config.profile);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Each worker leads its own process group so timeout/shutdown cleanup also terminates
        // descendants a plugin spawned.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|error| {
            WorkerError::Spawn(format!(
                "failed to start plugin worker '{}': {error}",
                argv[0]
            ))
        })?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| WorkerError::Spawn("plugin worker has no stdin pipe".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| WorkerError::Spawn("plugin worker has no stdout pipe".to_owned()))?;
        let Some(stderr) = child.stderr.take() else {
            return Err(WorkerError::Spawn(
                "plugin worker has no stderr pipe".to_owned(),
            ));
        };
        let stdin = Arc::new(AsyncMutex::new(stdin));
        let pending: Arc<Pending> = Arc::new(StdMutex::new(HashMap::new()));
        let closed: Arc<StdMutex<Option<WorkerError>>> = Arc::new(StdMutex::new(None));
        let reader_stdin = Arc::clone(&stdin);

        let stderr_task = tokio::spawn(async move {
            let mut reader = stderr;
            let mut chunk = [0u8; 4096];
            let mut tail: Vec<u8> = Vec::new();
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        tail.extend_from_slice(&chunk[..count]);
                        if tail.len() > MAX_STDERR_TAIL_BYTES {
                            let excess = tail.len() - MAX_STDERR_TAIL_BYTES;
                            tail.drain(..excess);
                        }
                    }
                }
            }
        });

        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_frame(&mut reader, MAX_WORKER_FRAME_BYTES).await {
                    Ok(None) => {
                        fail_pending(
                            &reader_pending,
                            &reader_closed,
                            WorkerError::Closed("plugin worker exited before answering".to_owned()),
                        );
                        break;
                    }
                    Ok(Some(frame)) => {
                        if frame.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        let text = String::from_utf8_lossy(&frame);
                        let message: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(error) => {
                                fail_pending(
                                    &reader_pending,
                                    &reader_closed,
                                    WorkerError::Protocol(format!(
                                        "invalid JSON frame from plugin worker: {error}"
                                    )),
                                );
                                break;
                            }
                        };
                        if let Some(host_id) = message.get("host_id").cloned() {
                            let method = message
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let params = message.get("params").cloned().unwrap_or(Value::Null);
                            let handler = host_handler
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            let response_stdin = Arc::clone(&reader_stdin);
                            let response_pending = Arc::clone(&reader_pending);
                            let response_closed = Arc::clone(&reader_closed);
                            // Handle off the reader task so the nested host request may itself
                            // call back into the worker without deadlocking frame delivery.
                            tokio::spawn(async move {
                                let body = if let Some(handler) = handler {
                                    match handler.handle_host_request(&method, params).await {
                                        Ok(result) => {
                                            json!({"host_response": host_id, "result": result})
                                        }
                                        Err(error) => {
                                            let (error_type, raw_message) = match error {
                                                WorkerError::Remote { type_name, message } => {
                                                    (type_name, message)
                                                }
                                                other => {
                                                    ("HostError".to_owned(), other.to_string())
                                                }
                                            };
                                            let message: String =
                                                raw_message.chars().take(512).collect();
                                            json!({
                                                "host_response": host_id,
                                                "error": {"type": error_type, "message": message},
                                            })
                                        }
                                    }
                                } else {
                                    json!({
                                        "host_response": host_id,
                                        "error": {
                                            "type": "HostError",
                                            "message": "host request handler is not available",
                                        },
                                    })
                                };
                                let _ = write_worker_message(
                                    &response_stdin,
                                    &response_pending,
                                    &response_closed,
                                    &body,
                                )
                                .await;
                            });
                            continue;
                        }
                        let Some(id) = message.get("id").and_then(Value::as_u64) else {
                            continue;
                        };
                        let outcome = if let Some(error) = message.get("error") {
                            let type_name = error
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("Error")
                                .to_owned();
                            let message = error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("plugin worker error")
                                .to_owned();
                            Err(WorkerError::Remote { type_name, message })
                        } else {
                            Ok(message.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let sender = reader_pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&id);
                        if let Some(sender) = sender {
                            let _ = sender.send(outcome);
                        }
                    }
                    Err(message) => {
                        fail_pending(
                            &reader_pending,
                            &reader_closed,
                            WorkerError::Protocol(message),
                        );
                        break;
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            pid,
            stdin,
            child: AsyncMutex::new(child),
            pending,
            closed,
            next_id: AtomicU64::new(1),
            death_recorded: AtomicBool::new(false),
            reader_task,
            stderr_task,
        }))
    }

    fn is_closed(&self) -> bool {
        self.closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn closed_error(&self) -> Option<WorkerError> {
        self.closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn send_value(&self, message: &Value) -> Result<(), WorkerError> {
        write_worker_message(&self.stdin, &self.pending, &self.closed, message).await
    }

    async fn notify(&self, method: &str, params: Value) {
        let message = json!({"method": method, "params": params});
        let _ = tokio::time::timeout(Duration::from_millis(100), self.send_value(&message)).await;
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, WorkerError> {
        if self.is_closed() {
            return Err(self.closed_error().unwrap_or_else(|| {
                WorkerError::Closed("plugin worker is not running".to_owned())
            }));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender);
        let message = json!({"id": id, "method": method, "params": params});
        if let Err(error) = self.send_value(&message).await {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return Err(error);
        }
        let timeout_future = async {
            match timeout {
                Some(duration) => tokio::time::sleep(duration).await,
                None => std::future::pending::<()>().await,
            }
        };
        let cancel_future = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout_future);
        tokio::pin!(cancel_future);
        let outcome = tokio::select! {
            biased;
            () = cancel_future => Err(WorkerError::Cancelled { method: method.to_owned() }),
            () = timeout_future => Err(WorkerError::Timeout {
                method: method.to_owned(),
                timeout: timeout.unwrap_or_default(),
            }),
            received = receiver => match received {
                Ok(result) => result,
                Err(_) => Err(self.closed_error().unwrap_or_else(|| {
                    WorkerError::Closed("plugin worker request channel closed".to_owned())
                })),
            },
        };
        if outcome.is_err() {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            if outcome
                .as_ref()
                .is_err_and(|error| error.is_cancelled() || error.is_timeout())
            {
                self.notify("cancel", json!({"id": id})).await;
            }
        }
        outcome
    }

    async fn kill(&self) {
        fail_pending(
            &self.pending,
            &self.closed,
            WorkerError::Closed("plugin worker was terminated".to_owned()),
        );
        let mut child = self.child.lock().await;
        if let Some(pid) = self.pid {
            super::process::signal_process_group(pid, false);
        }
        if tokio::time::timeout(Duration::from_millis(500), child.wait())
            .await
            .is_err()
        {
            if let Some(pid) = self.pid {
                super::process::signal_process_group(pid, true);
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        } else if let Some(pid) = self.pid {
            // Direct child exited; reap any descendants left in its process group.
            super::process::signal_process_group(pid, true);
        }
    }

    async fn shutdown(&self) {
        if !self.is_closed() {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                self.request("shutdown", json!({}), Some(Duration::from_secs(3)), None),
            )
            .await;
        }
        self.kill().await;
        self.reader_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for WorkerConnection {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            super::process::signal_process_group(pid, true);
        }
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
        self.reader_task.abort();
        self.stderr_task.abort();
    }
}

/// Parent-side worker lifecycle: bounded starts, request timeouts, cancellation and restarts.
pub struct WorkerClient {
    config: WorkerConfig,
    connection: AsyncMutex<Option<Arc<WorkerConnection>>>,
    deaths: StdMutex<Vec<Instant>>,
    generation: AtomicU64,
    host_handler: Arc<StdMutex<Option<Arc<dyn HostRequestHandler>>>>,
}

impl WorkerClient {
    pub fn new(config: WorkerConfig) -> Self {
        Self {
            config,
            connection: AsyncMutex::new(None),
            deaths: StdMutex::new(Vec::new()),
            generation: AtomicU64::new(0),
            host_handler: Arc::new(StdMutex::new(None)),
        }
    }

    /// Install (or clear) the host request handler used for nested worker->host calls.
    pub fn set_host_handler(&self, handler: Option<Arc<dyn HostRequestHandler>>) {
        *self
            .host_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = handler;
    }

    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    pub fn restart_budget(&self) -> (usize, Duration) {
        (self.config.max_restarts, self.config.restart_window)
    }

    /// Monotonic id of the current worker process generation (0 before first start).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn prune_deaths(&self) -> usize {
        let now = Instant::now();
        let mut deaths = self
            .deaths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        deaths.retain(|time| now.duration_since(*time) < self.config.restart_window);
        deaths.len()
    }

    fn restart_refused(&self) -> Option<WorkerError> {
        let count = self.prune_deaths();
        (count > self.config.max_restarts).then_some(WorkerError::RestartRefused {
            deaths: count,
            window: self.config.restart_window,
        })
    }

    /// Record one unexpected worker death; idempotent per connection.
    pub(crate) fn record_death(&self, connection: &Arc<WorkerConnection>) {
        if connection.death_recorded.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut deaths = self
            .deaths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        deaths.retain(|time| now.duration_since(*time) < self.config.restart_window);
        deaths.push(now);
    }

    /// Ensure a handshaken worker is alive, starting one when needed. Restarts are refused
    /// once more than `max_restarts` deaths occurred inside the rolling window.
    pub(crate) async fn ensure_started(&self) -> Result<Arc<WorkerConnection>, WorkerError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref()
            && !connection.is_closed()
        {
            return Ok(Arc::clone(connection));
        }
        if let Some(dead) = slot.take() {
            self.record_death(&dead);
            dead.kill().await;
        }
        if let Some(refusal) = self.restart_refused() {
            return Err(refusal);
        }
        let connection =
            match WorkerConnection::spawn(&self.config, Arc::clone(&self.host_handler)).await {
                Ok(connection) => connection,
                Err(error) => {
                    let mut deaths = self
                        .deaths
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let now = Instant::now();
                    deaths.retain(|time| now.duration_since(*time) < self.config.restart_window);
                    deaths.push(now);
                    return Err(error);
                }
            };
        let hello = connection
            .request(
                "hello",
                json!({"protocol": PLUGIN_WORKER_PROTOCOL}),
                Some(self.config.start_timeout),
                None,
            )
            .await;
        match hello {
            Ok(value) => {
                let protocol = value.get("protocol").and_then(Value::as_i64);
                if protocol != Some(PLUGIN_WORKER_PROTOCOL) {
                    connection.kill().await;
                    self.record_death(&connection);
                    return Err(WorkerError::Protocol(format!(
                        "plugin worker handshake failed: expected protocol {PLUGIN_WORKER_PROTOCOL}, got {protocol:?}"
                    )));
                }
            }
            Err(error) => {
                connection.kill().await;
                self.record_death(&connection);
                return Err(match error {
                    WorkerError::Timeout { .. } => WorkerError::Timeout {
                        method: "hello".to_owned(),
                        timeout: self.config.start_timeout,
                    },
                    other => other,
                });
            }
        }
        *slot = Some(Arc::clone(&connection));
        self.generation.fetch_add(1, Ordering::SeqCst);
        Ok(connection)
    }

    /// Kill the current connection (if it is still the current one) and clear the slot.
    pub(crate) async fn discard(&self, connection: &Arc<WorkerConnection>) {
        let mut slot = self.connection.lock().await;
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, connection))
        {
            slot.take();
            connection.kill().await;
        }
    }

    /// Kill a stalled worker after a timeout and count one death.
    pub(crate) async fn terminate_stalled(&self, connection: &Arc<WorkerConnection>) {
        self.record_death(connection);
        self.discard(connection).await;
    }

    /// Current pid, if a live worker exists.
    pub async fn pid(&self) -> Option<u32> {
        let slot = self.connection.lock().await;
        slot.as_ref()
            .filter(|connection| !connection.is_closed())
            .and_then(|connection| connection.pid)
    }

    pub async fn is_alive(&self) -> bool {
        let slot = self.connection.lock().await;
        slot.as_ref()
            .is_some_and(|connection| !connection.is_closed())
    }

    pub async fn shutdown(&self) {
        let connection = self.connection.lock().await.take();
        if let Some(connection) = connection {
            connection.shutdown().await;
        }
    }
}

/// Send one request on the live worker. `stalled_timeout` is returned separately so callers
/// can decide whether to terminate the worker (all timeouts here do).
pub(crate) async fn worker_request(
    client: &WorkerClient,
    method: &str,
    params: Value,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Value, WorkerError> {
    worker_request_optional(client, method, params, Some(timeout), cancel).await
}

/// Like [`worker_request`] with an optional deadline. `None` disables the request timeout
/// (`plugins.load_timeout_seconds: 0` / `plugins.hook_callback_timeout: 0` semantics) while still
/// honoring cancellation and worker death; the worker start/handshake deadline stays bounded.
pub(crate) async fn worker_request_optional(
    client: &WorkerClient,
    method: &str,
    params: Value,
    timeout: Option<Duration>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, WorkerError> {
    let connection = client.ensure_started().await?;
    let outcome = connection.request(method, params, timeout, cancel).await;
    match &outcome {
        Ok(_) => Ok(outcome.unwrap_or(Value::Null)),
        Err(error) if error.is_timeout() => {
            client.terminate_stalled(&connection).await;
            Err(error.clone())
        }
        Err(error) if error.is_closed() => {
            client.record_death(&connection);
            client.discard(&connection).await;
            Err(error.clone())
        }
        Err(_) => outcome,
    }
}

/// Convenience wrapper for worker `ping`, used by health checks and tests.
pub async fn ping_worker(client: &WorkerClient, timeout: Duration) -> Result<Value, WorkerError> {
    worker_request(client, "ping", json!({}), timeout, None).await
}

/// Run `shutdown` and kill the worker if it does not exit promptly.
pub async fn shutdown_worker(client: &WorkerClient) {
    client.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_env_is_fail_closed_and_scoped() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join(".env"), "DECLARED_KEY=from-profile\n").unwrap();
        let ambient = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), "/home/tester".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-ambient-leak".to_owned()),
            ("DECLARED_KEY".to_owned(), "from-ambient".to_owned()),
        ]);
        let config = WorkerConfig {
            command: Some(vec!["python3".to_owned()]),
            launcher: Vec::new(),
            profile: profile.path().to_path_buf(),
            ambient_env: ambient,
            profile_env: ProfileEnv::load(profile.path()),
            allowed_env: BTreeSet::from([
                "DECLARED_KEY".to_owned(),
                "UNSET_KEY".to_owned(),
                "BAD-NAME".to_owned(),
            ]),
            start_timeout: Duration::from_secs(1),
            max_restarts: 1,
            restart_window: Duration::from_secs(10),
        };
        let env = build_worker_env(&config);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            env.get("DECLARED_KEY").map(String::as_str),
            Some("from-profile")
        );
        assert_eq!(
            env.get("HERMES_HOME").map(String::as_str),
            Some(profile.path().to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("HERMES_PLUGIN_HOST_PROCESS").map(String::as_str),
            Some("1")
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("UNSET_KEY"));
        assert!(!env.contains_key("BAD-NAME"));
    }

    #[test]
    fn argv_applies_launcher_and_validates_nul() {
        let config = WorkerConfig {
            command: Some(vec![
                "python3".to_owned(),
                "-c".to_owned(),
                "pass".to_owned(),
            ]),
            launcher: vec!["sandbox-run".to_owned(), "--".to_owned()],
            profile: PathBuf::from("."),
            ambient_env: BTreeMap::new(),
            profile_env: ProfileEnv::default(),
            allowed_env: BTreeSet::new(),
            start_timeout: Duration::from_secs(1),
            max_restarts: 1,
            restart_window: Duration::from_secs(10),
        };
        assert_eq!(
            config.argv().unwrap(),
            ["sandbox-run", "--", "python3", "-c", "pass"]
        );
        let mut bad = config;
        bad.launcher = vec!["bad\0name".to_owned()];
        assert!(matches!(bad.argv(), Err(WorkerError::Config(_))));
    }
}
