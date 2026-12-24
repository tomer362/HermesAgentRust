//! Generated Python sources: `hermes_tools.py` tool stubs (socket UDS/TCP and remote file RPC),
//! the local persistent session-kernel runner, and the remote detached file-cell runner.
//!
//! Ports upstream `tools/code_execution_tool.py` (`generate_hermes_tools_module`, both transport
//! headers), `tools/code_kernel.py` (`RUNNER_CELL_SOURCE`/`KERNEL_RUNNER_SOURCE`) and
//! `tools/code_kernel_remote.py` (`REMOTE_KERNEL_RUNNER_SOURCE`). The stale-import scan, the
//! runner-side >1 MB stdout spill and the fail-open Windows parent-process watchdog live in the
//! generated runner, matching upstream's runtime placement.

use std::collections::BTreeSet;

/// Tool RPC transport generated into `hermes_tools.py`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcTransport {
    /// Local session kernel: Unix socket or loopback TCP (`HERMES_RPC_SOCKET`).
    Uds,
    /// Remote sandboxes: request/response files under `HERMES_RPC_DIR`.
    File,
}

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

const UDS_TRANSPORT_HEADER: &str = r#""""Auto-generated Hermes tools RPC stubs."""
import json, os, socket, shlex, threading, time

_sock = None
_call_lock = threading.Lock()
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

const FILE_TRANSPORT_HEADER: &str = r#""""Auto-generated Hermes tools RPC stubs (file-based transport)."""
import json, os, shlex, tempfile, threading, time

_RPC_DIR = os.environ.get("HERMES_RPC_DIR") or os.path.join(tempfile.gettempdir(), "hermes_rpc")
_seq = 0
_seq_lock = threading.Lock()
"#;

const FILE_CLIENT: &str = r#"
def _call(tool_name, args):
    """Send a tool call request via file-based RPC and wait for response."""
    global _seq
    with _seq_lock:
        _seq += 1
        seq = _seq
    seq_str = f"{seq:06d}"
    req_file = os.path.join(_RPC_DIR, f"req_{seq_str}")
    res_file = os.path.join(_RPC_DIR, f"res_{seq_str}")

    # Write request atomically (write to .tmp, then rename); owner-only even under a
    # permissive process umask because it carries the RPC token and tool args.
    tmp = req_file + ".tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump({
            "tool": tool_name,
            "args": args,
            "seq": seq,
            "token": os.environ.get("HERMES_RPC_TOKEN", ""),
        }, f)
    os.rename(tmp, req_file)

    deadline = time.monotonic() + 300
    poll_interval = 0.05
    while not os.path.exists(res_file):
        if time.monotonic() > deadline:
            raise RuntimeError(f"RPC timeout: no response for {tool_name} after 300s")
        time.sleep(poll_interval)
        poll_interval = min(poll_interval * 1.2, 0.25)

    with open(res_file, encoding="utf-8") as f:
        raw = f.read()
    try:
        os.unlink(res_file)
    except OSError:
        pass
    result = json.loads(raw)
    if isinstance(result, str):
        try:
            return json.loads(result)
        except (json.JSONDecodeError, TypeError):
            return result
    return result
"#;

/// Source of the generated `hermes_tools.py` for the UDP/TCP socket transport (the default).
pub fn generate_hermes_tools_module(enabled_tools: &BTreeSet<String>) -> String {
    generate_hermes_tools_module_with_transport(enabled_tools, RpcTransport::Uds)
}

