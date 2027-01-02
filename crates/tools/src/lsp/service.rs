//! LSP service orchestration, ported from `agent/lsp/manager.py`,
//! `agent/lsp/edit_check.py`, `agent/lsp/range_shift.py` and
//! `agent/lsp/__init__.py`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use similar::{DiffOp, TextDiff};

use super::client::{DIAGNOSTICS_DOCUMENT_WAIT, LspClient, as_disk_read, diagnostic_key};
use super::install::{InstallEnv, LspInstaller};
use super::protocol::RpcError;
use super::reporter::{format_lsp_block, report_for_file};
use super::servers::{
    LspConfig, ServerConfig, ServerDef, builtin_servers, custom_servers, find_server_for_file,
    hermes_home, language_id_for, load_lsp_config, spawn_command_with_installer,
};
use super::workspace::{
    expand_tilde, is_trusted_workspace, normalize_path_buf, operator_workspace_roots,
    resolve_workspace_for_file,
};

pub const MIN_IDLE_TIMEOUT: f64 = 30.0;

#[derive(Clone, Debug)]
pub struct DiagnosticsOutcome {
    pub diagnostics: Vec<Value>,
    pub report: String,
}

#[derive(Clone)]
struct Target {
    server: ServerDef,
    config: ServerConfig,
    root: PathBuf,
    trusted: bool,
    key: (String, String),
}

type ClientKey = (String, String);
type ClientHandle = std::sync::Arc<Mutex<LspClient>>;

pub struct LspService {
    config: LspConfig,
    builtins: Vec<ServerDef>,
    custom: Vec<ServerDef>,
    clients: Mutex<HashMap<ClientKey, ClientHandle>>,
    broken: Mutex<HashMap<ClientKey, Option<Instant>>>,
}

impl LspService {
    pub fn new(config: LspConfig) -> Self {
        let builtins = builtin_servers();
        let custom = custom_servers(&config.servers, &builtins);
        Self {
            config,
            builtins,
            custom,
            clients: Mutex::new(HashMap::new()),
            broken: Mutex::new(HashMap::new()),
        }
    }

