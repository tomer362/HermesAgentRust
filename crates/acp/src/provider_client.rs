//! Subprocess-spawning ACP client / OpenAI-client provider facade.
//!
//! Mirrors the bounded provider-facing half of upstream `agent/acp_client.py`: launch resolution
//! (profile defaults + env fallbacks), the tri-state `--acp` help probe, a JSON-RPC session loop
//! over a spawned agent CLI (whole-session deadline, stderr crash text, fail-closed permission
//! answers, confined `fs/*` requests, updates streamed into text/reasoning), `list_models` with
//! vendor enablement filtering, `session/set_config_option` / legacy `session/set_model` model
//! selection, and an OpenAI-shaped completion facade.
//!
//! The transport, help probe and process lifecycle are injectable seams
//! ([`AcpProcessSpawner`], [`AcpHelpProbe`]) so tests are deterministic without spawning real
//! agent CLIs; [`SystemProcessSpawner`] + [`SystemHelpProbe`] are the production defaults.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::bridge::{OpenAiToolCall, extract_tool_calls_from_text, format_messages_as_prompt};
use crate::client::handle_server_request_with_capabilities;
use crate::protocol::PROTOCOL_VERSION;

/// Upstream default whole-session request budget (`_DEFAULT_TIMEOUT_SECONDS`).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(900);
/// Bound for the `--help` probe process.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_LINES: usize = 40;
const AUTH_REQUIRED_CODE: i32 = -32000;

/// ACP client error carrying the upstream-compatible display message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpClientError {
    message: String,
}

impl AcpClientError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for AcpClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AcpClientError {}

/// Vendor/profile customization points (upstream `ACPClient` class attributes + hooks).
pub trait AcpProviderProfile: Send + Sync {
    fn label(&self) -> &str {
        "ACP"
    }
    fn default_command(&self) -> &str {
        ""
    }
    fn default_args(&self) -> Vec<String> {
        Vec::new()
    }
    fn command_env_vars(&self) -> Vec<String> {
        Vec::new()
    }
    fn args_env_var(&self) -> Option<&str> {
        None
    }
    fn placeholder_model(&self) -> &str {
        "acp"
    }
    fn marker_base_url(&self) -> &str {
        "acp://agent"
    }
    fn missing_command_hint(&self) -> Option<&str> {
        None
    }
    fn auth_required_hint(&self) -> Option<&str> {
        None
    }
    fn unsupported_transport_hint(&self) -> &str {
        "Either install a CLI release that supports --acp, or point the provider at a working command/args pair."
    }
    /// True when an advertised model entry is unavailable to this account (vendor `_meta`).
    fn model_entry_disabled(&self, _entry: &Value) -> bool {
        false
    }
    /// Vendor-specific early-exit message; `None` keeps the generic stderr/code message.
    fn early_exit_error(&self, _stderr_text: &str) -> Option<String> {
        None
    }
}

/// Default profile used when a host has no vendor-specific subclass.
#[derive(Clone, Debug)]
pub struct GenericAcpProfile {
    pub label: String,
    pub default_command: String,
    pub default_args: Vec<String>,
    pub command_env_vars: Vec<String>,
    pub args_env_var: Option<String>,
    pub placeholder_model: String,
    pub marker_base_url: String,
    pub missing_command_hint: Option<String>,
    pub auth_required_hint: Option<String>,
}

impl Default for GenericAcpProfile {
    fn default() -> Self {
        Self {
            label: "ACP".to_owned(),
            default_command: String::new(),
            default_args: Vec::new(),
            command_env_vars: Vec::new(),
            args_env_var: None,
            placeholder_model: "acp".to_owned(),
            marker_base_url: "acp://agent".to_owned(),
            missing_command_hint: None,
            auth_required_hint: None,
        }
    }
}

impl GenericAcpProfile {
    pub fn new(command: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            default_command: command.into(),
            default_args: args,
            ..Self::default()
        }
    }
}