/// Source of the generated `hermes_tools.py` for the selected RPC transport.
pub fn generate_hermes_tools_module_with_transport(
    enabled_tools: &BTreeSet<String>,
    transport: RpcTransport,
) -> String {
    let mut source = String::new();
    match transport {
        RpcTransport::Uds => {
            source.push_str(UDS_TRANSPORT_HEADER);
            source.push_str(COMMON_HELPERS);
            source.push_str(SOCKET_CLIENT);
        }
        RpcTransport::File => {
            source.push_str(FILE_TRANSPORT_HEADER);
            source.push_str(COMMON_HELPERS);
            source.push_str(FILE_CLIENT);
        }
    }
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

/// Shared cell-execution core embedded in both generated runners. Defines `run_cell` and the
/// stale-imported-module scanner.
pub const RUNNER_CELL_SOURCE: &str = r#"
GLOBALS = {"__name__": "__main__", "__builtins__": __builtins__}


def _clip(text):
    return (text, False) if len(text) <= _CAPTURE_LIMIT else (text[:_CAPTURE_LIMIT], True)


_MODULE_RECORDS = {}
_STDLIB_PREFIX = os.path.dirname(os.__file__) + os.sep
_INSTALLED_MARKERS = (os.sep + "site-packages" + os.sep, os.sep + "dist-packages" + os.sep)


def _edited_modules(report):
    """Record the source mtime and import spec of every imported project module; with
    *report*, name those whose file changed while the same import stayed loaded (a reload or
    re-import installs a new spec, so it is not named). Each change is named once."""
    edited = []
    for name, module in list(sys.modules.items()):
        try:
            fields = object.__getattribute__(module, "__dict__")
            path, spec = fields.get("__file__"), fields.get("__spec__")
            if (not isinstance(name, str) or not isinstance(path, str) or not path.endswith(".py")
                    or path.startswith(_STDLIB_PREFIX) or any(marker in path for marker in _INSTALLED_MARKERS)):
                continue
            mtime = os.stat(path).st_mtime_ns
        except Exception:
            continue
        seen = _MODULE_RECORDS.get(name)
        if report and seen is not None and seen[0] != mtime and seen[1] is spec:
            edited.append(name)
        if report or seen is None or seen[1] is not spec:
            _MODULE_RECORDS[name] = (mtime, spec)
    return sorted(edited)


def _scan_edited_modules(report):
    try:
        return _edited_modules(report)
    except Exception:
        return []


def run_cell(request, execution_count):
    """Exec one cell; returns (response payload, FULL stdout text)."""
    out, err = io.StringIO(), io.StringIO()
    status, trace = "ok", ""
    stale_modules = _scan_edited_modules(True)
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            exec(compile(request["code"], "<cell>", "exec"), GLOBALS)
    except SystemExit as exc:
        status, trace = "exit", "SystemExit: " + repr(exc.code)
    except BaseException:
        status, trace = "error", traceback.format_exc()
    _scan_edited_modules(False)
    stdout_text, stdout_clipped = _clip(out.getvalue())
    stderr_text, stderr_clipped = _clip(err.getvalue())
    return {
        "stale_modules": stale_modules,
        "id": request.get("id", ""),
        "status": status,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "stdout_clipped": stdout_clipped,
        "stderr_clipped": stderr_clipped,
        "traceback": trace,
        "execution_count": execution_count,
    }, out.getvalue()
"#;

const LOCAL_RUNNER_TEMPLATE: &str = r#""""Auto-generated Hermes session-kernel runner. One exec cell per request."""
import contextlib
import io
import json
import os
import sys
import threading
import traceback

_SENTINEL = os.environ["HERMES_KERNEL_SENTINEL"]
_CAPTURE_LIMIT = __CAPTURE_LIMIT__
_SPILL_DIR = os.environ.get("HERMES_KERNEL_SPILL_DIR", "")
_SPILL_CAP = __SPILL_CAP__
_PARENT_PROCESS_PID = os.environ.pop("HERMES_KERNEL_PARENT_PID", "")
__WATCHDOG__
_real_stdout = sys.stdout
__CELL_SOURCE__

def _spill(text, spill_name):
    """Best-effort: write the FULL clipped stdout owner-only, return its path or ""."""
    if not _SPILL_DIR:
        return ""
    try:
        spill_path = os.path.join(_SPILL_DIR, spill_name)
        fd = os.open(spill_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL
                     | getattr(os, "O_NOFOLLOW", 0), 0o600)
        try:
            handle = os.fdopen(fd, "w", encoding="utf-8", errors="replace")
        except Exception:
            os.close(fd)
            raise
        with handle:
            handle.write(text[:_SPILL_CAP])
            if len(text) > _SPILL_CAP:
                handle.write("\n\n[... spill capped ...]")
        return spill_path
    except Exception:
        return ""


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
        payload, full_stdout = run_cell(request, execution_count)
        payload["stdout_spill_path"] = (
            _spill(full_stdout, "cell_%06d_stdout.txt" % execution_count)
            if payload["stdout_clipped"] else ""
        )
        _reply(payload)
        if payload["status"] == "exit":
            break


if __name__ == "__main__":
    main()
"#;

const REMOTE_RUNNER_TEMPLATE: &str = r#""""Auto-generated Hermes REMOTE session-kernel runner (file cell protocol)."""
import contextlib
import io
import json
import os
import sys
import time
import traceback

KDIR = os.environ["HERMES_KERNEL_DIR"]
CELLS = os.path.join(KDIR, "cells")
_CAPTURE_LIMIT = __CAPTURE_LIMIT__
IDLE_EXIT_SECONDS = __IDLE_EXIT__
__CELL_SOURCE__

def main():
    execution_count = 0
    last_activity = time.time()
    while True:
        pending = sorted(
            f for f in os.listdir(CELLS)
            if f.startswith("cell_req_") and f.endswith(".json")
        )
        if not pending:
            if time.time() - last_activity > IDLE_EXIT_SECONDS:
                return
            time.sleep(0.2)
            continue
        for name in pending:
            req_path = os.path.join(CELLS, name)
            try:
                with open(req_path, "r", encoding="utf-8") as f:
                    request = json.load(f)
            except Exception:
                continue
            os.remove(req_path)
            last_activity = time.time()
            execution_count += 1
            payload, _ = run_cell(request, execution_count)
            res_name = name.replace("cell_req_", "cell_res_")
            tmp = os.path.join(CELLS, res_name + ".tmp")
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                json.dump(payload, f, ensure_ascii=False)
            os.replace(tmp, os.path.join(CELLS, res_name))
            if payload["status"] == "exit":
                return


if __name__ == "__main__":
    main()
"#;

/// Local persistent session-kernel runner source (`tools/code_kernel.py: KERNEL_RUNNER_SOURCE`).
pub fn kernel_runner_source() -> String {
    LOCAL_RUNNER_TEMPLATE
        .replace(
            "__CAPTURE_LIMIT__",
            &crate::code::RUNNER_CAPTURE_LIMIT.to_string(),
        )
        .replace(
            "__SPILL_CAP__",
            &crate::code::RUNNER_SPILL_CHARS.to_string(),
        )
        .replace("__WATCHDOG__", crate::code::process::WATCHDOG_PYTHON_SOURCE)
        .replace("__CELL_SOURCE__", RUNNER_CELL_SOURCE)
}

/// Remote detached file-cell runner source (`tools/code_kernel_remote.py`).
pub fn remote_kernel_runner_source(capture_limit: usize, idle_exit: u64) -> String {
    REMOTE_RUNNER_TEMPLATE
        .replace("__CAPTURE_LIMIT__", &capture_limit.to_string())
        .replace("__IDLE_EXIT__", &idle_exit.to_string())
        .replace("__CELL_SOURCE__", RUNNER_CELL_SOURCE)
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
        assert!(source.contains("HERMES_RPC_SOCKET"));
    }

    #[test]
    fn generated_file_transport_module_uses_atomic_owner_only_files() {
        let source = generate_hermes_tools_module_with_transport(
            &tools(&["read_file", "patch"]),
            RpcTransport::File,
        );
        assert!(source.contains("HERMES_RPC_DIR"));
        assert!(source.contains("_seq_lock = threading.Lock()"));
        assert!(source.contains("os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)"));
        assert!(source.contains("os.rename(tmp, req_file)"));
        assert!(source.contains("RPC timeout: no response"));
        assert!(source.contains("def read_file("));
        assert!(source.contains("def patch("));
        assert!(!source.contains("socket"));
        assert!(!source.contains("def terminal("));
        assert!(source.contains(r#""mode": mode"#));
    }

    #[test]
    fn local_runner_contains_stale_scan_spill_and_watchdog() {
        let source = kernel_runner_source();
        assert!(source.contains("stale_modules"));
        assert!(source.contains("_MODULE_RECORDS"));
        assert!(source.contains("cell_%06d_stdout.txt"));
        assert!(source.contains("O_NOFOLLOW"));
        assert!(source.contains("_PARENT_PROCESS_PID"));
        assert!(source.contains("_start_parent_process_watchdog()"));
        assert!(source.contains("hermes-parent-watchdog"));
    }

    #[test]
    fn remote_runner_uses_file_cell_protocol_and_shared_cell_source() {
        let source = remote_kernel_runner_source(crate::code::MAX_STDOUT_BYTES, 1800);
        assert!(source.contains("HERMES_KERNEL_DIR"));
        assert!(source.contains("IDLE_EXIT_SECONDS = 1800"));
        assert!(source.contains("cell_req_"));
        assert!(source.contains("cell_res_"));
        assert!(source.contains("os.replace(tmp"));
        assert!(source.contains("stale_modules"));
        assert!(!source.contains("os._exit(0)"));
    }

    #[test]
    fn generated_python_sources_parse_when_python_is_available() {
        let Some(python) = ["python3", "python"].into_iter().find(|name| {
            std::process::Command::new(name)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        }) else {
            return;
        };
        let sources = [
            generate_hermes_tools_module(&tools(&["read_file", "terminal"])),
            generate_hermes_tools_module_with_transport(&tools(&["read_file"]), RpcTransport::File),
            kernel_runner_source(),
            remote_kernel_runner_source(crate::code::MAX_STDOUT_BYTES, 1800),
        ];
        for source in sources {
            let mut child = std::process::Command::new(python)
                .args(["-c", "import ast,sys; ast.parse(sys.stdin.read())"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(source.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
