//! Synchronous LSP client over stdio, ported from `agent/lsp/client.py`.
//!
//! One child process per `(server, workspace_root)`, a reader thread that
//! dispatches responses/notifications/server requests, and freshness tracked
//! by document version (pushes and pulls are tagged with the version they
//! describe, so stale pushes never masquerade as a verdict).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::protocol::{
    ERROR_METHOD_NOT_FOUND, MessageKind, RpcError, classify_message, make_error_response,
    make_notification, make_request, make_response, read_message, write_message,
};

pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(45);
pub const DIAGNOSTICS_DOCUMENT_WAIT: Duration = Duration::from_secs(5);
pub const DIAGNOSTICS_FULL_WAIT: Duration = Duration::from_secs(10);
pub const DIAGNOSTICS_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

pub fn file_uri(path: &Path) -> String {
    let absolute = absolute_path(path);
    let mut raw = absolute.to_string_lossy().into_owned();
    if cfg!(windows) {
        raw = raw.replace('\\', "/");
        if !raw.starts_with('/') {
            raw.insert(0, '/');
        }
    }
    let mut encoded = String::from("file://");
    for byte in raw.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '/' | ':') {
            encoded.push(ch);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub fn uri_to_path(uri: &str) -> PathBuf {
    let Some(raw) = uri.strip_prefix("file://") else {
        return PathBuf::from(uri);
    };
    let mut bytes = Vec::with_capacity(raw.len());
    let raw_bytes = raw.as_bytes();
    let mut index = 0;
    while index < raw_bytes.len() {
        if raw_bytes[index] == b'%'
            && index + 2 < raw_bytes.len()
            && let Ok(value) = u8::from_str_radix(&raw[index + 1..index + 3], 16)
        {
            bytes.push(value);
            index += 3;
            continue;
        }
        bytes.push(raw_bytes[index]);
        index += 1;
    }
    let mut decoded = String::from_utf8_lossy(&bytes).into_owned();
    if cfg!(windows) && decoded.starts_with('/') && decoded.len() > 2 {
        let bytes = decoded.as_bytes();
        if bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
            decoded.remove(0);
        }
    }
    PathBuf::from(decoded)
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

/// `text` as `Path.read_text(encoding="utf-8-sig", errors="replace")` returns
/// it (BOM stripped, CRLF/CR normalized to LF).
pub fn as_disk_read(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn end_position(text: &str) -> Value {
    if text.is_empty() {
        return json!({"line": 0, "character": 0});
    }
    let lines: Vec<&str> = text.lines().collect();
    if text.ends_with('\n') || text.ends_with('\r') {
        return json!({"line": lines.len(), "character": 0});
    }
    let last = lines.last().copied().unwrap_or("");
    let character = last.encode_utf16().count();
    json!({"line": lines.len().saturating_sub(1), "character": character})
}

#[derive(Clone, Debug)]
struct DocState {
    version: i64,
    text: String,
    push: Vec<Value>,
    pull: Vec<Value>,
    push_version: i64,
    pull_version: i64,
    seed_seen: bool,
}

impl DocState {
    fn new(version: i64, text: String) -> Self {
        Self {
            version,
            text,
            push: Vec::new(),
            pull: Vec::new(),
            push_version: -1,
            pull_version: -1,
            seed_seen: false,
        }
    }

    fn fresh_push(&self, version: Option<i64>) -> bool {
        self.push_version >= version.unwrap_or(self.version)
    }

    fn fresh_pull(&self, version: Option<i64>) -> bool {
        self.pull_version >= version.unwrap_or(self.version)
    }

    fn fresh(&self, version: Option<i64>) -> bool {
        self.fresh_push(version) || self.fresh_pull(version)
    }
}

struct SharedState {
    docs: HashMap<PathBuf, DocState>,
    pending: HashSet<u64>,
    responses: HashMap<u64, Result<Value, RpcError>>,
    push_counter: u64,
    closed: bool,
}

struct ClientShared {
    state: Mutex<SharedState>,
    condvar: Condvar,
    stdin: Mutex<ChildStdin>,
    seed_first_push: bool,
    init_options: Value,
    workspace_root: PathBuf,
}

impl ClientShared {
    fn write_json(&self, message: &Value) -> Result<(), RpcError> {
        let result = {
            let mut stdin = self
                .stdin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            write_message(&mut *stdin, message)
        };
        if result.is_err() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            self.condvar.notify_all();
        }
        result
    }

    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        self.condvar.notify_all();
    }

    fn config_section(&self, item: &Value) -> Value {
        let Some(section) = item.get("section").and_then(Value::as_str) else {
            return if self.init_options.is_null() {
                Value::Null
            } else {
                self.init_options.clone()
            };
        };
        if section.is_empty() || self.init_options.is_null() {
            return if self.init_options.is_null() {
                Value::Null
            } else {
                self.init_options.clone()
            };
        }
        let mut current = &self.init_options;
        for part in section.split('.') {
            let Some(next) = current.get(part) else {
                return Value::Null;
            };
            current = next;
        }
        current.clone()
    }

    fn handle_server_request(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "window/workDoneProgress/create"
            | "client/registerCapability"
            | "client/unregisterCapability"
            | "workspace/diagnostic/refresh" => Ok(Value::Null),
            "workspace/workspaceFolders" => {
                let name = self
                    .workspace_root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.workspace_root.display().to_string());
                Ok(json!([{
                    "name": name,
                    "uri": file_uri(&self.workspace_root),
                }]))
            }
            "workspace/configuration" => {
                let Some(items) = params.get("items").and_then(Value::as_array) else {
                    return Ok(json!([Value::Null]));
                };
                Ok(Value::Array(
                    items.iter().map(|item| self.config_section(item)).collect(),
                ))
            }
            other => Err((ERROR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        }
    }

    fn handle_publish_diagnostics(&self, params: &Value) {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return;
        };
        let diagnostics = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let version = params.get("version").and_then(Value::as_i64);
        let path = uri_to_path(uri);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let doc = state
            .docs
            .entry(path)
            .or_insert_with(|| DocState::new(-1, String::new()));
        let is_seed = self.seed_first_push && !doc.seed_seen;
        doc.seed_seen = true;
        doc.push = diagnostics;
        if is_seed {
            return;
        }
        doc.push_version = version.unwrap_or(doc.version);
        state.push_counter = state.push_counter.wrapping_add(1);
        drop(state);
        self.condvar.notify_all();
    }
}

