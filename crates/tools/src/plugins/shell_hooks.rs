//! Shell-script hooks bridge and shared parser/runtime for `hooks:` config.
//!
//! Ports the runtime half of upstream `agent/shell_hooks.py` plus the parsing/execution helpers
//! shared with `hermes hooks` (`crates/cli/src/hooks_cmd.rs`): `hooks:` config parsing with
//! malformed-entry warnings, per-`(event, command)` allowlist consent (or
//! `HERMES_ACCEPT_HOOKS` / `hooks_auto_accept` opt-in), bounded subprocess execution with a JSON
//! stdin payload, timeout/process cleanup, and the Hermes wire-shape response parser (`action` /
//! `decision` dialects, exit code 2 blocks, `fail_closed` for `pre_tool_call`). Observer hooks fail
//! open; a blocked `pre_tool_call` or `pre_llm_call` directive is returned to the native turn loop.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::document as doc;
use hermes_config::profile_config;
use hermes_runtime::TurnHooks;
use serde_json::{Value, json};

/// Upstream `hermes_cli.plugins.VALID_HOOKS`.
pub const VALID_HOOKS: [&str; 50] = [
    "agent_loop_stopped",
    "api_request_error",
    "gateway_platform_event",
    "kanban_task_blocked",
    "kanban_task_claimed",
    "kanban_task_completed",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_interim_message",
    "on_kanban_dispatch_tick",
    "on_kanban_task_updated",
    "on_kanban_worker_exited",
    "on_kanban_worker_spawned",
    "on_kanban_worker_stale_claim",
    "on_room_member_activity",
    "on_session_delete",
    "on_session_end",
    "on_session_finalize",
    "on_session_open",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_session_reset",
    "on_session_start",
    "on_skill_lifecycle",
    "on_stream_delta",
    "on_stream_end",
    "on_stream_start",
    "post_api_request",
    "post_approval_response",
    "post_auxiliary_call",
    "post_compaction",
    "post_curator_run",
    "post_gateway_admission",
    "post_llm_call",
    "post_tool_call",
    "pre_api_request",
    "pre_approval_request",
    "pre_auxiliary_call",
    "pre_command",
    "pre_gateway_dispatch",
    "pre_llm_call",
    "pre_tool_call",
    "pre_transcription",
    "pre_verify",
    "subagent_start",
    "subagent_stop",
    "transform_api_error_classification",
    "transform_llm_output",
    "transform_terminal_output",
    "transform_tool_result",
];

pub const ALLOWLIST_FILENAME: &str = "shell-hooks-allowlist.json";
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const MAX_TIMEOUT_SECONDS: u64 = 300;
pub const BLOCK_EXIT_CODE: i32 = 2;
pub const DEFAULT_BLOCK_MESSAGE: &str = "Blocked by shell hook.";
pub const STDERR_MESSAGE_LIMIT: usize = 400;
pub const RESERVED_HOOK_BLOCKS: [&str; 2] = ["output_spill", "outbound"];
pub const SHELL_UNSUPPORTED_HOOKS: [&str; 1] = ["transform_api_error_classification"];
const SCRIPT_EXTENSIONS: [&str; 13] = [
    ".sh", ".bash", ".zsh", ".fish", ".py", ".pyw", ".rb", ".pl", ".lua", ".js", ".mjs", ".cjs",
    ".ts",
];

