//! The `execute_code` model tool: programmatic Python execution with Hermes tool RPC.
//!
//! Mirrors the model-facing and host-side subset of upstream `tools/code_execution_tool.py`
//! and the local session kernel in `tools/code_kernel.py`:
//!
//! * schema listing only the enabled sandbox tools and the configured cwd sentence;
//! * Python cells run in a persistent local session kernel via `hermes-exec`'s
//!   [`hermes_exec::LocalPythonBackend`] (with the [`hermes_exec::CodeExecutionBackend`] seam);
//! * byte-capped head/tail stdout with upstream truncation metadata and a redacted spill file
//!   under the profile's `cache/exec`, ANSI stripping and `redact_code_output`;
//! * the tool result envelope (`status`, `output`, `exit_code`, `tool_calls_made`,
//!   `duration_seconds`, `kernel`, tool errors, timeout/error messages and failure hints);
//! * the one-shot whole-script approval request metadata used by the dispatcher.
//!
//! Bounded gaps are recorded in the parity ledger: remote Docker/SSH/Modal/Daytona/Vercel
//! backends and the file-RPC transport, the gateway-lifecycle AST guard, stale-module warnings,
//! interrupted-cell signalling and cell-side spill beyond the runner capture cap.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hermes_config::code_execution::{CodeExecutionConfig, ExecutionMode};
use hermes_exec::{
    CellOutcome, CellStatus, CodeExecutionBackend, CodeRequest, LocalPythonBackend,
    MAX_STDOUT_BYTES, SANDBOX_ALLOWED_TOOLS, ToolBridge,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::profile_config;
use crate::redact::redact_code_output;

pub const TOOL: &str = "execute_code";
const MAX_SPILLED_STDOUT_BYTES: usize = 5_000_000;

const _TOOL_DOC_LINES: &[(&str, &str)] = &[
    (
        "web_search",
        "  web_search(query: str, limit: int = 5)\n    Returns {\"data\": {\"web\": [{\"url\", \"title\", \"description\"}, ...]}}",
    ),
    (
        "web_extract",
        "  web_extract(urls: list[str], char_limit: int = None)\n    Returns {\"results\": [{\"url\", \"title\", \"content\", \"error\"}, ...]} where content is markdown.\n    No LLM summarization. Pages over char_limit (default 15000) are head+tail truncated; full text stored on disk (path in the content footer).",
    ),
    (
        "read_file",
        "  read_file(path: str, offset: int = 1, limit: int = 2000)\n    Lines are 1-indexed. Returns {\"content\", \"text\" (no line numbers), \"total_lines\"}",
    ),
    (
        "write_file",
        "  write_file(path: str, content: str)\n    Always overwrites the entire file; an existing file must be read_file'd first or the write is refused.",
    ),
    (
        "search_files",
        "  search_files(pattern: str, target=\"content\", path=\".\", file_glob=None, limit=50, order=\"discovery\")\n    target=\"content\" returns {\"matches\": [{\"path\", \"line\", \"content\"}]}; target=\"files\" returns {\"files\": [path]}",
    ),
    (
        "patch",
        "  patch(path: str, old_string: str, new_string: str, replace_all: bool = False)",
    ),
    (
        "terminal",
        "  terminal(command: str, timeout=None, workdir=None)\n    Foreground only (no background/pty). Returns {\"output\": \"...\", \"exit_code\": N}",
    ),
];

/// Upstream `build_execute_code_schema`: list only the enabled sandbox tools, with the cwd
/// sentence selected by `code_execution.mode`.
pub fn build_execute_code_schema(
    enabled_sandbox_tools: Option<&BTreeSet<String>>,
    mode: ExecutionMode,
) -> Value {
    let all: BTreeSet<String> = SANDBOX_ALLOWED_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let enabled = enabled_sandbox_tools.unwrap_or(&all);
    let tool_lines: Vec<&str> = _TOOL_DOC_LINES
        .iter()
        .filter(|(name, _)| enabled.contains(*name))
        .map(|(_, doc)| *doc)
        .collect();
    let cwd_note = match mode {
        ExecutionMode::Strict => {
            "Scripts run in their own temp dir, not the session's CWD — pass absolute paths for any file that lives outside the session's working directory, or use terminal()/read_file() to reach it."
        }
        ExecutionMode::Project => {
            "Scripts run in the session's working directory. Interpreter: the project's activated venv/conda python when one is active (VIRTUAL_ENV/CONDA_PREFIX — matches terminal()); otherwise Python 3 from PATH (check `import x` before relying on project packages)."
        }
    };
    let description = format!(
        "Run Python that calls Hermes tools programmatically. Use when you need 3+ tool calls with logic between them: filtering/reducing large outputs before they enter context, branching, or loops (N pages/files, retry on failure). Use normal tool calls for single calls, results you must reason over in full, or anything needing user interaction.\n\nCalls run in a persistent session kernel: variables, imports, and loaded data survive across execute_code calls, so build on earlier work instead of re-loading it. A timed-out or interrupted call loses that state.\n\nAvailable via `from hermes_tools import ...` (each returns a dict):\n\n{}\n\nLimits: 5-minute timeout, max 50 tool calls per call. Stdout over 50KB shows head/tail inline; the FULL text is auto-saved to a file whose path rides in the result.\n\n{}\n\nHelpers require imports: `from hermes_tools import json_parse, shell_quote, retry`. json_parse(text) — tolerant json.loads for terminal() output; shell_quote(s) — shlex.quote for dynamic shell args; retry(fn, max_attempts=3, delay=2) — exponential backoff.",
        tool_lines.join("\n"),
        cwd_note
    );
    json!({
        "name": TOOL,
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Python code to execute; print your final result to stdout."
                },
                "reset": {
                    "type": "boolean",
                    "description": "Discard the kernel's persistent state and start fresh before running this code."
                }
            },
            "required": ["code"]
        }
    })
}