    pub fn for_profile(profile: Option<&Path>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::new(load_lsp_config(profile)))
    }

    pub fn config(&self) -> &LspConfig {
        &self.config
    }

    pub fn shutdown(&self) {
        let clients: Vec<_> = {
            let mut clients = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clients.drain().map(|(_, client)| client).collect()
        };
        for client in clients {
            let client = client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            client.shutdown();
        }
    }

    fn server_for(&self, file_path: &Path) -> Option<ServerDef> {
        find_server_for_file(file_path, &self.custom, &self.builtins)
    }

    pub fn handles_extension(&self, ext: &str) -> bool {
        if ext.is_empty() {
            return false;
        }
        let mut ext = ext.to_lowercase();
        if !ext.starts_with('.') {
            ext.insert(0, '.');
        }
        self.custom
            .iter()
            .chain(self.builtins.iter())
            .any(|server| server.extensions.contains(&ext))
    }

    fn server_config(&self, server_id: &str) -> ServerConfig {
        self.config
            .servers
            .get(server_id)
            .cloned()
            .unwrap_or(ServerConfig {
                command: None,
                env: HashMap::new(),
                init_options: None,
                disabled: false,
                extensions: None,
                root_markers: None,
                language_id: None,
                description: None,
            })
    }

    fn trusted_roots(&self) -> Vec<PathBuf> {
        self.config
            .trusted_workspaces
            .iter()
            .filter(|value| !value.is_empty())
            .map(|value| normalize_path_buf(&expand_tilde(value)))
            .collect()
    }

    fn workspace_trusted(&self, root: &Path, cwd: Option<&Path>) -> bool {
        let trusted = self.trusted_roots();
        let operators = operator_workspace_roots(cwd);
        is_trusted_workspace(root, &trusted, &operators)
    }

    /// `_local_workspace_untrusted`: the terminal cwd lies outside every trusted
    /// workspace.
    pub fn workspace_untrusted(&self, cwd: &Path) -> bool {
        let normal = normalize_path_buf(cwd);
        !self.workspace_trusted(&normal, Some(cwd))
    }

    pub fn trusted_for(&self, root: &Path, cwd: Option<&Path>) -> bool {
        self.workspace_trusted(root, cwd)
    }

    fn excluded_root(&self, root: &Path) -> bool {
        let root_text = root.to_string_lossy();
        let sep = std::path::MAIN_SEPARATOR;
        self.config.exclude_roots.iter().any(|pattern| {
            let pattern = expand_tilde(pattern).to_string_lossy().into_owned();
            let trimmed = pattern.trim_end_matches(sep);
            fnmatchcase(&root_text, &pattern)
                || fnmatchcase(&root_text, &format!("{trimmed}{sep}*"))
        })
    }

    fn is_broken(&self, key: &(String, String)) -> bool {
        let mut broken = self
            .broken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match broken.get(key).copied() {
            None => false,
            Some(Some(deadline)) if Instant::now() >= deadline => {
                broken.remove(key);
                false
            }
            Some(_) => true,
        }
    }

    fn mark_broken(&self, key: &(String, String)) {
        let deadline = if self.config.broken_retry_seconds > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(self.config.broken_retry_seconds))
        } else {
            None
        };
        self.broken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone(), deadline);
        let removed = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
        if let Some(client) = removed {
            let client = client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            client.shutdown();
        }
    }

    fn resolve_target(&self, file_path: &Path, cwd: Option<&Path>) -> Result<Target, String> {
        if !self.config.enabled {
            return Err("LSP is disabled".to_owned());
        }
        let file_path = absolute_path(file_path);
        let Some(server) = self.server_for(&file_path) else {
            return Err("No LSP server for this file".to_owned());
        };
        let config = self.server_config(&server.server_id);
        if config.disabled {
            return Err(format!(
                "LSP server {} is disabled in config",
                server.server_id
            ));
        }
        let Some(workspace_root) = resolve_workspace_for_file(&file_path, cwd) else {
            return Err("No git workspace for LSP diagnostics".to_owned());
        };
        let Some(root) = server.resolve_root(&file_path, &workspace_root) else {
            return Err(format!(
                "LSP server {} is gated off for this file",
                server.server_id
            ));
        };
        if self.excluded_root(&root) {
            return Err(format!("LSP is excluded for workspace {}", root.display()));
        }
        let trusted = self.workspace_trusted(&root, cwd);
        if !trusted && !server.untrusted_safe {
            return Err(format!(
                "LSP server {} skipped: untrusted workspace {} (add it to lsp.trusted_workspaces)",
                server.server_id,
                root.display()
            ));
        }
        let key = (server.server_id.clone(), root.display().to_string());
        if self.is_broken(&key) {
            return Err(format!(
                "LSP server {} is marked broken for this workspace",
                server.server_id
            ));
        }
        Ok(Target {
            server,
            config,
            root,
            trusted,
            key,
        })
    }

    pub fn enabled_for(&self, file_path: &Path, cwd: Option<&Path>) -> bool {
        self.resolve_target(file_path, cwd).is_ok()
    }

    fn wait_budget(&self, _target: &Target, cold: bool) -> Duration {
        let steady = self.config.wait_timeout;
        let value = if cold && self.config.warmup_timeout > steady {
            self.config.warmup_timeout
        } else {
            steady
        };
        if value.is_finite() && value > 0.0 {
            Duration::from_secs_f64(value)
        } else {
            DIAGNOSTICS_DOCUMENT_WAIT
        }
    }

    fn has_running_client(&self, key: &(String, String)) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .is_some_and(|client| {
                client
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_alive()
            })
    }

    fn get_or_spawn(&self, target: &Target) -> Result<std::sync::Arc<Mutex<LspClient>>, String> {
        if let Some(client) = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&target.key)
            .cloned()
        {
            if client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_alive()
            {
                return Ok(client);
            }
            self.clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&target.key);
        }
        let client = self
            .spawn_client(target)
            .map_err(|error| error.to_string())?;
        let client = std::sync::Arc::new(Mutex::new(client));
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(target.key.clone(), std::sync::Arc::clone(&client));
        Ok(client)
    }

    fn spawn_client(&self, target: &Target) -> Result<LspClient, RpcError> {
        let installer = LspInstaller::new(InstallEnv::from_lsp_config(
            hermes_home(),
            &self.config.install_strategy,
            &self.config.package_manager,
        ));
        let Some(command) =
            spawn_command_with_installer(&target.server, &target.config, &installer)
        else {
            return Err(RpcError::Protocol(format!(
                "LSP server {} binary not found",
                target.server.server_id
            )));
        };
        let mut init_map = match &target.server.base_init {
            Value::Object(map) => map.clone(),
            _ => serde_json::Map::new(),
        };
        if !target.trusted
            && let Some(untrusted) = &target.server.untrusted_init
            && let Value::Object(map) = untrusted
        {
            init_map = map.clone();
        }
        if target.server.server_id == "pyright" {
            let project_root = target.trusted.then_some(target.root.as_path());
            if let Some(python) = detect_python(project_root) {
                init_map.insert("python".to_owned(), json!({"pythonPath": python}));
            }
        }
        if target.server.server_id == "typescript" && !target.trusted {
            let Some(tsdk) = typescript_sdk_dir(&command[0], None) else {
                return Err(RpcError::Protocol(
                    "typescript-language-server: no TypeScript SDK next to the server, and this workspace is untrusted so its own node_modules/typescript is not loaded — diagnostics are skipped"
                        .to_owned(),
                ));
            };
            init_map.insert("tsserver".to_owned(), json!({"path": tsdk}));
        }
        if let Some(Value::Object(overrides)) = &target.config.init_options {
            for (key, value) in overrides {
                init_map.insert(key.clone(), value.clone());
            }
        }
        let init_options = Value::Object(init_map);
        let wait = self.config.wait_timeout;
        let init_seconds = if wait.is_finite() && wait > 0.0 {
            wait.clamp(5.0, 45.0)
        } else {
            5.0
        };
        LspClient::start(
            &target.server.server_id,
            &target.root,
            &command,
            &target.config.env,
            init_options,
            target.server.seed_first_push,
            Duration::from_secs_f64(init_seconds),
        )
    }

    /// Synchronous diagnostics for a file (no delta): `lsp_diagnostics` tool path.
    pub fn diagnostics_for_file(
        &self,
        file_path: &Path,
        cwd: Option<&Path>,
    ) -> Result<DiagnosticsOutcome, String> {
        let target = self.resolve_target(file_path, cwd)?;
        let abs_path = absolute_path(&normalize_path_buf(file_path));
        let cold = !self.has_running_client(&target.key);
        let budget = self.wait_budget(&target, cold);
        let client = match self.get_or_spawn(&target) {
            Ok(client) => client,
            Err(error) => {
                self.mark_broken(&target.key);
                return Err(error);
            }
        };
        let language_id = language_id_for(&abs_path, Some(&target.server));
        let result = {
            let client = client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let version = client
                .open_file(&abs_path, &language_id, None)
                .and_then(|version| {
                    client.save_file(&abs_path);
                    client.wait_for_diagnostics(
                        &abs_path,
                        version,
                        &self.config.wait_mode,
                        Some(budget),
                    )
                });
            match version {
                Ok(true) => {
                    let diagnostics = client.diagnostics_for(&abs_path, true);
                    let report = report_for_file(&abs_path.to_string_lossy(), &diagnostics);
                    Ok(DiagnosticsOutcome {
                        diagnostics,
                        report,
                    })
                }
                Ok(false) => Err("Timed out waiting for LSP diagnostics".to_owned()),
                Err(RpcError::Timeout) => Err("Timed out waiting for LSP diagnostics".to_owned()),
                Err(error) => Err(format!("LSP diagnostics failed: {error}")),
            }
        };
        if let Err(error) = &result
            && error.starts_with("LSP diagnostics failed")
        {
            self.mark_broken(&target.key);
        }
        result
    }

    /// Formatted diagnostics introduced by an edit (`write_file` / `patch`),
    /// with the pre-edit baseline filtered out via line-shift-aware delta.
    /// Empty when LSP is unavailable, disabled, slow, or clean.
    pub fn diagnostics_for_edit(
        &self,
        file_path: &Path,
        pre_content: Option<&str>,
        post_content: Option<&str>,
        cwd: Option<&Path>,
    ) -> String {
        let Ok(target) = self.resolve_target(file_path, cwd) else {
            return String::new();
        };
        let abs_path = absolute_path(&normalize_path_buf(file_path));
        let cold = !self.has_running_client(&target.key);
        let budget = self.wait_budget(&target, cold);
        let Ok(client) = self.get_or_spawn(&target) else {
            return String::new();
        };
        let language_id = language_id_for(&abs_path, Some(&target.server));
        let header = "LSP diagnostics introduced by this edit:\n";
        let client = client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if client.seeds_first_push() && client.document_text(&abs_path).is_none() {
            if pre_content.is_none() {
                let _ = client.open_file(&abs_path, &language_id, post_content);
                let seed = client.wait_for_seed(&abs_path, budget).unwrap_or_default();
                return format_lsp_block(&abs_path.to_string_lossy(), &seed, header);
            }
            let _ = client.open_file(&abs_path, &language_id, pre_content);
            let _ = client.wait_for_seed(&abs_path, budget);
        }
        let version = match client.open_file(&abs_path, &language_id, post_content) {
            Ok(version) => version,
            Err(_) => return String::new(),
        };
        client.save_file(&abs_path);
        let fresh =
            client.wait_for_diagnostics(&abs_path, version, &self.config.wait_mode, Some(budget));
        let fresh = matches!(fresh, Ok(true));
        if !fresh {
            return String::new();
        }
        let mut diagnostics = client.diagnostics_for(&abs_path, true);
        if diagnostics.is_empty() {
            return String::new();
        }
        if let Some(pre) = pre_content
            && client.document_text(&abs_path).is_some()
        {
            let post_text = client.document_text(&abs_path).unwrap_or_default();
            let pre_text = as_disk_read(pre);
            let post_text = as_disk_read(&post_text);
            let shift = LineShift::new(&pre_text, &post_text);
            let baseline = match client.open_file(&abs_path, &language_id, Some(&pre_text)) {
                Ok(base_version) => {
                    match client.wait_for_diagnostics(
                        &abs_path,
                        base_version,
                        &self.config.wait_mode,
                        Some(budget),
                    ) {
                        Ok(true) => client.diagnostics_for(&abs_path, true),
                        _ => Vec::new(),
                    }
                }
                Err(_) => Vec::new(),
            };
            let seen: HashSet<String> = shift_baseline(&baseline, &shift)
                .iter()
                .map(diagnostic_key)
                .collect();
            diagnostics.retain(|diag| !seen.contains(&diagnostic_key(diag)));
            let _ = client.open_file(&abs_path, &language_id, Some(&post_text));
        }
        format_lsp_block(&abs_path.to_string_lossy(), &diagnostics, header)
    }

    /// For tests and diagnostics tooling: whether a language server claims an
    /// extension via config or built-in registry.
    pub fn registry_handles_extension(ext: &str) -> bool {
        if ext.is_empty() {
            return false;
        }
        let ext = ext.to_lowercase();
        let builtins = builtin_servers();
        builtins
            .iter()
            .any(|server| server.extensions.contains(&ext))
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    let normalized = normalize_path_buf(path);
    if normalized.is_absolute() {
        normalized
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(normalized)
    }
}