pub fn is_tool_event(event: &str) -> bool {
    matches!(event, "pre_tool_call" | "post_tool_call")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellHookSpec {
    pub event: String,
    pub command: String,
    pub matcher: Option<String>,
    pub timeout: u64,
    pub fail_closed: bool,
}

#[derive(Clone, Debug)]
pub struct ShellHookRun {
    pub returncode: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub elapsed: f64,
    pub error: Option<String>,
    /// The Hermes wire-shape directive the dispatcher would act on (upstream `_evaluate_result`).
    pub parsed: Option<Value>,
}

impl ShellHookRun {
    fn failed(error: String) -> Self {
        Self {
            returncode: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            elapsed: 0.0,
            error: Some(error),
            parsed: None,
        }
    }
}

/// Upstream `_parse_hooks`: malformed entries warn and are skipped, never fatal. Events are
/// ordered alphabetically and entries keep config order (deterministic runtime order).
pub fn parse_shell_hooks(config: &Value, mut warn: impl FnMut(String)) -> Vec<ShellHookSpec> {
    let Some(block) = doc::get_path(config, "hooks").ok().flatten() else {
        return Vec::new();
    };
    let Some(events) = block.as_object() else {
        return Vec::new();
    };
    let mut hooks = Vec::new();
    for (event, entries) in events {
        if RESERVED_HOOK_BLOCKS.contains(&event.as_str())
            || SHELL_UNSUPPORTED_HOOKS.contains(&event.as_str())
        {
            continue;
        }
        if !VALID_HOOKS.contains(&event.as_str()) {
            warn(format!("unknown hook event {event:?} in hooks: config"));
            continue;
        }
        if entries.is_null() {
            continue;
        }
        let Some(entries) = entries.as_array() else {
            warn(format!("hooks.{event} must be a list of hook definitions"));
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                warn(format!(
                    "hooks.{event}[{index}] must be a mapping with a 'command' key"
                ));
                continue;
            };
            let Some(command) = entry
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                warn(format!(
                    "hooks.{event}[{index}] is missing a non-empty 'command' field"
                ));
                continue;
            };
            let matcher = entry
                .get("matcher")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|matcher| !matcher.is_empty() && is_tool_event(event))
                .map(str::to_owned);
            let timeout = match entry.get("timeout") {
                None => DEFAULT_TIMEOUT_SECONDS,
                Some(value) => match value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|float| float as i64))
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
                {
                    Some(seconds) if seconds < 1 => DEFAULT_TIMEOUT_SECONDS,
                    Some(seconds) => (seconds as u64).min(MAX_TIMEOUT_SECONDS),
                    None => DEFAULT_TIMEOUT_SECONDS,
                },
            };
            let fail_closed = entry
                .get("fail_closed")
                .or_else(|| entry.get("failClosed"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && event == "pre_tool_call";
            hooks.push(ShellHookSpec {
                event: event.clone(),
                command: command.to_owned(),
                matcher,
                timeout,
                fail_closed,
            });
        }
    }
    hooks.sort_by(|left, right| left.event.cmp(&right.event));
    hooks
}

pub fn allowlist_path(root: &Path) -> PathBuf {
    root.join(ALLOWLIST_FILENAME)
}

/// Approved `(event, command)` records from the profile allowlist (empty on missing/broken file).
pub fn load_allowlist(root: &Path) -> Vec<Value> {
    fs::read_to_string(allowlist_path(root))
        .ok()
        .and_then(|text| {
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}').trim()).ok()
        })
        .and_then(|value| value.get("approvals").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

pub fn find_approval<'a>(approvals: &'a [Value], event: &str, command: &str) -> Option<&'a Value> {
    approvals.iter().find(|entry| {
        entry.get("event").and_then(Value::as_str) == Some(event)
            && entry.get("command").and_then(Value::as_str) == Some(command)
    })
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Upstream `HERMES_SAFE_MODE=1` suppresses all user-configured hook execution.
pub fn safe_mode_enabled() -> bool {
    env_truthy("HERMES_SAFE_MODE")
}

/// Upstream `_resolve_effective_accept`: explicit argument, process env `HERMES_ACCEPT_HOOKS`,
/// or `hooks_auto_accept` in profile config.
pub fn resolve_effective_accept(config: &Value, accept_hooks_arg: bool) -> bool {
    if accept_hooks_arg || env_truthy("HERMES_ACCEPT_HOOKS") {
        return true;
    }
    match config.get("hooks_auto_accept") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

pub fn split_command_line(line: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => current.push(other),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            escaped @ ('"' | '\\' | '$' | '`') => current.push(escaped),
                            '\n' => {}
                            other => {
                                current.push('\\');
                                current.push(other);
                            }
                        },
                        other => current.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                let next = chars.next()?;
                if next != '\n' {
                    current.push(next);
                }
            }
            ch if ch.is_whitespace() => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                started = true;
                current.push(other);
            }
        }
    }
    if started {
        tokens.push(current);
    }
    Some(tokens)
}

pub fn expand_user(text: &str) -> String {
    let home = || {
        std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok())
    };
    if text == "~" {
        return home().unwrap_or_else(|| text.to_owned());
    }
    match (text.strip_prefix("~/"), home()) {
        (Some(rest), Some(home)) => format!("{}/{rest}", home.trim_end_matches('/')),
        _ => text.to_owned(),
    }
}

