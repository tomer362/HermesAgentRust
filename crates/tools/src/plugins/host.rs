//! Bounded plugin host runtime: discovery, enable/disable gating, manifest policy, lifecycle
//! hooks, tool registration and the external Python worker bridge.
//!
//! This is a deliberately bounded Rust port of the core of upstream
//! `hermes_cli/plugins.py` + `plugins_loader.py` + `plugin_host.py` + `plugin_host_child.py`.
//! It is enabled only by `plugins.isolation: host` (the default `in_process` keeps the normal
//! Rust runtime Python-free). When enabled, one worker process per profile runs enabled
//! directory plugins through the Python worker protocol in [`super::worker`], `register(ctx)`
//! registers tools/hooks, and the host exposes them as ordinary [`PluginTool`]s that attach to
//! [`crate::dispatcher::Tools`] / [`crate::registry`] through the dispatcher's plugin bridge.
//!
//! Tool registration is guarded by host-side policy:
//! * a valid provider-safe name is required;
//! * built-in tool names (and aliases) are reserved unless the plugin registers with
//!   `override=True` **and** the profile grants `tools.override`
//!   (`plugins.entries.<key>.granted_capabilities` or legacy `allow_tool_override: true`);
//! * an optional per-plugin `allowed_tools` allowlist (profile config) is default-deny when
//!   present and empty;
//! * each tool carries effect (`read_only` / `workspace_write` / `external`) and
//!   `requires_approval` metadata; external effects are replayed as external calls, and
//!   approval-required tools fail closed where no approval channel is available;
//! * `plugins.entries.<key>.trust: untrusted` forces approval for non-read-only plugin tools.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::profile_config;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::mcp::content::{bound_error_text, sanitize_error, tool_error_json};
use crate::registry::{self, EffectClass};

use super::manifest::{
    PluginManifest, discover_plugins, enabled_selection, is_enabled, load_order,
};
use super::worker::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_RESTART_BUDGET, DEFAULT_RESTART_WINDOW,
    DEFAULT_TOOL_TIMEOUT, IsolationMode, MAX_HOOK_TIMEOUT, MAX_LOAD_TIMEOUT, WorkerClient,
    WorkerConfig, WorkerError, shutdown_worker, worker_request,
};

/// Maximum model-facing plugin tool result size (chars), matching MCP's hard cap.
pub const MAX_PLUGIN_TOOL_RESULT_CHARS: usize = 2_000_000;
const MAX_DESCRIPTION_CHARS: usize = 8_000;
const MAX_TOOL_NAME_CHARS: usize = 64;
const MAX_HOOK_NAME_CHARS: usize = 128;

/// Options for one plugin host instance. Defaults come from the profile config
/// (`plugins.isolation`, `plugins.host.launcher`, `plugins.load_timeout_seconds`,
/// `plugins.hook_callback_timeout`); tests may override the worker command and ambient
/// environment without mutating process globals.
#[derive(Clone)]
pub struct PluginRuntimeOptions {
    pub isolation: IsolationMode,
    pub worker_command: Option<Vec<String>>,
    pub launcher: Vec<String>,
    pub ambient_env: Option<BTreeMap<String, String>>,
    pub profile_env: Option<ProfileEnv>,
    pub load_timeout: Duration,
    pub hook_timeout: Duration,
    pub tool_timeout: Duration,
    pub start_timeout: Duration,
    pub restart_budget: usize,
    pub restart_window: Duration,
}

impl PluginRuntimeOptions {
    /// Build options from a parsed profile config. Unknown `plugins.isolation` values fail
    /// closed to `in_process` (upstream warns and runs in-process).
    pub fn from_config(_profile: &Path, config: &Value) -> Self {
        let isolation = IsolationMode::parse(
            doc::get_path(config, "plugins.isolation")
                .ok()
                .flatten()
                .and_then(Value::as_str),
        );
        let launcher = parse_launcher(
            doc::get_path(config, "plugins.host.launcher")
                .ok()
                .flatten(),
        );
        let load_timeout = bounded_seconds(
            doc::get_path(config, "plugins.load_timeout_seconds")
                .ok()
                .flatten()
                .and_then(Value::as_f64),
            DEFAULT_LOAD_TIMEOUT,
            MAX_LOAD_TIMEOUT,
        );
        let hook_timeout = bounded_seconds(
            doc::get_path(config, "plugins.hook_callback_timeout")
                .ok()
                .flatten()
                .and_then(Value::as_f64),
            DEFAULT_HOOK_TIMEOUT,
            MAX_HOOK_TIMEOUT,
        );
        Self {
            isolation,
            worker_command: None,
            launcher,
            ambient_env: None,
            profile_env: None,
            load_timeout,
            hook_timeout,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            start_timeout: super::worker::DEFAULT_START_TIMEOUT,
            restart_budget: DEFAULT_RESTART_BUDGET,
            restart_window: DEFAULT_RESTART_WINDOW,
        }
    }
}

