//! The `terminal` tool (upstream `tools/terminal_tool.py`).
//!
//! Ports the schema, foreground argument rules, approval flow of
//! `approval/gate.py::check_all_command_guards`, the result envelope with head/tail truncation,
//! spill files, failure hints and cwd echo, persistent local shell snapshots, backend
//! configuration/scope selection (local, Docker, SSH and injectable cloud sandbox runners), and
//! background processes managed by the `process` module's `process_manage` tool.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use hermes_config::approval::{ApprovalPolicy, UnattendedMode};
use hermes_config::terminal::TerminalConfig;
use hermes_config::terminal_scope::{self, TerminalScope};
use hermes_exec::{
    CommandSpec, DockerBackend, DockerConfig, ExecBackend, ExecError, RawOutcome,
    RequirementReport, SandboxRunner, SessionCwdStore, ShellState, SpawnOptions,
    append_dropped_path_entries, build_configured_backend, check_requirement_report_configured,
    prune_spills, resolve_shell_init_files, resolve_terminal_temp_dir, strip_ansi,
};
use hermes_runtime::ApprovalDecision;
use hermes_runtime::approval::{ApprovalPrompt, ApprovalRequest, ApprovalScope, SessionApprovals};
use serde_json::{Map, Value, json};

use crate::profile_config;
use crate::write_file::{self, ApprovalContext};

mod aliases;
pub mod allowlist;
pub mod background;
pub mod guard;
pub mod hints;
pub mod process;
pub mod shell;

pub const FOREGROUND_MAX_TIMEOUT: u64 = 600;
const DEFAULT_TIMEOUT: u64 = 180;

/// Upstream `FOREGROUND_MAX_TIMEOUT`: `TERMINAL_MAX_FOREGROUND_TIMEOUT` overrides 600s when it
/// parses as a positive integer; a malformed value falls back to the default.
fn foreground_max_timeout() -> u64 {
    hermes_config::credentials::get("TERMINAL_MAX_FOREGROUND_TIMEOUT")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(FOREGROUND_MAX_TIMEOUT)
}
const TOOL: &str = "terminal";

const DESCRIPTION: &str = "Run shell commands on the OS/shell/backend named in your environment section. The cwd and env persist between calls: activate a virtualenv or export once. Output is truncated, full text saved to a file; never pipe through head/tail just to shorten output.\n\nForeground (default) returns when done; to wait a fixed time, sleep in the foreground, never a background or polling loop. Health-check background servers separately; use process_manage for jobs. Trust the result's \"cwd\" after a cd.";

/// The model-facing definition, exactly upstream's `TERMINAL_SCHEMA`.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "background": {
                    "type": "boolean",
                    "description": "Only for commands that must keep running after this call returns; returns a session_id.",
                    "default": false
                },
                "timeout": {
                    "type": "integer",
                    "description": format!("Max seconds (default 180, foreground max {}). Finishing early returns at once, so set it generously. Above {}s the command runs as a tracked background process with notify_on_complete=true (the result says so; do not re-run it).", foreground_max_timeout(), foreground_max_timeout()),
                    "minimum": 1
                },
                "workdir": {
                    "type": "string",
                    "description": "Absolute working directory for this command only."
                },
                "pty": {
                    "type": "boolean",
                    "description": "With background=true: pseudo-terminal for interactive CLIs (REPLs, coding agents); drive it with process_manage write/submit. Local backend only.",
                    "default": false
                },
                "notify": {
                    "description": "With background=true. true: one notification on exit; use it for anything that ends (builds, tests, deploys), or the job runs silently. ['pattern', ...]: notify when a line matches, only for one-shot readiness on processes that never exit; rate-limited. Omit for servers/daemons.",
                    "anyOf": [
                        {"type": "boolean"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "heartbeat": {
                    "type": "integer",
                    "minimum": 0,
                    "default": 0,
                    "description": "With background=true: also notify every N seconds (min 60) with new output; quiet ticks are skipped. For bounded jobs you must react to mid-run, never servers. Implies notify=true; 0 = off."
                },
                "persist_on_release": {
                    "type": "boolean",
                    "default": false,
                    "description": "With background=true: survive session end, /new, compression and other cleanup (not host exit). Only for jobs the user explicitly wants to outlive the conversation."
                }
            },
            "required": ["command"]
        }
    })
}

/// A validated foreground call.
pub struct Request {
    pub command: String,
    pub timeout: u64,
    pub workdir: Option<PathBuf>,
    pub background: Option<Background>,
}

/// How a call starts a tracked background process.
pub struct Background {
    /// The call asked for a notification (`notify`, `heartbeat`, or a promoted timeout).
    pub notify: bool,
    pub patterns: bool,
    /// Watch patterns for `notify: ["pattern", ...]` / `watch_patterns`.
    pub watch_patterns: Vec<String>,
    pub heartbeat: i64,
    pub pty: bool,
    pub persist: bool,
    /// The over-cap foreground timeout this call was promoted from.
    pub promoted_from: Option<u64>,
}

fn error_json(error: &str, status: Option<&str>) -> String {
    let mut body = json!({"output": "", "exit_code": -1, "error": error});
    if let Some(status) = status {
        body["status"] = json!(status);
    }
    body.to_string()
}

fn tool_error(message: &str) -> String {
    json!({"error": message}).to_string()
}

fn type_name(value: &Value) -> &'static str {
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

fn is_background_shell(command: &str) -> Option<&'static str> {
    let unquoted = strip_quotes(command);
    let padded = format!(" {unquoted} ");
    if ["nohup", "disown", "setsid"].iter().any(|word| {
        padded
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| w == *word)
    }) {
        return Some(
            "Foreground command uses shell-level background wrappers (nohup/disown/setsid). Re-send WITHOUT the wrapper as terminal(command=\"<cmd>\", background=true, notify_on_complete=true) so Hermes tracks the process, then run readiness checks and tests in separate commands.",
        );
    }
    let bytes: Vec<char> = unquoted.chars().collect();
    for (index, ch) in bytes.iter().enumerate() {
        if *ch != '&' {
            continue;
        }
        let before = index.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(index + 1).copied();
        if before == Some('&')
            || after == Some('&')
            || after == Some('>')
            || before == Some('>')
            || before == Some('<')
            || before == Some('|')
        {
            continue;
        }
        return Some(
            "Foreground command uses '&' backgrounding. Re-send WITHOUT the '&' as terminal(command=\"<cmd>\", background=true) — add notify_on_complete=true for bounded jobs — then run health checks and tests in follow-up terminal calls.",
        );
    }
    None
}

fn strip_quotes(command: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None => out.push(ch),
        }
    }
    out
}

/// Validate a call. `Err` carries the finished tool result for a rejected call.
pub fn request(arguments: &Value, cwd: &Path) -> Result<Request, String> {
    request_with_timeout(arguments, cwd, DEFAULT_TIMEOUT)
}

fn request_with_timeout(
    arguments: &Value,
    cwd: &Path,
    default_timeout: u64,
) -> Result<Request, String> {
    let empty = Map::new();
    let args = arguments.as_object().unwrap_or(&empty);
    if !args.contains_key("command") && args.contains_key("code") {
        return Err(tool_error(
            "terminal received a 'code' parameter, but it requires a shell command in 'command'. Use execute_code(code=...) for Python; for shell, retry as terminal(command=...).",
        ));
    }
    let background = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let notify = args.get("notify").filter(|value| !value.is_null());
    let persist = args
        .get("persist_on_release")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pty = args.get("pty").and_then(Value::as_bool).unwrap_or(false);
    let heartbeat = match args.get("heartbeat") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(number)) if number.as_i64().is_some_and(|value| value >= 0) => {
            number.as_i64().unwrap_or(0)
        }
        Some(_) => {
            return Err(tool_error(
                "heartbeat must be a whole number of seconds (0 disables; positive values are clamped to min 60).",
            ));
        }
    };
    if !background {
        if notify.is_some_and(|value| value != &json!(false)) {
            return Err(tool_error(
                "notify only applies to background commands (foreground results return directly). Either drop it, or run as terminal(command=..., background=true, notify=...).",
            ));
        }
        if pty {
            return Err(tool_error(
                "pty requires background=true (a PTY session is interacted with via process_manage(action='write'/'submit'), which needs a tracked background process). Retry as terminal(command=..., background=true, pty=true).",
            ));
        }
        if persist {
            return Err(tool_error(
                "persist_on_release only applies to background commands (a foreground process is awaited inline and has nothing to persist). Retry as terminal(command=..., background=true, persist_on_release=true).",
            ));
        }
    }
    if let Some(value) = notify
        && !value.is_boolean()
        && !value.is_array()
    {
        return Err(tool_error(
            "notify must be true/false (notify on exit) or a list of strings (notify on output pattern match).",
        ));
    }
    let command = match args.get("command") {
        Some(Value::String(command)) => command.clone(),
        other => {
            let name = other.map_or("NoneType", type_name);
            return Err(error_json(
                &format!("Invalid command: expected string, got {name}"),
                Some("error"),
            ));
        }
    };
    let timeout = match args.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(seconds) if seconds <= 0 => {
                return Err(tool_error(&format!(
                    "timeout must be a positive number of seconds (got {seconds})."
                )));
            }
            Some(seconds) => Some(seconds.unsigned_abs()),
            None => return Err(tool_error("timeout must be an integer number of seconds.")),
        },
    };
    let mut promoted_from = None;
    if !background {
        if let Some(message) = is_background_shell(&command) {
            return Err(error_json(message, Some("error")));
        }
        if timeout.is_some_and(|seconds| seconds > foreground_max_timeout()) {
            promoted_from = timeout;
        }
    }
    let workdir = match args.get("workdir") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) if !raw.is_empty() => {
            let path = Path::new(raw);
            let workspace = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            let resolved = path.canonicalize().ok().filter(|resolved| {
                path.is_absolute()
                    && (resolved.starts_with(&workspace) || resolved.starts_with(cwd))
                    && resolved.is_dir()
            });
            match resolved {
                Some(resolved) => Some(resolved),
                None => {
                    return Err(error_json(
                        "workdir must be an absolute path of an existing directory inside the workspace.",
                        Some("error"),
                    ));
                }
            }
        }
        Some(_) => {
            return Err(error_json(
                "workdir must be an absolute path string.",
                Some("error"),
            ));
        }
    };
    let background = if background || promoted_from.is_some() {
        // `notify` is the advertised interface; `notify_on_complete` and `watch_patterns` are
        // upstream's unadvertised aliases, and an explicit `notify` wins.
        let mut notify_on_complete = args
            .get("notify_on_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut watch_patterns: Vec<String> = args
            .get("watch_patterns")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .filter(|pattern| !pattern.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        match notify {
            Some(Value::Bool(flag)) => notify_on_complete = *flag,
            Some(Value::Array(list)) => {
                watch_patterns = list
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|pattern| !pattern.is_empty())
                    .map(str::to_owned)
                    .collect();
                notify_on_complete = false;
            }
            _ => {}
        }
        if heartbeat > 0 {
            notify_on_complete = true;
        }
        if promoted_from.is_some() {
            // Promotion implies notify_on_complete and drops any pattern list.
            notify_on_complete = true;
            watch_patterns.clear();
        }
        let patterns = !watch_patterns.is_empty();
        Some(Background {
            notify: notify_on_complete,
            patterns,
            watch_patterns,
            heartbeat,
            pty,
            persist,
            promoted_from,
        })
    } else {
        None
    };
    Ok(Request {
        command,
        timeout: timeout.unwrap_or(default_timeout),
        workdir,
        background,
    })
}

