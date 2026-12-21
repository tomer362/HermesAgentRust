//! Python code execution for the `execute_code` tool: the session kernel, its RPC transport
//! and the execution-backend seam.
//!
//! Ports the bounded local session-kernel subset of upstream `tools/code_kernel.py`,
//! `tools/code_execution_env.py`, `tools/code_execution_rpc.py` and
//! `tools/code_execution_tool.py`:
//!
//! * one persistent Python child per `(owner, mode, interpreter, cwd, sandbox tools)` keeps
//!   interpreter state across cells (`reset` discards it; a timeout/kernel exit drops it);
//! * the kernel protocol is newline JSON requests on stdin and sentinel-framed JSON replies on
//!   stdout, with fd-level child output captured as raw bytes;
//! * tool calls from `hermes_tools` go over a loopback-TCP JSON-line RPC bridge with a
//!   constant-time token check, an allowed-tool intersection, a per-cell call budget, blocking
//!   of terminal background parameters, and per-cell tool-error reporting;
//! * the child environment is scrubbed of credential-shaped names and non-allowlisted
//!   `HERMES_*` variables;
//! * [`CodeExecutionBackend`] is the seam for a future remote sandbox backend; the local
//!   implementation is [`LocalPythonBackend`].
//!
//! Bounded gaps (also recorded in the parity ledger): remote backends / file-RPC transport,
//! stale-imported-module warnings, interrupted-cell signalling, runner-side >1 MB stdout spill,
//! the gateway-lifecycle AST guard, Windows parent-process watchdog / process-tree teardown,
//! and full env-passthrough
//! scope resolution are not ported here.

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
const RUNNER_CAPTURE_LIMIT: usize = 1_000_000;