fn parse_launcher(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text
            .split_whitespace()
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn bounded_seconds(value: Option<f64>, default: Duration, max: Duration) -> Duration {
    match value {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            Duration::from_secs_f64(seconds.min(max.as_secs_f64()))
        }
        _ => default,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PluginDiagnostic {
    pub plugin: Option<String>,
    pub level: DiagnosticLevel,
    pub message: String,
}

/// One registered plugin tool with its host-enforced metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginToolRegistration {
    pub plugin_key: String,
    pub toolset: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub effect: EffectClass,
    pub requires_approval: bool,
    /// The tool was allowed to replace a built-in/earlier registration (operator grant).
    pub override_builtin: bool,
}

impl PluginToolRegistration {
    /// Upstream registry schema shape (`{name, description, parameters}`).
    pub fn schema(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters,
        })
    }

    /// Provider tool definition (`{"type": "function", "function": {…}}`).
    pub fn definition(&self) -> Value {
        json!({"type": "function", "function": self.schema()})
    }
}

/// A tool registered by a hosted plugin, callable through the existing dispatcher.
pub struct PluginTool {
    host: Arc<PluginHost>,
    registration: PluginToolRegistration,
}

impl PluginTool {
    pub fn new(host: Arc<PluginHost>, registration: PluginToolRegistration) -> Self {
        Self { host, registration }
    }

    pub fn name(&self) -> &str {
        &self.registration.name
    }

    pub fn plugin_key(&self) -> &str {
        &self.registration.plugin_key
    }

    pub fn toolset(&self) -> &str {
        &self.registration.toolset
    }

    pub fn description(&self) -> &str {
        &self.registration.description
    }

    pub fn effect(&self) -> EffectClass {
        self.registration.effect
    }

    pub fn requires_approval(&self) -> bool {
        self.registration.requires_approval
    }

    pub fn overrides_builtin(&self) -> bool {
        self.registration.override_builtin
    }

    pub fn registration(&self) -> &PluginToolRegistration {
        &self.registration
    }

    pub fn schema(&self) -> Value {
        self.registration.schema()
    }

    pub fn definition(&self) -> Value {
        self.registration.definition()
    }

    /// Invoke the plugin handler in the external worker. Errors become bounded, sanitized
    /// JSON `{"error": ...}` payloads like other model-facing tools.
    pub async fn call_for_model(&self, arguments: &Value) -> String {
        match self
            .host
            .call_tool(
                &self.registration.plugin_key,
                &self.registration.name,
                arguments,
            )
            .await
        {
            Ok(result) => bound_tool_result(result),
            Err(error) => tool_error_json(&sanitize_error(&bound_error_text(&error.to_string()))),
        }
    }
}

fn bound_tool_result(result: String) -> String {
    if result.chars().count() <= MAX_PLUGIN_TOOL_RESULT_CHARS {
        return result;
    }
    let mut out: String = result.chars().take(MAX_PLUGIN_TOOL_RESULT_CHARS).collect();
    out.push_str("… [truncated]");
    out
}

struct LoadedPlugin {
    manifest: PluginManifest,
    tools: Vec<PluginToolRegistration>,
    hooks: BTreeSet<String>,
    loaded: bool,
    load_failed: bool,
}

#[derive(Default)]
struct HostState {
    plugins: BTreeMap<String, LoadedPlugin>,
    order: Vec<String>,
    loaded_generation: Option<u64>,
}

/// One profile's plugin host. Construct with [`PluginHost::load_profile`] (or
/// [`PluginHost::load_with_options`] for tests), then attach [`Self::plugin_tools`] to the
/// dispatcher and call [`Self::invoke_hook`] at lifecycle points.
pub struct PluginHost {
    profile: PathBuf,
    isolation: IsolationMode,
    config: Value,
    options: PluginRuntimeOptions,
    worker: WorkerClient,
    state: AsyncMutex<HostState>,
    lifecycle: AsyncMutex<()>,
    diagnostics: StdMutex<Vec<PluginDiagnostic>>,
    calls: AtomicU64,
}