/// What the approval flow decided for one call, handed from `approve` to `invoke`.
pub enum Verdict {
    Run { note: Option<String> },
    Block(String),
}

struct ResolvedBackend {
    backend: Arc<dyn ExecBackend>,
    config: TerminalConfig,
    key: String,
}

type BackendCache = Mutex<Option<(String, Arc<dyn ExecBackend>, TerminalConfig)>>;

pub struct Terminal {
    pub cwd: PathBuf,
    pub profile: PathBuf,
    verdicts: Mutex<HashMap<String, Verdict>>,
    registry: Arc<background::Registry>,
    /// The profile's `terminal.timeout` default for calls that omit a timeout.
    default_timeout: u64,
    /// The interactive `/yolo` toggle: approves without asking, below the hardline floor.
    session_yolo: Arc<AtomicBool>,
    /// The current backend, its config and the key it was built from (config edits invalidate it).
    backend: BackendCache,
    /// Durable session cwd, updated from the shell wrapper's cwd marker after each command.
    session_cwd: Mutex<PathBuf>,
    /// True once the session cwd came from a remote/container shell observation or a durable
    /// record, so SSH keeps that path instead of its configured initial directory.
    session_cwd_remote: AtomicBool,
    /// Current chat session id/key used to share durable cwd across turns and tools rebuilds.
    session_key: Mutex<String>,
    /// Persistent shell snapshot state, keyed by the backend key.
    shell: Mutex<Option<(String, Arc<ShellState>)>>,
    /// Injectable cloud-sandbox runners (SDK adapter or test fake), by backend name.
    runners: Mutex<HashMap<String, Arc<dyn SandboxRunner>>>,
    /// Session-scoped interactive sudo password cache (memory only; never persisted).
    sudo_cache: hermes_exec::SudoPasswordCache,
    /// Injectable interactive sudo prompt seam (host CLI or tests); `None` is headless.
    sudo_prompt: Option<Arc<dyn hermes_exec::SudoPrompt>>,
    /// Shared hook chain used to resolve plugin `ctx.register_session_env` values per session.
    session_hooks: Mutex<Option<Arc<dyn hermes_runtime::TurnHooks>>>,
}

fn parse_terminal_config(source: &str) -> TerminalConfig {
    TerminalConfig::parse_with_env(source, hermes_config::credentials::get).unwrap_or_default()
}

/// Load the effective terminal config for a profile, honoring a bound terminal policy scope the
/// same way [`Terminal::backend`] does.
fn effective_terminal_config(profile: &Path) -> Result<TerminalConfig, ExecError> {
    let policy = match terminal_scope::get_terminal_scope() {
        Some(TerminalScope::Refusal(reason)) => {
            return Err(ExecError::Invalid(format!(
                "terminal policy unavailable for this profile: {reason}"
            )));
        }
        Some(TerminalScope::Policy(mapping)) => Some(mapping),
        None => None,
    };
    let source = profile_config::read_config(profile).unwrap_or_default();
    Ok(match policy {
        Some(mapping) => TerminalConfig::parse_with_env(&source, |name| mapping.get(name).cloned())
            .unwrap_or_default(),
        None => parse_terminal_config(&source),
    })
}

/// Human-readable startup warning when the configured terminal backend's requirements are not
/// met, mirroring upstream's CLI availability notice. `None` when the backend is usable.
pub fn startup_availability_notice(profile: &Path) -> Option<String> {
    let config = match effective_terminal_config(profile) {
        Ok(config) => config,
        Err(error) => {
            return Some(format!(
                "⚠ Terminal tool disabled: {error}. Run hermes doctor for details, or hermes setup terminal to pick another backend."
            ));
        }
    };
    let backend = config.backend.trim();
    let backend = if backend.is_empty() { "local" } else { backend };
    let report = check_requirement_report_configured(backend, &config);
    if report.available {
        return None;
    }
    Some(format_terminal_unavailable_notice(backend, &report))
}

/// Render the upstream startup-notice line from a failed requirement report.
pub fn format_terminal_unavailable_notice(backend: &str, report: &RequirementReport) -> String {
    let reason = report.reason.as_deref().unwrap_or("").trim();
    let detail = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    };
    format!(
        "⚠ Terminal tool disabled: the '{backend}' backend is not usable{detail}. Run hermes doctor for details, or hermes setup terminal to pick another backend."
    )
}

fn session_cwd_store() -> &'static Mutex<HashMap<String, PathBuf>> {
    static STORE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn profile_name_for(profile: &Path) -> String {
    let parent_name = profile
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    if parent_name == Some("profiles")
        && let Some(name) = profile.file_name().and_then(|name| name.to_str())
    {
        return name.to_owned();
    }
    "default".to_owned()
}

fn preview(command: &str) -> String {
    let command: String = command.chars().take(200).collect();
    let lines: Vec<String> = command
        .split('\n')
        .map(|line| crate::redact::file_line(line).into_owned())
        .collect();
    lines.join("\n")
}

impl ApprovalContext {
    fn clause(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::SingleQuery => (
                "single-query mode (-q) runs without a user present to approve it",
                "in single-query mode",
                "single_query_mode",
            ),
            Self::Cron => (
                "cron jobs run without a user present to approve it",
                "in cron jobs",
                "cron_mode",
            ),
            Self::UnattendedPlatform => (
                "this session runs on an unattended platform (api_server) with no user present to approve it",
                "on unattended platforms",
                "unattended_mode",
            ),
        }
    }
}

impl Terminal {
    pub fn new(cwd: PathBuf, profile: PathBuf) -> Self {
        let default_timeout = profile_config::read_config(&profile)
            .ok()
            .map(|source| parse_terminal_config(&source))
            .unwrap_or_default()
            .timeout;
        let registry = Arc::new(background::Registry::with_profile(&profile));
        let _ = registry.restore_completed_results();
        Self {
            session_cwd: Mutex::new(cwd.clone()),
            session_cwd_remote: AtomicBool::new(false),
            session_key: Mutex::new(String::new()),
            cwd,
            profile,
            verdicts: Mutex::default(),
            registry,
            default_timeout,
            session_yolo: Arc::default(),
            backend: Mutex::default(),
            shell: Mutex::default(),
            runners: Mutex::default(),
            sudo_cache: hermes_exec::SudoPasswordCache::new(),
            sudo_prompt: None,
            session_hooks: Mutex::default(),
        }
    }

    /// Attach the profile's hook chain so plugin-registered session env is injected into every
    /// command child process (`ctx.register_session_env`).
    pub fn use_session_hooks(&self, hooks: Arc<dyn hermes_runtime::TurnHooks>) {
        if let Ok(mut guard) = self.session_hooks.lock() {
            *guard = Some(hooks);
        }
    }

    async fn resolved_session_env(&self) -> (Vec<(String, String)>, Vec<String>, BTreeSet<String>) {
        let hooks = self
            .session_hooks
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let Some(hooks) = hooks else {
            return (Vec::new(), Vec::new(), BTreeSet::new());
        };
        let session_id = self.evidence_session_id();
        let resolved = hooks.resolve_session_env(&session_id).await;
        let declared = hooks.session_env_names().await;
        let mut set = Vec::new();
        let mut unset = Vec::new();
        for (name, value) in resolved {
            let valid = name
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            if !valid {
                continue;
            }
            match value {
                Some(value) if !value.contains(' ') => set.push((name, value)),
                Some(_) => {}
                None => unset.push(name),
            }
        }
        (set, unset, declared)
    }