struct Request {
    code: String,
    reset: bool,
}

fn tool_error(message: &str) -> String {
    json!({"error": message}).to_string()
}

fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn validate(arguments: &Value) -> Result<Request, String> {
    let empty = Map::new();
    let args = arguments.as_object().unwrap_or(&empty);
    if !args.contains_key("code") && args.contains_key("command") {
        return Err(tool_error(
            "execute_code received a 'command' parameter, but it requires Python source in 'code'. Use terminal(command=...) for shell commands; for Python, retry as execute_code(code=...).",
        ));
    }
    let code = match args.get("code") {
        None => String::new(),
        Some(Value::String(code)) => code.clone(),
        Some(Value::Null) => String::new(),
        Some(other) => {
            return Err(tool_error(&format!(
                "execute_code received a {} in 'code', but it requires Python source as a string. Retry as execute_code(code=\"...\").",
                python_type_name(other)
            )));
        }
    };
    if code.trim().is_empty() {
        return Err(tool_error(
            "No code provided. execute_code requires a non-empty 'code' parameter containing Python source. To run shell commands, use terminal(command=...) instead.",
        ));
    }
    let reset = args.get("reset").and_then(Value::as_bool).unwrap_or(false);
    Ok(Request { code, reset })
}

struct NoopBridge;

#[async_trait]
impl ToolBridge for NoopBridge {
    async fn dispatch(&self, tool: &str, _args: Value) -> String {
        tool_error(&format!(
            "Tool '{tool}' is not available in this execution context."
        ))
    }
}

/// The model-facing tool instance.
pub struct ExecuteCode {
    pub profile: PathBuf,
    pub cwd: PathBuf,
    backend: std::sync::Arc<dyn CodeExecutionBackend>,
    owner_lock: Mutex<String>,
    sandbox_tools: BTreeSet<String>,
}