/// Upstream `_command_script_path`: first token with a script extension, else the first
/// path-like token, else the first token.
pub fn command_script_path(command: &str) -> String {
    let Some(parts) = split_command_line(command) else {
        return command.to_owned();
    };
    if parts.is_empty() {
        return command.to_owned();
    }
    parts
        .iter()
        .find(|part| {
            let lower = part.to_lowercase();
            SCRIPT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
        })
        .or_else(|| {
            parts
                .iter()
                .find(|part| part.contains('/') || part.starts_with('~'))
        })
        .unwrap_or(&parts[0])
        .clone()
}

/// Upstream `script_mtime_iso`: `datetime.isoformat()` of the mtime with `Z` for UTC.
pub fn script_mtime(command: &str) -> Option<String> {
    let path = command_script_path(command);
    let modified = fs::metadata(expand_user(&path)).ok()?.modified().ok()?;
    let stamp = chrono::DateTime::<chrono::Utc>::from(modified);
    let micros = stamp.timestamp_subsec_micros();
    let base = stamp.format("%Y-%m-%dT%H:%M:%S");
    Some(if micros == 0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06}Z")
    })
}

/// Upstream `script_is_executable`: a bare script needs X_OK, an interpreter-prefixed one R_OK.
pub fn script_is_executable(command: &str) -> bool {
    let path = command_script_path(command);
    let expanded = PathBuf::from(expand_user(&path));
    if !expanded.is_file() {
        return false;
    }
    let Some(argv) = split_command_line(command) else {
        return false;
    };
    let bare = argv.first().is_some_and(|first| *first == path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&expanded)
            .map(|m| m.permissions().mode())
            .unwrap_or(0);
        if bare {
            mode & 0o111 != 0
        } else {
            mode & 0o444 != 0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = bare;
        true
    }
}

pub fn profile_name(root: &Path) -> String {
    if root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        root.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("(unknown)")
            .to_owned()
    } else {
        "(default)".to_owned()
    }
}