    /// Inject an interactive sudo password prompt (the CLI glue or a test double).
    pub fn with_sudo_prompt(mut self, prompt: Arc<dyn hermes_exec::SudoPrompt>) -> Self {
        self.sudo_prompt = Some(prompt);
        self
    }

    fn sudo_scope(&self) -> String {
        let session = self
            .session_key
            .lock()
            .ok()
            .map(|key| key.clone())
            .unwrap_or_default();
        if !session.is_empty() {
            return format!("session:{session}");
        }
        format!(
            "profile:{}",
            hermes_exec::redaction_scope_for_profile(&self.profile)
        )
    }

    /// Bind the durable session cwd to a chat session id (or clear/load it on resume).
    pub fn use_session_scope(&self, session_key: &str) {
        let changed = self
            .session_key
            .lock()
            .ok()
            .map(|key| key.as_str() != session_key)
            .unwrap_or(false);
        if let Ok(mut key) = self.session_key.lock() {
            *key = session_key.to_owned();
        }
        if changed && let Ok(mut shell) = self.shell.lock() {
            *shell = None;
        }
        if session_key.is_empty() {
            return;
        }
        let restored = session_cwd_store()
            .lock()
            .ok()
            .and_then(|store| {
                store
                    .get(&format!("{}\0{session_key}", self.profile.display()))
                    .cloned()
            })
            .or_else(|| SessionCwdStore::for_profile(&self.profile).load(session_key))
            .unwrap_or_else(|| self.cwd.clone());
        self.session_cwd_remote
            .store(restored != self.cwd, Ordering::Relaxed);
        if let Ok(mut cwd) = self.session_cwd.lock() {
            *cwd = restored;
        }
    }

    fn record_session_cwd(&self, cwd: &Path) {
        if let Ok(mut session) = self.session_cwd.lock() {
            *session = cwd.to_path_buf();
        }
        let key = self
            .session_key
            .lock()
            .ok()
            .map(|key| key.clone())
            .unwrap_or_default();
        if !key.is_empty() {
            if let Ok(mut store) = session_cwd_store().lock() {
                store.insert(
                    format!("{}\0{key}", self.profile.display()),
                    cwd.to_path_buf(),
                );
            }
            let _ = SessionCwdStore::for_profile(&self.profile).save(&key, cwd);
        }
    }

    /// Inject a cloud-sandbox runner for `name` (`modal`, `daytona`, `vercel_sandbox`).
    pub fn use_backend_runner(&mut self, name: &str, runner: Arc<dyn SandboxRunner>) {
        if let Ok(mut runners) = self.runners.lock() {
            runners.insert(name.trim().to_owned(), runner);
            if let Ok(mut backend) = self.backend.lock() {
                *backend = None;
            }
        }
    }

    /// Recover running host processes from the profile's `processes.json` using `backend`.
    pub fn recover_background_processes(&self, backend: &Arc<dyn ExecBackend>) -> usize {
        self.registry.recover_from_checkpoint(backend)
    }

    /// The durable session working directory (after `cd` markers).
    pub fn session_cwd(&self) -> PathBuf {
        self.session_cwd
            .lock()
            .ok()
            .map(|cwd| cwd.clone())
            .unwrap_or_else(|| self.cwd.clone())
    }

    /// Share the interactive session's `/yolo` flag.
    pub fn use_session_yolo(&mut self, flag: Arc<AtomicBool>) {
        self.session_yolo = flag;
    }

    /// The background processes this tool starts, shared with `process_manage`.
    pub fn registry(&self) -> Arc<background::Registry> {
        Arc::clone(&self.registry)
    }

    /// Start background processes in `registry` instead of this tool's own.
    pub fn use_registry(&mut self, registry: Arc<background::Registry>) {
        self.registry = registry;
    }