fn detect_python(project_root: Option<&Path>) -> Option<String> {
    let mut venvs: Vec<PathBuf> = Vec::new();
    if let Some(virtual_env) = env::var_os("VIRTUAL_ENV").filter(|value| !value.is_empty()) {
        venvs.push(PathBuf::from(virtual_env));
    }
    if let Some(root) = project_root {
        venvs.push(root.join(".venv"));
        venvs.push(root.join("venv"));
    }
    for venv in venvs {
        for relative in ["bin/python", "bin/python3", "Scripts/python.exe"] {
            let candidate = venv.join(relative);
            if candidate.exists() {
                return Some(candidate.display().to_string());
            }
        }
    }
    None
}

fn typescript_sdk_dir(bin_path: &str, root: Option<&Path>) -> Option<PathBuf> {
    let home = hermes_home();
    let mut trees = vec![home.join("lsp").join("node_modules")];
    if let Some(root) = root {
        trees.push(root.join("node_modules"));
    }
    let real = Path::new(bin_path).canonicalize().ok();
    if let Some(real) = real {
        let text = real.to_string_lossy();
        let marker = format!(
            "{}node_modules{}",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        );
        if let Some(index) = text.rfind(&marker) {
            trees.insert(0, PathBuf::from(&text[..index + marker.len() - 1]));
        }
    }
    for tree in trees {
        let lib = tree.join("typescript").join("lib");
        if lib.join("typescript.js").is_file() {
            return Some(lib);
        }
    }
    None
}