impl ExecuteCode {
    pub fn new(profile: PathBuf, cwd: PathBuf) -> Self {
        let backend = LocalPythonBackend::new(cwd.clone());
        Self::with_backend(profile, cwd, std::sync::Arc::new(backend))
    }

    /// Build with an explicit backend (tests use a fake backend or a pinned interpreter).
    pub fn with_backend(
        profile: PathBuf,
        cwd: PathBuf,
        backend: std::sync::Arc<dyn CodeExecutionBackend>,
    ) -> Self {
        Self {
            profile,
            cwd,
            backend,
            owner_lock: Mutex::new(String::new()),
            sandbox_tools: BTreeSet::new(),
        }
    }

    /// Intersect the session's enabled tools with upstream's `SANDBOX_ALLOWED_TOOLS`.
    pub fn set_enabled_tools(&mut self, names: impl IntoIterator<Item = String>) {
        self.sandbox_tools = names
            .into_iter()
            .filter(|name| SANDBOX_ALLOWED_TOOLS.contains(&name.as_str()))
            .collect();
    }

    pub fn enabled_sandbox_tools(&self) -> &BTreeSet<String> {
        &self.sandbox_tools
    }

    pub fn scope_owner(&self, owner: &str) {
        if let Ok(mut current) = self.owner_lock.lock() {
            *current = owner.to_owned();
        }
    }