    /// The guard of upstream's `check_all_command_guards`, run before the effect starts.
    /// Always records a verdict; the call itself is approved so `invoke` can return the
    /// upstream blocked envelope.
    pub async fn approve(
        &self,
        session: &hermes_contracts::SessionId,
        call: &hermes_contracts::ToolCall,
        context: ApprovalContext,
        prompt: Option<(&SessionApprovals<'_>, &dyn ApprovalPrompt)>,
    ) -> ApprovalDecision {
        let Ok(request) = request_with_timeout(&call.arguments, &self.cwd, self.default_timeout)
        else {
            return ApprovalDecision::Approved;
        };
        let verdict = self
            .judge(
                session,
                &request.command,
                request.workdir.as_deref(),
                context,
                prompt,
            )
            .await;
        if let Ok(mut verdicts) = self.verdicts.lock() {
            verdicts.insert(call.id.clone(), verdict);
        }
        ApprovalDecision::Approved
    }

    async fn judge(
        &self,
        session: &hermes_contracts::SessionId,
        command: &str,
        workdir: Option<&Path>,
        context: ApprovalContext,
        prompt: Option<(&SessionApprovals<'_>, &dyn ApprovalPrompt)>,
    ) -> Verdict {
        let lock_cwd = workdir.unwrap_or(&self.cwd);
        if let Some(reason) =
            crate::skill_lock::command_refusal(&self.profile, command, &lock_cwd.to_string_lossy())
        {
            return Verdict::Block(reason);
        }
        if let Some(description) = guard::hardline(command) {
            return Verdict::Block(format!(
                "BLOCKED (hardline): {description}. This command is on the unconditional blocklist and cannot be executed via the agent — not even with --yolo, /yolo, approvals.mode=off, or cron approve mode. If you genuinely need to run it, run it yourself in a terminal outside the agent."
            ));
        }
        let sudo_password = hermes_config::credentials::ProfileEnv::load(&self.profile)
            .resolve("SUDO_PASSWORD", |name| std::env::var(name).ok())
            .is_some_and(|value| !value.is_empty());
        let sudo_guard = guard::sudo_stdin(command, sudo_password);
        if let Some(description) = match sudo_guard {
            Ok(Some(description)) | Err(description) => Some(description),
            Ok(None) => None,
        } {
            return Verdict::Block(format!(
                "BLOCKED: {description}. Do not pipe passwords to 'sudo -S' — this is a brute-force attack vector. Set SUDO_PASSWORD in your .env file if the agent needs passwordless sudo, or run the sudo command manually in your own terminal."
            ));
        }
        if let Some(pattern) = self.user_deny_rule(command).await {
            return Verdict::Block(format!(
                "BLOCKED: this command matches the user-defined deny rule '{pattern}' (approvals.deny in config.yaml). It cannot be executed via the agent — not even with --yolo, /yolo, or approvals.mode=off. Do NOT retry or rephrase this command; the user has explicitly forbidden it."
            ));
        }
        let unread = guard::scan_incomplete(command);
        let bypass = self.session_yolo.load(Ordering::Relaxed)
            || write_file::bypasses_prompt(self.profile.clone()).await;
        if unread && bypass {
            return Verdict::Block(
                "BLOCKED: this command is too long or complex for the approval guard to read to the end, so only a human may approve it, and approvals are bypassed (--yolo, /yolo or approvals.mode: off). Split it into smaller commands the guard can read, or ask the user to run it themselves. Do not run it from a file to get around this check.".into(),
            );
        }
        if bypass {
            return Verdict::Run { note: None };
        }
        let entries = match self.grants().await {
            Ok(entries) => entries,
            Err(()) => {
                return Verdict::Block("The profile approval store could not be accessed.".into());
            }
        };
        let findings = guard::dangerous(command);
        let flagged = findings.join("; ");
        // Upstream checks the allowlist before any finding is weighed (`_allowlisted`).
        if let Some(rule) = allowlist::allowlist_entry(command, &entries) {
            return Verdict::Run {
                note: (!findings.is_empty()).then(|| {
                    format!(
                        "Command was flagged ({flagged}) and auto-approved by the command_allowlist entry `{rule}` in config.yaml."
                    )
                }),
            };
        }
        if findings.is_empty() {
            return Verdict::Run { note: None };
        }
        let pending: Vec<&String> = findings
            .iter()
            .filter(|key| !guard::key_approved(key, &entries))
            .collect();
        if pending.is_empty() {
            return Verdict::Run {
                note: Some(format!(
                    "Command was flagged ({flagged}) and auto-approved by the command_allowlist entry or 'always' approval the user saved earlier."
                )),
            };
        }
        let description = pending
            .iter()
            .map(|key| key.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        if let Some((approvals, prompt)) = prompt {
            let shown = format!(
                "Run command flagged as dangerous ({description}): {}",
                preview(command)
            );
            let question = ApprovalRequest {
                tool_name: TOOL,
                description: &shown,
                scope: if pending[0] == guard::SCAN_INCOMPLETE {
                    ApprovalScope::Once
                } else {
                    ApprovalScope::Permanent(pending[0])
                },
            };
            return match approvals.decide(session, &question, Some(prompt)).await {
                ApprovalDecision::Approved => Verdict::Run {
                    note: Some(format!(
                        "Command required approval ({description}) and was approved by the user."
                    )),
                },
                ApprovalDecision::Denied | ApprovalDecision::EditDenied => Verdict::Block(format!(
                    "Command denied: {description}. Use the approval prompt to allow it, or rephrase the command."
                )),
                ApprovalDecision::TimedOut => {
                    Verdict::Block("No human response arrived before the approval deadline.".into())
                }
                ApprovalDecision::StorageUnavailable => {
                    Verdict::Block("The profile approval store could not be accessed.".into())
                }
                ApprovalDecision::Unavailable => {
                    Verdict::Block(unattended_message(context, &description))
                }
            };
        }
        let mode = self.mode(context).await;
        if mode == UnattendedMode::Approve {
            if unread {
                return Verdict::Block(
                    "BLOCKED: this command is too long or complex for the approval guard to read to the end, so only a human may approve it, and no human is present to review it. Split it into smaller commands the guard can read, or ask the user to run it themselves. Do not run it from a file to get around this check.".into(),
                );
            }
            return Verdict::Run { note: None };
        }
        Verdict::Block(unattended_message(context, &description))
    }

    /// The first `approvals.deny` glob matching the command's detection variants or executable
    /// projections (upstream `_match_user_deny_rule`), or the parser-limit description when the
    /// deny walk could not read the whole command.
    async fn user_deny_rule(&self, command: &str) -> Option<String> {
        let profile = self.profile.clone();
        let source = tokio::task::spawn_blocking(move || profile_config::read_config(&profile))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let config = hermes_config::document::merged_config(&source).ok()?;
        let globs = hermes_config::document::get_path(&config, "approvals.deny")
            .ok()
            .flatten()
            .and_then(|value| value.as_array())?
            .iter()
            .filter_map(|value| value.as_str())
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if globs.is_empty() {
            return None;
        }
        if shell::command_parser_limit_exceeded(command) {
            return Some(shell::PARSER_LIMIT_DESCRIPTION.to_owned());
        }
        let (projections, capped) = guard::deny_projections(command);
        if !capped.is_empty() {
            return Some(shell::PARSER_LIMIT_DESCRIPTION.to_owned());
        }
        let variants = guard::detection_variants(command);
        for variant in variants.iter().chain(projections.iter()) {
            let candidate = variant.to_lowercase();
            let candidate = candidate.trim();
            for pattern in &globs {
                if allowlist::fnmatch(&pattern.to_lowercase(), candidate) {
                    return Some(pattern.clone());
                }
            }
        }
        None
    }

    /// The execution backend `terminal.backend` selects. Refusal scopes fail closed, and a
    /// backend this port cannot satisfy returns its actionable requirement error.
    async fn backend(&self) -> Result<ResolvedBackend, ExecError> {
        let scope = terminal_scope::get_terminal_scope();
        let policy = match scope {
            Some(TerminalScope::Refusal(reason)) => {
                return Err(ExecError::Invalid(format!(
                    "terminal policy unavailable for this profile: {reason}"
                )));
            }
            Some(TerminalScope::Policy(mapping)) => Some(mapping),
            None => None,
        };
        let profile = self.profile.clone();
        let cwd = self.cwd.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let source = profile_config::read_config(&profile).unwrap_or_default();
            let config = match policy {
                Some(mapping) => {
                    TerminalConfig::parse_with_env(&source, |name| mapping.get(name).cloned())
                        .unwrap_or_default()
                }
                None => parse_terminal_config(&source),
            };
            let egress = if config.backend.trim() == "docker" {
                hermes_config::egress::docker_egress_plan(&profile)
            } else {
                Ok(hermes_config::egress_docker::DockerEgressPlan::Off)
            };
            (profile, source, config, egress)
        })
        .await
        .unwrap_or_else(|_| {
            (
                PathBuf::new(),
                String::new(),
                TerminalConfig::default(),
                Ok(hermes_config::egress_docker::DockerEgressPlan::Off),
            )
        });
        let (profile, source, config, egress_plan) = loaded;
        let egress_posture = match egress_plan {
            Ok(hermes_config::egress_docker::DockerEgressPlan::Active(posture)) => Some(posture),
            Ok(hermes_config::egress_docker::DockerEgressPlan::Degraded { warning }) => {
                eprintln!("warning: {warning}");
                None
            }
            Ok(hermes_config::egress_docker::DockerEgressPlan::Off) => None,
            Err(error) => return Err(ExecError::Invalid(error)),
        };
        let name = config.backend.trim();
        let name = if name.is_empty() { "local" } else { name };
        let mut runner_names: Vec<String> = self
            .runners
            .lock()
            .map(|runners| runners.keys().cloned().collect())
            .unwrap_or_default();
        runner_names.sort();
        let egress_label = egress_posture.as_ref().map_or_else(
            || hermes_config::egress_docker::EGRESS_OFF.to_owned(),
            hermes_config::egress_docker::DockerEgressPosture::fingerprint,
        );
        let key = format!(
            "{name}\0{}\0{}\0{}\0{}\0{}",
            profile.display(),
            cwd.display(),
            runner_names.join(","),
            source,
            egress_label
        );
        if let Some((cached_key, backend, cached_config)) =
            self.backend.lock().ok().and_then(|guard| {
                guard.as_ref().map(|(key, backend, config)| {
                    (key.clone(), Arc::clone(backend), config.clone())
                })
            })
            && cached_key == key
        {
            return Ok(ResolvedBackend {
                backend,
                config: cached_config,
                key,
            });
        }
        let runner = self
            .runners
            .lock()
            .ok()
            .and_then(|runners| runners.get(name).cloned());
        let backend: Arc<dyn ExecBackend> = if name == "docker" {
            let mut docker = DockerConfig {
                image: config.docker_image.clone(),
                cwd: config.cwd.clone(),
                volumes: config.docker_volumes.clone(),
                forward_env: config.docker_forward_env.clone(),
                env: config.docker_env.clone(),
                network: config.docker_network,
                host_cwd: Some(cwd.clone()),
                auto_mount_cwd: config.docker_mount_cwd_to_workspace,
                run_as_host_user: config.docker_run_as_host_user,
                extra_args: config.docker_extra_args.clone(),
                persist_across_processes: config.docker_persist_across_processes,
                shm_size: config.docker_shm_size.clone(),
                shared_container_key: config.docker_shared_container_key.clone(),
                snap_compat: config.docker_snap_compat,
                image_pinned: config.docker_image_pinned,
                orphan_reaper: config.docker_orphan_reaper,
                profile_name: profile_name_for(&profile),
                cpu: config.container_cpu,
                memory_mb: config.container_memory,
                disk_mb: config.container_disk,
                persistent_filesystem: config.container_persistent,
                egress: egress_posture,
                ..DockerConfig::default()
            };
            if config.docker_mount_cwd_to_workspace
                && !matches!(config.cwd.trim(), "/root" | "/workspace")
                && config.cwd.trim().bytes().all(|b| b != b'/')
            {
                docker.cwd = "/workspace".to_owned();
            }
            Arc::new(DockerBackend::new(docker))
        } else {
            build_configured_backend(name, &config, &profile, "default", runner)?
        };
        if let Ok(mut guard) = self.backend.lock() {
            *guard = Some((key.clone(), Arc::clone(&backend), config.clone()));
        }
        Ok(ResolvedBackend {
            backend,
            config,
            key,
        })
    }

    async fn mode(&self, context: ApprovalContext) -> UnattendedMode {
        let profile = self.profile.clone();
        let policy = tokio::task::spawn_blocking(move || {
            profile_config::read_config(&profile)
                .ok()
                .and_then(|source| ApprovalPolicy::parse(&source).ok())
        })
        .await
        .ok()
        .flatten();
        policy.map_or(UnattendedMode::Deny, |policy| match context {
            ApprovalContext::SingleQuery => policy.single_query_mode,
            ApprovalContext::UnattendedPlatform => policy.unattended_mode,
            ApprovalContext::Cron => policy.cron_mode,
        })
    }

    /// Every permanent rule of the profile: imported `command_allowlist` entries and
    /// grants saved by an `always` answer.
    async fn grants(&self) -> Result<Vec<String>, ()> {
        let store = hermes_sqlite::SqliteApprovalGrants::open(self.profile.clone())
            .await
            .map_err(drop)?;
        let all = store.list().await.map_err(drop)?;
        Ok(all
            .into_iter()
            .filter(|(tool, _)| tool == "command_allowlist" || tool == TOOL)
            .map(|(_, rule)| rule)
            .collect())
    }

    pub async fn invoke(&self, call: &hermes_contracts::ToolCall) -> String {
        let request = match request_with_timeout(&call.arguments, &self.cwd, self.default_timeout) {
            Ok(request) => request,
            Err(result) => return result,
        };
        let verdict = self
            .verdicts
            .lock()
            .ok()
            .and_then(|mut verdicts| verdicts.remove(&call.id));
        let note = match verdict {
            Some(Verdict::Run { note }) => note,
            Some(Verdict::Block(message)) => return error_json(&message, Some("blocked")),
            None => {
                return error_json(
                    "Command denied: no approval verdict was recorded for this call.",
                    Some("blocked"),
                );
            }
        };
        self.execute_request(request, note).await
    }

    /// A `terminal()` helper call issued from inside an execute_code script. The whole script
    /// was approved once on entry; dangerous/hardline commands still fail closed because the
    /// per-call approval callback cannot be propagated from this invoke boundary.
    pub async fn invoke_programmatic(&self, call: &hermes_contracts::ToolCall) -> String {
        let request = match request_with_timeout(&call.arguments, &self.cwd, self.default_timeout) {
            Ok(request) => request,
            Err(result) => return result,
        };
        let lock_cwd = request.workdir.clone().unwrap_or_else(|| self.cwd.clone());
        if let Some(reason) = crate::skill_lock::command_refusal(
            &self.profile,
            &request.command,
            &lock_cwd.to_string_lossy(),
        ) {
            return error_json(&reason, Some("blocked"));
        }
        if let Some(description) = guard::hardline(&request.command) {
            return error_json(
                &format!(
                    "BLOCKED (hardline): {description}. This command is on the unconditional blocklist and cannot be executed via the agent — not even with --yolo, /yolo, approvals.mode=off, or cron approve mode. If you genuinely need to run it, run it yourself in a terminal outside the agent."
                ),
                Some("blocked"),
            );
        }
        let sudo_password = hermes_config::credentials::ProfileEnv::load(&self.profile)
            .resolve("SUDO_PASSWORD", |name| std::env::var(name).ok())
            .is_some_and(|value| !value.is_empty());
        if let Some(description) = match guard::sudo_stdin(&request.command, sudo_password) {
            Ok(Some(description)) | Err(description) => Some(description),
            Ok(None) => None,
        } {
            return error_json(
                &format!(
                    "BLOCKED: {description}. Do not pipe passwords to 'sudo -S' — this is a brute-force attack vector. Set SUDO_PASSWORD in your .env file if the agent needs passwordless sudo, or run the sudo command manually in your own terminal."
                ),
                Some("blocked"),
            );
        }
        let findings = guard::dangerous(&request.command);
        if !findings.is_empty() {
            return error_json(
                &format!(
                    "Command denied: nested terminal() command flagged as dangerous ({}). Run it as a top-level terminal call with its own approval instead.",
                    findings.join("; ")
                ),
                Some("blocked"),
            );
        }
        self.execute_request(request, None).await
    }

    async fn execute_request(&self, request: Request, note: Option<String>) -> String {
        let resolved = match self.backend().await {
            Ok(resolved) => resolved,
            Err(error) => {
                let fail = self.degraded_mode().await == "fail";
                return backend_failure_with_mode(error, fail);
            }
        };
        let backend = Arc::clone(&resolved.backend);
        let config = resolved.config.clone();
        let explicit_workdir = request.workdir.is_some();
        let host_cwd = request
            .workdir
            .clone()
            .unwrap_or_else(|| self.session_cwd());
        let local_backend = backend.name() == "local";
        let host_cwd = if explicit_workdir || !local_backend {
            host_cwd
        } else {
            usable_cwd(&host_cwd, &self.cwd)
        };
        let cwd = if !explicit_workdir
            && !self.session_cwd_remote.load(Ordering::Relaxed)
            && let Some(initial) = backend.initial_cwd()
        {
            initial
        } else {
            backend.map_cwd(&host_cwd)
        };
        let (session_env, session_env_remove, session_env_names) =
            self.resolved_session_env().await;
        if let Some(options) = &request.background {
            return self.spawn_background(
                &backend,
                &request.command,
                &cwd,
                options,
                note,
                &session_env,
                &session_env_remove,
            );
        }
        let shell_key = if session_env_names.is_empty() {
            resolved.key.clone()
        } else {
            format!(
                "{}\0{}",
                resolved.key,
                session_env_names
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        let shell = self.shell_state(&shell_key, backend.name(), &config, &session_env_names);
        let cwd_string = cwd.display().to_string();
        let mut shell_ready = shell.is_ready();
        if !shell_ready {
            let bootstrap_script = shell.bootstrap_script(&cwd_string);
            let bootstrap_command = append_dropped_path_entries(
                &bootstrap_script,
                &std::env::var("PATH").unwrap_or_default(),
                cfg!(windows),
            );
            let bootstrap = CommandSpec {
                command: bootstrap_command,
                cwd: cwd.clone(),
                env: Vec::new(),
                env_remove: Vec::new(),
                timeout: request.timeout.min(30),
                pty: false,
                login: true,
                spill_path: None,
                stdin_data: None,
                output_log: None,
            };
            if let Ok(outcome) = backend.run(&bootstrap).await
                && outcome.exit_code == 0
            {
                // Parse the bootstrap's secret channel before marking ready so profile
                // credential exports move into the in-memory handoff, never the snapshot file.
                let _ = shell.parse_output(&outcome.output);
                shell.mark_ready();
                shell_ready = true;
            }
        }
        let allow_fallback = !explicit_workdir;
        let (mut command, mut secret_stdin) = if shell_ready {
            shell.prepare_wrapped_command(&request.command, &cwd_string, allow_fallback)
        } else {
            (request.command.clone(), None)
        };
        // Configured SUDO_PASSWORD / scoped cached / interactively prompted password: rewrite
        // literal sudo words to the askpass prologue or the stdin form and carry the password
        // lines only over command stdin. Skipped when the persistent shell already owns stdin
        // for its secret-declaration restore, and for background spawns (their own stdin channel).
        let mut sudo_password_used = false;
        let mut configured_sudo_password = false;
        if !cfg!(windows) && secret_stdin.is_none() {
            let configured = hermes_config::credentials::ProfileEnv::load(&self.profile)
                .resolve("SUDO_PASSWORD", |name| std::env::var(name).ok())
                .filter(|value| !value.is_empty());
            configured_sudo_password = configured.is_some();
            let scope = self.sudo_scope();
            let sudo_password = hermes_exec::resolve_sudo_password(
                configured.as_deref(),
                &self.sudo_cache,
                &scope,
                self.sudo_prompt.as_deref(),
                &request.command,
                hermes_exec::SUDO_PROMPT_TIMEOUT_SECONDS,
            );
            if let Some(password) = sudo_password {
                hermes_exec::register_sudo_password_for_redaction(&self.profile, &password);
                let (transformed, sudo_stdin) =
                    hermes_exec::transform_sudo_command(&request.command, &password, true);
                if let Some(sudo_stdin) = sudo_stdin {
                    if shell_ready {
                        let (wrapped, restore) = shell.prepare_wrapped_command(
                            &transformed,
                            &cwd_string,
                            allow_fallback,
                        );
                        if restore.is_none() {
                            command = wrapped;
                            secret_stdin = Some(sudo_stdin);
                            sudo_password_used = true;
                        }
                    } else {
                        command = transformed;
                        secret_stdin = Some(sudo_stdin);
                        sudo_password_used = true;
                    }
                }
            }
        }
        let spill_path = self.new_spill_path();
        let spec = CommandSpec {
            command,
            cwd: cwd.clone(),
            env: session_env.clone(),
            env_remove: session_env_remove.clone(),
            timeout: request.timeout,
            pty: false,
            login: false,
            spill_path,
            stdin_data: secret_stdin,
            output_log: None,
        };
        match backend.run(&spec).await {
            Ok(mut outcome) => {
                let mut changed_cwd = None;
                let mut pipeline_status = None;
                if shell_ready {
                    let parsed = shell.parse_output(&outcome.output);
                    outcome.output = parsed.output;
                    if let Some((_used, cleaned)) = shell.parse_cwd_fallback(&outcome.output) {
                        outcome.output = cleaned;
                    }
                    if let Some(observed) = parsed.cwd
                        && !explicit_workdir
                    {
                        if local_backend {
                            let before = std::fs::canonicalize(&host_cwd)
                                .unwrap_or_else(|_| host_cwd.clone());
                            let after = std::fs::canonicalize(&observed)
                                .unwrap_or_else(|_| PathBuf::from(&observed));
                            if after != before {
                                changed_cwd = Some(observed.clone());
                            }
                        } else if observed != cwd_string {
                            // Remote/container observed cwd is already in backend coordinates;
                            // record it so the next turn starts there and echo the change.
                            changed_cwd = Some(observed.clone());
                        }
                        self.record_session_cwd(Path::new(&observed));
                        self.session_cwd_remote
                            .store(!local_backend, Ordering::Relaxed);
                    }
                    pipeline_status = parsed.pipeline_status;
                }
                let session_id = self.evidence_session_id();
                let mut sudo_cache_cleared = false;
                if sudo_password_used && !configured_sudo_password {
                    let scope = self.sudo_scope();
                    sudo_cache_cleared = hermes_exec::invalidate_cached_sudo_on_auth_failure(
                        &request.command,
                        &outcome.output,
                        configured_sudo_password,
                        &self.sudo_cache,
                        &scope,
                    );
                }
                let gateway_session = std::env::var("HERMES_GATEWAY_SESSION")
                    .map(|value| {
                        matches!(
                            value.trim().to_ascii_lowercase().as_str(),
                            "1" | "true" | "yes" | "on"
                        )
                    })
                    .unwrap_or(false);
                outcome.output = hermes_exec::append_sudo_headless_tip(
                    &outcome.output,
                    gateway_session,
                    false,
                    &self.profile.display().to_string(),
                );
                finalize(
                    &request.command,
                    outcome,
                    note,
                    changed_cwd,
                    pipeline_status,
                    Some((&self.profile, &session_id, &host_cwd)),
                    sudo_cache_cleared,
                )
            }
            Err(error) => {
                let fail = config.degraded_mode.trim().eq_ignore_ascii_case("fail");
                backend_run_failure(error, fail)
            }
        }
    }

    fn evidence_session_id(&self) -> String {
        self.session_key
            .lock()
            .ok()
            .map(|key| key.clone())
            .filter(|key| !key.is_empty())
            .or_else(|| {
                let owner = self.registry.owner_key().to_owned();
                (!owner.is_empty()).then_some(owner)
            })
            .unwrap_or_else(|| "default".to_owned())
    }

    async fn degraded_mode(&self) -> String {
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || {
            profile_config::read_config(&profile)
                .ok()
                .map(|source| parse_terminal_config(&source))
                .unwrap_or_default()
                .degraded_mode
        })
        .await
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
    }

    fn shell_state(
        &self,
        key: &str,
        backend_name: &str,
        config: &TerminalConfig,
        excluded_names: &BTreeSet<String>,
    ) -> Arc<ShellState> {
        if let Ok(mut guard) = self.shell.lock() {
            if let Some((cached_key, shell)) = guard.as_ref()
                && cached_key == key
            {
                return Arc::clone(shell);
            }
            let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
            let temp_dir = resolve_terminal_temp_dir(&config.temp_dir, backend_name, &self.profile);
            let persist_env = match backend_name {
                "local" => config.local_persistent && config.persistent_shell,
                "ssh" => config.ssh_persistent,
                _ => config.persistent_shell,
            };
            let (snapshot_path, durable) = if backend_name == "local" {
                let session_key = self
                    .session_key
                    .lock()
                    .ok()
                    .map(|key| key.clone())
                    .unwrap_or_default();
                let stable = stable_shell_snapshot_path(
                    &self.profile,
                    key,
                    &session_key,
                    config.local_persistent && config.persistent_shell,
                );
                match stable {
                    Some(path) => (path.display().to_string(), persist_env),
                    None => (
                        temp_dir
                            .join(format!("hermes-snap-{id}.sh"))
                            .display()
                            .to_string(),
                        false,
                    ),
                }
            } else {
                (
                    temp_dir
                        .join(format!("hermes-snap-{id}.sh"))
                        .display()
                        .to_string(),
                    false,
                )
            };
            let mut shell = ShellState::new(id, snapshot_path, persist_env)
                .with_durable(durable)
                .with_excluded_names(excluded_names.iter().cloned())
                .with_secret_names(
                    hermes_config::credentials::ProfileEnv::load(&self.profile)
                        .names()
                        .into_iter()
                        .filter(|name| {
                            let mut chars = name.chars();
                            matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
                                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        }),
                );
            if backend_name == "local" {
                let home = std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/"));
                let init_files = resolve_shell_init_files(
                    &config.shell_init_files,
                    config.auto_source_bashrc,
                    &home,
                    |name| std::env::var(name).ok(),
                    cfg!(windows),
                );
                shell = shell.with_init_files(init_files);
            }
            let shell = Arc::new(shell);
            *guard = Some((key.to_owned(), Arc::clone(&shell)));
            return shell;
        }
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        Arc::new(
            ShellState::new(
                id.clone(),
                std::env::temp_dir()
                    .join(format!("hermes-snap-{id}.sh"))
                    .display()
                    .to_string(),
                false,
            )
            .with_excluded_names(excluded_names.iter().cloned()),
        )
    }

    fn new_spill_path(&self) -> Option<PathBuf> {
        static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);
        let directory = self.profile.join("cache").join("terminal-output");
        prune_spills(&directory, SystemTime::now());
        let stamp = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
        Some(directory.join(format!("out-{stamp}-{}-{seq:x}.log", std::process::id())))
    }
}

/// Deterministic, private per-profile snapshot path for local sessions: exports survive a host
/// restart (reopened by the same backend/config + session scope) while credential values never
/// enter the file (they travel only through the in-memory handoff).
fn stable_shell_snapshot_path(
    profile: &Path,
    backend_key: &str,
    session_key: &str,
    persist_env: bool,
) -> Option<PathBuf> {
    if !persist_env {
        return None;
    }
    let directory = profile.join("cache").join("terminal").join("shell-state");
    fs::create_dir_all(&directory).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    }
    let digest = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(backend_key.as_bytes());
        hasher.update([0]);
        hasher.update(session_key.as_bytes());
        let bytes = hasher.finalize();
        bytes
            .iter()
            .take(12)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    prune_shell_snapshots(&directory, SystemTime::now());
    Some(directory.join(format!("hermes-snap-{digest}.sh")))
}