#[async_trait]
impl AcpProviderProfile for GenericAcpProfile {
    fn label(&self) -> &str {
        &self.label
    }
    fn default_command(&self) -> &str {
        &self.default_command
    }
    fn default_args(&self) -> Vec<String> {
        self.default_args.clone()
    }
    fn command_env_vars(&self) -> Vec<String> {
        self.command_env_vars.clone()
    }
    fn args_env_var(&self) -> Option<&str> {
        self.args_env_var.as_deref()
    }
    fn placeholder_model(&self) -> &str {
        &self.placeholder_model
    }
    fn marker_base_url(&self) -> &str {
        &self.marker_base_url
    }
    fn missing_command_hint(&self) -> Option<&str> {
        self.missing_command_hint.as_deref()
    }
    fn auth_required_hint(&self) -> Option<&str> {
        self.auth_required_hint.as_deref()
    }
}

/// Split a shell-style argument override (`shlex.split` subset: quotes and backslash escapes).
pub fn split_shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else if ch == '\\' && active == '"' {
                escaped = true;
            } else {
                current.push(ch);
            }
            started = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                started = true;
            }
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            ch if ch.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                current.push(other);
                started = true;
            }
        }
    }
    if started {
        words.push(current);
    }
    words
}

/// Resolve launch command/args from explicit values, env fallbacks and profile defaults.
pub fn resolve_launch(
    profile: &dyn AcpProviderProfile,
    explicit_command: Option<&str>,
    explicit_args: Option<&[String]>,
    env: &dyn Fn(&str) -> Option<String>,
) -> (String, Vec<String>) {
    let command = explicit_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            profile.command_env_vars().into_iter().find_map(|name| {
                env(&name)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            })
        })
        .unwrap_or_else(|| profile.default_command().trim().to_owned());
    let args = explicit_args
        .map(|args| args.to_vec())
        .or_else(|| {
            profile.args_env_var().and_then(|name| {
                let parsed = env(name)
                    .map(|value| split_shell_words(value.trim()))
                    .unwrap_or_default();
                (!parsed.is_empty()).then_some(parsed)
            })
        })
        .unwrap_or_else(|| profile.default_args());
    (command, args)
}

/// Stable child HOME: parent HOME, else USERPROFILE, else the system temp directory.
pub fn resolve_child_home(env: &dyn Fn(&str) -> Option<String>) -> String {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = env(key)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            return value;
        }
    }
    std::env::temp_dir().to_string_lossy().into_owned()
}

/// One command specification handed to an [`AcpProcessSpawner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpSpawnSpec {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Environment overrides (HOME) applied on top of the inherited environment.
    pub env: Vec<(String, String)>,
}

/// The minimal process transport the client drives. Implementations can wrap a real child
/// process (`SystemProcess`) or an in-memory scripted fake.
#[async_trait]
pub trait AcpProcess: Send {
    async fn write_line(&mut self, line: &str) -> io::Result<()>;
    async fn read_line(&mut self) -> io::Result<Option<String>>;
    fn exit_code(&mut self) -> Option<i32>;
    fn stderr_tail(&self) -> Vec<String>;
    async fn wait_exit(&mut self, timeout: Duration) -> Option<i32>;
    async fn terminate(&mut self);
}

/// Injectable process-spawn seam.
pub trait AcpProcessSpawner: Send + Sync {
    fn spawn(&self, spec: &AcpSpawnSpec) -> io::Result<Box<dyn AcpProcess>>;
}

/// Production spawner: tokio child process with piped stdio and a bounded stderr tail pump.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProcessSpawner;

impl AcpProcessSpawner for SystemProcessSpawner {
    fn spawn(&self, spec: &AcpSpawnSpec) -> io::Result<Box<dyn AcpProcess>> {
        let mut command = Command::new(&spec.command);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (name, value) in &spec.env {
            command.env(name, value);
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            let _ = child.start_kill();
            return Err(io::Error::other(
                "ACP process did not expose stdin/stdout pipes",
            ));
        };
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_task = stderr.map(|stderr| {
            let stderr_tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                            let mut tail = stderr_tail
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if tail.len() >= MAX_STDERR_LINES {
                                tail.pop_front();
                            }
                            tail.push_back(trimmed);
                        }
                    }
                }
            })
        });
        Ok(Box::new(SystemProcess {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr_tail,
            stderr_task,
        }))
    }
}