/// Upstream `_serialize_payload` / `_payload_fields`.
pub fn wire_payload(event: &str, kwargs: &Value, root: &Path) -> Value {
    let mut extra = kwargs.as_object().cloned().unwrap_or_default();
    for key in ["tool_name", "args", "session_id", "parent_session_id"] {
        extra.remove(key);
    }
    extra.insert("kanban_task_id".to_owned(), Value::Null);
    let tool_name = kwargs.get("tool_name").cloned().unwrap_or(Value::Null);
    let tool_input = kwargs
        .get("args")
        .filter(|args| args.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let session_id = kwargs
        .get("session_id")
        .or_else(|| kwargs.get("parent_session_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "hook_event_name": event,
        "tool_name": tool_name,
        "tool_input": tool_input,
        "session_id": session_id,
        "cwd": std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "profile": profile_name(root),
        "extra": extra,
    })
}

/// Upstream `_ToolMatcherMixin.matches_tool`: fullmatch regex; invalid regex falls back to
/// literal equality. Tool events without a matcher match every tool.
pub fn matcher_matches(matcher: Option<&str>, tool: Option<&str>) -> bool {
    let Some(matcher) = matcher else {
        return true;
    };
    let Some(tool) = tool else {
        return false;
    };
    regex::Regex::new(&format!("^(?:{matcher})$"))
        .map_or(tool == matcher, |regex| regex.is_match(tool))
}

fn block_message(primary: Option<&Value>, secondary: Option<&Value>) -> String {
    [primary, secondary]
        .into_iter()
        .flatten()
        .find(|value| !value.is_null() && value.as_str() != Some(""))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(DEFAULT_BLOCK_MESSAGE)
        .to_owned()
}

/// Upstream `_parse_response`: translate stdout JSON into a Hermes wire-shape dict.
pub fn parse_response(event: &str, stdout: &str) -> Option<Value> {
    let stdout = stdout.trim();
    if stdout.is_empty() {
        return None;
    }
    let data: Value = serde_json::from_str(stdout).ok()?;
    let data = data.as_object()?;
    let text = |key: &str| data.get(key).and_then(Value::as_str);
    let context = || {
        text("context")
            .filter(|context| !context.trim().is_empty())
            .map(|context| json!({"context": context}))
    };
    let dialect_block = || {
        for (verb, primary, secondary) in [
            ("action", "message", "reason"),
            ("decision", "reason", "message"),
        ] {
            if text(verb) == Some("block") {
                return Some(json!({
                    "action": "block",
                    "message": block_message(data.get(primary), data.get(secondary)),
                }));
            }
        }
        None
    };
    match event {
        "pre_tool_call" => {
            if let Some(block) = dialect_block() {
                return Some(block);
            }
            for (verb, payload) in [("action", "args"), ("decision", "tool_input")] {
                if text(verb) == Some("modify")
                    && let Some(args) = data.get(payload).filter(|value| value.is_object())
                {
                    return Some(json!({"action": "modify", "args": args}));
                }
            }
            if text("action") == Some("approve") {
                let mut directive = serde_json::Map::new();
                directive.insert("action".to_owned(), json!("approve"));
                for key in ["message", "rule_key"] {
                    if let Some(value) = text(key).map(str::trim).filter(|value| !value.is_empty())
                    {
                        directive.insert(key.to_owned(), json!(value));
                    }
                }
                return Some(Value::Object(directive));
            }
            None
        }
        "pre_verify" => {
            let action = data
                .get("action")
                .or_else(|| data.get("decision"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            let message = text("message")
                .filter(|message| !message.is_empty())
                .or_else(|| text("reason"));
            match message.map(str::trim).filter(|message| !message.is_empty()) {
                Some(message) if action == "continue" || action == "block" => {
                    Some(json!({"action": "continue", "message": message}))
                }
                _ => None,
            }
        }
        "pre_llm_call" => dialect_block().or_else(context),
        _ => context(),
    }
}

/// Upstream `_evaluate_result`: the failure semantics shared by the live callback and `hooks test`.
fn evaluate(hook: &ShellHookSpec, run: &ShellHookRun) -> Option<Value> {
    let blocking = hook.event == "pre_tool_call";
    let fail_closed = hook.fail_closed && blocking;
    let closed = |reason: String| json!({"action": "block", "message": format!("hook {} failed closed: {reason}", hook.command)});
    if run.error.is_some() || run.timed_out {
        return fail_closed.then(|| {
            closed(
                run.error
                    .clone()
                    .unwrap_or_else(|| format!("timed out after {}s", hook.timeout)),
            )
        });
    }
    let stderr = run.stderr.trim();
    if run.returncode == Some(BLOCK_EXIT_CODE) && blocking {
        if let Some(parsed) = parse_response(&hook.event, &run.stdout)
            && parsed.get("action").and_then(Value::as_str) == Some("block")
        {
            return Some(parsed);
        }
        let message = if stderr.is_empty() {
            DEFAULT_BLOCK_MESSAGE.to_owned()
        } else {
            stderr.chars().take(STDERR_MESSAGE_LIMIT).collect()
        };
        return Some(json!({"action": "block", "message": message}));
    }
    let stdout = run.stdout.trim();
    let parsed = parse_response(&hook.event, stdout);
    if parsed.is_none() && fail_closed && run.returncode != Some(0) {
        return Some(closed(format!(
            "hook exited {} with no directive",
            run.returncode
                .map_or("None".to_owned(), |code| code.to_string())
        )));
    }
    if parsed.is_none()
        && fail_closed
        && !stdout.is_empty()
        && !serde_json::from_str::<Value>(stdout).is_ok_and(|value| value.is_object())
    {
        return Some(closed(
            "unparseable stdout (expected a JSON object)".to_owned(),
        ));
    }
    parsed
}

#[cfg(windows)]
fn windows_script_argv(mut argv: Vec<String>) -> Vec<String> {
    let extension = Path::new(&argv[0])
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()));
    let interpreter = match extension.as_deref() {
        Some(".sh" | ".bash") => "bash",
        Some(".py") => "python",
        _ => return argv,
    };
    if !Path::new(&argv[0]).is_file() {
        return argv;
    }
    argv.insert(0, interpreter.to_owned());
    argv
}

async fn spawn(hook: &ShellHookSpec, payload: &Value) -> ShellHookRun {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let argv = match split_command_line(&expand_user(&hook.command)) {
        Some(argv) => argv,
        None => {
            return ShellHookRun::failed(format!(
                "command {:?} cannot be parsed: No closing quotation",
                hook.command
            ));
        }
    };
    if argv.is_empty() {
        return ShellHookRun::failed("empty command".to_owned());
    }
    #[cfg(windows)]
    let argv = windows_script_argv(argv);
    let Some((program, args)) = argv.split_first() else {
        return ShellHookRun::failed("empty command".to_owned());
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let started = std::time::Instant::now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ShellHookRun::failed(match error.kind() {
                std::io::ErrorKind::NotFound => "command not found".to_owned(),
                std::io::ErrorKind::PermissionDenied => "command not executable".to_owned(),
                _ if cfg!(windows) && error.raw_os_error() == Some(193) => format!(
                    "{program:?} cannot be run directly on Windows (there is no shebang support): start it with its interpreter, e.g. 'bash <path>'"
                ),
                _ => error.to_string(),
            });
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let text = payload.to_string();
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
        });
    }
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut output = Vec::new();
        if let Some(mut stdout) = child_stdout {
            let _ = stdout.read_to_end(&mut output).await;
        }
        output
    });
    let stderr_task = tokio::spawn(async move {
        let mut output = Vec::new();
        if let Some(mut stderr) = child_stderr {
            let _ = stderr.read_to_end(&mut output).await;
        }
        output
    });
    match tokio::time::timeout(Duration::from_secs(hook.timeout), child.wait()).await {
        Ok(Ok(status)) => {
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            ShellHookRun {
                returncode: status.code(),
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                timed_out: false,
                elapsed: started.elapsed().as_secs_f64(),
                error: None,
                parsed: None,
            }
        }
        Ok(Err(error)) => {
            let _ = child.start_kill();
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            ShellHookRun {
                returncode: None,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                timed_out: false,
                elapsed: started.elapsed().as_secs_f64(),
                error: Some(error.to_string()),
                parsed: None,
            }
        }
        Err(_) => {
            let pid = child.id();
            if let Some(pid) = pid {
                super::process::signal_process_group(pid, false);
            }
            if tokio::time::timeout(Duration::from_millis(250), child.wait())
                .await
                .is_err()
            {
                if let Some(pid) = pid {
                    super::process::signal_process_group(pid, true);
                }
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            } else if let Some(pid) = pid {
                super::process::signal_process_group(pid, true);
            }
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            ShellHookRun {
                returncode: None,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                timed_out: true,
                elapsed: started.elapsed().as_secs_f64(),
                error: None,
                parsed: None,
            }
        }
    }
}