/// Remove durable shell snapshots older than seven days (`hermes-snap-*.sh`).
fn prune_shell_snapshots(directory: &Path, now: SystemTime) {
    const MAX_AGE_SECONDS: u64 = 7 * 86400;
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("hermes-snap-") || !name.ends_with(".sh") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age.as_secs() > MAX_AGE_SECONDS)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Ok(guard) = self.shell.lock()
            && let Some((_, shell)) = guard.as_ref()
            && !shell.is_durable()
        {
            let path = Path::new(shell.snapshot_path());
            let _ = fs::remove_file(path);
            if let Some(parent) = path.parent()
                && let Some(name) = path.file_name().and_then(|name| name.to_str())
                && let Ok(entries) = fs::read_dir(parent)
            {
                for entry in entries.flatten() {
                    let entry_name = entry.file_name();
                    let entry_name = entry_name.to_string_lossy();
                    if entry_name.starts_with(&format!("{name}.tmp.")) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

fn usable_cwd(cwd: &Path, fallback: &Path) -> PathBuf {
    if cwd.is_dir() {
        return cwd.to_path_buf();
    }
    let mut current = cwd.parent();
    while let Some(parent) = current {
        if parent.is_dir() {
            return parent.to_path_buf();
        }
        current = parent.parent();
    }
    fallback.to_path_buf()
}

fn fatal_error_result(reason: &str) -> String {
    json!({
        "output": "",
        "exit_code": -1,
        "error": crate::redact::file_line(&format!("Failed to execute command: {reason}")),
        "status": "error",
    })
    .to_string()
}

fn backend_failure_with_mode(error: ExecError, fail: bool) -> String {
    match error {
        ExecError::Unavailable { reason, hint } => {
            if fail {
                let message = format!("{reason} {hint}").trim().to_owned();
                fatal_error_result(&message)
            } else {
                degraded_result(&reason, &hint)
            }
        }
        other => error_json(&crate::redact::file_line(&other.to_string()), None),
    }
}

fn backend_run_failure(error: io::Error, fail: bool) -> String {
    if let Some(ExecError::Unavailable { reason, hint }) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ExecError>())
    {
        if fail {
            let message = format!("{reason} {hint}").trim().to_owned();
            return fatal_error_result(&message);
        }
        return degraded_result(reason, hint);
    }
    error_json(
        &crate::redact::file_line(&format!("Command execution failed: {error}")),
        None,
    )
}

fn degraded_result(reason: &str, hint: &str) -> String {
    json!({
        "output": "",
        "exit_code": -1,
        "status": "degraded",
        "reason": crate::redact::file_line(reason),
        "retry_hint": hint,
        "error": crate::redact::file_line(&format!("Terminal backend degraded: {reason}")),
    })
    .to_string()
}

const SILENT_BACKGROUND_HINT: &str = "background=true without notify_on_complete=true means this process runs SILENTLY — you will not be told when it exits. If this is a bounded task (test suite, build, CI poller, deploy, anything with a defined end), you almost certainly wanted notify_on_complete=true so the system pings you on exit. Re-launch with notify_on_complete=true, or call process_manage(action='poll') / process_manage(action='wait') yourself to learn the outcome. Only ignore this hint for genuine long-lived processes that never exit (servers, watchers, daemons).";

const ASYNC_UNSUPPORTED_NOTE: &str = "notify_on_complete / watch_patterns are not available in this session — it cannot receive an async completion after the turn ends (a one-shot runner such as `hermes -z`, a /bg background task, a cron job, a Kanban worker, a hosted agent, or a stateless HTTP endpoint). The process is running in the background; retrieve its result with process_manage(action='poll') or process_manage(action='wait').";

const PROMOTED_NOTE_POLL_ONLY: &str = "Requested foreground timeout {requested}s exceeds the {cap}s cap, so this command was started as a tracked background process instead of being refused. Do NOT re-run it. This session cannot receive completion notifications, so poll it with process_manage(action=\"poll\", session_id=...) until it exits.";

const SUBAGENT_NOTIFY_NOTE: &str = "You are a subagent: this process's completion notice will NOT reach your parent, and the process is killed when you finish. Before you finish, either wait for it (process_manage wait), kill it, or hand it to your parent with process_manage(action='handoff', session_id=..., data='<purpose>') so the parent receives its completion. For CI watchers prefer returning the fact (PR number, SHA) and letting the parent watch.";

const PTY_DISABLED_REASON: &str = "PTY disabled for this command because it expects piped stdin/EOF (for example gh auth login --with-token). For local background processes, call process_manage(action='close') after writing so it receives EOF.";

/// Upstream's `_command_requires_pipe_stdin`: `gh auth login --with-token` waits for EOF on
/// piped stdin, which a PTY would keep open after `submit`.
fn command_requires_pipe_stdin(command: &str) -> bool {
    let normalized = command
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    normalized.starts_with("gh auth login") && normalized.contains("--with-token")
}

impl Terminal {
    /// `spawn_background_process`: start a tracked process and return its result. No
    /// notification can reach a later turn here, so `notify` and patterns are reported as
    /// unsupported, as upstream does for a session without async delivery.
    #[allow(clippy::too_many_arguments)]
    fn spawn_background(
        &self,
        backend: &Arc<dyn ExecBackend>,
        command: &str,
        cwd: &Path,
        options: &Background,
        approval: Option<String>,
        session_env: &[(String, String)],
        session_env_remove: &[String],
    ) -> String {
        let pty_disabled = options.pty && command_requires_pipe_stdin(command);
        let effective_pty = options.pty && !pty_disabled;
        let async_ok = self.registry.async_notifications();
        let delegated = self.registry.delegated_child();
        let mut route = self.registry.route();
        if async_ok && route.interval <= 0 && !route.platform.is_empty() {
            route.interval = 5;
        }
        let wants_notify = options.notify || options.heartbeat > 0;
        let spawn_options = SpawnOptions {
            notify_on_complete: async_ok && wants_notify,
            watch_patterns: if async_ok {
                options.watch_patterns.clone()
            } else {
                Vec::new()
            },
            heartbeat_seconds: if async_ok && !delegated {
                options.heartbeat
            } else {
                0
            },
            persist_on_release: options.persist,
            output_log: self.registry.profile_path().is_some()
                && !effective_pty
                && backend.name() == "local",
            session_key: self.registry.session_key().to_owned(),
            parent_session_id: self.registry.parent_session_id(),
            route,
            env: session_env.to_vec(),
            env_remove: session_env_remove.to_vec(),
        };
        let process = match self.registry.spawn_with_options(
            backend,
            command,
            cwd,
            effective_pty,
            spawn_options,
        ) {
            Ok(process) => process,
            Err(error) => {
                return json!({
                    "output": "",
                    "exit_code": -1,
                    "error": background::redact(&format!("Failed to start background process: {error}")),
                })
                .to_string();
            }
        };
        let mut result = json!({
            "output": "Background process started",
            "session_id": process.id(),
            "pid": process.pid(),
            "exit_code": 0,
            "error": null,
        });
        if let Some(note) = approval {
            result["approval"] = json!(note);
        }
        if pty_disabled {
            result["pty_note"] = json!(PTY_DISABLED_REASON);
        }
        if !options.notify && !options.patterns {
            result["hint"] = json!(SILENT_BACKGROUND_HINT);
        }
        if async_ok {
            if wants_notify {
                if delegated {
                    result["notify_on_complete"] = json!(false);
                    result["subagent_note"] = json!(SUBAGENT_NOTIFY_NOTE);
                } else {
                    result["notify_on_complete"] = json!(true);
                    if options.heartbeat > 0 {
                        result["heartbeat_seconds"] = json!(process.heartbeat_seconds());
                    }
                }
            }
            if options.patterns {
                result["watch_patterns"] = json!(process.watch_patterns());
            }
        } else {
            if options.notify || options.patterns {
                result["notify_on_complete"] = json!(false);
                result["notify_unsupported"] = json!(ASYNC_UNSUPPORTED_NOTE);
            }
            if options.heartbeat > 0 {
                result["heartbeat_ignored"] = json!(
                    "heartbeat needs notify=true delivery, which this session cannot receive"
                );
            }
        }
        if let Some(requested) = options.promoted_from {
            result["promoted_from_foreground"] = json!(
                PROMOTED_NOTE_POLL_ONLY
                    .replace("{requested}", &requested.to_string())
                    .replace("{cap}", &foreground_max_timeout().to_string())
            );
        }
        result.to_string()
    }
}

fn unattended_message(context: ApprovalContext, description: &str) -> String {
    let (clause, scope, key) = context.clause();
    format!(
        "BLOCKED: Command flagged as dangerous ({description}) but {clause}. Find an alternative approach that avoids this command. To allow dangerous commands {scope}, set approvals.{key}: approve in config.yaml."
    )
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

/// Upstream's `truncate_head_tail`: 40 percent head, 60 percent tail, notice on top.
/// `omitted_extra` counts characters the bounded capture already dropped.
pub fn truncate(text: &str, limit: usize, omitted_extra: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len() + omitted_extra;
    if total <= limit {
        return text.to_owned();
    }
    let head = limit * 4 / 10;
    let tail = limit - head;
    let head_text: String = chars.iter().take(head).collect();
    let tail_text: String = chars[chars.len().saturating_sub(tail)..].iter().collect();
    let omitted = total - head - tail;
    format!(
        "{head_text}\n\n... [OUTPUT TRUNCATED - {} chars omitted out of {} total] ...\n\n{tail_text}",
        thousands(omitted),
        thousands(total)
    )
}

fn signal_note(code: i64) -> Option<String> {
    let notes: &[(i64, &str)] = &[
        (3, "SIGQUIT (quit from keyboard)"),
        (
            4,
            "SIGILL (illegal instruction — corrupt binary or wrong architecture)",
        ),
        (
            6,
            "SIGABRT (abort — assertion failure, fatal runtime error, or glibc abort)",
        ),
        (
            7,
            "SIGBUS (bus error — misaligned or unmapped memory access)",
        ),
        (
            8,
            "SIGFPE (fatal arithmetic error, e.g. integer division by zero)",
        ),
        (
            9,
            "SIGKILL — often the kernel OOM killer on memory exhaustion, or an explicit kill -9",
        ),
        (11, "SIGSEGV (segmentation fault — the program crashed)"),
        (
            13,
            "SIGPIPE (wrote to a closed pipe — e.g. output piped to a reader that exited)",
        ),
        (
            15,
            "SIGTERM (terminated — kill/timeout or shutdown requested it to stop)",
        ),
        (24, "SIGXCPU (CPU time limit exceeded)"),
        (25, "SIGXFSZ (file size limit exceeded)"),
    ];
    let find = |signal: i64| {
        notes
            .iter()
            .find(|(number, _)| *number == signal)
            .map(|(_, note)| *note)
    };
    if code < 0 {
        let signal = -code;
        if signal == 2 {
            return None;
        }
        return Some(match find(signal) {
            Some(note) => format!("Command terminated by signal {signal}: {note}"),
            None => format!("Command terminated by signal {signal}"),
        });
    }
    if code > 128
        && let Some(note) = find(code - 128)
    {
        return Some(format!(
            "Exit code {code} usually means the command was terminated by signal {}: {note}",
            code - 128
        ));
    }
    None
}

fn exit_meaning(command: &str, code: i64) -> Option<String> {
    if code == 0 {
        return None;
    }
    if let Some(note) = signal_note(code) {
        return Some(note);
    }
    let last = command
        .split(['|', ';', '&'])
        .map(str::trim)
        .rfind(|segment| !segment.is_empty())
        .unwrap_or(command);
    let base = last
        .split_whitespace()
        .find(|word| !word.contains('=') || word.starts_with('-'))
        .and_then(|word| word.rsplit('/').next())
        .unwrap_or("");
    let note = match (base, code) {
        ("grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack", 1) => "No matches found (not an error)",
        ("diff" | "colordiff", 1) => "Files differ (expected, not an error)",
        ("test" | "[", 1) => "Condition evaluated to false (expected, not an error)",
        ("find", 1) => "Some directories were inaccessible (partial results may still be valid)",
        ("curl", 6) => "Could not resolve host",
        ("curl", 7) => "Failed to connect to host",
        ("curl", 22) => "HTTP response code indicated error (e.g. 404, 500)",
        ("curl", 28) => "Operation timed out",
        ("git", 1) => "Non-zero exit (often normal — e.g. 'git diff' returns 1 when files differ)",
        _ => return None,
    };
    Some(note.to_owned())
}

fn redact_lines(text: &str, command: Option<&str>) -> String {
    crate::redact::redact_terminal_output(text, command, false)
}

fn sanitize_spill(path: &Path, command: Option<&str>) -> Result<(), ()> {
    let raw = fs::read_to_string(path).map_err(|_| ())?;
    let sanitized = redact_lines(&strip_ansi(&raw), command);
    let parent = path.parent().ok_or(())?;
    let temporary = tempfile::NamedTempFile::new_in(parent).map_err(|_| ())?;
    fs::write(temporary.path(), sanitized.as_bytes()).map_err(|_| ())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o600));
    }
    temporary.persist(path).map_err(|_| ())?;
    Ok(())
}