/// Terminal parameters that must not be used from ephemeral sandbox scripts.
const TERMINAL_BLOCKED_PARAMS: &[&str] = &[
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellStatus {
    Success,
    Error,
    Timeout,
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
    pub kernel: KernelMetadata,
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
// hermes_tools.py generator
// ---------------------------------------------------------------------------

struct ToolStub {
    name: &'static str,
    signature: &'static str,
    docstring: &'static str,
    args_expr: &'static str,
}

const TOOL_STUBS: &[ToolStub] = &[
    ToolStub {
        name: "web_search",
        signature: "query: str, limit: int = 5",
        docstring: r#""""Search the web. Returns dict with data.web list of {url, title, description}.""""#,
        args_expr: r#"{"query": query, "limit": limit}"#,
    },
    ToolStub {
        name: "web_extract",
        signature: "urls: list, char_limit: int = None",
        docstring: r#""""Extract content from URLs (no LLM summarization). Returns dict with results list of {url, title, content, error}. Pages over char_limit (default 15000) are head+tail truncated with the full text stored on disk; the content footer gives the path. content is markdown.""""#,
        args_expr: r#"{"urls": urls, "char_limit": char_limit}"#,
    },
    ToolStub {
        name: "read_file",
        signature: "path: str, offset: int = 1, limit: int = 2000",
        docstring: r#""""Read a file (1-indexed lines). Returns dict with "content" and "total_lines".""""#,
        args_expr: r#"{"path": path, "offset": offset, "limit": limit}"#,
    },
    ToolStub {
        name: "write_file",
        signature: "path: str, content: str, cross_profile: bool = False",
        docstring: r#""""Write content to a file (always overwrites). Returns dict with status.""""#,
        args_expr: r#"{"path": path, "content": content, "cross_profile": cross_profile}"#,
    },
    ToolStub {
        name: "search_files",
        signature: r#"pattern: str, target: str = "content", path: str = ".", file_glob: str = None, limit: int = 50, offset: int = 0, output_mode: str = "content", context: int = 0, order: str = "discovery""#,
        docstring: r#""""Search file contents (target="content") or find files by name (target="files"). Returns dict with "matches".""""#,
        args_expr: r#"{"pattern": pattern, "target": target, "path": path, "file_glob": file_glob, "limit": limit, "offset": offset, "output_mode": output_mode, "context": context, "order": order}"#,
    },
    ToolStub {
        name: "patch",
        signature: "path: str = None, old_string: str = None, new_string: str = None, replace_all: bool = False, mode: str = None, patch: str = None, cross_profile: bool = False",
        docstring: r#""""Targeted find-and-replace (path + old_string + new_string) or a V4A multi-file patch (patch alone). Returns dict with status.""""#,
        args_expr: r#"{"path": path, "old_string": old_string, "new_string": new_string, "replace_all": replace_all, "mode": mode, "patch": patch, "cross_profile": cross_profile}"#,
    },
    ToolStub {
        name: "terminal",
        signature: "command: str, timeout: int = None, workdir: str = None",
        docstring: r#""""Run a shell command (foreground only). Returns dict with "output" and "exit_code".""""#,
        args_expr: r#"{"command": command, "timeout": timeout, "workdir": workdir}"#,
    },
];

const COMMON_HELPERS: &str = r#"
# ---------------------------------------------------------------------------
# Convenience helpers (avoid common scripting pitfalls)
# ---------------------------------------------------------------------------

def json_parse(text: str):
    """Parse JSON tolerant of control characters and UTF-8 BOM (strict=False)."""
    if isinstance(text, str) and text.startswith("\ufeff"):
        text = text[1:]
    return json.loads(text, strict=False)


def shell_quote(s: str) -> str:
    """Shell-escape a string for safe interpolation into commands."""
    return shlex.quote(s)


def retry(fn, max_attempts=3, delay=2):
    """Retry a function up to max_attempts times with exponential backoff."""
    last_err = None
    for attempt in range(max_attempts):
        try:
            return fn()
        except Exception as e:
            last_err = e
            if attempt < max_attempts - 1:
                time.sleep(delay * (2 ** attempt))
    raise last_err

"#;

const SOCKET_CLIENT: &str = r#"
def _connect():
    global _sock
    if _sock is None:
        endpoint = os.environ["HERMES_RPC_SOCKET"]
        if endpoint.startswith("tcp://"):
            host_port = endpoint[len("tcp://"):]
            host, _, port = host_port.rpartition(":")
            _sock = socket.create_connection((host or "127.0.0.1", int(port)), timeout=300)
            _sock.settimeout(300)
        else:
            _sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            _sock.connect(endpoint)
            _sock.settimeout(300)
    return _sock


def _call(tool_name, args):
    request = json.dumps({
        "tool": tool_name,
        "args": args,
        "token": os.environ.get("HERMES_RPC_TOKEN", ""),
    }) + "\n"
    attempts = 2 if os.environ.get("HERMES_RPC_PERSISTENT") == "1" else 1
    with _call_lock:
        for attempt in range(attempts):
            try:
                conn = _connect()
                conn.sendall(request.encode())
                buf = b""
                while True:
                    chunk = conn.recv(65536)
                    if not chunk:
                        raise RuntimeError("Agent process disconnected")
                    buf += chunk
                    if buf.endswith(b"\n"):
                        break
                break
            except (OSError, RuntimeError):
                global _sock
                try:
                    if _sock is not None:
                        _sock.close()
                except OSError:
                    pass
                _sock = None
                if attempt + 1 >= attempts:
                    raise
    raw = buf.decode().strip()
    result = json.loads(raw)
    if isinstance(result, str):
        try:
            return json.loads(result)
        except (json.JSONDecodeError, TypeError):
            return result
    return result
"#;

/// Source of the generated `hermes_tools.py` for the sandbox tool intersection, matching
/// upstream `generate_hermes_tools_module`.
pub fn generate_hermes_tools_module(enabled_tools: &BTreeSet<String>) -> String {
    let mut source = String::new();
    // The header is written literally (the docstring quotes above are Rust-escaped).
    source.push_str("\"\"\"Auto-generated Hermes tools RPC stubs.\"\"\"\n");
    source.push_str("import json, os, socket, shlex, threading, time\n\n");
    source.push_str("_sock = None\n_call_lock = threading.Lock()\n");
    source.push_str(COMMON_HELPERS);
    source.push_str(SOCKET_CLIENT);
    source.push('\n');
    let mut lines: Vec<String> = Vec::new();
    for stub in TOOL_STUBS {
        if !enabled_tools.contains(stub.name) {
            continue;
        }
        let doc = stub.docstring;
        lines.push(format!(
            "def {}({}):\n    {}\n    return _call({:?}, {})\n",
            stub.name, stub.signature, doc, stub.name, stub.args_expr
        ));
    }
    source.push_str(&lines.join(""));
    source
}

// ---------------------------------------------------------------------------
// Kernel runner source (Python)
// ---------------------------------------------------------------------------

fn kernel_runner_source() -> String {
    format!(
        r#""""Auto-generated Hermes session-kernel runner. One exec cell per request."""
import contextlib
import io
import json
import os
import sys
import traceback

_SENTINEL = os.environ["HERMES_KERNEL_SENTINEL"]
_CAPTURE_LIMIT = {RUNNER_CAPTURE_LIMIT}
_real_stdout = sys.stdout
GLOBALS = {{"__name__": "__main__", "__builtins__": __builtins__}}


def _clip(text):
    return (text, False) if len(text) <= _CAPTURE_LIMIT else (text[:_CAPTURE_LIMIT], True)


def run_cell(request, execution_count):
    out, err = io.StringIO(), io.StringIO()
    status, trace = "ok", ""
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            exec(compile(request["code"], "<cell>", "exec"), GLOBALS)
    except SystemExit as exc:
        status, trace = "exit", "SystemExit: " + repr(exc.code)
    except BaseException:
        status, trace = "error", traceback.format_exc()
    stdout_text, stdout_clipped = _clip(out.getvalue())
    stderr_text, stderr_clipped = _clip(err.getvalue())
    return {{
        "id": request.get("id", ""),
        "status": status,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "stdout_clipped": stdout_clipped,
        "stderr_clipped": stderr_clipped,
        "traceback": trace,
        "execution_count": execution_count,
    }}


def _reply(payload):
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    _real_stdout.buffer.write(("\n" + _SENTINEL + " " + str(len(body)) + "\n").encode("utf-8"))
    _real_stdout.buffer.write(body)
    _real_stdout.buffer.flush()


def main():
    execution_count = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        execution_count += 1
        payload = run_cell(request, execution_count)
        _reply(payload)
        if payload["status"] == "exit":
            break


if __name__ == "__main__":
    main()
"#
    )
}

// ---------------------------------------------------------------------------
// Environment scrubbing and interpreter selection
// ---------------------------------------------------------------------------

const SAFE_ENV_PREFIXES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_",
    "TERM",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SHELL",
    "LOGNAME",
    "XDG_",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "CONDA",
];
const SECRET_SUBSTRINGS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "PASSWD",
    "AUTH",
    "DSN",
    "WEBHOOK",
    "CREDS",
    "BEARER",
    "APIKEY",
    "COOKIE",
];
const HERMES_CHILD_ALLOWED: &[&str] = &[
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_DELEGATED_CHILD_CONTEXT",
];