    fn owner(&self) -> String {
        self.owner_lock
            .lock()
            .map(|owner| owner.clone())
            .unwrap_or_default()
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn reset_owner(&self, owner: &str) {
        self.backend.reset_owner(owner);
    }

    pub fn shutdown(&self) {
        self.backend.shutdown();
    }

    fn config(&self) -> CodeExecutionConfig {
        profile_config::read_config(&self.profile)
            .ok()
            .and_then(|source| CodeExecutionConfig::parse(&source).ok())
            .unwrap_or_default()
    }

    pub fn definition(&self) -> Value {
        build_execute_code_schema(Some(&self.sandbox_tools), self.config().mode)
    }

    /// Whether a call would run code (and therefore needs the one-shot whole-script approval
    /// and an external-effect checkpoint). Invalid arguments return an ordinary tool error
    /// before any approval.
    pub fn requests_effect(arguments: &Value) -> bool {
        validate(arguments).is_ok()
    }

    /// The approval description and grant identity for the dispatcher (`pattern_key:
    /// execute_code`, one-shot script approval).
    pub fn approval_request(arguments: &Value) -> Option<(String, String)> {
        let request = validate(arguments).ok()?;
        let preview: String = request.code.chars().take(4000).collect();
        let suffix = if request.code.chars().count() > 4000 {
            "\n... [code preview truncated]"
        } else {
            ""
        };
        let shown = redact_code_output(&preview);
        let description = format!(
            "execute_code script execution. The script can spawn subprocesses or mutate files without passing through terminal command approval; approval is one-shot for this run.\n\n**Code:**\n```python\n{shown}{suffix}\n```"
        );
        Some((description, "execute_code".to_owned()))
    }

    pub async fn invoke(&self, arguments: &Value, bridge: Option<&dyn ToolBridge>) -> String {
        let request = match validate(arguments) {
            Ok(request) => request,
            Err(error) => return error,
        };
        let config = self.config();
        let owner = self.owner();
        let owner = if owner.is_empty() { "default" } else { &owner };
        let noop = NoopBridge;
        let bridge = bridge.unwrap_or(&noop);
        let code_request = CodeRequest {
            owner,
            code: &request.code,
            mode: config.mode,
            sandbox_tools: &self.sandbox_tools,
            timeout: config.timeout,
            max_tool_calls: config.max_tool_calls,
            max_session_kernels: config.max_session_kernels,
            kernel_idle_timeout: config.kernel_idle_timeout,
            reset: request.reset,
            bridge,
        };
        let started = Instant::now();
        match self.backend.execute(code_request).await {
            Ok(outcome) => self.format_outcome(outcome, config.timeout, started.elapsed()),
            Err(error) => {
                let body = json!({
                    "status": "error",
                    "error": sanitize(&error),
                    "tool_calls_made": 0,
                    "duration_seconds": round2(started.elapsed()),
                });
                body.to_string()
            }
        }
    }

    fn format_outcome(&self, outcome: CellOutcome, timeout: u64, duration: Duration) -> String {
        let clean_stdout = sanitize(&outcome.stdout);
        let clean_stderr = sanitize(&outcome.stderr);
        let clean_trace = sanitize(&outcome.traceback);
        let capped = cap_stdout(&self.profile, &clean_stdout);

        let (status, output, exit_code, error, hint) = match outcome.status {
            CellStatus::Success => {
                let output = if clean_stderr.is_empty() {
                    capped.text.clone()
                } else {
                    format!("{}\n--- stderr ---\n{}", capped.text, clean_stderr)
                };
                ("success", output, 0, None, None)
            }
            CellStatus::Error => {
                let error = if clean_trace.is_empty() {
                    "Cell raised an exception.".to_owned()
                } else {
                    clean_trace.clone()
                };
                let output = if clean_stderr.is_empty() && clean_trace.is_empty() {
                    capped.text.clone()
                } else {
                    format!(
                        "{}\n--- stderr ---\n{}{}",
                        capped.text, clean_stderr, clean_trace
                    )
                };
                let hint = sandbox_failure_hint(&clean_trace, &self.sandbox_tools);
                ("error", output, 1, Some(error), hint)
            }
            CellStatus::Timeout => {
                let message = format!(
                    "Cell timed out after {timeout}s; the session kernel was killed and its state was lost. The next execute_code call starts a fresh kernel."
                );
                let output = if capped.text.is_empty() {
                    format!("⏰ {message}")
                } else {
                    format!("{}\n\n⏰ {message}", capped.text)
                };
                ("timeout", output, -1, Some(message), None)
            }
            CellStatus::KernelDied => {
                let error = outcome.error.clone().unwrap_or_else(|| {
                    "The session kernel died while running the cell.".to_owned()
                });
                ("error", capped.text.clone(), -1, Some(error), None)
            }
        };

        let mut kernel = json!({
            "mode": outcome.kernel.mode,
            "reused": outcome.kernel.reused,
            "execution_count": outcome.kernel.execution_count,
            "state_reset": outcome.kernel.state_reset,
        });
        if outcome.kernel.ended {
            kernel["ended"] = json!(true);
        }
        let mut body = json!({
            "status": status,
            "output": output,
            "exit_code": exit_code,
            "tool_calls_made": outcome.tool_calls_made,
            "duration_seconds": round2(duration),
            "kernel": kernel,
        });
        for (key, value) in capped.metadata {
            body[key] = value;
        }
        if let Some(error) = error {
            body["error"] = json!(error);
        }
        if let Some(warning) = capped.warning {
            body["warning"] = json!(warning);
        }
        if let Some(hint) = hint {
            body["hint"] = json!(hint);
        }
        if !outcome.tool_errors.is_empty() {
            let errors: Vec<Value> = outcome
                .tool_errors
                .iter()
                .map(|error| json!({"tool": error.tool, "error": error.error}))
                .collect();
            body["tool_errors"] = Value::Array(errors);
        }
        body.to_string()
    }
}

fn sanitize(text: &str) -> String {
    redact_code_output(&hermes_exec::strip_ansi(text))
}

fn round2(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100.0).round() / 100.0
}

fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

struct CappedStdout {
    text: String,
    metadata: Map<String, Value>,
    warning: Option<String>,
}