struct SystemProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl Drop for SystemProcess {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

#[async_trait]
impl AcpProcess for SystemProcess {
    async fn write_line(&mut self, line: &str) -> io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ACP process stdin is closed",
            ));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        let mut bytes = Vec::new();
        let read = self.stdout.read_until(b'\n', &mut bytes).await?;
        if read == 0 {
            return Ok(None);
        }
        if bytes.len() > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ACP frame exceeds maximum size",
            ));
        }
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .and_then(|status| status.code())
    }

    fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    async fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        match tokio::time::timeout(timeout, self.child.wait()).await {
            Ok(Ok(status)) => status.code(),
            Ok(Err(_)) => None,
            Err(_) => self.exit_code(),
        }
    }

    async fn terminate(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Injectable `--help` probe seam (`Some((returncode, stdout))`, or `None` when inconclusive).
pub trait AcpHelpProbe: Send + Sync {
    fn probe(&self, command: &str) -> Option<(i32, String)>;
}

/// Production `command --help` probe with a bounded wait.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHelpProbe;

impl AcpHelpProbe for SystemHelpProbe {
    fn probe(&self, command: &str) -> Option<(i32, String)> {
        let mut child = std::process::Command::new(command)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = std::time::Instant::now() + DEFAULT_PROBE_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut stdout = String::new();
                    if let Some(mut pipe) = child.stdout.take() {
                        use std::io::Read;
                        let _ = pipe.read_to_string(&mut stdout);
                    }
                    return Some((status.code().unwrap_or(-1), stdout));
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
    }
}

fn probe_cache() -> &'static Mutex<HashMap<String, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear the process-wide `--acp` probe cache (tests).
pub fn clear_acp_probe_cache() {
    probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// Tri-state `--acp` support probe (upstream `_acp_supported`): `Some(true)` = advertised,
/// `Some(false)` = help ran cleanly without the flag, `None` = inconclusive.
pub fn acp_supported_with_probe(
    command: &str,
    args: &[String],
    probe: &dyn AcpHelpProbe,
) -> Option<bool> {
    if !args.iter().any(|arg| arg == "--acp") {
        return Some(true);
    }
    if let Some(cached) = probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(command)
        .copied()
    {
        return Some(cached);
    }
    let (returncode, stdout) = probe.probe(command)?;
    if returncode != 0 {
        return None;
    }
    let pattern = Regex::new(r"(?:^|[\s\[])--acp(?:[\s=\],]|$)").expect("probe regex");
    let verdict = pattern.is_match(&stdout);
    probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(command.to_owned(), verdict);
    Some(verdict)
}

/// One model-selection JSON-RPC request (`session/set_config_option` or legacy `set_model`).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelSelectionRequest {
    pub method: &'static str,
    pub params: Value,
}

fn config_options_array(session: &Value) -> Result<Option<&Vec<Value>>, ()> {
    match session.get("configOptions") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(options)) => Ok(Some(options)),
        Some(_) => Err(()),
    }
}

fn find_model_option(options: &[Value]) -> Option<&Value> {
    options.iter().find(|option| {
        option.as_object().is_some_and(|object| {
            object.get("category").and_then(Value::as_str) == Some("model")
                || object.get("id").and_then(Value::as_str) == Some("model")
        })
    })
}

fn enabled_ids(
    entries: Option<&Value>,
    key: &str,
    disabled: &dyn Fn(&Value) -> bool,
) -> Vec<String> {
    let Some(entries) = entries.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let Some(value) = object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if disabled(entry) || !seen.insert(value.to_owned()) {
            continue;
        }
        out.push(value.to_owned());
    }
    out
}