fn fnmatchcase(text: &str, pattern: &str) -> bool {
    fn inner(text: &[char], pattern: &[char]) -> bool {
        if pattern.is_empty() {
            return text.is_empty();
        }
        match pattern[0] {
            '*' => {
                if inner(text, &pattern[1..]) {
                    return true;
                }
                !text.is_empty() && inner(&text[1..], pattern)
            }
            '?' => !text.is_empty() && inner(&text[1..], &pattern[1..]),
            ch => !text.is_empty() && text[0] == ch && inner(&text[1..], &pattern[1..]),
        }
    }
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    inner(&text, &pattern)
}

/// Diff-aware pre→post line map (0-indexed LSP lines), ported from
/// `agent/lsp/range_shift.py`.
#[derive(Clone, Debug)]
pub struct LineShift {
    ops: Vec<DiffOp>,
    post_last: Option<i64>,
    identity: bool,
}

impl LineShift {
    pub fn new(pre_text: &str, post_text: &str) -> Self {
        let pre_lines: Vec<&str> = pre_text.lines().collect();
        let post_lines: Vec<&str> = post_text.lines().collect();
        if pre_lines == post_lines {
            return Self {
                ops: Vec::new(),
                post_last: post_lines.len().checked_sub(1).map(|value| value as i64),
                identity: true,
            };
        }
        let diff = TextDiff::from_lines(pre_text, post_text);
        let ops = diff.ops().to_vec();
        Self {
            ops,
            post_last: post_lines.len().checked_sub(1).map(|value| value as i64),
            identity: false,
        }
    }