fn cap_stdout(profile: &Path, stdout_text: &str) -> CappedStdout {
    let bytes = stdout_text.as_bytes();
    let total = bytes.len();
    let captured = total.min(MAX_STDOUT_BYTES);
    let mut metadata = Map::new();
    metadata.insert("stdout_truncated".into(), json!(total > captured));
    metadata.insert("stdout_bytes_captured".into(), json!(captured));
    metadata.insert("stdout_bytes_total".into(), json!(total));
    metadata.insert("stdout_bytes_omitted".into(), json!(total - captured));
    if total <= MAX_STDOUT_BYTES {
        return CappedStdout {
            text: stdout_text.to_owned(),
            metadata,
            warning: None,
        };
    }
    let head = MAX_STDOUT_BYTES * 4 / 10;
    let tail = MAX_STDOUT_BYTES - head;
    let omitted = total - captured;
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&bytes[..head]));
    text.push_str(&format!(
        "\n\n... [OUTPUT TRUNCATED - {} bytes omitted out of {} total] ...\n\n",
        thousands(omitted),
        thousands(total)
    ));
    text.push_str(&String::from_utf8_lossy(&bytes[total - tail..]));
    let mut warning = Some(
        "execute_code stdout was truncated; the script did run, but only the captured head/tail output is included. Re-run only with narrower output if the omitted data is required.".to_owned(),
    );
    if let Some(path) = spill_full_stdout(profile, stdout_text) {
        metadata.insert("stdout_spill_path".into(), json!(path));
        warning = Some(format!(
            "execute_code stdout was truncated (head/tail shown); the script did run. FULL output saved to {path} — page it with read_file(path=\"{path}\", offset=...) instead of re-running."
        ));
    }
    CappedStdout {
        text,
        metadata,
        warning,
    }
}

fn spill_full_stdout(profile: &Path, stdout_text: &str) -> Option<String> {
    let capped = if stdout_text.chars().count() > MAX_SPILLED_STDOUT_BYTES {
        let prefix: String = stdout_text.chars().take(MAX_SPILLED_STDOUT_BYTES).collect();
        format!("{prefix}\n\n[... spill capped at 5,000,000 bytes ...]")
    } else {
        stdout_text.to_owned()
    };
    let digest = Sha256::digest(capped.as_bytes());
    let digest: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = profile.join("cache").join("exec");
    std::fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("stdout-{digest}.txt"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).ok()?;
    file.write_all(capped.as_bytes()).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Some(path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// Failure hints (upstream `_FAILURE_HINT_RULES` / `_sandbox_failure_hint`)
// ---------------------------------------------------------------------------

static IMPORT_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"cannot import name '(\w+)' from 'hermes_tools'").expect("hint regex")
});
static NAME_ERROR_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"NameError: name '(json_parse|shell_quote|retry)' is not defined")
        .expect("hint regex")
});
static MODULE_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"ModuleNotFoundError: No module named '([\w.]+)'").expect("hint regex")
});
static DICT_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"TypeError: string indices must be integers|AttributeError: 'str' object has no attribute 'get'",
    )
    .expect("hint regex")
});

fn missing_tools_hint(missing: &str, enabled: &BTreeSet<String>) -> String {
    if matches!(missing, "json_parse" | "shell_quote" | "retry") {
        return format!(
            "Import helpers with `from hermes_tools import {missing}`. If that import failed, the generated module may be stale or another hermes_tools may be first on sys.path. Check hermes_tools.__file__ and retry with reset=true."
        );
    }
    let available: Vec<&str> = SANDBOX_ALLOWED_TOOLS
        .iter()
        .filter(|name| enabled.contains(**name))
        .copied()
        .collect();
    let available_text = if available.is_empty() {
        "none".to_owned()
    } else {
        available.join(", ")
    };
    format!(
        "'{missing}' is not available inside the execute_code sandbox. Importable tools here: {available_text}. For anything else, use the normal tool call instead of execute_code."
    )
}