/// Account-authorized model ids advertised by `session/new` (configOptions v1 or legacy models).
pub fn session_model_ids_with(session: &Value, disabled: &dyn Fn(&Value) -> bool) -> Vec<String> {
    let Ok(options) = config_options_array(session) else {
        return Vec::new();
    };
    if let Some(option) = options.and_then(|options| find_model_option(options)) {
        return enabled_ids(option.get("options"), "value", disabled);
    }
    legacy_session_model_ids_with(session, disabled)
}

fn legacy_session_model_ids_with(
    session: &Value,
    disabled: &dyn Fn(&Value) -> bool,
) -> Vec<String> {
    let entries = session
        .get("models")
        .and_then(|models| models.get("availableModels"));
    enabled_ids(entries, "modelId", disabled)
}

/// Build the model-selection request for `requested_model`, honoring the advertised model list
/// (a reported list is authoritative; unknown/disabled ids and the placeholder are not sent).
pub fn model_selection_request_with(
    session: &Value,
    requested_model: &str,
    placeholder: &str,
    disabled: &dyn Fn(&Value) -> bool,
) -> Option<ModelSelectionRequest> {
    let session_id = session
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let requested = requested_model.trim();
    if requested.is_empty() || requested == placeholder {
        return None;
    }
    let Ok(options) = config_options_array(session) else {
        return None;
    };
    if let Some(option) = options.and_then(|options| find_model_option(options)) {
        let enabled = enabled_ids(option.get("options"), "value", disabled);
        if !enabled.iter().any(|id| id == requested) {
            return None;
        }
        let config_id = option
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("model");
        return Some(ModelSelectionRequest {
            method: "session/set_config_option",
            params: json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": requested,
            }),
        });
    }
    let available = legacy_session_model_ids_with(session, disabled);
    if !available.is_empty() && !available.iter().any(|id| id == requested) {
        return None;
    }
    Some(ModelSelectionRequest {
        method: "session/set_model",
        params: json!({
            "sessionId": session_id,
            "modelId": requested,
        }),
    })
}

/// One-shot ACP completion in OpenAI-shaped pieces.
#[derive(Clone, Debug, PartialEq)]
pub struct AcpCompletion {
    pub content: String,
    pub tool_calls: Vec<OpenAiToolCall>,
    pub reasoning: Option<String>,
    pub finish_reason: String,
    pub model: String,
}

impl AcpCompletion {
    /// OpenAI chat.completion JSON shape (text/tool calls/reasoning; zeroed usage counters).
    pub fn to_openai_json(&self) -> Value {
        let tool_calls: Vec<Value> = self
            .tool_calls
            .iter()
            .map(OpenAiToolCall::to_json)
            .collect();
        let mut message = serde_json::Map::new();
        message.insert("content".to_owned(), json!(self.content));
        message.insert("tool_calls".to_owned(), Value::Array(tool_calls));
        message.insert("reasoning".to_owned(), json!(self.reasoning));
        message.insert("reasoning_content".to_owned(), json!(self.reasoning));
        message.insert("reasoning_details".to_owned(), Value::Null);
        json!({
            "id": format!("acp-{}", uuid::Uuid::new_v4().simple()),
            "object": "chat.completion",
            "created": chrono::Utc::now().timestamp(),
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": Value::Object(message),
                "finish_reason": self.finish_reason,
            }],
            "usage": {
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "total_tokens": 0,
                "prompt_tokens_details": {"cached_tokens": 0},
            },
        })
    }

    /// OpenAI stream chunks: one data chunk carrying the whole delta + finish reason and a
    /// trailing usage chunk with empty choices (upstream `completion_to_stream_chunks`).
    pub fn to_stream_chunks(&self) -> Vec<Value> {
        let tool_call_deltas = if self.tool_calls.is_empty() {
            Value::Null
        } else {
            Value::Array(
                self.tool_calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| {
                        json!({
                            "index": index,
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.arguments,
                            },
                        })
                    })
                    .collect(),
            )
        };
        let content = if self.content.is_empty() {
            Value::Null
        } else {
            json!(self.content)
        };
        let delta = json!({
            "role": "assistant",
            "content": content,
            "tool_calls": tool_call_deltas,
            "reasoning_content": self.reasoning,
            "reasoning": self.reasoning,
        });
        vec![
            json!({
                "id": format!("acp-{}", uuid::Uuid::new_v4().simple()),
                "object": "chat.completion.chunk",
                "created": chrono::Utc::now().timestamp(),
                "model": self.model,
                "choices": [{
                    "index": 0,
                    "delta": delta,
                    "finish_reason": self.finish_reason,
                }],
                "usage": Value::Null,
            }),
            json!({
                "id": format!("acp-{}", uuid::Uuid::new_v4().simple()),
                "object": "chat.completion.chunk",
                "created": chrono::Utc::now().timestamp(),
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": 0,
                    "completion_tokens": 0,
                    "total_tokens": 0,
                    "prompt_tokens_details": {"cached_tokens": 0},
                },
            }),
        ]
    }
}