/// Truncate, strip ANSI, redact, and wrap the outcome as upstream's JSON envelope.
fn finalize(
    command: &str,
    outcome: RawOutcome,
    approval: Option<String>,
    changed_cwd: Option<String>,
    pipeline_status: Option<Vec<i64>>,
    verification: Option<(&Path, &str, &Path)>,
    sudo_cache_cleared: bool,
) -> String {
    // Strip ANSI and redact the entire capture before cutting head/tail: cutting an opaque
    // registered secret at the truncation boundary would leave fragments that match no rule.
    let output = strip_ansi(&outcome.output);
    let output = redact_lines(&output, Some(command));
    let output = truncate(&output, 50_000, outcome.dropped_chars);
    let output = output.trim().to_owned();
    let exit_note = exit_meaning(command, outcome.exit_code);
    let failure_hint = if outcome.exit_code == 0 {
        hints::annotate_masked_success(command, &output)
    } else if exit_note.is_none() {
        hints::annotate_failure(command, outcome.exit_code, &output)
    } else {
        None
    };
    let mut result = json!({
        "output": output,
        "exit_code": outcome.exit_code,
        "error": null,
    });
    if let Some(cwd) = changed_cwd {
        result["cwd"] = json!(cwd);
    }
    if let Some(statuses) = &pipeline_status
        && statuses.len() > 1
    {
        result["pipeline_status"] = json!(statuses);
    }
    if let Some((profile, session_id, cwd)) = verification {
        if let Some(evidence) = hermes_sqlite::verification_evidence::record_terminal_result(
            profile,
            command,
            cwd,
            session_id,
            outcome.exit_code,
            &output,
            pipeline_status.as_deref(),
        ) {
            result["verification_evidence"] = json!({
                "status": evidence.status,
                "kind": evidence.kind,
                "scope": evidence.scope,
                "canonical_command": evidence.canonical_command,
            });
        }
    } else {
        let _ = (&pipeline_status, &result);
    }
    let mut spill_meta = None;
    if let Some(path) = outcome.full_output_path.clone() {
        let total_chars = if outcome.output_total_chars > 0 {
            outcome.output_total_chars
        } else {
            fs::read_to_string(&path)
                .map(|text| text.chars().count())
                .unwrap_or(0)
        };
        if sanitize_spill(&path, Some(command)).is_ok() {
            let note = format!(
                "Output exceeded the capture window (head+tail shown). Full output ({} chars) saved to {} — search it with search_files or page it with read_file instead of re-running the command.",
                thousands(total_chars),
                path.display()
            );
            spill_meta = Some((total_chars, path, note));
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    if let Some((total, path, note)) = spill_meta {
        result["output_total_chars"] = json!(total);
        result["full_output_path"] = json!(path.display().to_string());
        result["truncation_note"] = json!(note);
    }
    if let Some(note) = approval {
        result["approval"] = json!(note);
    }
    if let Some(meaning) = exit_note {
        result["exit_code_meaning"] = json!(meaning);
    }
    if let Some(hint) = failure_hint {
        result["hint"] = json!(hint);
    }
    if sudo_cache_cleared {
        result["sudo_cache_cleared"] = json!(true);
    }
    result.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_password_rewrite_keeps_password_only_on_stdin() {
        let (command, stdin) = hermes_exec::transform_sudo_command("sudo id", "pw-secret", true);
        assert!(command.contains("SUDO_ASKPASS"));
        assert!(!command.contains("pw-secret"));
        assert_eq!(stdin.as_deref(), Some("pw-secret\n"));
        let (command, stdin) = hermes_exec::transform_sudo_command("echo hi", "pw-secret", true);
        assert_eq!(command, "echo hi");
        assert!(stdin.is_none());
    }

    #[test]
    fn pty_pipe_stdin_detection_matches_upstream() {
        assert!(command_requires_pipe_stdin(
            "gh auth login --hostname github.com --git-protocol https --with-token"
        ));
        assert!(command_requires_pipe_stdin(
            "  GH auth   login --with-token"
        ));
        assert!(!command_requires_pipe_stdin("gh auth login --web"));
        assert!(!command_requires_pipe_stdin(
            "echo gh auth login --with-token"
        ));
    }

    #[test]
    fn schema_matches_upstream_shape() {
        let schema = definition();
        assert_eq!(schema["name"], "terminal");
        assert_eq!(schema["parameters"]["required"], json!(["command"]));
        assert!(
            schema["parameters"]["properties"]["timeout"]["description"]
                .as_str()
                .unwrap()
                .contains("foreground max 600")
        );
    }

    #[test]
    fn truncation_keeps_head_and_tail_with_upstream_notice() {
        let text = "a".repeat(40_000) + &"b".repeat(40_000);
        let cut = truncate(&text, 50_000, 0);
        assert!(cut.starts_with(&"a".repeat(20_000)));
        assert!(cut.ends_with(&"b".repeat(30_000)));
        assert!(
            cut.contains("... [OUTPUT TRUNCATED - 30,000 chars omitted out of 80,000 total] ...")
        );
        assert_eq!(truncate("short", 50_000, 0), "short");
    }

    #[test]
    fn rejects_background_and_invalid_arguments() {
        let cwd = Path::new("/");
        for arguments in [
            json!({"command": "ls", "pty": true}),
            json!({"command": "ls", "timeout": 0}),
            json!({"command": 5}),
            json!({"command": "sleep 5 &"}),
            json!({"command": "ls", "workdir": "relative"}),
        ] {
            assert!(request(&arguments, cwd).is_err(), "{arguments}");
        }
        assert!(request(&json!({"command": "echo a && echo b 2>&1"}), cwd).is_ok());
    }

    #[test]
    fn background_and_promoted_calls_validate() {
        let cwd = Path::new("/");
        let plain = request(&json!({"command": "ls", "background": true}), cwd).unwrap();
        let options = plain.background.unwrap();
        assert!(!options.notify && !options.patterns);
        let notified = request(
            &json!({"command": "ls", "background": true, "notify": true}),
            cwd,
        )
        .unwrap();
        assert!(notified.background.unwrap().notify);
        let watched = request(
            &json!({"command": "ls", "background": true, "notify": ["ready"]}),
            cwd,
        )
        .unwrap();
        assert!(watched.background.unwrap().patterns);
        let promoted = request(&json!({"command": "ls", "timeout": 601}), cwd).unwrap();
        let options = promoted.background.unwrap();
        assert!(options.notify);
        assert_eq!(options.promoted_from, Some(601));
        assert!(
            request(&json!({"command": "ls", "timeout": 600}), cwd)
                .unwrap()
                .background
                .is_none()
        );
        // A promoted call still refuses shell-level backgrounding.
        assert!(request(&json!({"command": "nohup ls", "timeout": 601}), cwd).is_err());
    }
    #[tokio::test]
    async fn locked_skill_blocks_terminal_writes_through_the_programmatic_path() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        let skill = profile.join("skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo.\n---\nBody\n",
        )
        .unwrap();
        assert!(crate::skill_usage::set_locked(&profile, "demo", true));
        let workspace = temporary.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let terminal = Terminal::new(workspace, profile.clone());
        let call = hermes_contracts::ToolCall {
            id: "1".into(),
            name: TOOL.into(),
            arguments: json!({
                "command": format!("echo x > {}", skill.join("SKILL.md").display())
            }),
        };
        let result = terminal.invoke_programmatic(&call).await;
        let value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(value["status"], "blocked");
        assert!(value["error"].as_str().unwrap().contains("locked"));
        assert!(
            std::fs::read_to_string(skill.join("SKILL.md"))
                .unwrap()
                .contains("Body")
        );
    }

    #[test]
    fn profile_timeout_sets_the_default_for_calls_without_one() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), "terminal:\n  timeout: 42\n").unwrap();
        let terminal = Terminal::new(PathBuf::from("/"), profile);
        let request = request_with_timeout(
            &json!({"command": "ls"}),
            Path::new("/"),
            terminal.default_timeout,
        )
        .unwrap();
        assert_eq!(request.timeout, 42);
        let explicit = request_with_timeout(
            &json!({"command": "ls", "timeout": 5}),
            Path::new("/"),
            terminal.default_timeout,
        )
        .unwrap();
        assert_eq!(explicit.timeout, 5);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn docker_backend_is_resolved_from_terminal_config() {
        if std::env::var_os("HERMES_DOCKER_CHILD").is_none() {
            let temporary = tempfile::tempdir().unwrap();
            let fake = temporary.path().join("fake-docker");
            let log = temporary.path().join("calls.log");
            let script = r#"#!/bin/sh
LOG=@LOG@
{
  printf 'CALL\0'
  for a in "$@"; do printf '%s\0' "$a"; done
} >> "$LOG"
case "$1" in
version) printf 'Docker version'; exit 0 ;;
run)
  if [ "${2:-}" = "--rm" ]; then exit 0; fi
  printf 'container-123\n'; exit 0 ;;