/// Fire one hook with a payload through the production subprocess path and parse its directive.
pub async fn run_once(hook: &ShellHookSpec, payload: &Value) -> ShellHookRun {
    let mut run = spawn(hook, payload).await;
    run.parsed = evaluate(hook, &run);
    run
}

/// Runtime shell-hook layer for `TurnHooks` and gateway/RPC lifecycle hooks. Only allowlisted
/// (or explicitly auto-accepted) hooks are active; `HERMES_SAFE_MODE` disables all of them.
#[derive(Clone)]
pub struct ShellHookHooks {
    profile_label: String,
    hooks: Arc<Vec<ShellHookSpec>>,
}

impl ShellHookHooks {
    /// Build the profile's active shell-hook layer, or `None` when no hook is configured,
    /// consented, or when safe mode suppresses user hook code.
    pub fn for_profile(profile_root: &Path, accept_hooks: bool) -> Option<Self> {
        if safe_mode_enabled() {
            return None;
        }
        let source = profile_config::read_config(profile_root).ok()?;
        let config = doc::merged_config(&source).ok()?;
        Self::from_config(profile_root, &config, accept_hooks)
    }

    /// Build from an already parsed profile config (config is also consulted for
    /// `hooks_auto_accept`).
    pub fn from_config(profile_root: &Path, config: &Value, accept_hooks: bool) -> Option<Self> {
        if safe_mode_enabled() {
            return None;
        }
        let specs = parse_shell_hooks(config, |message| {
            eprintln!("warning: shell hook: {message}");
        });
        if specs.is_empty() {
            return None;
        }
        let accept = resolve_effective_accept(config, accept_hooks);
        let approvals = load_allowlist(profile_root);
        let active: Vec<ShellHookSpec> = specs
            .into_iter()
            .filter(|spec| {
                accept || find_approval(&approvals, &spec.event, &spec.command).is_some()
            })
            .collect();
        if active.is_empty() {
            return None;
        }
        Some(Self {
            profile_label: profile_name(profile_root),
            hooks: Arc::new(active),
        })
    }

    pub fn specs(&self) -> &[ShellHookSpec] {
        &self.hooks
    }

    pub fn has_hook(&self, name: &str) -> bool {
        self.hooks.iter().any(|hook| hook.event == name)
    }