/// Map a known sandbox script failure to one recovery hint (bounded scan, first match wins).
pub fn sandbox_failure_hint(stderr_text: &str, enabled: &BTreeSet<String>) -> Option<String> {
    if stderr_text.is_empty() {
        return None;
    }
    let window: String = stderr_text.chars().take(4000).collect();
    if let Some(captures) = IMPORT_HINT.captures(&window) {
        return Some(missing_tools_hint(&captures[1], enabled));
    }
    if let Some(captures) = NAME_ERROR_HINT.captures(&window) {
        return Some(format!(
            "Import {} before calling it: from hermes_tools import {}",
            &captures[1], &captures[1]
        ));
    }
    if let Some(captures) = MODULE_HINT.captures(&window) {
        return Some(format!(
            "'{}' is not installed in the sandbox interpreter. Use Python stdlib inside execute_code, or run the code via terminal() with the project venv's python instead.",
            &captures[1]
        ));
    }
    if DICT_HINT.is_match(&window) {
        return Some(
            "Tool functions in the sandbox return DICTS (already parsed) — do not json.loads() them or index them like strings. Example: read_file(path)['content'].".to_owned(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_exec::{KernelMetadata, ToolError};

    type SeenRequest = (String, String, bool, u64, usize);

    struct FakeBackend {
        result: Mutex<Option<Result<CellOutcome, String>>>,
        seen: Mutex<Vec<SeenRequest>>,
    }

    impl FakeBackend {
        fn returning(outcome: CellOutcome) -> Self {
            Self {
                result: Mutex::new(Some(Ok(outcome))),
                seen: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl CodeExecutionBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn execute(&self, request: CodeRequest<'_>) -> Result<CellOutcome, String> {
            self.seen.lock().unwrap().push((
                request.owner.to_owned(),
                request.code.to_owned(),
                request.reset,
                request.timeout,
                request.max_tool_calls,
            ));
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err("no result".into()))
        }

        fn reset_owner(&self, _owner: &str) {}

        fn shutdown(&self) {}
    }

    fn outcome(status: CellStatus, stdout: &str) -> CellOutcome {
        CellOutcome {
            status,
            stdout: stdout.to_owned(),
            stderr: String::new(),
            traceback: String::new(),
            error: None,
            exit_code: 0,
            tool_calls_made: 0,
            tool_errors: Vec::new(),
            kernel: KernelMetadata {
                mode: "session",
                reused: false,
                execution_count: 1,
                state_reset: false,
                ended: false,
            },
        }
    }

    fn fixture_with(
        backend: std::sync::Arc<dyn CodeExecutionBackend>,
    ) -> (tempfile::TempDir, ExecuteCode) {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let mut tool = ExecuteCode::with_backend(profile, temporary.path().join("ws"), backend);
        tool.set_enabled_tools([
            "read_file".to_owned(),
            "terminal".to_owned(),
            "other".to_owned(),
        ]);
        (temporary, tool)
    }

    #[test]
    fn schema_matches_upstream_shape_and_filters_enabled_tools() {
        let backend = FakeBackend::returning(outcome(CellStatus::Success, ""));
        let (_tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        let schema = tool.definition();
        assert_eq!(schema["name"], "execute_code");
        assert_eq!(schema["parameters"]["required"], json!(["code"]));
        let properties = schema["parameters"]["properties"].as_object().unwrap();
        assert_eq!(properties["code"]["type"], "string");
        assert_eq!(properties["reset"]["type"], "boolean");
        let description = schema["description"].as_str().unwrap();
        assert!(description.contains("  read_file("));
        assert!(description.contains("  terminal("));
        assert!(!description.contains("  write_file("));
        assert!(description.contains("session's working directory"));
        assert!(description.contains("5-minute timeout"));
        assert_eq!(tool.enabled_sandbox_tools().len(), 2);

        let strict = build_execute_code_schema(None, ExecutionMode::Strict);
        assert!(
            strict["description"]
                .as_str()
                .unwrap()
                .contains("own temp dir")
        );
        assert!(
            strict["description"]
                .as_str()
                .unwrap()
                .contains("write_file(")
        );
    }

    #[test]
    fn redirects_misdirected_and_invalid_arguments_before_approval() {
        assert!(ExecuteCode::approval_request(&json!({"command": "echo hi"})).is_none());
        assert!(!ExecuteCode::requests_effect(
            &json!({"command": "echo hi"})
        ));
        assert!(!ExecuteCode::requests_effect(&json!({"code": 42})));
        assert!(!ExecuteCode::requests_effect(&json!({"code": "   "})));
        assert!(ExecuteCode::requests_effect(&json!({"code": "print(1)"})));
        let (description, rule) =
            ExecuteCode::approval_request(&json!({"code": "print('hi')"})).unwrap();
        assert_eq!(rule, "execute_code");
        assert!(description.contains("execute_code script execution"));
        assert!(description.contains("print('hi')"));
    }

    #[tokio::test]
    async fn invalid_arguments_return_tool_errors_without_calling_backend() {
        let backend = FakeBackend::returning(outcome(CellStatus::Success, ""));
        let (_tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        let command = tool.invoke(&json!({"command": "ls"}), None).await;
        assert!(command.contains("Use terminal(command=...)"), "{command}");
        let wrong = tool.invoke(&json!({"code": 5}), None).await;
        assert!(wrong.contains("received a int in 'code'"), "{wrong}");
        let empty = tool.invoke(&json!({"code": "  "}), None).await;
        assert!(empty.contains("No code provided"), "{empty}");
    }

    #[tokio::test]
    async fn fake_backend_result_is_capped_redacted_and_annotated() {
        let long = format!(
            "DB_PASSWORD=supersecretvalue\n{}\nghp_{}",
            "x".repeat(60_000),
            "0123456789abcdef"
        );
        let backend = FakeBackend::returning(outcome(CellStatus::Success, &long));
        let (tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        tool.scope_owner("owner-1");
        let raw = tool
            .invoke(&json!({"code": "print('hi')", "reset": true}), None)
            .await;
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["status"], "success");
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["stdout_truncated"], true);
        let total = result["stdout_bytes_total"].as_u64().unwrap();
        assert!(total > MAX_STDOUT_BYTES as u64, "{result}");
        assert_eq!(result["stdout_bytes_captured"], MAX_STDOUT_BYTES as u64);
        assert_eq!(
            result["stdout_bytes_omitted"],
            total - MAX_STDOUT_BYTES as u64
        );
        assert_eq!(result["kernel"]["mode"], "session");
        assert_eq!(result["kernel"]["execution_count"], 1);
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("OUTPUT TRUNCATED"), "{output}");
        assert!(!output.contains("supersecretvalue"), "{output}");
        assert!(!output.contains("0123456789abcdef"), "{output}");
        let spill = result["stdout_spill_path"].as_str().unwrap();
        assert!(Path::new(spill).exists(), "{spill}");
        let expected_dir = std::fs::canonicalize(tmp.path().join("profile/cache/exec")).unwrap();
        let actual = std::fs::canonicalize(spill).unwrap();
        assert!(
            actual.starts_with(&expected_dir),
            "{spill} not under {}",
            expected_dir.display()
        );
        let spilled = std::fs::read_to_string(spill).unwrap();
        assert!(!spilled.contains("supersecretvalue"));
        assert!(spilled.contains("DB_PASSWORD="));
        assert!(
            result["warning"]
                .as_str()
                .unwrap()
                .contains("FULL output saved")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(spill).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn fake_backend_error_timeout_and_tool_errors_shape() {
        let mut error = outcome(CellStatus::Error, "before\n");
        error.stderr = "warn\n".into();
        error.traceback = "Traceback\nRuntimeError: boom\n".into();
        let backend = FakeBackend::returning(error);
        let (_tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        let result: Value = serde_json::from_str(
            &tool
                .invoke(&json!({"code": "raise RuntimeError"}), None)
                .await,
        )
        .unwrap();
        assert_eq!(result["status"], "error");
        assert_eq!(result["exit_code"], 1);
        assert_eq!(result["error"], "Traceback\nRuntimeError: boom\n");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("--- stderr ---")
        );
        assert!(result["output"].as_str().unwrap().contains("RuntimeError"));

        // Timeout envelope includes the notice in output and error.
        let backend = FakeBackend::returning(outcome(CellStatus::Timeout, "partial"));
        let (_tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"code": "time.sleep(9)"}), None).await)
                .unwrap();
        assert_eq!(result["status"], "timeout");
        assert_eq!(result["exit_code"], -1);
        let message = result["error"].as_str().unwrap();
        assert!(message.contains("timed out after 300s"));
        assert!(message.contains("state was lost"));
        assert!(result["output"].as_str().unwrap().contains("⏰"));

        // Tool errors ride along, capped to five entries.
        let mut with_errors = outcome(CellStatus::Success, "ok");
        with_errors.tool_calls_made = 2;
        with_errors.tool_errors = vec![ToolError {
            tool: "write_file".into(),
            error: "refused".into(),
        }];
        let backend = FakeBackend::returning(with_errors);
        let (_tmp, tool) = fixture_with(std::sync::Arc::new(backend));
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"code": "x"}), None).await).unwrap();
        assert_eq!(
            result["tool_errors"],
            json!([{"tool": "write_file", "error": "refused"}])
        );
        assert_eq!(result["tool_calls_made"], 2);
    }

    #[test]
    fn failure_hints_match_upstream_classes() {
        let enabled: BTreeSet<String> = ["read_file", "terminal"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            sandbox_failure_hint("ImportError: cannot import name 'shell_quote' from 'hermes_tools'", &enabled),
            Some("Import helpers with `from hermes_tools import shell_quote`. If that import failed, the generated module may be stale or another hermes_tools may be first on sys.path. Check hermes_tools.__file__ and retry with reset=true.".to_owned())
        );
        assert_eq!(
            sandbox_failure_hint("NameError: name 'retry' is not defined", &enabled),
            Some("Import retry before calling it: from hermes_tools import retry".to_owned())
        );
        assert!(
            sandbox_failure_hint("ModuleNotFoundError: No module named 'numpy'", &enabled)
                .unwrap()
                .contains("'numpy' is not installed")
        );
        assert!(
            sandbox_failure_hint(
                "AttributeError: 'str' object has no attribute 'get'",
                &enabled
            )
            .unwrap()
            .contains("return DICTS")
        );
        assert_eq!(sandbox_failure_hint("plain failure", &enabled), None);
    }

    #[test]
    fn code_output_redaction_masks_env_dumps_but_keeps_source() {
        let opaque = "abc123randomstring";
        let env_dump = format!(
            "MY_SERVICE_TOKEN={opaque}\nexport DB_PASSWORD={opaque}9\nDB_PASSWORD=first second third\n"
        );
        let out = redact_code_output(&env_dump);
        assert!(!out.contains(opaque), "{out}");
        assert!(!out.contains("second") && !out.contains("third"), "{out}");
        assert!(out.contains("MY_SERVICE_TOKEN="), "{out}");
        assert!(out.contains("export DB_PASSWORD="), "{out}");

        let source = "MAX_TOKENS = 100\n    API_KEY = 'fixture-value'\nprint(f'API_KEY={key}')\n";
        assert_eq!(redact_code_output(source), source);
        let quotes = redact_code_output("export DB_PASSWORD='short pw'\n");
        assert_eq!(quotes, "export DB_PASSWORD='***'\n");
        let inline = redact_code_output(&format!("FOO=bar MY_SERVICE_TOKEN={opaque}\n"));
        assert!(!inline.contains(opaque), "{inline}");
        assert!(inline.starts_with("FOO=bar MY_SERVICE_TOKEN="), "{inline}");
    }
}
