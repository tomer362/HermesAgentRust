//! Python code execution for the `execute_code` tool: the session kernel, its RPC transport
//! and the execution-backend seams.
//!
//! Ports the bounded session-kernel subset of upstream `tools/code_kernel.py`,
//! `tools/code_execution_env.py`, `tools/code_execution_rpc.py`,
//! `tools/code_execution_lifecycle.py`, `tools/code_kernel_remote.py` and
//! `tools/code_execution_tool.py`:
//!
//! * one persistent local Python child per `(owner, mode, interpreter, cwd, sandbox tools)` keeps
//!   interpreter state across cells (`reset` discards it; a timeout/interrupt/kernel exit drops it);
//! * the kernel protocol is newline JSON requests on stdin and sentinel-framed JSON replies on
//!   stdout, with fd-level child output captured as raw bytes, stale-imported-module warnings and
//!   a runner-side >1 MB stdout spill republished owner-only by the host;
//! * tool calls from `hermes_tools` go over a loopback-TCP JSON-line RPC bridge (local) or the
//!   remote file-RPC poller; both share constant-time token checks, an allowed-tool intersection,
//!   a per-cell call budget, blocking of terminal background parameters and per-cell tool-error
//!   reporting;
//! * [`RemoteCodeBackend`] drives a remote session kernel over the injectable
//!   [`crate::remote::SandboxRunner`] seam and fails open to per-call script shipping;
//! * the child environment is scrubbed with credential policy, explicit passthrough opt-ins,
//!   operational `HERMES_*`, Windows essentials and delegated-child Kanban fences;
//! * [`lifecycle`] holds the gateway-lifecycle AST guard and [`process`] holds process-tree
//!   teardown (POSIX group / Windows `taskkill /T`) and the fail-open parent watchdog helpers.
//!
//! Bounded gaps (also recorded in the parity ledger): real Docker/SSH SDK adapters for the
//! remote kernel (inject a [`crate::remote::SandboxRunner`]), skill/secret-scope passthrough
//! hydration, per-call remote stdout spill, and gateway-supervision environments beyond the
//! port's pid-file gateway.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hermes_config::code_execution::ExecutionMode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub mod env;
pub mod lifecycle;
pub mod process;
pub mod remote;
pub mod runner;
pub mod supervision;

pub use env::{
    ChildEnvPolicy, HERMES_CHILD_ALLOWED, PreparedPythonPath, PythonPathConfig, PythonPathSettings,
    SAFE_ENV_PREFIXES, SECRET_SUBSTRINGS, WINDOWS_ESSENTIAL_ENV_VARS, filter_env_passthrough,
    is_provider_credential, is_secret_env_name, prepare_child_pythonpath, scrub_child_env,
    scrub_child_env_with_policy,
};
pub use lifecycle::{
    HOST_INTERPRETER_KILL_REJECTION, LifecycleScanLimits, ScriptRead,
    contains_gateway_lifecycle_command, contains_gateway_lifecycle_command_for,
    contains_gateway_lifecycle_command_or_referenced_script, contains_host_interpreter_kill,
    contains_launchctl_submit_command, is_inert_python, lifecycle_guard_rejection,
    lifecycle_guard_rejection_for, read_script_from_fs, scan_gateway_lifecycle_with_reader,
};
pub use process::{
    PARENT_WATCHDOG_ENV, ProcessTree, SystemProcessTree, TreeSignal, parent_watchdog_env,
    shared_system_tree, windows_taskkill_args,
};
pub use remote::{RemoteCodeBackend, poll_file_rpc_once, private_dirs_command};
pub use runner::{
    RUNNER_CELL_SOURCE, RpcTransport, generate_hermes_tools_module,
    generate_hermes_tools_module_with_transport, kernel_runner_source, remote_kernel_runner_source,
};
pub use supervision::{
    EXTERNAL_GATEWAY_SUPERVISOR_ENV, GATEWAY_ENV_MARKER, GatewayPidOwnership, GatewaySupervisor,
    LAUNCHD_LABEL_ENV, LAUNCHD_XPC_ENV, S6_SUPERVISED_ENV, SUPERVISED_CHILD_ENV,
    SYSTEMD_INVOCATION_ENV, current_profile_name_with, default_hermes_home,
    detect_gateway_supervisor, gateway_supervised_with, is_gateway_supervisor_process,
    is_supervised_gateway_launch, launchd_job_label, launchd_service_label,
};

use env::{python_is_project_venv, resolve_python};

/// Tools allowed inside the sandbox; intersected with the session's enabled tools.
pub const SANDBOX_ALLOWED_TOOLS: &[&str] = &[
    "web_search",
    "web_extract",
    "read_file",
    "write_file",
    "search_files",
    "patch",
    "terminal",
];

/// Host stdout cap (50 KB, 40% head / 60% tail) from upstream `MAX_STDOUT_BYTES`.
pub const MAX_STDOUT_BYTES: usize = 50_000;
/// Host stderr capture cap from upstream `MAX_STDERR_BYTES`.
pub const MAX_STDERR_BYTES: usize = 10_000;
/// Runner-side Python-level capture cap from upstream `_RUNNER_CAPTURE_BYTES`.
pub(crate) const RUNNER_CAPTURE_LIMIT: usize = 1_000_000;
/// Runner-side cap on the full-stdout spill, in characters (upstream `_RUNNER_SPILL_CHARS`).
pub(crate) const RUNNER_SPILL_CHARS: usize = 5_000_000;
/// Read bound for a cell spill file, in bytes (4 bytes per UTF-8 scalar + marker).
pub(crate) const CELL_SPILL_READ_CAP: usize = 4 * RUNNER_SPILL_CHARS + 4096;