/// OpenAI-shaped chat completion request handed to [`AcpClient::create_chat_completion`].
#[derive(Clone, Debug, Default)]
pub struct AcpChatCompletionRequest {
    pub model: Option<String>,
    pub messages: Vec<Value>,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
    pub timeout: Option<Duration>,
    pub stream: bool,
}

fn request_error_for(
    profile: &dyn AcpProviderProfile,
    method: &str,
    code: i32,
    message: &str,
) -> AcpClientError {
    let mut text = format!("{} {method} failed: {message}", profile.label());
    if code == AUTH_REQUIRED_CODE
        && let Some(hint) = profile.auth_required_hint()
    {
        text.push(' ');
        text.push_str(hint);
    }
    AcpClientError::new(text)
}

fn exited_error_for(
    profile: &dyn AcpProviderProfile,
    stderr: &str,
    code: Option<i32>,
) -> AcpClientError {
    if let Some(vendor) = profile.early_exit_error(stderr) {
        return AcpClientError::new(vendor);
    }
    let detail = if stderr.trim().is_empty() {
        match code {
            Some(code) => format!("exit code {code}"),
            None => "process closed".to_owned(),
        }
    } else {
        stderr.trim().to_owned()
    };
    AcpClientError::new(format!(
        "{} process exited early: {detail}",
        profile.label()
    ))
}

/// ACP stdio client facade (upstream `ACPClient`).
pub struct AcpClient {
    profile: Arc<dyn AcpProviderProfile>,
    command: String,
    args: Vec<String>,
    cwd: PathBuf,
    base_url: String,
    api_key: String,
    spawner: Arc<dyn AcpProcessSpawner>,
    probe: Arc<dyn AcpHelpProbe>,
}