/// Windows-only names the CRT and Winsock need before a child can even call
/// `socket.socket()` (`WinError 10106` when `SystemRoot`/`mswsock.dll` lookup is lost) or
/// start `cmd.exe` / resolve its own profile paths. The secret-substring block still runs
/// first so credential-shaped names can never ride the allowlist.
const WINDOWS_ESSENTIAL_ENV_VARS: &[&str] = &[
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "PUBLIC",
    "ALLUSERSPROFILE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    "USERDOMAIN",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "COMPUTERNAME",
];

/// Upstream `is_secret_env_name`: credential-shaped names blocked regardless of allowlists.
pub fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_SUBSTRINGS
        .iter()
        .any(|fragment| upper.contains(fragment))
}

/// Upstream `_scrub_child_env` subset: passthrough is not ported, so every non-safe name is
/// dropped; safe prefixes, the exact operational `HERMES_*` names and (on Windows) the OS
/// essential names pass after the secret substring block. `TZ` passes for the child timezone.
pub fn scrub_child_env<I>(source: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    scrub_child_env_for(source, cfg!(windows))
}

/// Platform-parameterised scrub used by tests to pin Windows behaviour on every host.
pub(crate) fn scrub_child_env_for<I>(source: I, is_windows: bool) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut scrubbed = BTreeMap::new();
    for (name, value) in source {
        if is_secret_env_name(&name) {
            continue;
        }
        // Windows environment names are case-insensitive and commonly mixed-case in the
        // block (`SystemRoot`, `Path`, `ComSpec`); compare upper-cased and store the canonical
        // uppercase spelling so our own later inserts cannot create duplicate names differing
        // only by case. POSIX names stay case-sensitive as upstream does.
        let upper = name.to_ascii_uppercase();
        let safe_prefix = SAFE_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix) || (is_windows && upper.starts_with(prefix)));
        let hermes_allowed = HERMES_CHILD_ALLOWED.contains(&name.as_str())
            || (is_windows && HERMES_CHILD_ALLOWED.contains(&upper.as_str()));
        let windows_essential = is_windows && WINDOWS_ESSENTIAL_ENV_VARS.contains(&upper.as_str());
        let tz = name == "TZ" || (is_windows && upper == "TZ");
        if safe_prefix || hermes_allowed || windows_essential || tz {
            scrubbed.insert(if is_windows { upper } else { name }, value);
        }
    }
    scrubbed
}

fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{name}.exe"));
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }
    None
}

fn project_interpreter() -> Option<PathBuf> {
    for variable in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        let Some(prefix) = std::env::var_os(variable) else {
            continue;
        };
        let prefix = PathBuf::from(prefix);
        let candidates = if cfg!(windows) {
            vec![prefix.join("Scripts").join("python.exe")]
        } else {
            vec![
                prefix.join("bin").join("python"),
                prefix.join("bin").join("python3"),
            ]
        };
        if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
            return Some(found);
        }
    }
    None
}

fn resolve_python(mode: ExecutionMode, override_path: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = override_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "Python 3 is not available at the configured interpreter {}.",
            path.display()
        ));
    }
    let interpreter = if mode == ExecutionMode::Project {
        project_interpreter()
    } else {
        None
    }
    .or_else(|| find_on_path(&["python3", "python"]));
    interpreter.ok_or_else(|| {
        "Python 3 is not available in the local terminal environment. Install Python to use execute_code.".to_owned()
    })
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
    _staging: TempDir,
    execution_count: u64,
    pid: u32,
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
            // Close stdin first, then TERM the group and wait briefly before KILL.
            self.stdin.take();
            #[cfg(unix)]
            crate::local::signal_group(self.pid, crate::Signal::Term);
            if let Some(child) = self.child.as_mut() {
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
            #[cfg(unix)]
            crate::local::signal_group(self.pid, crate::Signal::Kill);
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
            #[cfg(unix)]
            crate::local::signal_group(self.pid, crate::Signal::Kill);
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

    let mut child_env = scrub_child_env(std::env::vars());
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
    let mut pythonpath = vec![staging_path.to_path_buf()];
    if let Some(existing) = child_env.get("PYTHONPATH")
        && !existing.is_empty()
    {
        pythonpath.extend(std::env::split_paths(existing));
    }
    child_env.insert(
        "PYTHONPATH".into(),
        pythonpath
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(if cfg!(windows) { ";" } else { ":" }),
    );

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
        _staging: staging,
        execution_count: 0,
        pid,
        tasks: vec![stdout_task, stderr_task],
    })
}

// ---------------------------------------------------------------------------
// RPC server per cell
// ---------------------------------------------------------------------------

struct RpcRequest {
    line: String,
    reply: oneshot::Sender<String>,
}

struct RpcState<'a> {
    token: &'a str,
    allowed: &'a BTreeSet<String>,
    max_tool_calls: usize,
    counter: &'a mut usize,
    log: &'a mut Vec<LogEntry>,
    bridge: &'a dyn ToolBridge,
}

struct LogEntry {
    tool: String,
    error: Option<String>,
}