image) printf 'null'; exit 0 ;;
ps) exit 0 ;;
inspect) printf '\n'; exit 0 ;;
exec)
  last=""
  for a in "$@"; do last="$a"; done
  body=$(printf '%s\n' "$last" | sed '1d')
  exec bash -c "$body" ;;
*) exit 0 ;;
esac
"#;
            let script = script.replace(
                "@LOG@",
                &format!("'{}'", log.to_string_lossy().replace('\'', "'\\''")),
            );
            std::fs::write(&fake, script).unwrap();
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let profile = temporary.path().join("profiles").join("research");
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join("config.yaml"),
                "terminal:\n  backend: docker\n  docker_image: test/image:from-config\n  docker_persist_across_processes: false\n  container_persistent: false\n  container_disk: 0\n  docker_network: false\n  docker_mount_cwd_to_workspace: true\n  docker_env:\n    FROM_CONFIG: from-config\n  docker_forward_env: [FROM_FORWARD]\n",
            )
            .unwrap();
            let workspace = temporary.path().join("workspace");
            std::fs::create_dir_all(workspace.join("sub")).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "terminal::tests::docker_backend_is_resolved_from_terminal_config",
                    "--nocapture",
                ])
                .env("HERMES_DOCKER_CHILD", "1")
                .env("HERMES_DOCKER_BINARY", &fake)
                .env("CHILD_PROFILE", &profile)
                .env("CHILD_WORKSPACE", &workspace)
                .env("CHILD_LOG", &log)
                .env("FROM_FORWARD", "from-host")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let log_bytes = std::fs::read(&log).unwrap_or_default();
            let log_text = String::from_utf8_lossy(&log_bytes).replace('\0', " ");
            assert!(log_text.contains("run -d"), "{log_text}");
            assert!(log_text.contains("test/image:from-config"), "{log_text}");
            assert!(log_text.contains(":/workspace"), "{log_text}");
            assert!(log_text.contains("--network=none"), "{log_text}");
            assert!(log_text.contains("hermes-agent=1"), "{log_text}");
            assert!(log_text.contains("FROM_FORWARD"), "{log_text}");
            return;
        }
        let profile = PathBuf::from(std::env::var("CHILD_PROFILE").unwrap());
        let workspace = PathBuf::from(std::env::var("CHILD_WORKSPACE").unwrap());
        let mut terminal = Terminal::new(workspace.clone(), profile);
        terminal.use_session_yolo(Arc::new(AtomicBool::new(true)));
        let call = hermes_contracts::ToolCall {
            id: "call-1".into(),
            name: "terminal".into(),
            arguments: json!({
                "command": "printf '%s:%s\\n' \"$FROM_CONFIG\" \"$FROM_FORWARD\"",
                "timeout": 5
            }),
        };
        let session = hermes_contracts::SessionId::try_from("sess-1".to_owned()).unwrap();
        terminal
            .approve(&session, &call, ApprovalContext::SingleQuery, None)
            .await;
        let result: Value = serde_json::from_str(&terminal.invoke(&call).await).unwrap();
        assert_eq!(result["exit_code"], 0, "{result}");
        assert_eq!(result["output"], "from-config:from-host", "{result}");
        assert!(result.get("error").is_none_or(Value::is_null), "{result}");
        // The mounted workspace maps a host subdirectory into /workspace.
        assert!(terminal.cwd == workspace);
    }
}