    pub async fn invoke(&self, name: &str, payload: Value) -> Vec<Value> {
        let tool_name = payload
            .get("tool_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let selected: Vec<ShellHookSpec> = self
            .hooks
            .iter()
            .filter(|hook| {
                hook.event == name
                    && (!is_tool_event(name)
                        || matcher_matches(hook.matcher.as_deref(), tool_name.as_deref()))
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            return Vec::new();
        }
        let wire = wire_payload_with_profile(name, &payload, &self.profile_label);
        let mut results = Vec::new();
        for hook in &selected {
            let run = run_once(hook, &wire).await;
            if let Some(directive) = run.parsed {
                results.push(directive);
            }
        }
        results
    }
}

fn wire_payload_with_profile(event: &str, kwargs: &Value, profile_label: &str) -> Value {
    let mut payload = wire_payload(event, kwargs, Path::new(""));
    if let Some(object) = payload.as_object_mut() {
        object.insert("profile".to_owned(), json!(profile_label));
    }
    payload
}

#[async_trait]
impl TurnHooks for ShellHookHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.invoke(name, payload).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_sorts_events_and_clamps_malformed_entries() {
        let config = json!({
            "hooks": {
                "post_tool_call": [{"command": "/bin/after", "timeout": 5000}],
                "pre_tool_call": [
                    {"command": "  /bin/guard  ", "matcher": "terminal|write_file", "fail_closed": true},
                    {"matcher": "ignored"},
                    "not-a-mapping"
                ],
                "outbound": [{"url": "https://example.invalid"}],
                "unknown_event": [{"command": "/bin/nope"}]
            }
        });
        let mut warnings = Vec::new();
        let hooks = parse_shell_hooks(&config, |warning| warnings.push(warning));
        let names: Vec<(&str, &str)> = hooks
            .iter()
            .map(|hook| (hook.event.as_str(), hook.command.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("post_tool_call", "/bin/after"),
                ("pre_tool_call", "/bin/guard"),
            ]
        );
        assert_eq!(hooks[0].timeout, MAX_TIMEOUT_SECONDS);
        assert_eq!(hooks[1].matcher.as_deref(), Some("terminal|write_file"));
        assert!(hooks[1].fail_closed);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("unknown hook event"))
        );
    }

    #[test]
    fn matcher_is_a_fullmatch_and_invalid_regex_falls_back_to_literal() {
        assert!(matcher_matches(None, Some("anything")));
        assert!(matcher_matches(None, None));
        assert!(matcher_matches(
            Some("terminal|write_file"),
            Some("write_file")
        ));
        assert!(!matcher_matches(Some("term"), Some("terminal")));
        assert!(matcher_matches(Some("bad("), Some("bad(")));
        assert!(!matcher_matches(Some("bad("), Some("other")));
    }

    #[test]
    fn response_parser_normalizes_hermes_and_claude_dialects() {
        assert_eq!(
            parse_response("pre_tool_call", r#"{"decision":"block","reason":"nope"}"#),
            Some(json!({"action": "block", "message": "nope"}))
        );
        assert_eq!(
            parse_response(
                "pre_tool_call",
                r#"{"decision":"modify","tool_input":{"text":"changed"}}"#
            ),
            Some(json!({"action": "modify", "args": {"text": "changed"}}))
        );
        assert_eq!(
            parse_response("pre_llm_call", r#"{"context":"remember"}"#),
            Some(json!({"context": "remember"}))
        );
        assert_eq!(
            parse_response("pre_llm_call", r#"{"decision":"block","reason":"veto"}"#),
            Some(json!({"action": "block", "message": "veto"}))
        );
        assert_eq!(
            parse_response("post_tool_call", r#"{"context":"observed"}"#),
            Some(json!({"context": "observed"}))
        );
        assert_eq!(parse_response("pre_tool_call", "not json"), None);
    }

    #[test]
    fn consent_and_wire_payload_shapes_match_config_contract() {
        let config = json!({"hooks_auto_accept": "yes"});
        assert!(resolve_effective_accept(&config, false));
        assert!(resolve_effective_accept(&json!({}), true));
        assert!(!resolve_effective_accept(&json!({}), false));
        let payload = wire_payload(
            "pre_tool_call",
            &json!({
                "tool_name": "terminal",
                "args": {"command": "echo hello"},
                "session_id": "s1",
                "platform": "cli"
            }),
            Path::new("/tmp/profiles/coder"),
        );
        assert_eq!(payload["hook_event_name"], "pre_tool_call");
        assert_eq!(payload["tool_name"], "terminal");
        assert_eq!(payload["tool_input"], json!({"command": "echo hello"}));
        assert_eq!(payload["session_id"], "s1");
        assert_eq!(payload["profile"], "coder");
        assert_eq!(payload["extra"]["platform"], "cli");
    }
}