impl AcpClient {
    /// Build a client with explicit launch command/args and a profile.
    pub fn with_launch(
        profile: Arc<dyn AcpProviderProfile>,
        command: impl Into<String>,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            base_url: profile.marker_base_url().to_owned(),
            api_key: profile.placeholder_model().to_owned(),
            profile,
            command: command.into(),
            args,
            cwd,
            spawner: Arc::new(SystemProcessSpawner),
            probe: Arc::new(SystemHelpProbe),
        }
    }

    /// Resolve command/args from profile defaults + environment variables, then build a client.
    pub fn from_profile(
        profile: Arc<dyn AcpProviderProfile>,
        cwd: PathBuf,
    ) -> Result<Self, AcpClientError> {
        let env = |name: &str| std::env::var(name).ok();
        let (command, args) = resolve_launch(profile.as_ref(), None, None, &env);
        if command.trim().is_empty() {
            return Err(AcpClientError::new(format!(
                "Could not start {} command '': {}",
                profile.label(),
                Self::missing_hint(profile.as_ref())
            )));
        }
        Ok(Self::with_launch(profile, command, args, cwd))
    }

    pub fn with_spawner(mut self, spawner: Arc<dyn AcpProcessSpawner>) -> Self {
        self.spawner = spawner;
        self
    }

    pub fn with_probe(mut self, probe: Arc<dyn AcpHelpProbe>) -> Self {
        self.probe = probe;
        self
    }

    pub fn profile(&self) -> &Arc<dyn AcpProviderProfile> {
        &self.profile
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    fn missing_hint(profile: &dyn AcpProviderProfile) -> String {
        if let Some(hint) = profile.missing_command_hint() {
            return hint.to_owned();
        }
        let vars = profile.command_env_vars();
        if vars.is_empty() {
            "Install the agent CLI.".to_owned()
        } else {
            format!("Install the agent CLI or set {}.", vars.join("/"))
        }
    }

    fn check_support(&self) -> Result<(), AcpClientError> {
        if acp_supported_with_probe(&self.command, &self.args, self.probe.as_ref()) == Some(false) {
            let preview = if self.args.is_empty() {
                "(none)".to_owned()
            } else {
                self.args
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            return Err(AcpClientError::new(format!(
                "ACP transport not supported by '{}': `{preview}` is rejected as an unknown option. This usually means the CLI is an older release (e.g. Claude Code v2.x) or a different tool than expected. {}",
                self.command,
                self.profile.unsupported_transport_hint()
            )));
        }
        Ok(())
    }

    fn spawn_spec(&self) -> AcpSpawnSpec {
        let home = std::env::var("HOME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| resolve_child_home(&|name| std::env::var(name).ok()));
        let mut env = vec![("HOME".to_owned(), home.clone())];
        if cfg!(windows)
            && !std::env::var("USERPROFILE")
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        {
            env.push(("USERPROFILE".to_owned(), home));
        }
        AcpSpawnSpec {
            command: self.command.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            env,
        }
    }

    async fn open_session(
        &self,
        timeout: Duration,
        allow_file_requests: bool,
    ) -> Result<Session, AcpClientError> {
        self.check_support()?;
        let spec = self.spawn_spec();
        let process = self.spawner.spawn(&spec).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                AcpClientError::new(format!(
                    "Could not start {} command '{}'. {}",
                    self.profile.label(),
                    self.command,
                    Self::missing_hint(self.profile.as_ref())
                ))
            } else {
                AcpClientError::new(format!(
                    "Could not start {} command '{}': {error}",
                    self.profile.label(),
                    self.command
                ))
            }
        })?;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut session = Session {
            profile: Arc::clone(&self.profile),
            process,
            cwd: self.cwd.clone(),
            next_id: 1,
            deadline,
            allow_file_requests,
            session: json!({}),
        };
        let initialize = session
            .request(
                "initialize",
                initialize_params(),
                &mut String::new(),
                &mut String::new(),
            )
            .await;
        if let Err(error) = initialize {
            session.close().await;
            return Err(error);
        }
        let created = match session
            .request(
                "session/new",
                json!({
                    "cwd": self.cwd.to_string_lossy(),
                    "mcpServers": [],
                }),
                &mut String::new(),
                &mut String::new(),
            )
            .await
        {
            Ok(value) => value.unwrap_or_else(|| json!({})),
            Err(error) => {
                session.close().await;
                return Err(error);
            }
        };
        let has_session_id = created
            .get("sessionId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        if !has_session_id {
            session.close().await;
            return Err(AcpClientError::new(format!(
                "{} did not return a sessionId.",
                self.profile.label()
            )));
        }
        session.session = created;
        Ok(session)
    }

    /// Models advertised by a short-lived authenticated session, with vendor enablement filtering.
    pub async fn list_models(&self, timeout: Duration) -> Result<Vec<String>, AcpClientError> {
        let session = self.open_session(timeout, false).await?;
        let models = self.session_model_ids(&session.session);
        session.close().await;
        Ok(models)
    }

    pub fn session_model_ids(&self, session: &Value) -> Vec<String> {
        session_model_ids_with(session, &|entry| self.profile.model_entry_disabled(entry))
    }

    pub fn model_selection_request(
        &self,
        session: &Value,
        requested_model: &str,
    ) -> Option<ModelSelectionRequest> {
        model_selection_request_with(
            session,
            requested_model,
            self.profile.placeholder_model(),
            &|entry| self.profile.model_entry_disabled(entry),
        )
    }

    /// Run one prompt through a short-lived ACP session and collect text/reasoning chunks.
    pub async fn run_prompt(
        &self,
        prompt_text: &str,
        timeout: Duration,
        model: Option<&str>,
    ) -> Result<(String, String), AcpClientError> {
        let mut session = self.open_session(timeout, true).await?;
        let result = self.run_prompt_in(&mut session, prompt_text, model).await;
        session.close().await;
        result
    }

    async fn run_prompt_in(
        &self,
        session: &mut Session,
        prompt_text: &str,
        model: Option<&str>,
    ) -> Result<(String, String), AcpClientError> {
        let requested = model.unwrap_or("").trim();
        if !requested.is_empty()
            && requested != self.profile.placeholder_model()
            && let Some(selection) = self.model_selection_request(&session.session, requested)
        {
            // Model selection degrades to the session default (upstream behavior).
            let _ = session
                .request(
                    selection.method,
                    selection.params,
                    &mut String::new(),
                    &mut String::new(),
                )
                .await;
        }
        let session_id = session
            .session
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut text = String::new();
        let mut reasoning = String::new();
        session
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": [{"type": "text", "text": prompt_text}],
                }),
                &mut text,
                &mut reasoning,
            )
            .await?;
        Ok((text, reasoning))
    }

    /// Run an OpenAI-shaped completion (bridge prompt + tool-call extraction).
    pub async fn complete(
        &self,
        model: Option<&str>,
        messages: &[Value],
        tools: Option<&Value>,
        tool_choice: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<AcpCompletion, AcpClientError> {
        let prompt = format_messages_as_prompt(messages, tools, tool_choice, None);
        let timeout = timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        let (text, reasoning) = self.run_prompt(&prompt, timeout, model).await?;
        let (tool_calls, cleaned) = extract_tool_calls_from_text(&text);
        let finish_reason = if tool_calls.is_empty() {
            "stop".to_owned()
        } else {
            "tool_calls".to_owned()
        };
        Ok(AcpCompletion {
            content: cleaned,
            tool_calls,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            finish_reason,
            model: model
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| self.profile.placeholder_model().to_owned()),
        })
    }

    /// OpenAI-client facade entry point: returns completion JSON (or stream chunks when
    /// `request.stream` is true, matching upstream's `create` return shape).
    pub async fn create_chat_completion(
        &self,
        request: AcpChatCompletionRequest,
    ) -> Result<Value, AcpClientError> {
        let completion = self
            .complete(
                request.model.as_deref(),
                &request.messages,
                request.tools.as_ref(),
                request.tool_choice.as_ref(),
                request.timeout,
            )
            .await?;
        if request.stream {
            Ok(Value::Array(completion.to_stream_chunks()))
        } else {
            Ok(completion.to_openai_json())
        }
    }
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {"fs": {"readTextFile": true, "writeTextFile": true}},
        "clientInfo": {
            "name": "hermes-agent",
            "title": "Hermes Agent",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

struct Session {
    profile: Arc<dyn AcpProviderProfile>,
    process: Box<dyn AcpProcess>,
    cwd: PathBuf,
    next_id: u64,
    deadline: tokio::time::Instant,
    allow_file_requests: bool,
    session: Value,
}

impl Session {
    async fn close(mut self) {
        self.process.terminate().await;
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        text_parts: &mut String,
        reasoning_parts: &mut String,
    ) -> Result<Option<Value>, AcpClientError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&frame)
            .map_err(|error| AcpClientError::new(format!("serialize ACP frame: {error}")))?;
        if let Err(error) = self.process.write_line(&line).await {
            let recoverable = error.kind() == io::ErrorKind::BrokenPipe
                || error.raw_os_error() == Some(22)
                || error.kind() == io::ErrorKind::InvalidInput;
            if recoverable {
                let exit = self.process.wait_exit(Duration::from_millis(500)).await;
                let code = exit.or_else(|| self.process.exit_code());
                if code.is_some() {
                    let stderr = self.process.stderr_tail().join("\n");
                    return Err(exited_error_for(self.profile.as_ref(), &stderr, code));
                }
            }
            return Err(AcpClientError::new(format!(
                "{} {method} request failed: {error}",
                self.profile.label()
            )));
        }
        loop {
            let remaining = self
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(AcpClientError::new(format!(
                    "Timed out waiting for {} response to {method}.",
                    self.profile.label()
                )));
            }
            let read = tokio::time::timeout(remaining, self.process.read_line()).await;
            let line = match read {
                Err(_) => {
                    return Err(AcpClientError::new(format!(
                        "Timed out waiting for {} response to {method}.",
                        self.profile.label()
                    )));
                }
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => {
                    let stderr = self.process.stderr_tail().join("\n");
                    let code = self.process.exit_code();
                    return Err(exited_error_for(self.profile.as_ref(), &stderr, code));
                }
                Ok(Err(error)) => {
                    let stderr = self.process.stderr_tail().join("\n");
                    if let Some(code) = self.process.exit_code() {
                        return Err(exited_error_for(self.profile.as_ref(), &stderr, Some(code)));
                    }
                    return Err(AcpClientError::new(format!(
                        "{} {method} read failed: {error}",
                        self.profile.label()
                    )));
                }
            };
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if let Some(message_method) = message.get("method").and_then(Value::as_str) {
                self.handle_server_message(message_method, &message, text_parts, reasoning_parts)
                    .await?;
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603) as i32;
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("request failed");
                return Err(request_error_for(self.profile.as_ref(), method, code, text));
            }
            return Ok(message.get("result").cloned());
        }
    }

    async fn handle_server_message(
        &mut self,
        method: &str,
        message: &Value,
        text_parts: &mut String,
        reasoning_parts: &mut String,
    ) -> Result<(), AcpClientError> {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method == "session/update" {
            let update = params.get("update").cloned().unwrap_or(Value::Null);
            let kind = update
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content = update.get("content");
            let text = content
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !text.is_empty() {
                match kind {
                    "agent_message_chunk" => text_parts.push_str(text),
                    "agent_thought_chunk" => reasoning_parts.push_str(text),
                    _ => {}
                }
            }
            return Ok(());
        }
        let Some(message_id) = message.get("id").cloned() else {
            return Ok(());
        };
        let response = if method == "session/request_permission" {
            json!({
                "jsonrpc": "2.0",
                "id": message_id,
                "result": {"outcome": {"outcome": "cancelled"}},
            })
        } else if method == "fs/read_text_file" || method == "fs/write_text_file" {
            if !self.allow_file_requests {
                json!({
                    "jsonrpc": "2.0",
                    "id": message_id,
                    "error": {
                        "code": -32601,
                        "message": "File access is unavailable during model discovery.",
                    },
                })
            } else {
                match handle_server_request_with_capabilities(
                    method, &params, &self.cwd, true, None,
                ) {
                    Ok(result) => json!({
                        "jsonrpc": "2.0",
                        "id": message_id,
                        "result": result,
                    }),
                    Err(error) => json!({
                        "jsonrpc": "2.0",
                        "id": message_id,
                        "error": {"code": error.code, "message": error.message},
                    }),
                }
            }
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": message_id,
                "error": {
                    "code": -32601,
                    "message": format!(
                        "ACP client method '{method}' is not supported by Hermes yet."
                    ),
                },
            })
        };
        let line = serde_json::to_string(&response)
            .map_err(|error| AcpClientError::new(format!("serialize ACP response: {error}")))?;
        self.process
            .write_line(&line)
            .await
            .map_err(|error| AcpClientError::new(format!("write ACP response: {error}")))
    }
}