impl PluginHost {
    /// Read the profile's config.yaml and load its enabled plugins when `plugins.isolation:
    /// host`. A profile with no enabled plugins never starts a worker process.
    pub async fn load_profile(profile: &Path) -> anyhow::Result<Self> {
        let config_text = profile_config::read_config(profile)?;
        let config = if config_text.trim().is_empty() {
            json!({})
        } else {
            doc::parse_document(&config_text)
                .map_err(|error| anyhow::anyhow!("parse profile config: {error}"))?
        };
        let options = PluginRuntimeOptions::from_config(profile, &config);
        Ok(Self::load_with_options(profile, config, options).await)
    }

    /// Build a host with explicit options/config. Does no work when isolation is `in_process`.
    pub async fn load_with_options(
        profile: &Path,
        config: Value,
        options: PluginRuntimeOptions,
    ) -> Self {
        let mut host = Self::new(profile, config.clone(), options.clone());
        if options.isolation != IsolationMode::Host {
            return host;
        }
        let (manifests, discover_diagnostics) = discover_plugins(profile);
        host.push_diagnostics(None, DiagnosticLevel::Warning, discover_diagnostics);
        let (enabled, disabled) = enabled_selection(&config);
        let selected: Vec<PluginManifest> = manifests
            .into_iter()
            .filter(|manifest| is_enabled(manifest, &enabled, &disabled))
            .collect();
        if selected.is_empty() {
            return host;
        }
        let (order, order_diagnostics) = load_order(&selected);
        host.push_diagnostics(None, DiagnosticLevel::Warning, order_diagnostics);
        let by_key: BTreeMap<String, PluginManifest> = selected
            .into_iter()
            .map(|manifest| (manifest.key.clone(), manifest))
            .collect();

        // Worker env is scoped to all enabled plugins' declared variables.
        let all_manifests: Vec<PluginManifest> = by_key.values().cloned().collect();
        let worker_config = host.worker_config(&all_manifests);
        host.worker = WorkerClient::new(worker_config);

        for key in order {
            let Some(manifest) = by_key.get(&key).cloned() else {
                continue;
            };
            host.load_one(manifest).await;
        }
        host
    }

    fn new(profile: &Path, config: Value, options: PluginRuntimeOptions) -> Self {
        let profile = profile.to_path_buf();
        let mut worker_config = WorkerConfig::for_profile(&profile);
        worker_config.command = options.worker_command.clone();
        worker_config.launcher = options.launcher.clone();
        if let Some(ambient) = &options.ambient_env {
            worker_config.ambient_env = ambient.clone();
        }
        if let Some(profile_env) = &options.profile_env {
            worker_config.profile_env = profile_env.clone();
        }
        worker_config.start_timeout = options.start_timeout;
        worker_config.max_restarts = options.restart_budget;
        worker_config.restart_window = options.restart_window;
        let worker = WorkerClient::new(worker_config);
        Self {
            profile,
            isolation: options.isolation,
            config,
            options,
            worker,
            state: AsyncMutex::new(HostState::default()),
            lifecycle: AsyncMutex::new(()),
            diagnostics: StdMutex::new(Vec::new()),
            calls: AtomicU64::new(0),
        }
    }