    pub fn shift(&self, line: i64) -> Option<i64> {
        if self.identity {
            return Some(line);
        }
        for op in &self.ops {
            match *op {
                DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    let old_index = old_index as i64;
                    let len = len as i64;
                    if line >= old_index && line < old_index + len {
                        return Some(new_index as i64 + (line - old_index));
                    }
                    if line < old_index {
                        break;
                    }
                }
                DiffOp::Delete {
                    old_index, old_len, ..
                }
                | DiffOp::Replace {
                    old_index, old_len, ..
                } => {
                    let old_index = old_index as i64;
                    let old_len = old_len as i64;
                    if line >= old_index && line < old_index + old_len {
                        return None;
                    }
                    if line < old_index {
                        break;
                    }
                }
                DiffOp::Insert { old_index, .. } => {
                    if line < old_index as i64 {
                        break;
                    }
                }
            }
        }
        self.post_last.map(|last| last.max(0))
    }
}

/// Apply a line shift to diagnostic ranges, dropping diagnostics in deleted regions.
pub fn shift_baseline(baseline: &[Value], shift: &LineShift) -> Vec<Value> {
    let mut out = Vec::new();
    for diagnostic in baseline {
        if !diagnostic.is_object() {
            continue;
        }
        let range = diagnostic.get("range");
        let start = range.and_then(|range| range.get("start"));
        let end = range.and_then(|range| range.get("end"));
        let start_line = start
            .and_then(|position| position.get("line"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let end_line = end
            .and_then(|position| position.get("line"))
            .and_then(Value::as_i64)
            .unwrap_or(start_line);
        let Some(new_start) = shift.shift(start_line) else {
            continue;
        };
        let new_end = shift.shift(end_line).unwrap_or(new_start);
        let start_character = start
            .and_then(|position| position.get("character"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let end_character = end
            .and_then(|position| position.get("character"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut cloned = diagnostic.clone();
        cloned["range"] = json!({
            "start": {"line": new_start, "character": start_character},
            "end": {"line": new_end, "character": end_character},
        });
        out.push(cloned);
    }
    out
}