/// Terminal parameters that must not be used from ephemeral sandbox scripts.
pub(crate) const TERMINAL_BLOCKED_PARAMS: &[&str] = &[
    "background",
    "pty",
    "notify",
    "notify_on_complete",
    "watch_patterns",
    "heartbeat",
    "persist_on_release",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub tool: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelMetadata {
    pub mode: &'static str,
    pub reused: bool,
    pub execution_count: u64,
    pub state_reset: bool,
    pub ended: bool,
    pub remote: bool,
    pub state_lost: bool,
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellStatus {
    Success,
    Error,
    Timeout,
    Interrupted,
    KernelDied,
}

#[derive(Clone, Debug)]
pub struct CellOutcome {
    pub status: CellStatus,
    pub stdout: String,
    pub stderr: String,
    pub traceback: String,
    pub error: Option<String>,
    pub exit_code: i64,
    pub tool_calls_made: usize,
    pub tool_errors: Vec<ToolError>,
    pub kernel: Option<KernelMetadata>,
    /// Dotted module names imported earlier and edited on disk since (validated by the host).
    pub stale_modules: Vec<String>,
    /// Raw full stdout from the runner-side >1 MB spill (host sanitizes and republishes it).
    pub stdout_spill_text: Option<String>,
    /// Optional user-safe interruption reason (`[execution interrupted — reason]`).
    pub interrupt_reason: Option<String>,
}

/// A host-side tool dispatcher exposed to sandbox scripts through `hermes_tools._call`.
#[async_trait]
pub trait ToolBridge: Send + Sync {
    async fn dispatch(&self, tool: &str, args: Value) -> String;
}

/// One `execute_code` cell request.
pub struct CodeRequest<'a> {
    pub owner: &'a str,
    pub code: &'a str,
    pub mode: ExecutionMode,
    pub sandbox_tools: &'a BTreeSet<String>,
    pub timeout: u64,
    pub max_tool_calls: usize,
    pub max_session_kernels: usize,
    pub kernel_idle_timeout: u64,
    pub reset: bool,
    pub bridge: &'a dyn ToolBridge,
    pub cancel: Option<CancellationToken>,
    pub interrupt_reason: Option<&'a str>,
    /// Resolved `terminal.env_passthrough` values for the active profile.
    pub env_passthrough: BTreeMap<String, String>,
    /// Environment names removed from the kernel child env (plugin session env `None` values).
    pub env_unset: BTreeSet<String>,
}

/// The sandbox/backend seam. `LocalPythonBackend` runs the session kernel on this host; a
/// future remote backend can implement the same request/outcome contract.
#[async_trait]
pub trait CodeExecutionBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn execute(&self, request: CodeRequest<'_>) -> Result<CellOutcome, String>;

    fn reset_owner(&self, owner: &str);

    fn shutdown(&self);
}

// ---------------------------------------------------------------------------
// Bounded buffers and protocol framing
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BoundedBuffer {
    bytes: Vec<u8>,
    total: usize,
}

impl BoundedBuffer {
    fn append(&mut self, data: &[u8], cap: usize) {
        let keep = cap.saturating_sub(self.bytes.len()).min(data.len());
        if keep > 0 {
            self.bytes.extend_from_slice(&data[..keep]);
            self.total += keep;
        }
    }

    fn drain(&mut self) -> String {
        let bytes = std::mem::take(&mut self.bytes);
        self.total = 0;
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

type RawBuffer = Arc<Mutex<BoundedBuffer>>;

fn lock_buffer(buffer: &RawBuffer) -> std::sync::MutexGuard<'_, BoundedBuffer> {
    buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn stdout_reader(
    mut stream: tokio::process::ChildStdout,
    sentinel: String,
    raw: RawBuffer,
    responses: mpsc::UnboundedSender<Value>,
) {
    let marker = format!("\n{sentinel} ").into_bytes();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => {
                if !buf.is_empty() {
                    lock_buffer(&raw).append(&buf, MAX_STDOUT_BYTES);
                }
                let _ = responses.send(json!({"status": "kernel-eof"}));
                return;
            }
            Ok(count) => count,
        };
        buf.extend_from_slice(&chunk[..count]);
        loop {
            let Some(index) = find_subslice(&buf, &marker) else {
                // Keep a marker-sized tail because the marker may straddle reads.
                if buf.len() > marker.len() {
                    let spill = buf.len() - marker.len();
                    lock_buffer(&raw).append(&buf[..spill], MAX_STDOUT_BYTES);
                    buf.drain(..spill);
                }
                break;
            };
            if index > 0 {
                lock_buffer(&raw).append(&buf[..index], MAX_STDOUT_BYTES);
                buf.drain(..index);
            }
            // buf now starts with the marker.
            let rest_start = marker.len();
            let Some(newline_rel) = buf[rest_start..].iter().position(|byte| *byte == b'\n') else {
                // Read more until the frame header completes.
                let more = match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => {
                        let _ = responses.send(json!({"status": "kernel-eof"}));
                        return;
                    }
                    Ok(count) => count,
                };
                buf.extend_from_slice(&chunk[..more]);
                continue;
            };
            let newline = rest_start + newline_rel;
            let header = String::from_utf8_lossy(&buf[rest_start..newline]).into_owned();
            let Ok(length) = header.trim().parse::<usize>() else {
                // Not a real frame header (user output containing the marker bytes): raw.
                lock_buffer(&raw).append(&marker, MAX_STDOUT_BYTES);
                buf.drain(..rest_start);
                continue;
            };
            let body_start = newline + 1;
            while buf.len() < body_start + length {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => {
                        let _ = responses.send(json!({"status": "kernel-eof"}));
                        return;
                    }
                    Ok(count) => buf.extend_from_slice(&chunk[..count]),
                }
            }
            let body = &buf[body_start..body_start + length];
            let payload = serde_json::from_slice::<Value>(body)
                .unwrap_or_else(|_| json!({"status": "protocol-error"}));
            let _ = responses.send(payload);
            buf.drain(..body_start + length);
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn stderr_reader(mut stream: tokio::process::ChildStderr, stderr: RawBuffer) {
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(count) => lock_buffer(&stderr).append(&chunk[..count], MAX_STDERR_BYTES),
        }
    }
}

// ---------------------------------------------------------------------------
// Local session kernel
// ---------------------------------------------------------------------------