fn reader_loop(shared: Arc<ClientShared>, stdout: std::process::ChildStdout) {
    let mut reader = BufReader::new(stdout);
    loop {
        let message = match read_message(&mut reader) {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(_) => break,
        };
        match classify_message(&message) {
            MessageKind::Response => {
                let Some(id) = message.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let response = if let Some(error) = message.get("error") {
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned();
                    Err(RpcError::Lsp {
                        code,
                        message: detail,
                    })
                } else {
                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                };
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.pending.remove(&id) {
                    state.responses.insert(id, response);
                    drop(state);
                    shared.condvar.notify_all();
                }
            }
            MessageKind::Request => {
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let reply = match shared.handle_server_request(method, &params) {
                    Ok(result) => make_response(id, result),
                    Err((code, detail)) => make_error_response(id, code, &detail),
                };
                let _ = shared.write_json(&reply);
            }
            MessageKind::Notification => {
                if message.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
                {
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    shared.handle_publish_diagnostics(&params);
                }
            }
            MessageKind::Invalid => {}
        }
    }
    shared.close();
}

pub struct LspClient {
    server_id: String,
    workspace_root: PathBuf,
    shared: Arc<ClientShared>,
    next_id: AtomicU64,
    sync_kind: std::sync::atomic::AtomicU8,
    pull_supported: AtomicBool,
    child: Mutex<Option<Child>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    stderr: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
}