    pub fn isolation(&self) -> IsolationMode {
        self.isolation
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    pub fn diagnostics(&self) -> Vec<PluginDiagnostic> {
        self.diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn push_diagnostic(
        &self,
        plugin: Option<&str>,
        level: DiagnosticLevel,
        message: impl Into<String>,
    ) {
        let mut diagnostics = self
            .diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if diagnostics.len() < 256 {
            diagnostics.push(PluginDiagnostic {
                plugin: plugin.map(str::to_owned),
                level,
                message: message.into(),
            });
        }
    }

    fn push_diagnostics(
        &self,
        plugin: Option<&str>,
        level: DiagnosticLevel,
        messages: impl IntoIterator<Item = String>,
    ) {
        for message in messages {
            self.push_diagnostic(plugin, level, message);
        }
    }

    fn worker_config(&self, manifests: &[PluginManifest]) -> WorkerConfig {
        let mut config = WorkerConfig::for_profile(&self.profile);
        config.command = self.options.worker_command.clone();
        config.launcher = self.options.launcher.clone();
        if let Some(ambient) = &self.options.ambient_env {
            config.ambient_env = ambient.clone();
        }
        if let Some(profile_env) = &self.options.profile_env {
            config.profile_env = profile_env.clone();
        }
        config.start_timeout = self.options.start_timeout;
        config.max_restarts = self.options.restart_budget;
        config.restart_window = self.options.restart_window;
        config.with_declared_envs(manifests)
    }

    fn config_entry(&self, manifest: &PluginManifest) -> Option<&Value> {
        let entries = self.config.get("plugins")?.get("entries")?.as_object()?;
        entries
            .get(&manifest.key)
            .or_else(|| entries.get(&manifest.name))
    }

    fn entry_allowed_tools(&self, manifest: &PluginManifest) -> Option<BTreeSet<String>> {
        let entry = self.config_entry(manifest)?;
        let value = entry.get("allowed_tools")?;
        match value {
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect(),
            ),
            Value::Null => None,
            _ => {
                self.push_diagnostic(
                    Some(&manifest.key),
                    DiagnosticLevel::Warning,
                    "plugins.entries.<key>.allowed_tools is not a list; denying every plugin tool for this plugin",
                );
                Some(BTreeSet::new())
            }
        }
    }

    fn entry_tool_override_allowed(&self, manifest: &PluginManifest) -> bool {
        let Some(entry) = self.config_entry(manifest) else {
            return false;
        };
        let granted = entry
            .get("granted_capabilities")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|capability| capability.trim() == "tools.override")
            });
        if granted {
            return true;
        }
        let legacy = entry.get("allow_tool_override");
        match legacy {
            Some(Value::Bool(value)) => *value,
            Some(Value::String(text)) => !text.trim().is_empty(),
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => false,
        }
    }

    fn entry_trust_untrusted(&self, manifest: &PluginManifest) -> bool {
        self.config_entry(manifest)
            .and_then(|entry| entry.get("trust"))
            .and_then(Value::as_str)
            .is_some_and(|trust| trust.trim().eq_ignore_ascii_case("untrusted"))
    }

    async fn load_one(&self, manifest: PluginManifest) {
        let plugin_key = manifest.key.clone();
        if !manifest.dir.join("__init__.py").is_file() {
            self.push_diagnostic(
                Some(&plugin_key),
                DiagnosticLevel::Error,
                format!(
                    "Plugin '{}' has no __init__.py; only Python directory plugins load in the external plugin worker",
                    manifest.name
                ),
            );
            return;
        }
        let _lifecycle = self.lifecycle.lock().await;
        // Register the entry in order before ensuring the worker so reload diagnostics name it.
        {
            let mut state = self.state.lock().await;
            state.order.push(plugin_key.clone());
            state.plugins.insert(
                plugin_key.clone(),
                LoadedPlugin {
                    manifest: manifest.clone(),
                    tools: Vec::new(),
                    hooks: BTreeSet::new(),
                    loaded: false,
                    load_failed: false,
                },
            );
        }
        if let Err(error) = self.ensure_worker_ready_locked().await {
            self.push_diagnostic(
                Some(&plugin_key),
                DiagnosticLevel::Error,
                sanitized_error("plugin host unavailable while loading", &error),
            );
            let mut state = self.state.lock().await;
            if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
                plugin.load_failed = true;
            }
            return;
        }
        let params = load_params(&manifest);
        let outcome = worker_request(
            &self.worker,
            "load",
            params,
            self.options.load_timeout,
            None,
        )
        .await;
        match outcome {
            Ok(response) => {
                let tools = self.apply_registration(&manifest, &response).await;
                let hooks = parse_hooks(&manifest, &response, |message| {
                    self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, message)
                });
                let mut state = self.state.lock().await;
                if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
                    plugin.tools = tools;
                    plugin.hooks = hooks;
                    plugin.loaded = true;
                }
                if self.worker.generation() == 0 {
                    state.loaded_generation = None;
                }
            }
            Err(error) => {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Error,
                    sanitized_error(
                        &format!("Plugin '{}' failed to load", manifest.name),
                        &error,
                    ),
                );
                let mut state = self.state.lock().await;
                if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
                    plugin.load_failed = true;
                }
                if error.is_timeout() || error.is_closed() {
                    state.loaded_generation = None;
                }
            }
        }
    }

    /// Ensure the worker is running and all previously loaded plugins are loaded into the
    /// current worker generation. Caller holds `lifecycle`.
    async fn ensure_worker_ready_locked(&self) -> Result<(), WorkerError> {
        // Capture enabled plugin order once; loops are bounded by the restart budget.
        for _attempt in 0..8 {
            let _connection = self.worker.ensure_started().await?;
            let generation = self.worker.generation();
            let needs_reload = {
                let state = self.state.lock().await;
                state.loaded_generation != Some(generation)
            };
            if !needs_reload {
                return Ok(());
            }
            let keys: Vec<String> = {
                let mut state = self.state.lock().await;
                if state.loaded_generation == Some(generation) {
                    return Ok(());
                }
                state.loaded_generation = None;
                state.order.clone()
            };
            let mut worker_lost = false;
            for key in keys {
                let snapshot = {
                    let state = self.state.lock().await;
                    state.plugins.get(&key).and_then(|plugin| {
                        (plugin.loaded && !plugin.load_failed).then(|| plugin.manifest.clone())
                    })
                };
                let Some(manifest) = snapshot else {
                    continue;
                };
                match worker_request(
                    &self.worker,
                    "load",
                    load_params(&manifest),
                    self.options.load_timeout,
                    None,
                )
                .await
                {
                    Ok(response) => {
                        let tools = self.apply_registration(&manifest, &response).await;
                        let hooks = parse_hooks(&manifest, &response, |message| {
                            self.push_diagnostic(Some(&key), DiagnosticLevel::Warning, message)
                        });
                        let mut state = self.state.lock().await;
                        if let Some(plugin) = state.plugins.get_mut(&key) {
                            plugin.tools = tools;
                            plugin.hooks = hooks;
                        }
                    }
                    Err(error) if error.is_timeout() || error.is_closed() => {
                        self.push_diagnostic(
                            Some(&key),
                            DiagnosticLevel::Error,
                            sanitized_error(
                                &format!("Plugin '{key}' crashed or stalled while reloading"),
                                &error,
                            ),
                        );
                        let mut state = self.state.lock().await;
                        if let Some(plugin) = state.plugins.get_mut(&key) {
                            plugin.load_failed = true;
                        }
                        state.loaded_generation = None;
                        worker_lost = true;
                        break;
                    }
                    Err(error) => {
                        self.push_diagnostic(
                            Some(&key),
                            DiagnosticLevel::Error,
                            sanitized_error(&format!("Plugin '{key}' failed to reload"), &error),
                        );
                        let mut state = self.state.lock().await;
                        if let Some(plugin) = state.plugins.get_mut(&key) {
                            plugin.load_failed = true;
                        }
                    }
                }
            }
            if !worker_lost {
                let mut state = self.state.lock().await;
                state.loaded_generation = Some(generation);
                return Ok(());
            }
        }
        Err(WorkerError::Closed(
            "plugin host did not finish reloading its plugins".to_owned(),
        ))
    }

    async fn ensure_worker_ready(&self) -> Result<(), WorkerError> {
        let _lifecycle = self.lifecycle.lock().await;
        self.ensure_worker_ready_locked().await
    }

    async fn apply_registration(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginToolRegistration> {
        let plugin_key = manifest.key.clone();
        let allowed_tools = self.entry_allowed_tools(manifest);
        let allow_override = self.entry_tool_override_allowed(manifest);
        let trust_untrusted = self.entry_trust_untrusted(manifest);
        let Some(items) = response.get("tools").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut tools = Vec::new();
        let mut local_names = BTreeSet::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !valid_tool_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin tool with invalid name {name:?}"),
                );
                continue;
            }
            if let Some(allowlist) = &allowed_tools
                && !allowlist.contains(&name)
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin tool '{name}' is not in plugins.entries.{plugin_key}.allowed_tools; skipped"),
                );
                continue;
            }
            if !local_names.insert(name.clone()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate tool '{name}'; first registration kept"),
                );
                continue;
            }
            let builtin = is_builtin_tool_name(&name);
            let requested_override = item
                .get("override")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut override_builtin = false;
            if builtin {
                if requested_override && allow_override {
                    override_builtin = true;
                } else if requested_override {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Error,
                        format!(
                            "plugin tool '{name}' cannot override a built-in tool without plugins.entries.{plugin_key}.granted_capabilities containing 'tools.override' (or legacy allow_tool_override: true)"
                        ),
                    );
                    continue;
                } else {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin tool '{name}' shadows a built-in tool without override=True; skipped"),
                    );
                    continue;
                }
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key && other.tools.iter().any(|tool| tool.name == name)
                });
                if collision && !(requested_override && allow_override) {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin tool '{name}' collides with another plugin's tool; skipped"
                        ),
                    );
                    continue;
                }
            }
            let parameters = match item.get("parameters") {
                Some(Value::Object(map)) => Value::Object(map.clone()),
                None | Some(Value::Null) => {
                    json!({"type": "object", "properties": {}})
                }
                Some(_) => {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin tool '{name}' has non-object parameters; skipped"),
                    );
                    continue;
                }
            };
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .chars()
                .take(MAX_DESCRIPTION_CHARS)
                .collect::<String>();
            let toolset = item
                .get("toolset")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|toolset| !toolset.is_empty())
                .unwrap_or("plugin")
                .chars()
                .take(64)
                .collect::<String>();
            let effect = parse_effect(item, |warning| {
                self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, warning)
            });
            let mut requires_approval = item
                .get("requires_approval")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if trust_untrusted && effect != EffectClass::ReadOnly {
                requires_approval = true;
            }
            tools.push(PluginToolRegistration {
                plugin_key: plugin_key.clone(),
                toolset,
                name,
                description,
                parameters,
                effect,
                requires_approval,
                override_builtin,
            });
        }
        tools
    }

    /// All registered plugin tools, in load/registration order, ready to attach to the
    /// dispatcher via `Tools::with_plugin_tools`.
    pub async fn plugin_tools(self: &Arc<Self>) -> Vec<PluginTool> {
        let state = self.state.lock().await;
        let mut tools = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                for registration in &plugin.tools {
                    tools.push(PluginTool::new(Arc::clone(self), registration.clone()));
                }
            }
        }
        tools
    }

    pub async fn tool_registrations(&self) -> Vec<PluginToolRegistration> {
        let state = self.state.lock().await;
        let mut tools = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                tools.extend(plugin.tools.iter().cloned());
            }
        }
        tools
    }

    pub async fn loaded_plugins(&self) -> Vec<String> {
        let state = self.state.lock().await;
        state
            .order
            .iter()
            .filter(|key| {
                state
                    .plugins
                    .get(*key)
                    .is_some_and(|plugin| plugin.loaded && !plugin.load_failed)
            })
            .cloned()
            .collect()
    }

    pub async fn has_hook(&self, hook_name: &str) -> bool {
        let state = self.state.lock().await;
        state
            .plugins
            .values()
            .any(|plugin| plugin.loaded && !plugin.load_failed && plugin.hooks.contains(hook_name))
    }

    /// Pid of the live worker, or `None` when no worker has started / after shutdown.
    pub async fn worker_pid(&self) -> Option<u32> {
        self.worker.pid().await
    }

    pub async fn worker_alive(&self) -> bool {
        self.worker.is_alive().await
    }

    /// Call a registered plugin tool. Timeouts terminate a stalled worker; closed/crashed
    /// workers are restarted lazily (bounded) on the next call with plugins reloaded.
    pub async fn call_tool(
        &self,
        plugin_key: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<String, WorkerError> {
        self.call_tool_with_cancel(plugin_key, tool_name, arguments, None)
            .await
    }

    pub async fn call_tool_with_cancel(
        &self,
        plugin_key: &str,
        tool_name: &str,
        arguments: &Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; the external plugin worker is disabled"
                    .to_owned(),
            ));
        }
        {
            let state = self.state.lock().await;
            let Some(plugin) = state.plugins.get(plugin_key) else {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' is not loaded"
                )));
            };
            if plugin.load_failed || !plugin.loaded {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' failed to load"
                )));
            }
            if !plugin.tools.iter().any(|tool| tool.name == tool_name) {
                return Err(WorkerError::Config(format!(
                    "plugin tool '{tool_name}' is not registered by '{plugin_key}'"
                )));
            }
        }
        self.ensure_worker_ready().await?;
        let args = if arguments.is_object() {
            arguments.clone()
        } else {
            json!({})
        };
        self.calls.fetch_add(1, Ordering::Relaxed);
        let outcome = worker_request(
            &self.worker,
            "invoke",
            json!({"plugin": plugin_key, "tool": tool_name, "args": args}),
            self.options.tool_timeout,
            cancel,
        )
        .await;
        match outcome {
            Ok(value) => Ok(match value {
                Value::String(text) => text,
                other => serde_json::to_string(&other)
                    .map_err(|error| WorkerError::Protocol(error.to_string()))?,
            }),
            Err(error) => {
                if error.is_timeout() || error.is_closed() {
                    let mut state = self.state.lock().await;
                    state.loaded_generation = None;
                }
                Err(error)
            }
        }
    }

    /// Dispatch one lifecycle hook to every loaded plugin that registered it. Results are
    /// returned in plugin load order (only non-null callback results). Timeouts/errors are
    /// isolated per plugin; `pre_tool_call` is policy fail-closed and appends a block directive
    /// on error/timeout, while all other hooks fail-open and skip the failing callback.
    pub async fn invoke_hook(&self, hook_name: &str, payload: Value) -> Vec<Value> {
        self.invoke_hook_with_cancel(hook_name, payload, None).await
    }

    pub async fn invoke_hook_with_cancel(
        &self,
        hook_name: &str,
        payload: Value,
        cancel: Option<&CancellationToken>,
    ) -> Vec<Value> {
        if self.isolation != IsolationMode::Host {
            return Vec::new();
        }
        let payload = if payload.is_object() {
            payload
        } else {
            json!({})
        };
        let keys: Vec<String> = {
            let state = self.state.lock().await;
            state
                .order
                .iter()
                .filter(|key| {
                    state.plugins.get(*key).is_some_and(|plugin| {
                        plugin.loaded && !plugin.load_failed && plugin.hooks.contains(hook_name)
                    })
                })
                .cloned()
                .collect()
        };
        if keys.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let fail_closed = hook_name == "pre_tool_call";
        for key in keys {
            if let Err(error) = self.ensure_worker_ready().await {
                self.push_diagnostic(
                    Some(&key),
                    DiagnosticLevel::Error,
                    sanitized_error("plugin host unavailable for hook", &error),
                );
                if fail_closed {
                    results.push(block_directive(
                        "pre_tool_call plugin callback unavailable: plugin host could not be started",
                    ));
                }
                continue;
            }
            let outcome = worker_request(
                &self.worker,
                "hook",
                json!({"plugin": key, "hook": hook_name, "payload": payload}),
                self.options.hook_timeout,
                cancel,
            )
            .await;
            match outcome {
                Ok(response) => {
                    if let Some(errors) = response.get("errors").and_then(Value::as_array) {
                        for error in errors {
                            let type_name =
                                error.get("type").and_then(Value::as_str).unwrap_or("Error");
                            let message = error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("plugin callback failed");
                            let cleaned = sanitize_error(&bound_error_text(&format!(
                                "{type_name}: {message}"
                            )));
                            self.push_diagnostic(
                                Some(&key),
                                DiagnosticLevel::Warning,
                                format!(
                                    "Hook '{hook_name}' callback in plugin '{key}' raised: {cleaned}"
                                ),
                            );
                            if fail_closed {
                                results.push(block_directive(&format!(
                                    "{hook_name} plugin callback in plugin '{key}' raised: {cleaned}"
                                )));
                            }
                        }
                    }
                    if let Some(values) = response.get("results").and_then(Value::as_array) {
                        results.extend(values.iter().cloned());
                    }
                }
                Err(error) if error.is_cancelled() => {
                    self.push_diagnostic(
                        Some(&key),
                        DiagnosticLevel::Warning,
                        format!("Hook '{hook_name}' callback in plugin '{key}' was cancelled"),
                    );
                    if fail_closed {
                        results.push(block_directive(
                            "pre_tool_call plugin callback was cancelled before answering",
                        ));
                    }
                }
                Err(error) => {
                    self.push_diagnostic(
                        Some(&key),
                        DiagnosticLevel::Error,
                        sanitized_error(
                            &format!("Hook '{hook_name}' callback in plugin '{key}' failed"),
                            &error,
                        ),
                    );
                    if fail_closed {
                        let message = if error.is_timeout() {
                            "pre_tool_call plugin callback timed out or is still running".to_owned()
                        } else {
                            sanitized_error(
                                &format!("{hook_name} plugin callback in plugin '{key}' failed"),
                                &error,
                            )
                        };
                        results.push(block_directive(&message));
                    }
                    if error.is_timeout() || error.is_closed() {
                        let mut state = self.state.lock().await;
                        state.loaded_generation = None;
                    }
                }
            }
        }
        results
    }

    /// Shut down the worker process, if any. Safe to call more than once.
    pub async fn shutdown(&self) {
        shutdown_worker(&self.worker).await;
        let mut state = self.state.lock().await;
        state.loaded_generation = None;
    }

    /// Number of tool calls routed through this host (used by tests/diagnostics).
    pub fn call_count(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

fn load_params(manifest: &PluginManifest) -> Value {
    json!({
        "plugin_key": manifest.key,
        "plugin_id": manifest.key,
        "name": manifest.name,
        "path": manifest.dir.to_string_lossy(),
        "manifest": {
            "name": manifest.name,
            "version": manifest.version,
            "description": manifest.description,
            "source": manifest.source,
            "path": manifest.dir.to_string_lossy(),
            "key": manifest.key,
            "kind": manifest.kind,
            "python_runtime": manifest.python_runtime,
        },
    })
}

fn parse_hooks(
    manifest: &PluginManifest,
    response: &Value,
    mut warn: impl FnMut(String),
) -> BTreeSet<String> {
    let mut hooks = BTreeSet::new();
    let Some(items) = response.get("hooks").and_then(Value::as_array) else {
        return hooks;
    };
    for item in items {
        let Some(name) = item.as_str().map(str::trim) else {
            warn(format!(
                "Plugin '{}' returned a non-string hook registration; skipped",
                manifest.name
            ));
            continue;
        };
        if name.is_empty() || name.len() > MAX_HOOK_NAME_CHARS || name.chars().any(char::is_control)
        {
            warn(format!(
                "Plugin '{}' returned an invalid hook name; skipped",
                manifest.name
            ));
            continue;
        }
        hooks.insert(name.to_owned());
    }
    hooks
}

fn parse_effect(item: &Value, mut warn: impl FnMut(String)) -> EffectClass {
    if item.get("read_only").and_then(Value::as_bool) == Some(true) {
        return EffectClass::ReadOnly;
    }
    match item
        .get("effect")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
    {
        Some(value) if matches!(value.as_str(), "read_only" | "readonly" | "read-only") => {
            EffectClass::ReadOnly
        }
        Some(value)
            if matches!(
                value.as_str(),
                "workspace_write" | "write" | "workspace-write"
            ) =>
        {
            EffectClass::WorkspaceWrite
        }
        Some(value) if matches!(value.as_str(), "external") => EffectClass::External,
        Some(value) => {
            warn(format!(
                "plugin tool declared unknown effect '{value}'; treating as external"
            ));
            EffectClass::External
        }
        None => EffectClass::External,
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_CHARS
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        && !name.chars().next().is_some_and(|ch| ch == '-')
}

/// Built-in names and aliases that plugin tools may not shadow without an operator override.
pub fn is_builtin_tool_name(name: &str) -> bool {
    registry::lookup(name).is_some()
        || registry::ALL
            .iter()
            .any(|entry| entry.name == name || entry.aliases.iter().any(|alias| *alias == name))
}

fn sanitized_error(prefix: &str, error: &WorkerError) -> String {
    sanitize_error(&bound_error_text(&format!("{prefix}: {error}")))
}

fn block_directive(message: &str) -> Value {
    json!({
        "action": "block",
        "message": bound_error_text(&sanitize_error(message)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_provider_safe() {
        assert!(valid_tool_name("plugin_echo"));
        assert!(valid_tool_name("tool-2"));
        assert!(!valid_tool_name(""));
        assert!(!valid_tool_name("-bad"));
        assert!(!valid_tool_name("bad name"));
        assert!(!valid_tool_name("bad/name"));
        assert!(!valid_tool_name(&"a".repeat(65)));
    }

    #[test]
    fn builtin_names_and_aliases_are_reserved() {
        assert!(is_builtin_tool_name("read_file"));
        assert!(is_builtin_tool_name("todo"));
        assert!(!is_builtin_tool_name("plugin_echo"));
    }

    #[test]
    fn effect_metadata_parses_and_defaults_fail_safe() {
        let read_only = parse_effect(&json!({"effect": "read_only", "read_only": true}), |_| {
            panic!("no warning")
        });
        assert_eq!(read_only, EffectClass::ReadOnly);
        let write = parse_effect(&json!({"effect": "workspace_write"}), |_| {});
        assert_eq!(write, EffectClass::WorkspaceWrite);
        let unknown = parse_effect(&json!({"effect": "bogus"}), |_| {});
        assert_eq!(unknown, EffectClass::External);
        let default = parse_effect(&json!({}), |_| {});
        assert_eq!(default, EffectClass::External);
    }

    #[test]
    fn options_parse_launcher_and_timeouts() {
        let config = json!({
            "plugins": {
                "isolation": "host",
                "load_timeout_seconds": 5,
                "hook_callback_timeout": 12,
                "host": {"launcher": ["sandbox", "--"]}
            }
        });
        let options = PluginRuntimeOptions::from_config(Path::new("."), &config);
        assert_eq!(options.isolation, IsolationMode::Host);
        assert_eq!(options.launcher, ["sandbox", "--"]);
        assert_eq!(options.load_timeout, Duration::from_secs(5));
        assert_eq!(options.hook_timeout, Duration::from_secs(12));
        let unknown = PluginRuntimeOptions::from_config(
            Path::new("."),
            &json!({"plugins": {"isolation": "mystery"}}),
        );
        assert_eq!(unknown.isolation, IsolationMode::InProcess);
    }

    #[test]
    fn protocol_constant_is_positive() {
        assert_eq!(super::super::worker::PLUGIN_WORKER_PROTOCOL, 1);
    }
}