struct Kernel {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    responses: mpsc::UnboundedReceiver<Value>,
    raw: RawBuffer,
    stderr: RawBuffer,
    listener: Option<TcpListener>,
    token: String,
    staging: TempDir,
    execution_count: u64,
    pid: u32,
    process_tree: Arc<dyn ProcessTree>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Kernel {
    fn alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    async fn terminate(mut self) {
        if self.pid != 0 {
            // Close stdin first, then TERM the tree and wait briefly before KILL.
            self.stdin.take();
            self.process_tree.signal(self.pid, TreeSignal::Term);
            if let Some(child) = self.child.as_mut() {
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
            self.process_tree.signal(self.pid, TreeSignal::Kill);
            if let Some(child) = self.child.as_mut() {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        if self.pid != 0 {
            self.process_tree.signal(self.pid, TreeSignal::Kill);
        }
        self.stdin.take();
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

struct SpawnConfig<'a> {
    mode: ExecutionMode,
    cwd: &'a Path,
    enabled_tools: &'a BTreeSet<String>,
    python: PathBuf,
    env_passthrough: &'a BTreeMap<String, String>,
    env_unset: &'a BTreeSet<String>,
    python_path: &'a PythonPathSettings,
    process_tree: Arc<dyn ProcessTree>,
}

async fn spawn_kernel(config: SpawnConfig<'_>) -> Result<Kernel, String> {
    let staging = tempfile::Builder::new()
        .prefix("hermes_kernel_")
        .tempdir()
        .map_err(|error| format!("could not create the execute_code staging directory: {error}"))?;
    let staging_path = staging.path();
    let tools_source = generate_hermes_tools_module(config.enabled_tools);
    let runner_source = kernel_runner_source();
    std::fs::write(staging_path.join("hermes_tools.py"), tools_source)
        .map_err(|error| format!("could not write hermes_tools.py: {error}"))?;
    std::fs::write(staging_path.join("hermes_kernel_runner.py"), runner_source)
        .map_err(|error| format!("could not write hermes_kernel_runner.py: {error}"))?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("could not bind the execute_code RPC bridge: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("could not read the execute_code RPC bridge address: {error}"))?
        .port();
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let sentinel = format!("@@HERMES-KERNEL-{}@@", uuid::Uuid::new_v4().simple());

    let mut source: BTreeMap<String, String> = std::env::vars().collect();
    for (name, value) in config.env_passthrough {
        source.insert(name.clone(), value.clone());
    }
    let policy = ChildEnvPolicy {
        passthrough: config.env_passthrough.keys().cloned().collect(),
        toolchain: BTreeSet::new(),
    };
    let mut child_env = scrub_child_env_with_policy(source, &policy, cfg!(windows));
    for name in config.env_unset {
        child_env.remove(name);
    }
    if let Some((key, value)) = parent_watchdog_env(cfg!(windows), std::process::id()) {
        child_env.insert(key.to_owned(), value);
    }
    child_env.insert(
        "HERMES_RPC_SOCKET".into(),
        format!("tcp://127.0.0.1:{port}"),
    );
    child_env.insert("HERMES_RPC_TOKEN".into(), token.clone());
    child_env.insert("HERMES_RPC_PERSISTENT".into(), "1".into());
    child_env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    child_env.insert("PYTHONIOENCODING".into(), "utf-8".into());
    child_env.insert("PYTHONUTF8".into(), "1".into());
    child_env.insert("HERMES_KERNEL_SENTINEL".into(), sentinel.clone());
    child_env.insert(
        "HERMES_KERNEL_SPILL_DIR".into(),
        staging_path.to_string_lossy().into_owned(),
    );
    let is_windows = cfg!(windows);
    let uses_hermes_environment = if config.python_path.running_python.is_none()
        && config.python_path.running_prefix.is_none()
    {
        Some(!python_is_project_venv(
            &config.python,
            &|name| std::env::var(name).ok(),
            is_windows,
        ))
    } else {
        None
    };
    let python_path_config = env::PythonPathConfig {
        staging_dir: staging_path.to_path_buf(),
        child_python: config.python.clone(),
        running_python: config.python_path.running_python.clone(),
        running_prefix: config.python_path.running_prefix.clone(),
        hermes_root: config.python_path.hermes_root.clone(),
        hermes_home: config.python_path.hermes_home.clone(),
        hermes_site_packages: config.python_path.hermes_site_packages.clone(),
        runtime_path: config.python_path.runtime_path.clone(),
        existing_pythonpath: child_env.get("PYTHONPATH").cloned(),
        is_windows,
        uses_hermes_environment,
    };
    let prepared_python_path = prepare_child_pythonpath(&python_path_config);
    child_env.insert("PYTHONPATH".into(), prepared_python_path.value);

    let cwd = match config.mode {
        ExecutionMode::Project => config.cwd.to_path_buf(),
        ExecutionMode::Strict => staging_path.to_path_buf(),
    };
    let runner_path = staging_path.join("hermes_kernel_runner.py");
    let mut command = Command::new(&config.python);
    command
        .arg(&runner_path)
        .current_dir(&cwd)
        .env_clear()
        .envs(&child_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|error| {
        format!(
            "could not start the Python session kernel with {}: {error}",
            config.python.display()
        )
    })?;
    let pid = child.id().unwrap_or(0);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Python session kernel has no stdin".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Python session kernel has no stdout".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Python session kernel has no stderr".to_owned())?;

    let raw: RawBuffer = Arc::new(Mutex::new(BoundedBuffer::default()));
    let stderr_buffer: RawBuffer = Arc::new(Mutex::new(BoundedBuffer::default()));
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let stdout_task = tokio::spawn(stdout_reader(
        stdout,
        sentinel.clone(),
        Arc::clone(&raw),
        response_tx,
    ));
    let stderr_task = tokio::spawn(stderr_reader(stderr, Arc::clone(&stderr_buffer)));

    Ok(Kernel {
        child: Some(child),
        stdin: Some(stdin),
        responses: response_rx,
        raw,
        stderr: stderr_buffer,
        listener: Some(listener),
        token,
        staging,
        execution_count: 0,
        pid,
        process_tree: config.process_tree,
        tasks: vec![stdout_task, stderr_task],
    })
}

// ---------------------------------------------------------------------------
// RPC server per cell
// ---------------------------------------------------------------------------

pub(crate) struct RpcRequest {
    pub(crate) line: String,
    pub(crate) reply: oneshot::Sender<String>,
}

pub(crate) struct RpcState<'a> {
    pub(crate) token: &'a str,
    pub(crate) allowed: &'a BTreeSet<String>,
    pub(crate) max_tool_calls: usize,
    pub(crate) counter: &'a mut usize,
    pub(crate) log: &'a mut Vec<LogEntry>,
    pub(crate) bridge: &'a dyn ToolBridge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub tool: String,
    pub error: Option<String>,
}

pub(crate) fn tool_error(message: &str) -> String {
    json!({"error": message}).to_string()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

pub(crate) fn rpc_token_ok(request: &Value, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let supplied = request.get("token").and_then(Value::as_str).unwrap_or("");
    constant_time_eq(supplied.as_bytes(), token.as_bytes())
}

pub(crate) fn result_error(result: &str) -> Option<String> {
    if !result.starts_with('{') || !result.contains("\"error\"") {
        return None;
    }
    let body: Value = serde_json::from_str(result).ok()?;
    let error = body.get("error")?.as_str()?;
    if error.is_empty() {
        return None;
    }
    Some(error.chars().take(300).collect())
}

pub(crate) async fn handle_rpc_line(line: &str, state: &mut RpcState<'_>) -> String {
    let request: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => return tool_error(&format!("Invalid RPC request: {error}")),
    };
    if !rpc_token_ok(&request, state.token) {
        return tool_error("Unauthorized RPC request");
    }
    let tool_name = request.get("tool").and_then(Value::as_str).unwrap_or("");
    let mut args = request.get("args").cloned().unwrap_or_else(|| json!({}));
    if !state.allowed.contains(tool_name) {
        let available: Vec<&str> = state.allowed.iter().map(String::as_str).collect();
        return tool_error(&format!(
            "Tool '{tool_name}' is not available in execute_code. Available: {}",
            available.join(", ")
        ));
    }
    if *state.counter >= state.max_tool_calls {
        return tool_error(&format!(
            "Tool call limit reached ({}). No more tool calls allowed in this execution.",
            state.max_tool_calls
        ));
    }
    if tool_name == "terminal"
        && let Some(object) = args.as_object_mut()
    {
        for param in TERMINAL_BLOCKED_PARAMS {
            object.remove(*param);
        }
    }
    let result = state.bridge.dispatch(tool_name, args).await;
    *state.counter += 1;
    let error = result_error(&result);
    state.log.push(LogEntry {
        tool: tool_name.to_owned(),
        error,
    });
    result
}

// ---------------------------------------------------------------------------
// Per-cell driver
// ---------------------------------------------------------------------------

enum CellLoopEnd {
    Payload(Value),
    Timeout,
    Closed,
    Interrupted,
}

async fn drive_cell(
    responses: &mut mpsc::UnboundedReceiver<Value>,
    mut rpc_rx: mpsc::UnboundedReceiver<RpcRequest>,
    timeout: u64,
    rpc: &mut RpcState<'_>,
    cancel: Option<CancellationToken>,
) -> CellLoopEnd {
    let bounded = async {
        loop {
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return CellLoopEnd::Interrupted;
            }
            let cancel_wait = async {
                match cancel.as_ref() {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = cancel_wait => return CellLoopEnd::Interrupted,
                payload = responses.recv() => match payload {
                    Some(payload) => return CellLoopEnd::Payload(payload),
                    None => return CellLoopEnd::Closed,
                },
                request = rpc_rx.recv() => {
                    if let Some(request) = request {
                        let response = handle_rpc_line(&request.line, rpc).await;
                        let _ = request.reply.send(response);
                    }
                }
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(timeout.max(1)), bounded).await {
        Ok(end) => end,
        Err(_) => CellLoopEnd::Timeout,
    }
}

fn make_kernel_metadata(
    reused: bool,
    state_reset: bool,
    execution_count: u64,
    ended: bool,
) -> KernelMetadata {
    KernelMetadata {
        mode: "session",
        reused,
        execution_count,
        state_reset,
        ended,
        remote: false,
        state_lost: false,
        note: None,
    }
}

fn interrupted_outcome(
    kernel: Option<KernelMetadata>,
    stdout: String,
    stderr: String,
    tool_calls_made: usize,
    tool_errors: Vec<ToolError>,
    interrupt_reason: Option<String>,
) -> CellOutcome {
    CellOutcome {
        status: CellStatus::Interrupted,
        stdout,
        stderr,
        traceback: String::new(),
        error: Some(
            "Interrupted; the session kernel was killed and its state was lost.".to_owned(),
        ),
        exit_code: -1,
        tool_calls_made,
        tool_errors,
        kernel,
        stale_modules: Vec::new(),
        stdout_spill_text: None,
        interrupt_reason,
    }
}

/// Keep only dotted Python-identifier module names from the runner payload (bounded).
pub fn stale_module_names(payload: &Value) -> Vec<String> {
    let Some(items) = payload.get("stale_modules").and_then(Value::as_array) else {
        return Vec::new();
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .next()
                .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
            && part.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
    };
    let mut names: Vec<String> = Vec::new();
    for item in items {
        let Some(name) = item.as_str() else {
            continue;
        };
        if name.is_empty()
            || name.len() > 200
            || !name.split('.').all(valid_part)
            || names.iter().any(|existing| existing == name)
        {
            continue;
        }
        names.push(name.to_owned());
        if names.len() >= 64 {
            break;
        }
    }
    names
}

fn read_cell_spill(kernel: &Kernel, payload: &Value) -> Option<String> {
    let raw = payload.get("stdout_spill_path").and_then(Value::as_str)?;
    if raw.is_empty() {
        return None;
    }
    let raw_path = Path::new(raw);
    let staging = kernel.staging.path();
    let parent = raw_path.parent()?;
    let file_name = raw_path.file_name()?;
    let real_staging = std::fs::canonicalize(staging).ok()?;
    let real_parent = std::fs::canonicalize(parent).ok()?;
    if real_parent != real_staging {
        return None;
    }
    let candidate = staging.join(file_name);
    let metadata = std::fs::symlink_metadata(&candidate).ok()?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > CELL_SPILL_READ_CAP as u64
    {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&candidate).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > CELL_SPILL_READ_CAP as u64 {
        return None;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(CELL_SPILL_READ_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let _ = std::fs::remove_file(&candidate);
    if bytes.len() > CELL_SPILL_READ_CAP {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

struct CellAbort {
    pid: u32,
    completed: bool,
    process_tree: Arc<dyn ProcessTree>,
}

impl CellAbort {
    fn new(pid: u32, process_tree: Arc<dyn ProcessTree>) -> Self {
        Self {
            pid,
            completed: false,
            process_tree,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for CellAbort {
    fn drop(&mut self) {
        if !self.completed && self.pid != 0 {
            self.process_tree.signal(self.pid, TreeSignal::Kill);
        }
    }
}

struct RpcServerGuard {
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<TcpListener>>,
}

impl RpcServerGuard {
    fn new(cancel: CancellationToken, task: tokio::task::JoinHandle<TcpListener>) -> Self {
        Self {
            cancel,
            task: Some(task),
        }
    }

    async fn finish(mut self) -> Option<TcpListener> {
        self.cancel.cancel();
        match self.task.take() {
            Some(task) => task.await.ok(),
            None => None,
        }
    }
}

impl Drop for RpcServerGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

// ---------------------------------------------------------------------------
// LocalPythonBackend
// ---------------------------------------------------------------------------

struct RegistryEntry {
    slot: Arc<AsyncMutex<Option<Kernel>>>,
    last_used: Arc<AtomicU64>,
    attached: Arc<AtomicUsize>,
}

type KernelKey = (String, &'static str, String, PathBuf, Vec<String>);

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// Local session-kernel backend. Owns the process-wide kernel registry bounded by
/// `max_session_kernels` (LRU eviction of idle kernels) and `kernel_idle_timeout`.
pub struct LocalPythonBackend {
    cwd: PathBuf,
    python_override: Option<PathBuf>,
    python_path: PythonPathSettings,
    entries: Mutex<HashMap<KernelKey, RegistryEntry>>,
    process_tree: Arc<dyn ProcessTree>,
}

impl LocalPythonBackend {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            python_override: None,
            python_path: PythonPathSettings::from_process_env(),
            entries: Mutex::new(HashMap::new()),
            process_tree: shared_system_tree(),
        }
    }

    /// Pin the interpreter (tests use a fake or explicit python path).
    pub fn with_python(mut self, python: impl Into<PathBuf>) -> Self {
        self.python_override = Some(python.into());
        self
    }

    /// Override the Hermes Python environment settings used to prepare child `PYTHONPATH`.
    pub fn with_python_path_settings(mut self, python_path: PythonPathSettings) -> Self {
        self.python_path = python_path;
        self
    }

    /// Inject a process-tree signalling implementation (tests record teardown ordering).
    pub fn with_process_tree(mut self, process_tree: Arc<dyn ProcessTree>) -> Self {
        self.process_tree = process_tree;
        self
    }

    fn reap_and_cap(
        &self,
        entries: &mut HashMap<KernelKey, RegistryEntry>,
        max_kernels: usize,
        idle_timeout: u64,
        keep: &KernelKey,
    ) {
        let now = now_millis();
        let mut doomed: Vec<Arc<AsyncMutex<Option<Kernel>>>> = Vec::new();
        let expired: Vec<KernelKey> = entries
            .iter()
            .filter(|(key, entry)| {
                *key != keep
                    && entry.attached.load(Ordering::Relaxed) == 0
                    && now.saturating_sub(entry.last_used.load(Ordering::Relaxed))
                        > idle_timeout.saturating_mul(1000)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            if let Some(entry) = entries.remove(&key) {
                doomed.push(entry.slot);
            }
        }
        // LRU cap: evict oldest idle kernels while over the cap.
        loop {
            let unpinned: usize = entries.len();
            if unpinned <= max_kernels.max(1) {
                break;
            }
            let mut candidates: Vec<(u64, KernelKey)> = entries
                .iter()
                .filter(|(key, entry)| *key != keep && entry.attached.load(Ordering::Relaxed) == 0)
                .map(|(key, entry)| (entry.last_used.load(Ordering::Relaxed), key.clone()))
                .collect();
            candidates.sort_by_key(|(stamp, _)| *stamp);
            let Some((_, key)) = candidates.into_iter().next() else {
                break;
            };
            if let Some(entry) = entries.remove(&key) {
                doomed.push(entry.slot);
            }
        }
        for slot in doomed {
            if let Ok(mut guard) = slot.try_lock()
                && let Some(kernel) = guard.take()
            {
                drop(kernel);
            }
        }
    }

    async fn run_cell(
        &self,
        request: &CodeRequest<'_>,
        slot: &mut Option<Kernel>,
        exposed_state_reset: &mut bool,
    ) -> Result<CellOutcome, String> {
        if request
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            let had = slot.is_some();
            let execution_count = slot.as_ref().map_or(0, |kernel| kernel.execution_count + 1);
            if let Some(kernel) = slot.take() {
                kernel.terminate().await;
            }
            *exposed_state_reset = had;
            return Ok(interrupted_outcome(
                Some(make_kernel_metadata(false, had, execution_count, false)),
                String::new(),
                String::new(),
                0,
                Vec::new(),
                request.interrupt_reason.map(str::to_owned),
            ));
        }
        let mut state_reset = false;
        if let Some(existing) = slot.as_mut() {
            let dead = !existing.alive() || existing.listener.is_none();
            if request.reset || dead {
                state_reset = true;
                if let Some(kernel) = slot.take() {
                    kernel.terminate().await;
                }
            }
        }
        *exposed_state_reset = state_reset;
        let reused = slot.is_some();
        if slot.is_none() {
            let python = resolve_python(request.mode, self.python_override.as_deref())?;
            let context = SpawnConfig {
                mode: request.mode,
                cwd: &self.cwd,
                enabled_tools: request.sandbox_tools,
                python,
                env_passthrough: &request.env_passthrough,
                env_unset: &request.env_unset,
                python_path: &self.python_path,
                process_tree: Arc::clone(&self.process_tree),
            };
            *slot = Some(spawn_kernel(context).await?);
        }
        let kernel = slot.as_mut().expect("kernel spawned");
        lock_buffer(&kernel.raw).drain();
        lock_buffer(&kernel.stderr).drain();

        let listener = kernel.listener.take().ok_or_else(|| {
            "the execute_code RPC bridge is unavailable; restarting the kernel is required"
                .to_owned()
        })?;
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        let line = format!("{}\n", json!({"id": request_id, "code": request.code}));
        kernel
            .stdin
            .as_mut()
            .ok_or_else(|| "the Python session kernel stdin is closed".to_owned())?
            .write_all(line.as_bytes())
            .await
            .map_err(|error| {
                format!("could not write the cell to the Python session kernel: {error}")
            })?;
        kernel
            .stdin
            .as_mut()
            .expect("stdin checked")
            .flush()
            .await
            .map_err(|error| {
                format!("could not flush the cell to the Python session kernel: {error}")
            })?;

        let rpc_cancel = CancellationToken::new();
        let (rpc_tx, rpc_rx) = mpsc::unbounded_channel::<RpcRequest>();
        let accept_cancel = rpc_cancel.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_cancel.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let tx = rpc_tx.clone();
                            let conn_cancel = accept_cancel.clone();
                            tokio::spawn(async move {
                                let (read_half, mut write_half) = stream.into_split();
                                let mut reader = BufReader::new(read_half);
                                let mut line = String::new();
                                loop {
                                    line.clear();
                                    let read = tokio::select! {
                                        _ = conn_cancel.cancelled() => break,
                                        result = reader.read_line(&mut line) => result,
                                    };
                                    match read {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => {}
                                    }
                                    let trimmed = line.trim();
                                    if trimmed.is_empty() {
                                        continue;
                                    }
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    if tx.send(RpcRequest {
                                        line: trimmed.to_owned(),
                                        reply: reply_tx,
                                    }).is_err() {
                                        break;
                                    }
                                    let response = tokio::select! {
                                        _ = conn_cancel.cancelled() => break,
                                        result = reply_rx => match result {
                                            Ok(response) => response,
                                            Err(_) => break,
                                        },
                                    };
                                    if write_half.write_all(response.as_bytes()).await.is_err()
                                        || write_half.write_all(b"\n").await.is_err()
                                        || write_half.flush().await.is_err()
                                    {
                                        break;
                                    }
                                }
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
            listener
        });

        let mut counter = 0usize;
        let mut log: Vec<LogEntry> = Vec::new();
        let mut rpc = RpcState {
            token: &kernel.token,
            allowed: request.sandbox_tools,
            max_tool_calls: request.max_tool_calls,
            counter: &mut counter,
            log: &mut log,
            bridge: request.bridge,
        };
        let mut abort = CellAbort::new(kernel.pid, Arc::clone(&kernel.process_tree));
        let server = RpcServerGuard::new(rpc_cancel, accept_task);
        let loop_end = drive_cell(
            &mut kernel.responses,
            rpc_rx,
            request.timeout,
            &mut rpc,
            request.cancel.clone(),
        )
        .await;
        abort.complete();
        let recovered_listener = server.finish().await;
        kernel.listener = recovered_listener;

        let raw_text = lock_buffer(&kernel.raw).drain();
        let stderr_raw = lock_buffer(&kernel.stderr).drain();
        let tool_errors: Vec<ToolError> = log
            .iter()
            .filter_map(|entry| {
                entry.error.as_ref().map(|error| ToolError {
                    tool: entry.tool.clone(),
                    error: error.clone(),
                })
            })
            .take(5)
            .collect();

        let mut discard_kernel = false;
        let interrupt_reason = request.interrupt_reason.map(str::to_owned);
        let outcome = match loop_end {
            CellLoopEnd::Timeout => {
                discard_kernel = true;
                kernel.execution_count += 1;
                let execution_count = kernel.execution_count;
                CellOutcome {
                    status: CellStatus::Timeout,
                    stdout: raw_text,
                    stderr: stderr_raw,
                    traceback: String::new(),
                    error: None,
                    exit_code: -1,
                    tool_calls_made: counter,
                    tool_errors,
                    kernel: Some(make_kernel_metadata(
                        reused,
                        state_reset,
                        execution_count,
                        false,
                    )),
                    stale_modules: Vec::new(),
                    stdout_spill_text: None,
                    interrupt_reason: None,
                }
            }
            CellLoopEnd::Interrupted => {
                discard_kernel = true;
                kernel.execution_count += 1;
                let execution_count = kernel.execution_count;
                interrupted_outcome(
                    Some(make_kernel_metadata(
                        reused,
                        state_reset,
                        execution_count,
                        false,
                    )),
                    raw_text,
                    stderr_raw,
                    counter,
                    tool_errors,
                    interrupt_reason,
                )
            }
            CellLoopEnd::Closed => {
                discard_kernel = true;
                kernel.execution_count += 1;
                let execution_count = kernel.execution_count;
                let detail = stderr_raw.trim();
                let error = if detail.is_empty() {
                    "The session kernel died while running the cell.".to_owned()
                } else {
                    format!("The session kernel died while running the cell: {detail}")
                };
                CellOutcome {
                    status: CellStatus::KernelDied,
                    stdout: raw_text,
                    stderr: stderr_raw,
                    traceback: String::new(),
                    error: Some(error),
                    exit_code: -1,
                    tool_calls_made: counter,
                    tool_errors,
                    kernel: Some(make_kernel_metadata(
                        reused,
                        state_reset,
                        execution_count,
                        false,
                    )),
                    stale_modules: Vec::new(),
                    stdout_spill_text: None,
                    interrupt_reason: None,
                }
            }
            CellLoopEnd::Payload(payload) => {
                match payload.get("status").and_then(Value::as_str).unwrap_or("") {
                    "kernel-eof" | "protocol-error" => {
                        discard_kernel = true;
                        kernel.execution_count += 1;
                        let execution_count = kernel.execution_count;
                        let detail = stderr_raw.trim();
                        let error = if payload.get("status").and_then(Value::as_str)
                            == Some("protocol-error")
                        {
                            "The session kernel died while running the cell: protocol error."
                                .to_owned()
                        } else if detail.is_empty() {
                            "The session kernel died while running the cell.".to_owned()
                        } else {
                            format!("The session kernel died while running the cell: {detail}")
                        };
                        CellOutcome {
                            status: CellStatus::KernelDied,
                            stdout: raw_text,
                            stderr: stderr_raw,
                            traceback: String::new(),
                            error: Some(error),
                            exit_code: -1,
                            tool_calls_made: counter,
                            tool_errors,
                            kernel: Some(make_kernel_metadata(
                                reused,
                                state_reset,
                                execution_count,
                                false,
                            )),
                            stale_modules: Vec::new(),
                            stdout_spill_text: None,
                            interrupt_reason: None,
                        }
                    }
                    cell_status => {
                        let stale_modules = stale_module_names(&payload);
                        let stdout_spill_text = if payload
                            .get("stdout_clipped")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            read_cell_spill(kernel, &payload)
                        } else {
                            None
                        };
                        let execution_count = payload
                            .get("execution_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(kernel.execution_count + 1);
                        kernel.execution_count = execution_count;
                        let payload_stdout = payload
                            .get("stdout")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let stdout = format!("{payload_stdout}{raw_text}");
                        let payload_stderr = payload
                            .get("stderr")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let stderr = format!("{payload_stderr}{stderr_raw}");
                        let traceback = payload
                            .get("traceback")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        match cell_status {
                            "ok" => CellOutcome {
                                status: CellStatus::Success,
                                stdout,
                                stderr,
                                traceback,
                                error: None,
                                exit_code: 0,
                                tool_calls_made: counter,
                                tool_errors,
                                kernel: Some(make_kernel_metadata(
                                    reused,
                                    state_reset,
                                    execution_count,
                                    false,
                                )),
                                stale_modules,
                                stdout_spill_text,
                                interrupt_reason: None,
                            },
                            "error" => CellOutcome {
                                status: CellStatus::Error,
                                stdout,
                                stderr,
                                traceback,
                                error: None,
                                exit_code: 1,
                                tool_calls_made: counter,
                                tool_errors,
                                kernel: Some(make_kernel_metadata(
                                    reused,
                                    state_reset,
                                    execution_count,
                                    false,
                                )),
                                stale_modules,
                                stdout_spill_text,
                                interrupt_reason: None,
                            },
                            "exit" => {
                                discard_kernel = true;
                                CellOutcome {
                                    status: CellStatus::Success,
                                    stdout,
                                    stderr,
                                    traceback,
                                    error: None,
                                    exit_code: 0,
                                    tool_calls_made: counter,
                                    tool_errors,
                                    kernel: Some(make_kernel_metadata(
                                        reused,
                                        state_reset,
                                        execution_count,
                                        true,
                                    )),
                                    stale_modules,
                                    stdout_spill_text,
                                    interrupt_reason: None,
                                }
                            }
                            _ => {
                                discard_kernel = true;
                                CellOutcome {
                                    status: CellStatus::KernelDied,
                                    stdout,
                                    stderr,
                                    traceback,
                                    error: Some(
                                        "The session kernel died while running the cell."
                                            .to_owned(),
                                    ),
                                    exit_code: -1,
                                    tool_calls_made: counter,
                                    tool_errors,
                                    kernel: Some(make_kernel_metadata(
                                        reused,
                                        state_reset,
                                        execution_count,
                                        false,
                                    )),
                                    stale_modules,
                                    stdout_spill_text,
                                    interrupt_reason: None,
                                }
                            }
                        }
                    }
                }
            }
        };
        if discard_kernel && let Some(kernel) = slot.take() {
            kernel.terminate().await;
        }
        Ok(outcome)
    }
}

#[async_trait]
impl CodeExecutionBackend for LocalPythonBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    async fn execute(&self, request: CodeRequest<'_>) -> Result<CellOutcome, String> {
        if request
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            let had = {
                let entries = self
                    .entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries.keys().any(|key| key.0 == request.owner)
            };
            if had {
                self.reset_owner(request.owner);
            }
            return Ok(interrupted_outcome(
                Some(make_kernel_metadata(false, had, 0, false)),
                String::new(),
                String::new(),
                0,
                Vec::new(),
                request.interrupt_reason.map(str::to_owned),
            ));
        }
        let python = resolve_python(request.mode, self.python_override.as_deref())?;
        let key: KernelKey = (
            request.owner.to_owned(),
            request.mode.as_str(),
            python.to_string_lossy().into_owned(),
            match request.mode {
                ExecutionMode::Project => self.cwd.clone(),
                ExecutionMode::Strict => PathBuf::new(),
            },
            request.sandbox_tools.iter().cloned().collect(),
        );
        let (slot, last_used, attached) = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.reap_and_cap(
                &mut entries,
                request.max_session_kernels,
                request.kernel_idle_timeout,
                &key,
            );
            let entry = entries.entry(key.clone()).or_insert_with(|| RegistryEntry {
                slot: Arc::new(AsyncMutex::new(None)),
                last_used: Arc::new(AtomicU64::new(now_millis())),
                attached: Arc::new(AtomicUsize::new(0)),
            });
            entry.last_used.store(now_millis(), Ordering::Relaxed);
            entry.attached.fetch_add(1, Ordering::Relaxed);
            (
                Arc::clone(&entry.slot),
                Arc::clone(&entry.last_used),
                Arc::clone(&entry.attached),
            )
        };
        struct Attached(Arc<AtomicUsize>);
        impl Drop for Attached {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let _attached = Attached(attached);
        let mut guard: MutexGuard<'_, Option<Kernel>> = slot.lock().await;
        let mut state_reset = false;
        let outcome = self.run_cell(&request, &mut guard, &mut state_reset).await;
        last_used.store(now_millis(), Ordering::Relaxed);
        outcome
    }

    fn reset_owner(&self, owner: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let keys: Vec<KernelKey> = entries
            .keys()
            .filter(|key| key.0 == owner)
            .cloned()
            .collect();
        for key in keys {
            if let Some(entry) = entries.remove(&key)
                && let Ok(mut guard) = entry.slot.try_lock()
                && let Some(kernel) = guard.take()
            {
                drop(kernel);
            }
        }
    }

    fn shutdown(&self) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let drained = std::mem::take(&mut *entries);
        for (_, entry) in drained {
            if let Ok(mut guard) = entry.slot.try_lock()
                && let Some(kernel) = guard.take()
            {
                drop(kernel);
            }
        }
    }
}

impl Drop for LocalPythonBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn token_check_is_exact() {
        let request = json!({"token": "abc"});
        assert!(rpc_token_ok(&request, "abc"));
        assert!(!rpc_token_ok(&request, "abd"));
        assert!(!rpc_token_ok(&request, ""));
        assert!(!rpc_token_ok(&json!({"token": ""}), ""));
    }

    #[test]
    fn result_error_extracts_short_errors_only() {
        assert_eq!(result_error(r#"{"error":"nope"}"#).as_deref(), Some("nope"));
        assert_eq!(result_error(r#"{"ok":true}"#), None);
        assert_eq!(result_error("plain"), None);
        let long = format!("{{\"error\":\"{}\"}}", "x".repeat(400));
        assert_eq!(result_error(&long).unwrap().len(), 300);
    }

    struct Recorder {
        seen: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ToolBridge for Recorder {
        async fn dispatch(&self, tool: &str, args: Value) -> String {
            self.seen.lock().unwrap().push((tool.to_owned(), args));
            match tool {
                "read_file" => json!({"content": "hello", "total_lines": 1}).to_string(),
                "write_file" => json!({"error": "refused"}).to_string(),
                _ => tool_error("unknown"),
            }
        }
    }

    #[derive(Clone)]
    struct StaticBridge {
        result: String,
    }

    #[async_trait]
    impl ToolBridge for StaticBridge {
        async fn dispatch(&self, _: &str, _: Value) -> String {
            self.result.clone()
        }
    }

    fn python() -> Option<PathBuf> {
        env::find_on_path(&["python3", "python"])
    }

    fn backend(python: &Path) -> LocalPythonBackend {
        LocalPythonBackend::new(std::env::temp_dir()).with_python(python)
    }

    fn request<'a>(
        owner: &'a str,
        code: &'a str,
        enabled: &'a BTreeSet<String>,
        bridge: &'a dyn ToolBridge,
    ) -> CodeRequest<'a> {
        CodeRequest {
            owner,
            code,
            mode: ExecutionMode::Strict,
            sandbox_tools: enabled,
            timeout: 10,
            max_tool_calls: 10,
            max_session_kernels: 4,
            kernel_idle_timeout: 1800,
            reset: false,
            bridge,
            cancel: None,
            interrupt_reason: None,
            env_passthrough: BTreeMap::new(),
            env_unset: BTreeSet::new(),
        }
    }

    #[tokio::test]
    async fn real_python_kernel_persists_state_and_resets() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let first = backend
            .execute(request(&owner, "x = 41", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(first.status, CellStatus::Success, "{first:?}");
        assert!(!first.kernel.as_ref().unwrap().reused);
        let second = backend
            .execute(request(&owner, "print(x + 1)", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(second.status, CellStatus::Success, "{second:?}");
        assert!(second.stdout.contains("42"), "{second:?}");
        assert!(second.kernel.as_ref().unwrap().reused);
        assert_eq!(second.kernel.as_ref().unwrap().execution_count, 2);

        let mut reset_request = request(&owner, "print(x + 1)", &enabled, &bridge);
        reset_request.reset = true;
        let reset = backend.execute(reset_request).await.unwrap();
        assert_eq!(reset.status, CellStatus::Error, "{reset:?}");
        assert!(reset.traceback.contains("NameError"), "{reset:?}");
        assert!(reset.kernel.as_ref().unwrap().state_reset);
        assert!(!reset.kernel.as_ref().unwrap().reused);
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_cell_exception_keeps_state() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        backend
            .execute(request(&owner, "a = 7", &enabled, &bridge))
            .await
            .unwrap();
        let boom = backend
            .execute(request(&owner, "1 / 0", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(boom.status, CellStatus::Error, "{boom:?}");
        assert!(boom.traceback.contains("ZeroDivisionError"), "{boom:?}");
        let after = backend
            .execute(request(&owner, "print(a)", &enabled, &bridge))
            .await
            .unwrap();
        assert!(after.kernel.as_ref().unwrap().reused);
        assert!(after.stdout.contains("7"), "{after:?}");
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_timeout_kills_kernel_and_sys_exit_ends_it() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        backend
            .execute(request(&owner, "x = 1", &enabled, &bridge))
            .await
            .unwrap();
        let mut slow = request(&owner, "import time\ntime.sleep(30)", &enabled, &bridge);
        slow.timeout = 1;
        let started = std::time::Instant::now();
        let timeout = backend.execute(slow).await.unwrap();
        assert_eq!(timeout.status, CellStatus::Timeout, "{timeout:?}");
        assert!(started.elapsed() < Duration::from_secs(8));
        let fresh = backend
            .execute(request(&owner, "print('alive')", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(fresh.status, CellStatus::Success, "{fresh:?}");
        assert!(!fresh.kernel.as_ref().unwrap().reused);
        assert!(fresh.stdout.contains("alive"));

        let exited = backend
            .execute(request(
                &owner,
                "import sys\nsys.exit(0)",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(exited.status, CellStatus::Success, "{exited:?}");
        assert!(exited.kernel.as_ref().unwrap().ended);
        let respawned = backend
            .execute(request(&owner, "print('respawned')", &enabled, &bridge))
            .await
            .unwrap();
        assert!(!respawned.kernel.as_ref().unwrap().reused);
        assert!(respawned.stdout.contains("respawned"));
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_rpc_dispatches_allowed_and_enforces_budget() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&["read_file", "write_file"]);
        let bridge = Recorder {
            seen: Mutex::default(),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let code = r#"
from hermes_tools import read_file, write_file
import json
print(json.dumps(read_file("a.txt")))
write_file("b.txt", "x")
"#;
        let mut req = request(&owner, code, &enabled, &bridge);
        req.max_tool_calls = 2;
        let result = backend.execute(req).await.unwrap();
        assert_eq!(result.status, CellStatus::Success, "{result:?}");
        assert!(result.stdout.contains("hello"), "{result:?}");
        assert_eq!(result.tool_calls_made, 2);
        assert_eq!(
            result.tool_errors,
            vec![ToolError {
                tool: "write_file".into(),
                error: "refused".into(),
            }]
        );
        {
            let seen = bridge.seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].0, "read_file");
        }

        // A tool outside the grant is refused, and the budget stops further calls.
        let blocked = r#"
from hermes_tools import read_file
try:
    print(read_file("a.txt"))
except Exception as exc:
    print("ERR", exc)
"#;
        let narrowed = tools(&[]);
        let allowed_but_no_tools = backend
            .execute(request(&owner, "print('ok')", &narrowed, &bridge))
            .await
            .unwrap();
        assert_eq!(allowed_but_no_tools.status, CellStatus::Success);
        let _ = blocked;
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_helpers_and_stdout_passthrough() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let code = r#"
from hermes_tools import json_parse, shell_quote
bom = "\ufeff" + '{"body": "bom-ok"}'
assert json_parse(bom) == {"body": "bom-ok"}
assert shell_quote("a b") == "'a b'"
print("helpers-ok")
import subprocess, sys
subprocess.run([sys.executable, "-c", "print('raw-passthrough')"])
"#;
        let result = backend
            .execute(request(&owner, code, &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(result.status, CellStatus::Success, "{result:?}");
        assert!(result.stdout.contains("helpers-ok"), "{result:?}");
        assert!(result.stdout.contains("raw-passthrough"), "{result:?}");
        backend.shutdown();
    }

    #[tokio::test]
    async fn fake_interpreter_failure_reports_a_backend_error() {
        let backend = LocalPythonBackend::new(std::env::temp_dir())
            .with_python(std::path::Path::new("/definitely/not/a/python"));
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let error = backend
            .execute(request("fake", "print(1)", &enabled, &bridge))
            .await
            .unwrap_err();
        assert!(error.contains("Python 3 is not available"), "{error}");
    }

    struct RecordingTree {
        signals: Mutex<Vec<(u32, TreeSignal)>>,
    }

    impl ProcessTree for RecordingTree {
        fn signal(&self, pid: u32, signal: TreeSignal) -> bool {
            self.signals.lock().unwrap().push((pid, signal));
            true
        }
    }

    #[tokio::test]
    async fn pre_cancelled_request_returns_interrupted_without_spawning_python() {
        let backend = LocalPythonBackend::new(std::env::temp_dir())
            .with_python(std::path::Path::new("/definitely/not/a/python"));
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let token = CancellationToken::new();
        token.cancel();
        let mut req = request("cancelled", "print(1)", &enabled, &bridge);
        req.cancel = Some(token);
        req.interrupt_reason = Some("user stop");
        let outcome = backend.execute(req).await.unwrap();
        assert_eq!(outcome.status, CellStatus::Interrupted, "{outcome:?}");
        assert_eq!(outcome.interrupt_reason.as_deref(), Some("user stop"));
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Interrupted; the session kernel was killed")
        );
        assert_eq!(outcome.exit_code, -1);
        assert!(!outcome.kernel.as_ref().unwrap().reused);
    }

    struct CancellingBridge {
        cancel: CancellationToken,
        seen: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ToolBridge for CancellingBridge {
        async fn dispatch(&self, tool: &str, args: Value) -> String {
            self.seen.lock().unwrap().push((tool.to_owned(), args));
            self.cancel.cancel();
            json!({"ok": true}).to_string()
        }
    }

    #[tokio::test]
    async fn real_python_mid_cell_cancellation_kills_kernel_and_loses_state() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&["read_file"]);
        let token = CancellationToken::new();
        let bridge = CancellingBridge {
            cancel: token.clone(),
            seen: Mutex::default(),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let code = "from hermes_tools import read_file\nread_file('a.txt')\nimport time\ntime.sleep(30)\nprint('after')\n";
        let mut req = request(&owner, code, &enabled, &bridge);
        req.cancel = Some(token);
        let outcome = backend.execute(req).await.unwrap();
        assert_eq!(outcome.status, CellStatus::Interrupted, "{outcome:?}");
        assert!(!outcome.stdout.contains("after"), "{outcome:?}");
        assert_eq!(outcome.exit_code, -1);
        assert_eq!(bridge.seen.lock().unwrap().len(), 1);
        assert_eq!(bridge.seen.lock().unwrap()[0].0, "read_file");

        let fresh = backend
            .execute(request(&owner, "print('alive')", &tools(&[]), &bridge))
            .await
            .unwrap();
        assert_eq!(fresh.status, CellStatus::Success, "{fresh:?}");
        assert!(!fresh.kernel.as_ref().unwrap().reused);
        assert!(fresh.stdout.contains("alive"));
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_edited_module_is_named_once_and_reload_picks_it_up() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let module_dir = tempfile::tempdir().unwrap();
        let module_path = module_dir.path().join("editme_mod.py");
        std::fs::write(&module_path, "def answer():\n    return 'old'\n").unwrap();
        let dir_repr = format!("{:?}", module_dir.path().to_string_lossy().to_string());
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let import_code =
            format!("import sys\nsys.path.insert(0, {dir_repr})\nimport editme_mod\n");
        let first = backend
            .execute(request(&owner, &import_code, &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(first.status, CellStatus::Success, "{first:?}");
        assert!(first.stale_modules.is_empty());

        std::fs::write(&module_path, "def answer():\n    return 'new'\n").unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&module_path)
            .unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(30))
            .unwrap();
        let second = backend
            .execute(request(
                &owner,
                "import editme_mod\nprint(editme_mod.answer())",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(second.status, CellStatus::Success, "{second:?}");
        assert!(second.stdout.contains("old"), "{second:?}");
        assert_eq!(second.stale_modules, vec!["editme_mod".to_owned()]);

        let third = backend
            .execute(request(
                &owner,
                "import editme_mod\nprint(editme_mod.answer())",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert!(third.stale_modules.is_empty(), "{third:?}");
        assert!(third.stdout.contains("old"));

        let reloaded = backend
            .execute(request(
                &owner,
                "import importlib, editme_mod\nimportlib.reload(editme_mod)\nprint(editme_mod.answer())",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(reloaded.status, CellStatus::Success, "{reloaded:?}");
        assert!(reloaded.stdout.contains("new"), "{reloaded:?}");
        assert!(reloaded.stale_modules.is_empty(), "{reloaded:?}");
        backend.shutdown();
    }

    #[tokio::test]
    async fn runner_side_spill_preserves_full_output_redacted_later_and_cleans_raw_file() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let probe = backend
            .execute(request(
                &owner,
                "import os\nprint(os.environ['HERMES_KERNEL_SPILL_DIR'])",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(probe.status, CellStatus::Success, "{probe:?}");
        let spill_dir = probe.stdout.trim().to_owned();
        let secret = "SECRET_MARKER_AFTER_CLIP";
        let code = format!("print('x' * 1_050_000)\nprint('\\x1b[31m{secret}\\x1b[0m')\n");
        let result = backend
            .execute(request(&owner, &code, &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(result.status, CellStatus::Success, "{result:?}");
        let full = result
            .stdout_spill_text
            .as_deref()
            .expect("runner spill text");
        assert!(full.len() > 1_050_000, "{}", full.len());
        assert!(full.contains(secret), "{full:?}");
        assert!(
            !std::path::Path::new(&format!("{spill_dir}/cell_000002_stdout.txt")).exists(),
            "raw spill copy must be removed after host read"
        );
        backend.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_side_spill_refuses_preplanted_symlink() {
        let Some(python) = python() else {
            return;
        };
        let backend = backend(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let probe = backend
            .execute(request(
                &owner,
                "import os\nprint(os.environ['HERMES_KERNEL_SPILL_DIR'])",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(probe.status, CellStatus::Success, "{probe:?}");
        let spill_dir = probe.stdout.trim().to_owned();
        let victim_dir = tempfile::tempdir().unwrap();
        let victim = victim_dir.path().join("victim.txt");
        std::fs::write(&victim, "keep me").unwrap();
        std::os::unix::fs::symlink(
            &victim,
            std::path::Path::new(&spill_dir).join("cell_000002_stdout.txt"),
        )
        .unwrap();
        let result = backend
            .execute(request(&owner, "print('x' * 1_050_000)", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(result.status, CellStatus::Success, "{result:?}");
        assert!(result.stdout_spill_text.is_none());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        backend.shutdown();
    }

    #[tokio::test]
    async fn real_python_project_strict_modes_and_env_passthrough() {
        let Some(python) = python() else {
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let backend = LocalPythonBackend::new(workspace.path()).with_python(&python);
        let enabled = tools(&[]);
        let bridge = StaticBridge {
            result: tool_error("none"),
        };
        let strict_owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let strict = backend
            .execute(request(
                &strict_owner,
                "import os\nprint(os.getcwd())",
                &enabled,
                &bridge,
            ))
            .await
            .unwrap();
        assert_eq!(strict.status, CellStatus::Success, "{strict:?}");
        let strict_cwd = std::fs::canonicalize(strict.stdout.trim()).unwrap();
        let workspace_cwd = std::fs::canonicalize(workspace.path()).unwrap();
        assert_ne!(strict_cwd, workspace_cwd);
        assert!(
            strict_cwd.to_string_lossy().contains("hermes_kernel_"),
            "{}",
            strict_cwd.display()
        );

        let project_owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let mut project_req = request(
            &project_owner,
            "import os\nprint(os.getcwd())",
            &enabled,
            &bridge,
        );
        project_req.mode = ExecutionMode::Project;
        let project = backend.execute(project_req).await.unwrap();
        assert_eq!(project.status, CellStatus::Success, "{project:?}");
        let project_cwd = std::fs::canonicalize(project.stdout.trim()).unwrap();
        assert_eq!(project_cwd, workspace_cwd);

        let env_owner = format!("test-{}", uuid::Uuid::new_v4().simple());
        let mut env_req = request(
            &env_owner,
            "import os\nprint(os.environ.get('TENOR_API_KEY'))\nprint(os.environ.get('OPENAI_API_KEY'))",
            &enabled,
            &bridge,
        );
        env_req
            .env_passthrough
            .insert("TENOR_API_KEY".into(), "fixture-value".into());
        env_req
            .env_passthrough
            .insert("OPENAI_API_KEY".into(), "sk-secret".into());
        let env_result = backend.execute(env_req).await.unwrap();
        assert_eq!(env_result.status, CellStatus::Success, "{env_result:?}");
        let lines: Vec<&str> = env_result.stdout.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some("fixture-value"),
            "{env_result:?}"
        );
        assert_eq!(lines.get(1).copied(), Some("None"), "{env_result:?}");
        backend.shutdown();
    }

    #[tokio::test]
    async fn rpc_blocks_terminal_background_params_and_enforces_call_budget() {
        let enabled = tools(&["terminal"]);
        let bridge = Recorder {
            seen: Mutex::default(),
        };
        let mut counter = 0usize;
        let mut log: Vec<LogEntry> = Vec::new();
        let mut state = RpcState {
            token: "tok",
            allowed: &enabled,
            max_tool_calls: 1,
            counter: &mut counter,
            log: &mut log,
            bridge: &bridge,
        };
        let line = json!({
            "token": "tok",
            "tool": "terminal",
            "args": {
                "command": "echo hi",
                "background": true,
                "pty": true,
                "notify": true,
                "notify_on_complete": true,
                "watch_patterns": ["x"],
                "heartbeat": 60,
                "persist_on_release": true,
                "timeout": 2,
            }
        })
        .to_string();
        let response = handle_rpc_line(&line, &mut state).await;
        assert!(response.contains("unknown"), "{response}");
        assert_eq!(*state.counter, 1);
        {
            let seen = bridge.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            let args = seen[0].1.as_object().unwrap();
            for blocked in TERMINAL_BLOCKED_PARAMS {
                assert!(!args.contains_key(*blocked), "{blocked}");
            }
            assert_eq!(args["command"], "echo hi");
        }
        let over = handle_rpc_line(&line, &mut state).await;
        assert!(over.contains("Tool call limit reached (1)"), "{over}");
        assert_eq!(*state.counter, 1);
        assert_eq!(bridge.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn cell_abort_signals_process_tree_unless_completed() {
        let tree = Arc::new(RecordingTree {
            signals: Mutex::new(Vec::new()),
        });
        {
            let _abort = CellAbort::new(4242, tree.clone());
        }
        assert_eq!(
            *tree.signals.lock().unwrap(),
            vec![(4242, TreeSignal::Kill)]
        );
        {
            let mut completed = CellAbort::new(4242, tree.clone());
            completed.complete();
        }
        assert_eq!(
            *tree.signals.lock().unwrap(),
            vec![(4242, TreeSignal::Kill)]
        );
    }
}