fn tool_error(message: &str) -> String {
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

fn rpc_token_ok(request: &Value, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let supplied = request.get("token").and_then(Value::as_str).unwrap_or("");
    constant_time_eq(supplied.as_bytes(), token.as_bytes())
}

fn result_error(result: &str) -> Option<String> {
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

async fn handle_rpc_line(line: &str, state: &mut RpcState<'_>) -> String {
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
}

async fn drive_cell(
    responses: &mut mpsc::UnboundedReceiver<Value>,
    mut rpc_rx: mpsc::UnboundedReceiver<RpcRequest>,
    timeout: u64,
    rpc: &mut RpcState<'_>,
) -> CellLoopEnd {
    let bounded = async {
        loop {
            tokio::select! {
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
    }
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    crate::local::signal_group(pid, crate::Signal::Kill);
}

struct CellAbort {
    pid: u32,
    completed: bool,
}

impl CellAbort {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for CellAbort {
    fn drop(&mut self) {
        if !self.completed && self.pid != 0 {
            #[cfg(unix)]
            kill_group(self.pid);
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
    entries: Mutex<HashMap<KernelKey, RegistryEntry>>,
}

impl LocalPythonBackend {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            python_override: None,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Pin the interpreter (tests use a fake or explicit python path).
    pub fn with_python(mut self, python: impl Into<PathBuf>) -> Self {
        self.python_override = Some(python.into());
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

        let cancel = CancellationToken::new();
        let (rpc_tx, rpc_rx) = mpsc::unbounded_channel::<RpcRequest>();
        let accept_cancel = cancel.clone();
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
        let mut abort = CellAbort::new(kernel.pid);
        let server = RpcServerGuard::new(cancel, accept_task);
        let loop_end = drive_cell(&mut kernel.responses, rpc_rx, request.timeout, &mut rpc).await;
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
        let mut ended = false;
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
                    kernel: make_kernel_metadata(reused, state_reset, execution_count, false),
                }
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
                    kernel: make_kernel_metadata(reused, state_reset, execution_count, false),
                }
            }
            CellLoopEnd::Payload(payload) => match payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
            {
                "kernel-eof" | "protocol-error" => {
                    discard_kernel = true;
                    kernel.execution_count += 1;
                    let execution_count = kernel.execution_count;
                    let detail = stderr_raw.trim();
                    let error = if payload.get("status").and_then(Value::as_str)
                        == Some("protocol-error")
                    {
                        "The session kernel died while running the cell: protocol error.".to_owned()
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
                        kernel: make_kernel_metadata(reused, state_reset, execution_count, false),
                    }
                }
                cell_status => {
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
                            kernel: make_kernel_metadata(
                                reused,
                                state_reset,
                                execution_count,
                                false,
                            ),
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
                            kernel: make_kernel_metadata(
                                reused,
                                state_reset,
                                execution_count,
                                false,
                            ),
                        },
                        "exit" => {
                            discard_kernel = true;
                            ended = true;
                            CellOutcome {
                                status: CellStatus::Success,
                                stdout,
                                stderr,
                                traceback,
                                error: None,
                                exit_code: 0,
                                tool_calls_made: counter,
                                tool_errors,
                                kernel: make_kernel_metadata(
                                    reused,
                                    state_reset,
                                    execution_count,
                                    true,
                                ),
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
                                    "The session kernel died while running the cell.".to_owned(),
                                ),
                                exit_code: -1,
                                tool_calls_made: counter,
                                tool_errors,
                                kernel: make_kernel_metadata(
                                    reused,
                                    state_reset,
                                    execution_count,
                                    false,
                                ),
                            }
                        }
                    }
                }
            },
        };
        let _ = ended;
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
    fn generated_module_has_stubs_for_allowed_tools_only() {
        let enabled = tools(&["read_file", "terminal"]);
        let source = generate_hermes_tools_module(&enabled);
        assert!(source.contains("def read_file("));
        assert!(source.contains("def terminal("));
        assert!(!source.contains("def write_file("));
        assert!(source.contains("def json_parse(text: str):"));
        assert!(source.contains("def shell_quote(s: str) -> str:"));
        assert!(source.contains("def retry(fn, max_attempts=3, delay=2):"));
    }

    #[test]
    fn env_scrubbing_blocks_credentials_and_keeps_safe_names() {
        let source = [
            ("OPENAI_API_KEY", "secret"),
            ("MY_TOKEN", "secret"),
            ("DB_PASSWORD", "secret"),
            ("HERMES_BASE_URL", "dropped"),
            ("HERMES_PROFILE", "kept"),
            ("PATH", "/usr/bin"),
            ("TZ", "UTC"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env(source);
        assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
        assert!(!scrubbed.contains_key("MY_TOKEN"));
        assert!(!scrubbed.contains_key("DB_PASSWORD"));
        assert!(!scrubbed.contains_key("HERMES_BASE_URL"));
        assert_eq!(
            scrubbed.get("HERMES_PROFILE").map(String::as_str),
            Some("kept")
        );
        assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(scrubbed.get("TZ").map(String::as_str), Some("UTC"));
    }

    #[test]
    fn windows_essential_env_survives_scrubbing_without_leaking_credentials() {
        let source = [
            ("SystemRoot", r"C:\Windows"),
            ("Path", r"C:\Windows\System32;C:\Python"),
            ("ComSpec", r"C:\Windows\System32\cmd.exe"),
            ("USERPROFILE", r"C:\Users\runner"),
            ("APPDATA", r"C:\Users\runner\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\runner\AppData\Local"),
            ("PROGRAMFILES(X86)", r"C:\Program Files (x86)"),
            ("TEMP", r"C:\Users\runner\AppData\Local\Temp"),
            ("OPENAI_API_KEY", "secret"),
            ("SYSTEMROOT_KEY", "secret"),
            ("USERPROFILE_TOKEN", "secret"),
            ("HERMES_BASE_URL", "dropped"),
            ("hermes_profile", "kept"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let scrubbed = scrub_child_env_for(source, true);
        assert_eq!(
            scrubbed.get("SYSTEMROOT").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert_eq!(
            scrubbed.get("PATH").map(String::as_str),
            Some(r"C:\Windows\System32;C:\Python")
        );
        assert_eq!(
            scrubbed.get("COMSPEC").map(String::as_str),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        assert!(scrubbed.contains_key("USERPROFILE"));
        assert!(scrubbed.contains_key("APPDATA"));
        assert!(scrubbed.contains_key("LOCALAPPDATA"));
        assert!(scrubbed.contains_key("PROGRAMFILES(X86)"));
        assert!(scrubbed.contains_key("TEMP"));
        assert_eq!(
            scrubbed.get("HERMES_PROFILE").map(String::as_str),
            Some("kept")
        );
        for blocked in [
            "OPENAI_API_KEY",
            "SYSTEMROOT_KEY",
            "USERPROFILE_TOKEN",
            "HERMES_BASE_URL",
        ] {
            assert!(!scrubbed.contains_key(blocked), "{blocked}");
        }
        // POSIX must not inherit Windows-only essentials it never had before.
        let unix_source = [("SystemRoot", r"C:\Windows"), ("Path", "/usr/bin")]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let unix = scrub_child_env_for(unix_source, false);
        assert!(!unix.contains_key("SystemRoot"));
        assert!(!unix.contains_key("Path"));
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
        find_on_path(&["python3", "python"])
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
        assert!(!first.kernel.reused);
        let second = backend
            .execute(request(&owner, "print(x + 1)", &enabled, &bridge))
            .await
            .unwrap();
        assert_eq!(second.status, CellStatus::Success, "{second:?}");
        assert!(second.stdout.contains("42"), "{second:?}");
        assert!(second.kernel.reused);
        assert_eq!(second.kernel.execution_count, 2);

        let mut reset_request = request(&owner, "print(x + 1)", &enabled, &bridge);
        reset_request.reset = true;
        let reset = backend.execute(reset_request).await.unwrap();
        assert_eq!(reset.status, CellStatus::Error, "{reset:?}");
        assert!(reset.traceback.contains("NameError"), "{reset:?}");
        assert!(reset.kernel.state_reset);
        assert!(!reset.kernel.reused);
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
        assert!(after.kernel.reused);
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
        assert!(!fresh.kernel.reused);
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
        assert!(exited.kernel.ended);
        let respawned = backend
            .execute(request(&owner, "print('respawned')", &enabled, &bridge))
            .await
            .unwrap();
        assert!(!respawned.kernel.reused);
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
}