impl LspClient {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        server_id: &str,
        workspace_root: &Path,
        command: &[String],
        env: &HashMap<String, String>,
        init_options: Value,
        seed_first_push: bool,
        initialize_timeout: Duration,
    ) -> Result<Self, RpcError> {
        let Some(program) = command.first() else {
            return Err(RpcError::Protocol(format!(
                "LSP server {server_id} has an empty command"
            )));
        };
        let mut process = Command::new(program);
        process
            .args(&command[1..])
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            process.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|error| {
            RpcError::Protocol(format!("LSP server binary not found: {program} ({error})"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RpcError::Protocol("LSP stdin pipe unavailable".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcError::Protocol("LSP stdout pipe unavailable".to_owned()))?;
        let stderr = child.stderr.take();
        let shared = Arc::new(ClientShared {
            state: Mutex::new(SharedState {
                docs: HashMap::new(),
                pending: HashSet::new(),
                responses: HashMap::new(),
                push_counter: 0,
                closed: false,
            }),
            condvar: Condvar::new(),
            stdin: Mutex::new(stdin),
            seed_first_push,
            init_options: init_options.clone(),
            workspace_root: workspace_root.to_path_buf(),
        });
        let stderr_handle = stderr.map(|stderr| {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buffer = [0u8; 4096];
                while matches!(reader.read(&mut buffer), Ok(size) if size > 0) {}
            })
        });
        let reader_shared = Arc::clone(&shared);
        let reader_handle = thread::spawn(move || reader_loop(reader_shared, stdout));
        let client = Self {
            server_id: server_id.to_owned(),
            workspace_root: workspace_root.to_path_buf(),
            shared,
            next_id: AtomicU64::new(0),
            sync_kind: std::sync::atomic::AtomicU8::new(1),
            pull_supported: AtomicBool::new(true),
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader_handle)),
            stderr: Mutex::new(stderr_handle),
            stopping: AtomicBool::new(false),
        };
        if let Err(error) = client.initialize(init_options, initialize_timeout) {
            client.force_cleanup();
            return Err(error);
        }
        Ok(client)
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn seeds_first_push(&self) -> bool {
        self.shared.seed_first_push
    }

    pub fn is_alive(&self) -> bool {
        !self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed
    }

    fn initialize(&self, init_options: Value, timeout: Duration) -> Result<(), RpcError> {
        let folder_name = self
            .workspace_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.workspace_root.display().to_string());
        let params = json!({
            "rootUri": file_uri(&self.workspace_root),
            "rootPath": self.workspace_root,
            "processId": std::process::id(),
            "workspaceFolders": [{
                "name": folder_name,
                "uri": file_uri(&self.workspace_root),
            }],
            "initializationOptions": init_options,
            "capabilities": {
                "window": {"workDoneProgress": true},
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {"dynamicRegistration": true},
                    "diagnostics": {"refreshSupport": false},
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "didOpen": true,
                        "didChange": true,
                        "didSave": true,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                    },
                    "diagnostic": {"dynamicRegistration": true, "relatedDocumentSupport": true},
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "versionSupport": true,
                        "codeDescriptionSupport": true,
                        "dataSupport": false,
                    },
                },
                "general": {"positionEncodings": ["utf-16"]},
            },
        });
        let result = self.request("initialize", params, timeout)?;
        let sync = result
            .get("capabilities")
            .and_then(|capabilities| capabilities.get("textDocumentSync"))
            .and_then(|sync| {
                sync.as_i64()
                    .or_else(|| sync.get("change").and_then(Value::as_i64))
            })
            .unwrap_or(1);
        self.sync_kind.store(sync as u8, Ordering::SeqCst);
        self.notify("initialized", json!({}))?;
        if !init_options.is_null()
            && init_options
                .as_object()
                .is_some_and(|object| !object.is_empty())
        {
            let _ = self.notify(
                "workspace/didChangeConfiguration",
                json!({"settings": init_options}),
            );
        }
        Ok(())
    }

    fn send_start(&self, method: &str, params: Value) -> Result<u64, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed {
                return Err(RpcError::Protocol(format!(
                    "cannot send {method:?}: server connection closed"
                )));
            }
            state.pending.insert(id);
        }
        if let Err(error) = self.shared.write_json(&make_request(id, method, params)) {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending.remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    fn cancel_request(&self, id: u64) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending.remove(&id);
            state.responses.remove(&id);
        }
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let _ = self
            .shared
            .write_json(&make_notification("$/cancelRequest", json!({"id": id})));
    }

    fn wait_response(&self, id: u64, timeout: Duration) -> Result<Value, RpcError> {
        let deadline = Instant::now() + timeout;
        loop {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(response) = state.responses.remove(&id) {
                return response;
            }
            if state.closed {
                state.pending.remove(&id);
                return Err(RpcError::Protocol("server connection closed".to_owned()));
            }
            let now = Instant::now();
            if now >= deadline {
                state.pending.remove(&id);
                drop(state);
                self.cancel_request(id);
                return Err(RpcError::Timeout);
            }
            let (next, _) = self
                .shared
                .condvar
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
            drop(state);
        }
    }

    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.send_start(method, params)?;
        self.wait_response(id, timeout)
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.shared.write_json(&make_notification(method, params))
    }

    pub fn open_file(
        &self,
        path: &Path,
        language_id: &str,
        text: Option<&str>,
    ) -> Result<i64, RpcError> {
        if !self.is_alive() {
            return Err(RpcError::Protocol("client not running".to_owned()));
        }
        let abs_path = absolute_path(path);
        let document_text = match text {
            Some(text) => as_disk_read(text),
            None => {
                let bytes = fs::read(&abs_path).map_err(|error| {
                    RpcError::Protocol(format!("cannot read {}: {error}", abs_path.display()))
                })?;
                as_disk_read(&String::from_utf8_lossy(&bytes))
            }
        };
        let uri = file_uri(&abs_path);
        let (is_new, version, old_text) = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.docs.get(&abs_path).filter(|doc| doc.version >= 0) {
                Some(doc) => (false, doc.version + 1, Some(doc.text.clone())),
                None => (true, 0, None),
            }
        };
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes": [{"uri": uri, "type": if is_new { 1 } else { 2 }}]}),
        )?;
        if is_new {
            {
                let mut state = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.docs.remove(&abs_path);
                state
                    .docs
                    .insert(abs_path.clone(), DocState::new(0, document_text.clone()));
            }
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 0,
                    "text": document_text,
                }}),
            )?;
            return Ok(0);
        }
        let sync_kind = self.sync_kind.load(Ordering::SeqCst);
        let change = if sync_kind == 2 {
            json!({
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": end_position(old_text.as_deref().unwrap_or("")),
                },
                "text": document_text,
            })
        } else {
            json!({"text": document_text})
        };
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(doc) = state.docs.get_mut(&abs_path) {
                doc.version = version;
                doc.text = document_text;
            }
        }
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [change],
            }),
        )?;
        Ok(version)
    }

    pub fn save_file(&self, path: &Path) {
        if !self.is_alive() {
            return;
        }
        let abs_path = absolute_path(path);
        let _ = self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": file_uri(&abs_path)}}),
        );
    }

    fn apply_pull_result(&self, abs_path: &Path, sent_version: i64, result: &Value) {
        let Some(items) = result.get("items").and_then(Value::as_array).cloned() else {
            return;
        };
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let doc = state
            .docs
            .entry(abs_path.to_path_buf())
            .or_insert_with(|| DocState::new(-1, String::new()));
        doc.pull = items;
        doc.pull_version = sent_version;
        if let Some(related) = result.get("relatedDocuments").and_then(Value::as_object) {
            for (uri, report) in related {
                let Some(items) = report.get("items").and_then(Value::as_array).cloned() else {
                    continue;
                };
                let path = uri_to_path(uri);
                let entry = state
                    .docs
                    .entry(path)
                    .or_insert_with(|| DocState::new(-1, String::new()));
                let version = entry.version;
                entry.pull = items;
                entry.pull_version = version;
            }
        }
    }

    /// Wait for fresh diagnostics for `path` at `version`. Concurrent push and
    /// pull: a pull that resolves early updates the store; the wait returns as
    /// soon as either store is fresh, bounded by `timeout`.
    pub fn wait_for_diagnostics(
        &self,
        path: &Path,
        version: i64,
        mode: &str,
        timeout: Option<Duration>,
    ) -> Result<bool, RpcError> {
        let timeout = timeout
            .filter(|duration| !duration.is_zero())
            .unwrap_or(if mode == "full" {
                DIAGNOSTICS_FULL_WAIT
            } else {
                DIAGNOSTICS_DOCUMENT_WAIT
            });
        let abs_path = absolute_path(path);
        let deadline = Instant::now() + timeout;
        let sent_version = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .docs
            .get(&abs_path)
            .map(|doc| doc.version)
            .unwrap_or(-1);
        let mut pull_id = if self.pull_supported.load(Ordering::SeqCst) {
            Some(self.send_start(
                "textDocument/diagnostic",
                json!({"textDocument": {"uri": file_uri(&abs_path)}}),
            )?)
        } else {
            None
        };
        let pull_deadline = Instant::now() + DIAGNOSTICS_REQUEST_TIMEOUT;
        let mut pull_done = pull_id.is_none();
        let outcome: Result<bool, RpcError> = loop {
            let now = Instant::now();
            if now >= deadline {
                break Ok(false);
            }
            let mut pull_response = None;
            let fresh;
            let closed;
            let wait_for;
            {
                let mut state = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(id) = pull_id
                    && !pull_done
                {
                    if let Some(response) = state.responses.remove(&id) {
                        pull_response = Some(response);
                        state.pending.remove(&id);
                        pull_id = None;
                        pull_done = true;
                    } else if now >= pull_deadline {
                        state.pending.remove(&id);
                        pull_id = None;
                        pull_done = true;
                        drop(state);
                        self.cancel_request(id);
                        continue;
                    }
                }
                fresh = state
                    .docs
                    .get(&abs_path)
                    .is_some_and(|doc| doc.fresh(Some(version)));
                closed = state.closed;
                wait_for = if pull_id.is_some() && !pull_done {
                    (deadline - now).min(pull_deadline.saturating_duration_since(now))
                } else {
                    deadline - now
                };
                if fresh {
                    break Ok(true);
                }
                if closed {
                    break Err(RpcError::Protocol(
                        "server connection closed while waiting for diagnostics".to_owned(),
                    ));
                }
            }
            if let Some(response) = pull_response {
                match response {
                    Ok(value) => {
                        if value.get("items").and_then(Value::as_array).is_some() {
                            self.apply_pull_result(&abs_path, sent_version, &value);
                        }
                    }
                    Err(RpcError::Lsp { code, .. }) if code == ERROR_METHOD_NOT_FOUND => {
                        self.pull_supported.store(false, Ordering::SeqCst);
                    }
                    Err(_) => {}
                }
                continue;
            }
            if wait_for.is_zero() {
                continue;
            }
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(doc) = state.docs.get(&abs_path)
                && doc.fresh(Some(version))
            {
                break Ok(true);
            }
            if state.closed {
                break Err(RpcError::Protocol(
                    "server connection closed while waiting for diagnostics".to_owned(),
                ));
            }
            let _ = self
                .shared
                .condvar
                .wait_timeout(state, wait_for)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        };
        if let Some(id) = pull_id {
            self.cancel_request(id);
        }
        outcome
    }

    pub fn wait_for_seed(&self, path: &Path, timeout: Duration) -> Option<Vec<Value>> {
        let abs_path = absolute_path(path);
        let deadline = Instant::now() + timeout;
        loop {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(doc) = state.docs.get(&abs_path)
                && doc.seed_seen
            {
                return Some(doc.push.clone());
            }
            if state.closed || Instant::now() >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = self
                .shared
                .condvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub fn document_text(&self, path: &Path) -> Option<String> {
        let abs_path = absolute_path(path);
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .docs
            .get(&abs_path)
            .filter(|doc| doc.version >= 0)
            .map(|doc| doc.text.clone())
    }

    pub fn diagnostics_for(&self, path: &Path, fresh_only: bool) -> Vec<Value> {
        let abs_path = absolute_path(path);
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(doc) = state.docs.get(&abs_path) else {
            return Vec::new();
        };
        let push = if !fresh_only || doc.fresh_push(None) {
            doc.push.as_slice()
        } else {
            &[]
        };
        let pull = if !fresh_only || doc.fresh_pull(None) {
            doc.pull.as_slice()
        } else {
            &[]
        };
        dedupe(push, pull)
    }

    fn force_cleanup(&self) {
        self.shared.close();
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
        if let Some(handle) = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }

    pub fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.is_alive() {
            let _ = self.request("shutdown", Value::Null, Duration::from_secs(2));
            let _ = self.notify("exit", Value::Null);
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        let mut child_guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    drop(child_guard);
                    thread::sleep(Duration::from_millis(10));
                    child_guard = self
                        .child
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                _ => break,
            }
        }
        if let Some(child) = child_guard.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        child_guard.take();
        drop(child_guard);
        self.shared.close();
        if let Some(handle) = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
        if let Some(handle) = self
            .stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn dedupe(push: &[Value], pull: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for diag in push.iter().chain(pull.iter()) {
        if !diag.is_object() {
            continue;
        }
        let key = diagnostic_key(diag);
        if seen.insert(key) {
            out.push(diag.clone());
        }
    }
    out
}

fn value_text(diag: &Value, key: &str) -> String {
    match diag.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(other) => other.to_string(),
    }
}

fn range_position(diag: &Value, end: bool) -> (i64, i64) {
    let key = if end { "end" } else { "start" };
    let position = diag
        .get("range")
        .and_then(|range| range.get(key))
        .and_then(Value::as_object);
    let line = position
        .and_then(|object| object.get("line"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let character = position
        .and_then(|object| object.get("character"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    (line, character)
}

/// Content-equality key: severity + code + source + message + range. Shared
/// with the service's cross-edit delta filter.
pub fn diagnostic_key(diag: &Value) -> String {
    let severity = diag
        .get("severity")
        .and_then(Value::as_i64)
        .filter(|value| *value != 0)
        .unwrap_or(1);
    let code = diag
        .get("code")
        .filter(|value| !value.is_null())
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    let source = value_text(diag, "source");
    let message = value_text(diag, "message");
    let (start_line, start_character) = range_position(diag, false);
    let (end_line, end_character) = range_position(diag, true);
    format!(
        "{severity}\x00{code}\x00{source}\x00{}\x00{start_line}:{start_character}-{end_line}:{end_character}",
        message.trim()
    )
}
