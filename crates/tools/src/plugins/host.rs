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
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::auxiliary_task::{PluginAuxiliaryTask, build_plugin_auxiliary_task};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_config::profile_config;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::mcp::content::{bound_error_text, sanitize_error, tool_error_json};
use crate::registry::{self, EffectClass};
use hermes_runtime::TurnHooks;

use super::blueprints::{
    PluginAutomationBlueprint, build_plugin_blueprint, finalize_plugin_blueprint,
};
use super::config_facade;
use super::in_process::{self, InProcessRuntimeStatus};
use super::llm::{self, PluginLlmBackend};
use super::manifest::{
    PluginDiscoveryOptions, PluginManifest, capability_legacy_path, current_platform,
    discover_plugins_with_options, enabled_selection, is_enabled, load_order,
    running_hermes_version, version_satisfies, version_spec_valid,
};
use super::portable::load_portable_package;
use super::worker::{
    DEFAULT_HOOK_TIMEOUT, DEFAULT_LOAD_TIMEOUT, DEFAULT_RESTART_BUDGET, DEFAULT_RESTART_WINDOW,
    DEFAULT_TOOL_TIMEOUT, HostRequestHandler, IsolationMode, MAX_HOOK_TIMEOUT, MAX_LOAD_TIMEOUT,
    WorkerClient, WorkerConfig, WorkerError, shutdown_worker, worker_request,
    worker_request_optional,
};

/// Maximum model-facing plugin tool result size (chars), matching MCP's hard cap.
pub const MAX_PLUGIN_TOOL_RESULT_CHARS: usize = 2_000_000;
const MAX_DESCRIPTION_CHARS: usize = 8_000;
const MAX_TOOL_NAME_CHARS: usize = 64;
const MAX_HOOK_NAME_CHARS: usize = 128;

/// Optional host-side dispatcher for `ctx.dispatch_tool` calls from plugins. When unset the
/// host's bounded default dispatches to hosted plugin tools (subject to the calling plugin's
/// `plugins.entries.<key>.dispatch_tools` allowlist); native tool dispatch remains a seam for
/// a host that can supply the live tool set.
#[async_trait]
pub trait HostToolDispatch: Send + Sync {
    async fn dispatch_tool(
        &self,
        plugin_key: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<String, WorkerError>;
}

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
    /// `plugins.load_timeout_seconds: 0` disables the per-plugin load deadline.
    pub load_timeout_disabled: bool,
    pub hook_timeout: Duration,
    /// `plugins.hook_callback_timeout: 0` disables the callback/middleware deadline.
    pub hook_timeout_disabled: bool,
    pub tool_timeout: Duration,
    pub start_timeout: Duration,
    pub restart_budget: usize,
    pub restart_window: Duration,
    /// Discovery seams: opt-in project plugins and entry-point metadata paths.
    pub discovery: PluginDiscoveryOptions,
    /// Optional host-side native tool dispatcher for `ctx.dispatch_tool`.
    pub host_tool_dispatcher: Option<Arc<dyn HostToolDispatch>>,
    /// Optional host-side backend for the trust-gated `ctx.llm` facade.
    pub llm_backend: Option<Arc<dyn PluginLlmBackend>>,
    /// Forward reasoning deltas to `on_stream_delta` (`plugins.stream_reasoning_deltas`).
    pub stream_reasoning_deltas: bool,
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
        let (load_timeout, load_timeout_disabled) = timeout_setting(
            doc::get_path(config, "plugins.load_timeout_seconds")
                .ok()
                .flatten()
                .and_then(Value::as_f64),
            DEFAULT_LOAD_TIMEOUT,
            MAX_LOAD_TIMEOUT,
        );
        let (hook_timeout, hook_timeout_disabled) = timeout_setting(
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
            load_timeout_disabled,
            hook_timeout,
            hook_timeout_disabled,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            start_timeout: super::worker::DEFAULT_START_TIMEOUT,
            restart_budget: DEFAULT_RESTART_BUDGET,
            restart_window: DEFAULT_RESTART_WINDOW,
            discovery: PluginDiscoveryOptions::from_env(),
            host_tool_dispatcher: None,
            llm_backend: None,
            stream_reasoning_deltas: doc::get_path(config, "plugins.stream_reasoning_deltas")
                .ok()
                .flatten()
                .and_then(Value::as_bool)
                .unwrap_or(false),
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

fn timeout_setting(value: Option<f64>, default: Duration, max: Duration) -> (Duration, bool) {
    match value {
        Some(seconds) if seconds.is_finite() && seconds == 0.0 => (default, true),
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => (
            Duration::from_secs_f64(seconds.min(max.as_secs_f64())),
            false,
        ),
        _ => (default, false),
    }
}

fn base_worker_config(profile: &Path, options: &PluginRuntimeOptions) -> WorkerConfig {
    let mut config = WorkerConfig::for_profile(profile);
    config.command = options.worker_command.clone();
    config.launcher = options.launcher.clone();
    if let Some(ambient) = &options.ambient_env {
        config.ambient_env = ambient.clone();
    }
    if let Some(profile_env) = &options.profile_env {
        config.profile_env = profile_env.clone();
    }
    config.start_timeout = options.start_timeout;
    config.max_restarts = options.restart_budget;
    config.restart_window = options.restart_window;
    config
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

/// One plugin-registered slash command (`ctx.register_command`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PluginCommandRegistration {
    #[serde(skip_serializing)]
    pub plugin_key: String,
    pub name: String,
    pub description: String,
    pub args_hint: String,
    pub argument_mode: Option<String>,
    pub busy_policy: Option<String>,
}

/// One plugin-registered CLI subcommand (`ctx.register_cli_command`). The host validates the
/// name, projects the metadata for CLI listing, and can execute the worker's `handler_fn`
/// through [`PluginHost::execute_cli_command`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCliCommandRegistration {
    pub plugin_key: String,
    pub name: String,
    pub help: String,
    pub description: String,
    pub has_handler: bool,
}

/// One plugin session-environment registration (`ctx.register_session_env`): the declared
/// variable names resolved per `session_id` at child spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSessionEnvRegistration {
    pub plugin_key: String,
    pub names: Vec<String>,
}

/// One plugin language-pack layer (`ctx.register_locale` / `ctx.register_locale_dir` or a
/// manifest-only `provides_locales` pack). `messages` is the flattened `dotted.key -> text`
/// catalog; layers merge in load order with the last writer winning key by key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLocaleRegistration {
    pub plugin_key: String,
    pub lang: String,
    pub surface: String,
    pub messages: BTreeMap<String, String>,
    pub source: String,
    pub endonym: Option<String>,
    pub rtl: bool,
}

/// One native MCP server config contributed by a portable `plugin.json` package (`mcp.json`).
#[derive(Clone, Debug, PartialEq)]
pub struct PluginMcpServerRegistration {
    pub plugin_key: String,
    pub name: String,
    pub config: Value,
}

/// One plugin-registered skill (`ctx.register_skill`). The path is validated to live inside the
/// plugin directory and canonicalized before being exposed.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginSkillRegistration {
    pub plugin_key: String,
    pub qualified_name: String,
    pub namespace: String,
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub frontmatter: Value,
}

/// One data-only model provider profile (`ctx.register_provider`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PluginProviderRegistration {
    pub plugin_key: String,
    pub name: String,
    pub base_url: String,
    pub key_env: Option<String>,
    pub aliases: Vec<String>,
    pub api_mode: Option<String>,
    pub display_name: Option<String>,
    pub model: Option<String>,
}

/// One object-taking provider registered through `ctx.register_<kind>_provider(...)` or
/// `ctx.register_provider_object(...)`. The live object stays in the external worker; the host
/// stores its validated descriptor and invokes methods through the worker's `provider_call` op.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PluginObjectProviderRegistration {
    pub plugin_key: String,
    pub kind: String,
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    pub methods: Vec<String>,
    pub attributes: Value,
}

/// One bounded system prompt section (`ctx.register_system_prompt_section`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PluginSystemPromptSection {
    #[serde(skip_serializing)]
    pub plugin_key: String,
    pub id: String,
    pub content: String,
    pub position: String,
    pub max_chars: usize,
    /// `ctx.register_system_prompt_section(id, callable)`: evaluated with session info at prompt
    /// render time through the worker (`system_prompt_sections_text_with_session`).
    pub dynamic: bool,
}

/// Outcome of applying one request middleware chain.
#[derive(Clone, Debug)]
pub struct MiddlewareOutcome {
    pub payload: Value,
    pub changed: bool,
    pub results: Vec<Value>,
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
    /// Platforms this tool's toolset defaults on for (`register_tool(default_platforms=...)`).
    /// Empty means every platform; a toolset is platform-scoped only when every tool names
    /// platforms (union), matching upstream `get_plugin_toolset_default_platforms`.
    pub default_platforms: Vec<String>,
    /// Declared per-tool model-facing result cap (`register_tool(max_result_size_chars=...)`),
    /// clamped to [`MAX_PLUGIN_TOOL_RESULT_CHARS`]; `None` uses the host default cap.
    pub max_result_size_chars: Option<usize>,
    /// Static declared `deadline_floor` seconds (callable declarations are evaluated through
    /// [`PluginHost::deadline_floor_for_tool`]).
    pub deadline_floor_seconds: Option<f64>,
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

    pub fn default_platforms(&self) -> &[String] {
        &self.registration.default_platforms
    }

    pub fn max_result_size_chars(&self) -> usize {
        self.registration
            .max_result_size_chars
            .unwrap_or(MAX_PLUGIN_TOOL_RESULT_CHARS)
    }

    pub fn deadline_floor_seconds(&self) -> Option<f64> {
        self.registration.deadline_floor_seconds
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

    /// Resolve the call's declared `deadline_floor` seconds from the worker, if any. Callable
    /// declarations are evaluated in the worker against `arguments`; malformed/raising
    /// declarations degrade to `None` (upstream `get_deadline_floor`).
    pub async fn deadline_floor(&self, arguments: &Value) -> Option<Duration> {
        self.host
            .deadline_floor_for_tool(
                &self.registration.plugin_key,
                &self.registration.name,
                arguments,
            )
            .await
            .ok()
            .flatten()
    }

    /// Invoke the plugin handler in the external worker. Closed-schema unknown arguments are
    /// refused before the handler runs (upstream `tools/arg_validation.py`), errors become
    /// bounded, sanitized JSON `{"error": ...}` payloads like other model-facing tools, and
    /// results are bounded by the tool's `max_result_size_chars` declaration (or the host cap).
    pub async fn call_for_model(&self, arguments: &Value) -> String {
        let validation = crate::arg_validation::check_tool_args(
            &self.registration.name,
            None,
            &self.registration.parameters,
            arguments,
        );
        if let Some(refusal) = validation.refusal {
            return tool_error_json(&sanitize_error(&bound_error_text(&refusal)));
        }
        match self
            .host
            .call_tool(
                &self.registration.plugin_key,
                &self.registration.name,
                arguments,
            )
            .await
        {
            Ok(result) => bound_tool_result_with_cap(result, self.max_result_size_chars()),
            Err(error) => tool_error_json(&sanitize_error(&bound_error_text(&error.to_string()))),
        }
    }
}

fn bound_tool_result_with_cap(result: String, cap: usize) -> String {
    let cap = cap.clamp(1, MAX_PLUGIN_TOOL_RESULT_CHARS);
    if result.chars().count() <= cap {
        return result;
    }
    let mut out: String = result.chars().take(cap).collect();
    out.push_str("… [truncated]");
    out
}

struct AppliedRegistrations {
    tools: Vec<PluginToolRegistration>,
    hooks: BTreeSet<String>,
    commands: Vec<PluginCommandRegistration>,
    cli_commands: Vec<PluginCliCommandRegistration>,
    automation_blueprints: Vec<PluginAutomationBlueprint>,
    session_env: Vec<PluginSessionEnvRegistration>,
    locales: Vec<PluginLocaleRegistration>,
    skills: Vec<PluginSkillRegistration>,
    middleware: BTreeSet<String>,
    providers: Vec<PluginProviderRegistration>,
    object_providers: Vec<PluginObjectProviderRegistration>,
    auxiliary_tasks: Vec<PluginAuxiliaryTask>,
    sections: Vec<PluginSystemPromptSection>,
}

struct LoadedPlugin {
    manifest: PluginManifest,
    tools: Vec<PluginToolRegistration>,
    hooks: BTreeSet<String>,
    commands: Vec<PluginCommandRegistration>,
    cli_commands: Vec<PluginCliCommandRegistration>,
    automation_blueprints: Vec<PluginAutomationBlueprint>,
    session_env: Vec<PluginSessionEnvRegistration>,
    locales: Vec<PluginLocaleRegistration>,
    skills: Vec<PluginSkillRegistration>,
    middleware: BTreeSet<String>,
    providers: Vec<PluginProviderRegistration>,
    object_providers: Vec<PluginObjectProviderRegistration>,
    auxiliary_tasks: Vec<PluginAuxiliaryTask>,
    sections: Vec<PluginSystemPromptSection>,
    mcp_servers: Vec<PluginMcpServerRegistration>,
    loaded: bool,
    load_failed: bool,
}

#[derive(Default)]
struct HostState {
    plugins: BTreeMap<String, LoadedPlugin>,
    order: Vec<String>,
    loaded_generation: Option<u64>,
}

/// Shared interior of a [`PluginHost`]. `PluginHost` is a cheap Arc handle so nested worker
/// requests (`ctx.dispatch_tool`) can call back into the same host without a second state copy.
/// Shared state behind a [`PluginHost`] handle.
pub struct HostInner {
    profile: PathBuf,
    isolation: IsolationMode,
    config: StdMutex<Value>,
    options: PluginRuntimeOptions,
    worker: WorkerClient,
    state: AsyncMutex<HostState>,
    lifecycle: AsyncMutex<()>,
    state_io: AsyncMutex<()>,
    in_process_status: InProcessRuntimeStatus,
    diagnostics: StdMutex<Vec<PluginDiagnostic>>,
    discovered: StdMutex<Vec<PluginManifest>>,
    calls: AtomicU64,
    dispatch_depth: AtomicU64,
}

/// One profile's plugin host. Construct with [`PluginHost::load_profile`] (or
/// [`PluginHost::load_with_options`] for tests), then attach [`Self::plugin_tools`] to the
/// dispatcher and call [`Self::invoke_hook`] at lifecycle points.
pub struct PluginHost {
    inner: Arc<HostInner>,
}

impl std::ops::Deref for PluginHost {
    type Target = HostInner;

    fn deref(&self) -> &HostInner {
        &self.inner
    }
}

struct HostRequestAdapter {
    host: Weak<HostInner>,
}

#[async_trait]
impl HostRequestHandler for HostRequestAdapter {
    async fn handle_host_request(&self, method: &str, params: Value) -> Result<Value, WorkerError> {
        let Some(inner) = self.host.upgrade() else {
            return Err(WorkerError::Closed(
                "plugin host is no longer available".to_owned(),
            ));
        };
        let host = PluginHost { inner };
        let profile_root = host.profile.clone();
        match method {
            "dispatch_tool" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let tool_name = params
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = params.get("args").cloned().unwrap_or(Value::Null);
                let result = host
                    .dispatch_tool_from_plugin(plugin_key, tool_name, &arguments)
                    .await?;
                Ok(Value::String(result))
            }
            "get_config" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let default = params.get("default").cloned().unwrap_or(Value::Null);
                Ok(host
                    .plugin_config_lookup(plugin_key, key)
                    .await
                    .unwrap_or(default))
            }
            "set_config" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                host.set_plugin_config(plugin_key, key, value).await?;
                Ok(Value::Null)
            }
            "mark_profile_run_elsewhere" => {
                let plugin = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let profile = params
                    .get("profile")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let state_root =
                    hermes_config::profiles_run_elsewhere::state_root_for_home(&profile_root);
                hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
                    &state_root,
                    profile,
                    plugin,
                )
                .map(|entry| {
                    json!({
                        "profile": entry.profile,
                        "plugin": entry.plugin,
                        "since": entry.since,
                        "path": entry.path.display().to_string(),
                    })
                })
                .map_err(|message| WorkerError::Remote {
                    type_name: "ValueError".to_owned(),
                    message,
                })
            }
            "clear_profile_run_elsewhere" => {
                let plugin = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let profile = params
                    .get("profile")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let state_root =
                    hermes_config::profiles_run_elsewhere::state_root_for_home(&profile_root);
                hermes_config::profiles_run_elsewhere::clear_profile_run_elsewhere(
                    &state_root,
                    profile,
                    plugin,
                )
                .map(|removed| json!(removed))
                .map_err(|message| WorkerError::Remote {
                    type_name: "ValueError".to_owned(),
                    message,
                })
            }
            "llm_complete" => host.handle_llm_request(params).await,
            "register_redaction_patterns" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin");
                let patterns: Vec<String> = params
                    .get("patterns")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let accepted = crate::redact::register_redaction_patterns(plugin_key, &patterns);
                Ok(json!(accepted))
            }
            "redact_text" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let force = params
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let policy = hermes_config::redaction::RedactionPolicy::for_profile(&profile_root);
                Ok(Value::String(crate::redact::redact_sensitive_text_full(
                    text,
                    crate::redact::RedactOptions {
                        force,
                        file_read: true,
                        secret_file: true,
                        redact_url_credentials: true,
                        redact_enabled: policy.redact_secrets,
                        keep_phone_numbers: !policy.redact_phone_numbers,
                        ..crate::redact::RedactOptions::default()
                    },
                )))
            }
            "has_capability" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let capability = params
                    .get("capability")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(Value::Bool(
                    host.plugin_has_capability(plugin_key, capability).await,
                ))
            }
            "state_get" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let default = params.get("default").cloned().unwrap_or(Value::Null);
                Ok(host.state_get(plugin_key, key).await?.unwrap_or(default))
            }
            "state_set" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                host.state_set(plugin_key, key, value).await?;
                Ok(Value::Bool(true))
            }
            "state_delete" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(Value::Bool(host.state_delete(plugin_key, key).await?))
            }
            "state_keys" => {
                let plugin_key = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(json!(host.state_keys(plugin_key).await?))
            }
            other => Err(WorkerError::Protocol(format!(
                "unknown host request method {other:?}"
            ))),
        }
    }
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

    /// Build a host with explicit options/config. Discovery always records the manifests known
    /// to this profile (in-process seam); only `plugins.isolation: host` starts the external
    /// Python worker and loads enabled plugins.
    pub async fn load_with_options(
        profile: &Path,
        config: Value,
        options: PluginRuntimeOptions,
    ) -> Self {
        let (manifests, mut diagnostic_messages) =
            discover_plugins_with_options(profile, &options.discovery);
        let discovered = manifests.clone();
        let in_process_status = in_process::status(&config);
        if options.isolation == IsolationMode::InProcess
            && let InProcessRuntimeStatus::Unsupported { .. } = &in_process_status
        {
            diagnostic_messages.push(in_process::refusal_message(discovered.len()));
        }
        let mut worker_config = base_worker_config(profile, &options);
        let mut to_load: Vec<PluginManifest> = Vec::new();
        if options.isolation == IsolationMode::Host {
            let (enabled, disabled) = enabled_selection(&config);
            let current_platform = current_platform();
            let selected: Vec<PluginManifest> = manifests
                .into_iter()
                .filter(|manifest| is_enabled(manifest, &enabled, &disabled))
                .filter(|manifest| {
                    if !manifest.supports_platform(&current_platform) {
                        diagnostic_messages.push(format!(
                            "Plugin '{}' is unavailable on {}; supported platforms: {}; skipped",
                            manifest.name,
                            current_platform,
                            if manifest.platforms.is_empty() {
                                "(all)".to_owned()
                            } else {
                                manifest.platforms.join(", ")
                            }
                        ));
                        return false;
                    }
                    if manifest.requires_hermes.trim().is_empty() {
                        return true;
                    }
                    let spec = manifest.requires_hermes.trim();
                    if !version_spec_valid(spec) {
                        diagnostic_messages.push(format!(
                            "Plugin '{}' has invalid requires_hermes spec '{}'; skipped",
                            manifest.name, spec
                        ));
                        return false;
                    }
                    let current = running_hermes_version();
                    if !version_satisfies(spec, &current) {
                        diagnostic_messages.push(format!(
                            "Plugin '{}' requires Hermes '{}' (running {}); skipped",
                            manifest.name, spec, current
                        ));
                        return false;
                    }
                    true
                })
                .collect();
            if !selected.is_empty() {
                let (order, order_diagnostics) = load_order(&selected);
                diagnostic_messages.extend(order_diagnostics);
                let by_key: BTreeMap<String, PluginManifest> = selected
                    .into_iter()
                    .map(|manifest| (manifest.key.clone(), manifest))
                    .collect();
                let all_manifests: Vec<PluginManifest> = by_key.values().cloned().collect();
                worker_config = worker_config.with_declared_envs(&all_manifests);
                for key in order {
                    if let Some(manifest) = by_key.get(&key) {
                        to_load.push(manifest.clone());
                    }
                }
            }
        }
        let diagnostics = diagnostic_messages
            .into_iter()
            .map(|message| PluginDiagnostic {
                plugin: None,
                level: if message.starts_with("plugins.in_process.enabled requests") {
                    DiagnosticLevel::Error
                } else {
                    DiagnosticLevel::Warning
                },
                message,
            })
            .collect();
        let inner = HostInner {
            profile: profile.to_path_buf(),
            isolation: options.isolation,
            config: StdMutex::new(config),
            options,
            worker: WorkerClient::new(worker_config),
            state: AsyncMutex::new(HostState::default()),
            lifecycle: AsyncMutex::new(()),
            state_io: AsyncMutex::new(()),
            in_process_status,
            diagnostics: StdMutex::new(diagnostics),
            discovered: StdMutex::new(discovered),
            calls: AtomicU64::new(0),
            dispatch_depth: AtomicU64::new(0),
        };
        let host = Self {
            inner: Arc::new(inner),
        };
        host.worker
            .set_host_handler(Some(Arc::new(HostRequestAdapter {
                host: Arc::downgrade(&host.inner),
            })));
        for manifest in to_load {
            host.load_one(manifest).await;
        }
        host
    }

    /// Manifests discovered for this profile, including entry-point/project seams, before the
    /// enable gate and before any worker starts (the in-process discovery surface).
    pub fn discovered_plugins(&self) -> Vec<PluginManifest> {
        self.discovered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn isolation(&self) -> IsolationMode {
        self.isolation
    }

    /// Explicit in-process Python runtime request status (disabled unless configured; fail-closed
    /// unsupported when requested and no Rust Python embedding backend is linked).
    pub fn in_process_status(&self) -> &InProcessRuntimeStatus {
        &self.in_process_status
    }

    fn load_timeout(&self) -> Option<Duration> {
        (!self.options.load_timeout_disabled).then_some(self.options.load_timeout)
    }

    fn hook_timeout(&self) -> Option<Duration> {
        (!self.options.hook_timeout_disabled).then_some(self.options.hook_timeout)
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

    fn config_snapshot(&self) -> Value {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn config_entry(&self, manifest: &PluginManifest) -> Option<Value> {
        let config = self.config_snapshot();
        let entries = config.get("plugins")?.get("entries")?.as_object()?;
        entries
            .get(&manifest.key)
            .or_else(|| entries.get(&manifest.name))
            .cloned()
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
        let Some(entry) = self.config_entry(manifest) else {
            return false;
        };
        entry
            .get("trust")
            .and_then(Value::as_str)
            .is_some_and(|trust| trust.trim().eq_ignore_ascii_case("untrusted"))
    }

    async fn load_one(&self, manifest: PluginManifest) {
        let plugin_key = manifest.key.clone();
        if manifest.portable {
            self.load_portable_one(manifest).await;
            return;
        }
        if !manifest.is_entrypoint() && !manifest.dir.join("__init__.py").is_file() {
            if manifest_has_locale_pack(&manifest) {
                self.load_locale_pack_one(manifest).await;
                return;
            }
            self.push_diagnostic(
                Some(&plugin_key),
                DiagnosticLevel::Error,
                format!(
                    "Plugin '{}' has no __init__.py; only Python directory, entry-point and manifest-only locale plugins load in the external plugin worker",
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
                    commands: Vec::new(),
                    cli_commands: Vec::new(),
                    automation_blueprints: Vec::new(),
                    session_env: Vec::new(),
                    locales: Vec::new(),
                    skills: Vec::new(),
                    middleware: BTreeSet::new(),
                    providers: Vec::new(),
                    object_providers: Vec::new(),
                    auxiliary_tasks: Vec::new(),
                    sections: Vec::new(),
                    mcp_servers: Vec::new(),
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
        // A reload replaces the previous generation's registrations, including plugin redaction
        // patterns (a pattern the new load no longer registers must stop applying).
        crate::redact::unregister_redaction_patterns(&plugin_key);
        let outcome =
            worker_request_optional(&self.worker, "load", params, self.load_timeout(), None).await;
        match outcome {
            Ok(response) => {
                let applied = self.apply_response(&manifest, &response).await;
                let mut state = self.state.lock().await;
                if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
                    plugin.tools = applied.tools;
                    plugin.hooks = applied.hooks;
                    plugin.commands = applied.commands;
                    plugin.cli_commands = applied.cli_commands;
                    plugin.automation_blueprints = applied.automation_blueprints;
                    plugin.session_env = applied.session_env;
                    plugin.locales = applied.locales;
                    plugin.skills = applied.skills;
                    plugin.middleware = applied.middleware;
                    plugin.providers = applied.providers;
                    plugin.object_providers = applied.object_providers;
                    plugin.auxiliary_tasks = applied.auxiliary_tasks;
                    plugin.sections = applied.sections;
                    plugin.loaded = true;
                }
                if self.worker.generation() == 0 {
                    state.loaded_generation = None;
                }
            }
            Err(error) => {
                crate::redact::unregister_redaction_patterns(&plugin_key);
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

    /// Load one portable `plugin.json` package without spawning the Python worker: validate the
    /// manifest, register its in-root skills and translate `mcp.json` servers into host-visible
    /// registrations.
    async fn load_portable_one(&self, manifest: PluginManifest) {
        let plugin_key = manifest.key.clone();
        let _lifecycle = self.lifecycle.lock().await;
        {
            let mut state = self.state.lock().await;
            state.order.push(plugin_key.clone());
            state.plugins.insert(
                plugin_key.clone(),
                LoadedPlugin {
                    manifest: manifest.clone(),
                    tools: Vec::new(),
                    hooks: BTreeSet::new(),
                    commands: Vec::new(),
                    cli_commands: Vec::new(),
                    automation_blueprints: Vec::new(),
                    session_env: Vec::new(),
                    locales: Vec::new(),
                    skills: Vec::new(),
                    middleware: BTreeSet::new(),
                    providers: Vec::new(),
                    object_providers: Vec::new(),
                    auxiliary_tasks: Vec::new(),
                    sections: Vec::new(),
                    mcp_servers: Vec::new(),
                    loaded: false,
                    load_failed: false,
                },
            );
        }
        let package =
            match load_portable_package(&manifest.dir, &self.profile, &plugin_key, &manifest.raw) {
                Ok(package) => package,
                Err(message) => {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Error,
                        format!(
                            "Plugin '{}' portable package failed to load: {message}",
                            manifest.name
                        ),
                    );
                    let mut state = self.state.lock().await;
                    if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
                        plugin.load_failed = true;
                    }
                    return;
                }
            };
        for message in &package.diagnostics {
            self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, message.clone());
        }
        let skill_items: Vec<Value> = package
            .skills
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.name,
                    "namespace": package.namespace,
                    "path": skill.path.to_string_lossy(),
                    "description": skill.description,
                    "frontmatter": Value::Object(skill.frontmatter.clone()),
                })
            })
            .collect();
        let skills = self
            .apply_skills(&manifest, &json!({ "skills": skill_items }))
            .await;
        let mut mcp_servers = Vec::new();
        for server in package.mcp_servers {
            let collision = {
                let state = self.state.lock().await;
                state.plugins.iter().find_map(|(other_key, other)| {
                    if other_key == &plugin_key {
                        return None;
                    }
                    other
                        .mcp_servers
                        .iter()
                        .any(|existing| existing.name == server.name)
                        .then(|| other_key.clone())
                })
            };
            if let Some(holder) = collision {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!(
                        "portable MCP server '{}' is already provided by plugin '{holder}'; skipped",
                        server.name
                    ),
                );
                continue;
            }
            mcp_servers.push(PluginMcpServerRegistration {
                plugin_key: plugin_key.clone(),
                name: server.name,
                config: server.config,
            });
        }
        let mut state = self.state.lock().await;
        if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
            plugin.skills = skills;
            plugin.mcp_servers = mcp_servers;
            plugin.loaded = true;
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
                        (plugin.loaded
                            && !plugin.load_failed
                            && !plugin.manifest.portable
                            && !manifest_locale_only_plugin(&plugin.manifest))
                        .then(|| plugin.manifest.clone())
                    })
                };
                let Some(manifest) = snapshot else {
                    continue;
                };
                crate::redact::unregister_redaction_patterns(&key);
                match worker_request_optional(
                    &self.worker,
                    "load",
                    load_params(&manifest),
                    self.load_timeout(),
                    None,
                )
                .await
                {
                    Ok(response) => {
                        let applied = self.apply_response(&manifest, &response).await;
                        let mut state = self.state.lock().await;
                        if let Some(plugin) = state.plugins.get_mut(&key) {
                            plugin.tools = applied.tools;
                            plugin.hooks = applied.hooks;
                            plugin.commands = applied.commands;
                            plugin.cli_commands = applied.cli_commands;
                            plugin.automation_blueprints = applied.automation_blueprints;
                            plugin.session_env = applied.session_env;
                            plugin.locales = applied.locales;
                            plugin.skills = applied.skills;
                            plugin.middleware = applied.middleware;
                            plugin.providers = applied.providers;
                            plugin.object_providers = applied.object_providers;
                            plugin.auxiliary_tasks = applied.auxiliary_tasks;
                            plugin.sections = applied.sections;
                        }
                    }
                    Err(error) if error.is_timeout() || error.is_closed() => {
                        crate::redact::unregister_redaction_patterns(&key);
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
                        crate::redact::unregister_redaction_patterns(&key);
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

    async fn apply_response(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> AppliedRegistrations {
        let plugin_key = manifest.key.clone();
        let tools = self.apply_registration(manifest, response).await;
        let hooks = parse_hooks(manifest, response, |message| {
            self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, message)
        });
        let middleware = parse_middleware(manifest, response, |message| {
            self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, message)
        });
        let commands = self.apply_commands(manifest, response).await;
        let cli_commands = self.apply_cli_commands(manifest, response).await;
        let automation_blueprints = self.apply_automation_blueprints(manifest, response).await;
        let session_env = self.apply_session_env(manifest, response).await;
        let locales = self.apply_locales(manifest, response);
        let skills = self.apply_skills(manifest, response).await;
        let providers = self.apply_providers(manifest, response).await;
        let object_providers = self.apply_object_providers(manifest, response).await;
        let auxiliary_tasks = self.apply_auxiliary_tasks(manifest, response).await;
        let sections = self.apply_sections(manifest, response).await;
        AppliedRegistrations {
            tools,
            hooks,
            commands,
            cli_commands,
            automation_blueprints,
            session_env,
            locales,
            skills,
            middleware,
            providers,
            object_providers,
            auxiliary_tasks,
            sections,
        }
    }

    async fn apply_auxiliary_tasks(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginAuxiliaryTask> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("auxiliary_tasks").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut registered: BTreeMap<String, PluginAuxiliaryTask> = {
            let state = self.state.lock().await;
            let mut map = BTreeMap::new();
            for (key, plugin) in &state.plugins {
                if key == &plugin_key {
                    continue;
                }
                for task in &plugin.auxiliary_tasks {
                    map.insert(task.key.clone(), task.clone());
                }
            }
            map
        };
        let mut tasks = Vec::new();
        for item in items {
            let key = item
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let display_name = item
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .chars()
                .take(128)
                .collect::<String>();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .chars()
                .take(1_000)
                .collect::<String>();
            let defaults = item.get("defaults").and_then(Value::as_object).cloned();
            let inherit_from = item
                .get("inherit_from")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let display_name = if display_name.is_empty() {
                key.clone()
            } else {
                display_name
            };
            match build_plugin_auxiliary_task(
                &manifest.name,
                &plugin_key,
                &key,
                &display_name,
                &description,
                defaults,
                inherit_from,
                &registered,
            ) {
                Ok(task) => {
                    registered.insert(task.key.clone(), task.clone());
                    tasks.push(task);
                }
                Err(message) => {
                    self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, message)
                }
            }
        }
        tasks
    }

    async fn apply_commands(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginCommandRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("commands").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut commands = Vec::new();
        let mut local_names = BTreeSet::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !valid_command_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin command with invalid name {name:?}"),
                );
                continue;
            }
            if !local_names.insert(name.clone()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate command '/{name}'; first kept"),
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other.commands.iter().any(|command| command.name == name)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin command '/{name}' is already registered by another plugin; skipped"),
                    );
                    continue;
                }
            }
            let clean = |key: &str, limit: usize| {
                item.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default()
                    .chars()
                    .take(limit)
                    .collect::<String>()
            };
            let description = clean("description", 1_000);
            let args_hint = clean("args_hint", 200);
            let argument_mode = item
                .get("argument_mode")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|mode| matches!(*mode, "options" | "text" | "mixed"))
                .map(str::to_owned);
            let busy_policy = item
                .get("busy_policy")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|policy| *policy == "dispatch")
                .map(str::to_owned);
            commands.push(PluginCommandRegistration {
                plugin_key: plugin_key.clone(),
                name,
                description,
                args_hint,
                argument_mode,
                busy_policy,
            });
        }
        commands
    }

    async fn apply_cli_commands(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginCliCommandRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("cli_commands").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut commands = Vec::new();
        let mut local_names = BTreeSet::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !valid_command_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin CLI command with invalid name {name:?}"),
                );
                continue;
            }
            if !local_names.insert(name.clone()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate CLI command '{name}'; first kept"),
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other
                            .cli_commands
                            .iter()
                            .any(|command| command.name == name)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin CLI command '{name}' is already registered by another plugin; skipped"
                        ),
                    );
                    continue;
                }
            }
            let field = |key: &str, limit: usize| {
                item.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default()
                    .chars()
                    .take(limit)
                    .collect::<String>()
            };
            commands.push(PluginCliCommandRegistration {
                plugin_key: plugin_key.clone(),
                name,
                help: field("help", 200),
                description: field("description", 1_000),
                has_handler: item
                    .get("has_handler")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        commands
    }

    async fn apply_automation_blueprints(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginAutomationBlueprint> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response
            .get("automation_blueprints")
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut blueprints = Vec::new();
        for item in items {
            let blueprint = match build_plugin_blueprint(&plugin_key, &manifest.name, item)
                .and_then(finalize_plugin_blueprint)
            {
                Ok(blueprint) => blueprint,
                Err(message) => {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin automation blueprint rejected: {message}"),
                    );
                    continue;
                }
            };
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other
                            .automation_blueprints
                            .iter()
                            .any(|existing| existing.key == blueprint.key)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin automation blueprint '{}' is already registered; skipped",
                            blueprint.key
                        ),
                    );
                    continue;
                }
            }
            blueprints.push(blueprint);
        }
        blueprints
    }

    async fn apply_session_env(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginSessionEnvRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("session_env").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut registrations = Vec::new();
        for item in items {
            let Some(values) = item.get("names").and_then(Value::as_array) else {
                continue;
            };
            let mut names = Vec::new();
            let mut invalid = false;
            for value in values {
                let Some(name) = value.as_str().map(str::trim) else {
                    invalid = true;
                    break;
                };
                if !valid_env_name(name) || name.to_ascii_uppercase().starts_with("HERMES_") {
                    invalid = true;
                    break;
                }
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_owned());
                }
            }
            if invalid || names.is_empty() {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    "plugin session env names must be valid environment variable names outside HERMES_*; skipped",
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let clash = state.plugins.iter().find_map(|(other_key, other)| {
                    if other_key == &plugin_key {
                        return None;
                    }
                    other
                        .session_env
                        .iter()
                        .any(|existing| {
                            existing.names.iter().any(|held| {
                                names.iter().any(|name| name.eq_ignore_ascii_case(held))
                            })
                        })
                        .then(|| other_key.clone())
                });
                if let Some(holder) = clash {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin session env name is already registered by plugin '{holder}'; skipped"
                        ),
                    );
                    continue;
                }
            }
            registrations.push(PluginSessionEnvRegistration {
                plugin_key: plugin_key.clone(),
                names,
            });
        }
        registrations
    }

    fn apply_locales(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginLocaleRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("locales").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut registrations = Vec::new();
        for item in items {
            let Some(object) = item.as_object() else {
                continue;
            };
            let lang_raw = object.get("lang").and_then(Value::as_str).unwrap_or("");
            let lang = normalize_locale_language(lang_raw);
            if !valid_locale_language(&lang) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin locale with invalid language id {lang_raw:?}"),
                );
                continue;
            }
            let surface = object
                .get("surface")
                .and_then(Value::as_str)
                .map(|surface| surface.trim().to_ascii_lowercase())
                .filter(|surface| matches!(surface.as_str(), "core" | "tui" | "desktop"))
                .unwrap_or_else(|| "core".to_owned());
            let messages = if let Some(mapping) = object.get("messages").and_then(Value::as_object)
            {
                let mut out = BTreeMap::new();
                for (key, value) in mapping {
                    flatten_locale_value(value, key, &mut out);
                }
                if out.len() > MAX_LOCALE_KEYS {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin locale {lang}/{surface} has too many keys; truncated to {MAX_LOCALE_KEYS}"
                        ),
                    );
                    out = out.into_iter().take(MAX_LOCALE_KEYS).collect();
                }
                out
            } else if let Some(path) = object.get("source_path").and_then(Value::as_str) {
                match read_locale_file(&manifest.dir, path) {
                    Ok(messages) => messages,
                    Err(error) => {
                        self.push_diagnostic(
                            Some(&plugin_key),
                            DiagnosticLevel::Warning,
                            format!("plugin locale {lang}/{surface} skipped: {error}"),
                        );
                        continue;
                    }
                }
            } else {
                continue;
            };
            registrations.push(PluginLocaleRegistration {
                plugin_key: plugin_key.clone(),
                lang,
                surface: surface.clone(),
                messages,
                source: format!("plugin:{}", manifest.name),
                endonym: object
                    .get("endonym")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|endonym| !endonym.is_empty())
                    .map(str::to_owned),
                rtl: object.get("rtl").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        registrations
    }

    /// Load a manifest-only `provides_locales` pack without spawning the Python worker.
    async fn load_locale_pack_one(&self, manifest: PluginManifest) {
        let plugin_key = manifest.key.clone();
        let _lifecycle = self.lifecycle.lock().await;
        {
            let mut state = self.state.lock().await;
            state.order.push(plugin_key.clone());
            state.plugins.insert(
                plugin_key.clone(),
                LoadedPlugin {
                    manifest: manifest.clone(),
                    tools: Vec::new(),
                    hooks: BTreeSet::new(),
                    commands: Vec::new(),
                    cli_commands: Vec::new(),
                    automation_blueprints: Vec::new(),
                    session_env: Vec::new(),
                    locales: Vec::new(),
                    skills: Vec::new(),
                    middleware: BTreeSet::new(),
                    providers: Vec::new(),
                    object_providers: Vec::new(),
                    auxiliary_tasks: Vec::new(),
                    sections: Vec::new(),
                    mcp_servers: Vec::new(),
                    loaded: false,
                    load_failed: false,
                },
            );
        }
        let (locales, warnings) = manifest_locale_registrations(&manifest);
        for warning in warnings {
            self.push_diagnostic(Some(&plugin_key), DiagnosticLevel::Warning, warning);
        }
        let mut state = self.state.lock().await;
        if let Some(plugin) = state.plugins.get_mut(&plugin_key) {
            plugin.locales = locales;
            plugin.loaded = true;
        }
    }

    async fn apply_skills(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginSkillRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("skills").and_then(Value::as_array) else {
            return Vec::new();
        };
        let plugin_root =
            std::fs::canonicalize(&manifest.dir).unwrap_or_else(|_| manifest.dir.clone());
        let mut skills = Vec::new();
        let mut local_names = BTreeSet::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !valid_skill_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin skill with invalid name {name:?}"),
                );
                continue;
            }
            if !local_names.insert(name.clone()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate skill '{name}'; first kept"),
                );
                continue;
            }
            let namespace = item
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|namespace| !namespace.is_empty())
                .unwrap_or(&manifest.name)
                .to_owned();
            let qualified_name = format!("{namespace}:{name}");
            let Some(raw_path) = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
            else {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin skill '{qualified_name}' has no path; skipped"),
                );
                continue;
            };
            let candidate = PathBuf::from(raw_path);
            let candidate = if candidate.is_absolute() {
                candidate
            } else {
                manifest.dir.join(candidate)
            };
            let canonical = match std::fs::canonicalize(&candidate) {
                Ok(path) => path,
                Err(error) => {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin skill '{qualified_name}' path is unavailable: {error}"),
                    );
                    continue;
                }
            };
            if !canonical.starts_with(&plugin_root) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!(
                        "plugin skill '{qualified_name}' path escapes the plugin directory; skipped"
                    ),
                );
                continue;
            }
            if !canonical.is_file()
                || canonical.file_name().and_then(|name| name.to_str()) != Some("SKILL.md")
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!(
                        "plugin skill '{qualified_name}' must point at a SKILL.md file; skipped"
                    ),
                );
                continue;
            }
            if let Ok(metadata) = std::fs::metadata(&canonical)
                && metadata.len() > 1024 * 1024
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!(
                        "plugin skill '{qualified_name}' exceeds the 1 MiB skill limit; skipped"
                    ),
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other
                            .skills
                            .iter()
                            .any(|skill| skill.qualified_name == qualified_name)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin skill '{qualified_name}' is already registered by another plugin; skipped"),
                    );
                    continue;
                }
            }
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .chars()
                .take(4_000)
                .collect::<String>();
            let frontmatter = match item.get("frontmatter") {
                Some(Value::Object(map)) => Value::Object(map.clone()),
                _ => json!({}),
            };
            skills.push(PluginSkillRegistration {
                plugin_key: plugin_key.clone(),
                qualified_name,
                namespace,
                name,
                path: canonical,
                description,
                frontmatter,
            });
        }
        skills
    }

    async fn apply_providers(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginProviderRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("providers").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut providers = Vec::new();
        let mut local_names = BTreeSet::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !valid_provider_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin provider with invalid name {name:?}"),
                );
                continue;
            }
            if !local_names.insert(name.clone()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate provider '{name}'; first kept"),
                );
                continue;
            }
            let base_url = item
                .get("base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned();
            if !(base_url.starts_with("https://") || base_url.starts_with("http://"))
                || base_url.len() > 2048
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin provider '{name}' has an invalid http(s) base_url; skipped"),
                );
                continue;
            }
            let key_env = item
                .get("key_env")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|env| !env.is_empty())
                .map(str::to_owned);
            if let Some(env) = &key_env
                && !valid_env_name(env)
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin provider '{name}' has invalid key_env {env:?}; skipped"),
                );
                continue;
            }
            let mut aliases = Vec::new();
            if let Some(values) = item.get("aliases").and_then(Value::as_array) {
                for value in values {
                    let Some(alias) = value.as_str().map(str::trim).map(str::to_ascii_lowercase)
                    else {
                        continue;
                    };
                    if valid_provider_name(&alias)
                        && alias != name
                        && !aliases.iter().any(|existing| existing == &alias)
                    {
                        aliases.push(alias);
                    }
                }
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other.providers.iter().any(|provider| {
                            provider.name == name
                                || provider.aliases.iter().any(|alias| aliases.contains(alias))
                                || aliases.iter().any(|alias| {
                                    alias == &provider.name || provider.aliases.contains(alias)
                                })
                        })
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin provider '{name}' collides with another plugin's provider; skipped"),
                    );
                    continue;
                }
            }
            let text = |key: &str, limit: usize| {
                item.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| value.chars().take(limit).collect::<String>())
            };
            providers.push(PluginProviderRegistration {
                plugin_key: plugin_key.clone(),
                name,
                base_url,
                key_env,
                aliases,
                api_mode: text("api_mode", 64),
                display_name: text("display_name", 128),
                model: text("model", 256),
            });
        }
        providers
    }

    async fn apply_object_providers(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginObjectProviderRegistration> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("object_providers").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut providers = Vec::new();
        let mut local_keys = BTreeSet::new();
        for item in items {
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !OBJECT_PROVIDER_KINDS.contains(&kind.as_str()) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin object provider with unknown kind {kind:?}"),
                );
                continue;
            }
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !valid_object_provider_name(&name) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin {kind} provider with invalid name {name:?}"),
                );
                continue;
            }
            let lowered = name.to_ascii_lowercase();
            if object_provider_builtins(&kind)
                .iter()
                .any(|builtin| *builtin == lowered)
            {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin {kind} provider '{name}' shadows a built-in name; skipped"),
                );
                continue;
            }
            if !local_keys.insert((kind.clone(), name.clone())) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin registered duplicate {kind} provider '{name}'; first kept"),
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other
                            .object_providers
                            .iter()
                            .any(|provider| provider.kind == kind && provider.name == name)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin {kind} provider '{name}' collides with another plugin's provider; skipped"
                        ),
                    );
                    continue;
                }
            }
            let type_name = item
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.chars().take(128).collect::<String>())
                .unwrap_or_else(|| "object".to_owned());
            let mut methods = Vec::new();
            if let Some(values) = item.get("methods").and_then(Value::as_array) {
                for value in values {
                    let Some(method) = value.as_str().map(str::trim) else {
                        continue;
                    };
                    if !valid_method_name(method) || methods.iter().any(|item| item == method) {
                        continue;
                    }
                    methods.push(method.to_owned());
                    if methods.len() >= 128 {
                        break;
                    }
                }
            }
            methods.sort();
            let attributes = match item.get("attributes") {
                Some(Value::Object(map)) => Value::Object(map.clone()),
                _ => json!({}),
            };
            providers.push(PluginObjectProviderRegistration {
                plugin_key: plugin_key.clone(),
                kind,
                name,
                type_name,
                methods,
                attributes,
            });
        }
        providers
    }

    async fn apply_sections(
        &self,
        manifest: &PluginManifest,
        response: &Value,
    ) -> Vec<PluginSystemPromptSection> {
        let plugin_key = manifest.key.clone();
        let Some(items) = response.get("sections").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut sections = Vec::new();
        let (mut total_sections, mut total_chars) = {
            let state = self.state.lock().await;
            let mut sections_count = 0usize;
            let mut chars = 0usize;
            for (key, plugin) in &state.plugins {
                if key == &plugin_key {
                    continue;
                }
                sections_count += plugin.sections.len();
                chars += plugin
                    .sections
                    .iter()
                    .map(|section| {
                        if section.dynamic {
                            section.max_chars
                        } else {
                            section.content.chars().count()
                        }
                    })
                    .sum::<usize>();
            }
            (sections_count, chars)
        };
        for item in items {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            if !valid_section_id(&id) {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("ignoring plugin system prompt section with invalid id {id:?}"),
                );
                continue;
            }
            let position = item
                .get("position")
                .and_then(Value::as_str)
                .unwrap_or("after_memory")
                .trim()
                .to_owned();
            if position != "after_memory" {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin section '{id}' has unsupported position {position:?}; skipped"),
                );
                continue;
            }
            let max_chars = item
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(4000) as usize;
            if max_chars == 0 || max_chars > 4000 {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin section '{id}' has invalid max_chars; skipped"),
                );
                continue;
            }
            let dynamic = item
                .get("dynamic")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let content: String = if dynamic {
                String::new()
            } else {
                let Some(raw_content) = item.get("content").and_then(Value::as_str) else {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!("plugin section '{id}' has non-string content; skipped"),
                    );
                    continue;
                };
                raw_content.chars().take(max_chars).collect()
            };
            if total_sections >= 32 {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin section '{id}' skipped: 32 section limit reached"),
                );
                continue;
            }
            let reserved_chars = if dynamic {
                max_chars
            } else {
                content.chars().count()
            };
            if total_chars + reserved_chars > 8_000 {
                self.push_diagnostic(
                    Some(&plugin_key),
                    DiagnosticLevel::Warning,
                    format!("plugin section '{id}' skipped: 8000 char section budget exceeded"),
                );
                continue;
            }
            {
                let state = self.state.lock().await;
                let collision = state.plugins.iter().any(|(other_key, other)| {
                    other_key != &plugin_key
                        && other.sections.iter().any(|section| section.id == id)
                });
                if collision {
                    self.push_diagnostic(
                        Some(&plugin_key),
                        DiagnosticLevel::Warning,
                        format!(
                            "plugin section '{id}' is already registered by another plugin; skipped"
                        ),
                    );
                    continue;
                }
            }
            total_sections += 1;
            total_chars += reserved_chars;
            sections.push(PluginSystemPromptSection {
                plugin_key: plugin_key.clone(),
                id,
                content,
                position,
                max_chars,
                dynamic,
            });
        }
        sections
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
            let default_platforms = item
                .get("default_platforms")
                .and_then(Value::as_array)
                .map(|items| {
                    let mut seen = BTreeSet::new();
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|platform| !platform.is_empty() && platform.len() <= 64)
                        .filter(|platform| seen.insert((*platform).to_owned()))
                        .map(str::to_owned)
                        .take(32)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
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
            let max_result_size_chars = item
                .get("max_result_size_chars")
                .and_then(Value::as_u64)
                .filter(|cap| *cap > 0)
                .map(|cap| (cap as usize).min(MAX_PLUGIN_TOOL_RESULT_CHARS));
            let deadline_floor_seconds = item
                .get("deadline_floor_seconds")
                .and_then(Value::as_f64)
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0 && *seconds <= 86_400.0);
            tools.push(PluginToolRegistration {
                plugin_key: plugin_key.clone(),
                toolset,
                name,
                description,
                parameters,
                effect,
                requires_approval,
                override_builtin,
                default_platforms,
                max_result_size_chars,
                deadline_floor_seconds,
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

    /// Plugin toolsets that default on only for some platforms: toolset -> the union of the
    /// `default_platforms` its tools were registered with. A toolset absent here defaults on
    /// everywhere (including when any tool in it left `default_platforms` empty).
    pub async fn toolset_default_platforms(&self) -> BTreeMap<String, Vec<String>> {
        let state = self.state.lock().await;
        let mut scoped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut everywhere: BTreeSet<String> = BTreeSet::new();
        for key in &state.order {
            let Some(plugin) = state.plugins.get(key) else {
                continue;
            };
            if !plugin.loaded || plugin.load_failed {
                continue;
            }
            for tool in &plugin.tools {
                if tool.default_platforms.is_empty() {
                    everywhere.insert(tool.toolset.clone());
                } else {
                    scoped
                        .entry(tool.toolset.clone())
                        .or_default()
                        .extend(tool.default_platforms.iter().cloned());
                }
            }
        }
        scoped
            .into_iter()
            .filter(|(toolset, _)| !everywhere.contains(toolset))
            .map(|(toolset, platforms)| (toolset, platforms.into_iter().collect()))
            .collect()
    }

    /// Plugin tools allowed on `platform` (toolsets scoped to other platforms are omitted).
    pub async fn plugin_tools_for_platform(self: &Arc<Self>, platform: &str) -> Vec<PluginTool> {
        let scoped = self.toolset_default_platforms().await;
        let wanted = platform.trim().to_ascii_lowercase();
        self.plugin_tools()
            .await
            .into_iter()
            .filter(|tool| {
                scoped.get(tool.toolset()).is_none_or(|platforms| {
                    platforms
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(&wanted))
                })
            })
            .collect()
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

    /// Evaluate a plugin tool's `deadline_floor` declaration (static number or callable
    /// `deadline_floor(args)`) in the worker. Returning `None` means no floor was declared or
    /// the declaration was invalid; failures are isolated and never take dispatch down.
    pub async fn deadline_floor_for_tool(
        &self,
        plugin_key: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<Option<Duration>, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Ok(None);
        }
        {
            let state = self.state.lock().await;
            let Some(plugin) = state.plugins.get(plugin_key) else {
                return Ok(None);
            };
            if !plugin.loaded
                || plugin.load_failed
                || !plugin.tools.iter().any(|tool| tool.name == tool_name)
            {
                return Ok(None);
            }
        }
        if self.ensure_worker_ready().await.is_err() {
            return Ok(None);
        }
        let args = if arguments.is_object() {
            arguments.clone()
        } else {
            json!({})
        };
        let outcome = worker_request(
            &self.worker,
            "tool_deadline",
            json!({"plugin": plugin_key, "tool": tool_name, "args": args}),
            self.options.tool_timeout,
            None,
        )
        .await;
        match outcome {
            Ok(value) => {
                let Some(seconds) = value.get("seconds").and_then(Value::as_f64) else {
                    return Ok(None);
                };
                if !seconds.is_finite() || seconds <= 0.0 || seconds > 86_400.0 {
                    return Ok(None);
                }
                Ok(Some(Duration::from_secs_f64(seconds)))
            }
            Err(error) => {
                if error.is_timeout() || error.is_closed() {
                    let mut state = self.state.lock().await;
                    state.loaded_generation = None;
                }
                Ok(None)
            }
        }
    }

    /// Commands registered by loaded plugins, in load order.
    pub async fn command_registrations(&self) -> Vec<PluginCommandRegistration> {
        let state = self.state.lock().await;
        let mut commands = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                commands.extend(plugin.commands.iter().cloned());
            }
        }
        commands
    }

    /// CLI subcommands registered by loaded plugins, in load order.
    pub async fn cli_command_registrations(&self) -> Vec<PluginCliCommandRegistration> {
        let state = self.state.lock().await;
        let mut commands = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                commands.extend(plugin.cli_commands.iter().cloned());
            }
        }
        commands
    }

    /// Validated automation blueprints contributed by loaded plugins, in load order.
    pub async fn automation_blueprint_registrations(&self) -> Vec<PluginAutomationBlueprint> {
        let state = self.state.lock().await;
        let mut blueprints = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                blueprints.extend(plugin.automation_blueprints.iter().cloned());
            }
        }
        blueprints
    }

    /// Session-environment registrations of loaded plugins, in load order.
    pub async fn session_env_registrations(&self) -> Vec<PluginSessionEnvRegistration> {
        let state = self.state.lock().await;
        let mut registrations = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                registrations.extend(plugin.session_env.iter().cloned());
            }
        }
        registrations
    }

    /// Every session-env variable name any loaded plugin resolves (for shell snapshot
    /// exclusion, mirroring upstream `session_env_names`).
    pub async fn session_env_names(&self) -> BTreeSet<String> {
        self.session_env_registrations()
            .await
            .into_iter()
            .flat_map(|registration| registration.names)
            .collect()
    }

    /// Resolve every loaded plugin's session-env resolver for `session_id` through the worker.
    /// Resolver errors, non-map results and undeclared names contribute nothing (fail-open like
    /// upstream `resolve_session_env`); later registrations of the same plugin win per name.
    pub async fn resolve_session_env(&self, session_id: &str) -> BTreeMap<String, Option<String>> {
        let mut resolved = BTreeMap::new();
        if self.isolation != IsolationMode::Host || session_id.trim().is_empty() {
            return resolved;
        }
        let keys: Vec<String> = {
            let state = self.state.lock().await;
            state
                .order
                .iter()
                .filter(|key| {
                    state.plugins.get(*key).is_some_and(|plugin| {
                        plugin.loaded && !plugin.load_failed && !plugin.session_env.is_empty()
                    })
                })
                .cloned()
                .collect()
        };
        if keys.is_empty() {
            return resolved;
        }
        if let Err(error) = self.ensure_worker_ready().await {
            self.push_diagnostic(
                None,
                DiagnosticLevel::Warning,
                sanitized_error("plugin host unavailable for session env", &error),
            );
            return resolved;
        }
        for key in keys {
            let outcome = worker_request(
                &self.worker,
                "session_env",
                json!({"plugin": key, "session_id": session_id}),
                self.options.tool_timeout,
                None,
            )
            .await;
            match outcome {
                Ok(response) => {
                    if let Some(values) = response.get("values").and_then(Value::as_object) {
                        for (name, value) in values {
                            if !valid_env_name(name) {
                                continue;
                            }
                            match value {
                                Value::String(text) => {
                                    resolved.insert(name.clone(), Some(text.clone()));
                                }
                                Value::Null => {
                                    resolved.insert(name.clone(), None);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Err(error) => {
                    self.push_diagnostic(
                        Some(&key),
                        DiagnosticLevel::Warning,
                        sanitized_error(
                            &format!("session env resolver in plugin '{key}' failed"),
                            &error,
                        ),
                    );
                    if error.is_timeout() || error.is_closed() {
                        let mut state = self.state.lock().await;
                        state.loaded_generation = None;
                    }
                }
            }
        }
        resolved
    }

    /// Skills registered by loaded plugins, in load order.
    pub async fn skill_registrations(&self) -> Vec<PluginSkillRegistration> {
        let state = self.state.lock().await;
        let mut skills = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                skills.extend(plugin.skills.iter().cloned());
            }
        }
        skills
    }

    /// Native MCP servers contributed by loaded portable packages, in load order.
    pub async fn mcp_server_registrations(&self) -> Vec<PluginMcpServerRegistration> {
        let state = self.state.lock().await;
        let mut servers = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                servers.extend(plugin.mcp_servers.iter().cloned());
            }
        }
        servers
    }

    /// Provider profiles registered by loaded plugins, in load order.
    pub async fn provider_registrations(&self) -> Vec<PluginProviderRegistration> {
        let state = self.state.lock().await;
        let mut providers = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                providers.extend(plugin.providers.iter().cloned());
            }
        }
        providers
    }

    /// Validated object-taking provider descriptors registered by loaded plugins, in load order.
    pub async fn object_provider_registrations(&self) -> Vec<PluginObjectProviderRegistration> {
        let state = self.state.lock().await;
        let mut providers = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                providers.extend(plugin.object_providers.iter().cloned());
            }
        }
        providers
    }

    /// Invoke one method on a plugin-registered provider object in the external worker.
    /// `args` are positional JSON values and `kwargs` must be an object (or null).
    pub async fn call_object_provider(
        &self,
        kind: &str,
        name: &str,
        method: &str,
        args: Vec<Value>,
        kwargs: Value,
    ) -> Result<Value, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; plugin provider objects are disabled".to_owned(),
            ));
        }
        let kind = kind.trim().to_ascii_lowercase();
        let name = name.trim().to_owned();
        if !valid_method_name(method) {
            return Err(WorkerError::Config(format!(
                "invalid provider method {method:?}"
            )));
        }
        let target = {
            let state = self.state.lock().await;
            state.order.iter().find_map(|key| {
                let plugin = state.plugins.get(key)?;
                (plugin.loaded && !plugin.load_failed)
                    .then(|| {
                        plugin
                            .object_providers
                            .iter()
                            .find(|provider| provider.kind == kind && provider.name == name)
                            .map(|provider| (key.clone(), provider.methods.clone()))
                    })
                    .flatten()
            })
        };
        let Some((plugin_key, methods)) = target else {
            return Err(WorkerError::Config(format!(
                "plugin {kind} provider '{name}' is not registered"
            )));
        };
        if !methods.iter().any(|candidate| candidate == method) {
            return Err(WorkerError::Config(format!(
                "plugin {kind} provider '{name}' has no method '{method}'"
            )));
        }
        let kwargs = if kwargs.is_object() {
            kwargs
        } else {
            json!({})
        };
        self.ensure_worker_ready().await?;
        self.calls.fetch_add(1, Ordering::Relaxed);
        worker_request(
            &self.worker,
            "provider_call",
            json!({
                "plugin": plugin_key,
                "kind": kind,
                "name": name,
                "method": method,
                "args": args,
                "kwargs": kwargs,
            }),
            self.options.tool_timeout,
            None,
        )
        .await
    }

    /// Emit a plugin event into the worker's bounded event bus. Subscribers registered with
    /// `ctx.subscribe(event, callback)` receive the payload fields as keyword arguments; callback
    /// failures are isolated. Returns the number of subscribers invoked.
    pub async fn emit_event(&self, event: &str, payload: Value) -> Result<usize, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; plugin events are disabled".to_owned(),
            ));
        }
        let event = event.trim();
        if event.is_empty() || event.len() > 128 || event.chars().any(char::is_control) {
            return Err(WorkerError::Config(
                "plugin event name must be 1-128 non-control characters".to_owned(),
            ));
        }
        let payload = if payload.is_object() {
            payload
        } else {
            json!({})
        };
        self.ensure_worker_ready().await?;
        let response = worker_request(
            &self.worker,
            "emit_event",
            json!({"event": event, "payload": payload}),
            self.options.tool_timeout,
            None,
        )
        .await?;
        Ok(response
            .get("count")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0))
    }

    /// Read one key from the plugin's durable JSON state (`<profile>/plugin-data/<key>/state.json`).
    pub async fn state_get(
        &self,
        plugin_key: &str,
        key: &str,
    ) -> Result<Option<Value>, WorkerError> {
        validate_state_plugin_key(plugin_key)?;
        validate_state_key(key)?;
        let _guard = self.state_io.lock().await;
        let map = self.read_plugin_state(plugin_key)?;
        Ok(map.get(key).cloned())
    }

    /// Set one key in the plugin's durable JSON state (bounded to 256 KiB per plugin).
    pub async fn state_set(
        &self,
        plugin_key: &str,
        key: &str,
        value: Value,
    ) -> Result<(), WorkerError> {
        validate_state_plugin_key(plugin_key)?;
        validate_state_key(key)?;
        let _guard = self.state_io.lock().await;
        let mut map = self.read_plugin_state(plugin_key)?;
        map.insert(key.to_owned(), value);
        self.write_plugin_state(plugin_key, &map)
    }

    pub async fn state_delete(&self, plugin_key: &str, key: &str) -> Result<bool, WorkerError> {
        validate_state_plugin_key(plugin_key)?;
        validate_state_key(key)?;
        let _guard = self.state_io.lock().await;
        let mut map = self.read_plugin_state(plugin_key)?;
        let removed = map.remove(key).is_some();
        if removed {
            self.write_plugin_state(plugin_key, &map)?;
        }
        Ok(removed)
    }

    pub async fn state_keys(&self, plugin_key: &str) -> Result<Vec<String>, WorkerError> {
        validate_state_plugin_key(plugin_key)?;
        let _guard = self.state_io.lock().await;
        let map = self.read_plugin_state(plugin_key)?;
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        Ok(keys)
    }

    fn plugin_state_path(&self, plugin_key: &str) -> PathBuf {
        let safe: String = plugin_key
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let safe = if safe.is_empty() || safe == "." || safe == ".." {
            "plugin".to_owned()
        } else {
            safe
        };
        self.profile
            .join("plugin-data")
            .join(safe)
            .join("state.json")
    }

    fn read_plugin_state(
        &self,
        plugin_key: &str,
    ) -> Result<serde_json::Map<String, Value>, WorkerError> {
        let path = self.plugin_state_path(plugin_key);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::Map::new());
            }
            Err(error) => {
                return Err(WorkerError::Config(format!(
                    "read plugin state failed: {error}"
                )));
            }
        };
        if text.len() > MAX_PLUGIN_STATE_BYTES {
            return Err(WorkerError::Config(
                "plugin state exceeds 256 KiB limit".to_owned(),
            ));
        }
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(WorkerError::Config(
                "plugin state file is not a JSON object".to_owned(),
            )),
            Err(_) => Err(WorkerError::Config(
                "plugin state file contains invalid JSON".to_owned(),
            )),
        }
    }

    fn write_plugin_state(
        &self,
        plugin_key: &str,
        map: &serde_json::Map<String, Value>,
    ) -> Result<(), WorkerError> {
        let encoded = serde_json::to_vec_pretty(map)
            .map_err(|error| WorkerError::Config(format!("encode plugin state: {error}")))?;
        if encoded.len() > MAX_PLUGIN_STATE_BYTES {
            return Err(WorkerError::Config(
                "plugin state exceeds 256 KiB limit".to_owned(),
            ));
        }
        let path = self.plugin_state_path(plugin_key);
        let Some(parent) = path.parent() else {
            return Err(WorkerError::Config(
                "plugin state path has no parent".to_owned(),
            ));
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| WorkerError::Config(format!("create plugin state dir: {error}")))?;
        let temporary = parent.join(format!(
            ".state.{}.{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        std::fs::write(&temporary, encoded)
            .map_err(|error| WorkerError::Config(format!("write plugin state: {error}")))?;
        if std::fs::rename(&temporary, &path).is_err() {
            let _ = std::fs::remove_file(&temporary);
            return Err(WorkerError::Config(
                "publish plugin state failed".to_owned(),
            ));
        }
        Ok(())
    }

    /// Language-pack layers registered by loaded plugins in load order.
    pub async fn locale_registrations(&self) -> Vec<PluginLocaleRegistration> {
        let state = self.state.lock().await;
        let mut registrations = Vec::new();
        for key in &state.order {
            let Some(plugin) = state.plugins.get(key) else {
                continue;
            };
            if plugin.loaded && !plugin.load_failed {
                registrations.extend(plugin.locales.iter().cloned());
            }
        }
        registrations
    }

    /// Merged `dotted.key -> text` messages for `(lang, surface)` across loaded plugin locale
    /// layers (last registered wins key by key).
    pub async fn locale_messages(&self, lang: &str, surface: &str) -> BTreeMap<String, String> {
        let lang = normalize_locale_language(lang);
        let surface = surface.trim().to_ascii_lowercase();
        let mut merged = BTreeMap::new();
        for registration in self.locale_registrations().await {
            if registration.lang == lang && registration.surface == surface {
                merged.extend(registration.messages);
            }
        }
        merged
    }

    /// Auxiliary tasks registered by loaded plugins, sorted by key (`get_plugin_auxiliary_tasks`).
    pub async fn auxiliary_task_registrations(&self) -> Vec<PluginAuxiliaryTask> {
        let state = self.state.lock().await;
        let mut tasks = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                tasks.extend(plugin.auxiliary_tasks.iter().cloned());
            }
        }
        tasks.sort_by(|left, right| left.key.cmp(&right.key));
        tasks
    }

    /// System prompt sections registered by loaded plugins, in load order.
    pub async fn system_prompt_sections(&self) -> Vec<PluginSystemPromptSection> {
        let state = self.state.lock().await;
        let mut sections = Vec::new();
        for key in &state.order {
            if let Some(plugin) = state.plugins.get(key)
                && plugin.loaded
                && !plugin.load_failed
            {
                sections.extend(plugin.sections.iter().cloned());
            }
        }
        sections
    }

    /// System prompt sections rendered with `session_info`: static sections use their stored
    /// content, callable sections are evaluated in the worker (`content(session_info)`), trimmed,
    /// validated (reserved markers / `max_chars`) and skipped with a diagnostic on failure.
    pub async fn system_prompt_sections_with_session(
        &self,
        session_info: Value,
    ) -> Vec<PluginSystemPromptSection> {
        let sections = self.system_prompt_sections().await;
        if !sections.iter().any(|section| section.dynamic) {
            return sections;
        }
        let session_info = if session_info.is_object() {
            session_info
        } else {
            json!({})
        };
        let mut rendered = Vec::with_capacity(sections.len());
        let mut worker_ready = false;
        for mut section in sections {
            if !section.dynamic {
                rendered.push(section);
                continue;
            }
            if !worker_ready {
                worker_ready = true;
                if let Err(error) = self.ensure_worker_ready().await {
                    self.push_diagnostic(
                        Some(&section.plugin_key),
                        DiagnosticLevel::Warning,
                        sanitized_error("plugin host unavailable for prompt section", &error),
                    );
                    continue;
                }
            }
            let outcome = worker_request(
                &self.worker,
                "render_section",
                json!({
                    "plugin": section.plugin_key,
                    "section": section.id,
                    "session_info": session_info,
                }),
                self.options.tool_timeout,
                None,
            )
            .await;
            match outcome {
                Ok(response) => {
                    let Some(content) = response.get("content").and_then(Value::as_str) else {
                        self.push_diagnostic(
                            Some(&section.plugin_key),
                            DiagnosticLevel::Warning,
                            format!(
                                "plugin section '{}' callable did not return a string; skipped",
                                section.id
                            ),
                        );
                        continue;
                    };
                    let text = content.trim();
                    if text.is_empty()
                        || text.contains("<!-- hermes-plugin-sections:start -->")
                        || text.contains("<!-- hermes-plugin-sections:end -->")
                    {
                        self.push_diagnostic(
                            Some(&section.plugin_key),
                            DiagnosticLevel::Warning,
                            format!(
                                "plugin section '{}' callable returned empty or reserved content; skipped",
                                section.id
                            ),
                        );
                        continue;
                    }
                    if text.chars().count() > section.max_chars {
                        self.push_diagnostic(
                            Some(&section.plugin_key),
                            DiagnosticLevel::Warning,
                            format!(
                                "plugin section '{}' callable exceeded max_chars ({} > {}); skipped",
                                section.id,
                                text.chars().count(),
                                section.max_chars
                            ),
                        );
                        continue;
                    }
                    section.content = text.to_owned();
                    rendered.push(section);
                }
                Err(error) => {
                    self.push_diagnostic(
                        Some(&section.plugin_key),
                        DiagnosticLevel::Warning,
                        sanitized_error(
                            &format!("plugin section '{}' callable failed", section.id),
                            &error,
                        ),
                    );
                    if error.is_timeout() || error.is_closed() {
                        let mut state = self.state.lock().await;
                        state.loaded_generation = None;
                    }
                }
            }
        }
        rendered
    }

    /// Rendered, length-framed plugin system prompt sections, or `None` when empty.
    pub async fn system_prompt_sections_text(&self) -> Option<String> {
        self.system_prompt_sections_text_with_session(json!({}))
            .await
    }

    /// [`Self::system_prompt_sections_text`] with the session-info mapping callable sections
    /// receive (`session_id`, `model`, `platform`, ...).
    pub async fn system_prompt_sections_text_with_session(
        &self,
        session_info: Value,
    ) -> Option<String> {
        let sections = self.system_prompt_sections_with_session(session_info).await;
        if sections.is_empty() {
            return None;
        }
        let mut text = String::from("<!-- hermes-plugin-sections:start -->");
        for section in sections {
            text.push_str(&format!(
                "\n## Plugin Context: {}\n<!-- hermes-plugin-section-chars:{} -->\n\n{}",
                section.id,
                section.content.chars().count(),
                section.content
            ));
        }
        text.push_str("\n<!-- hermes-plugin-sections:end -->");
        Some(text)
    }

    /// Execute a plugin-registered slash command by name with the raw argument text.
    pub async fn execute_command(
        &self,
        name: &str,
        raw_args: &str,
    ) -> Result<Option<String>, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; the external plugin worker is disabled"
                    .to_owned(),
            ));
        }
        let clean = name
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase()
            .replace(' ', "-");
        let target = {
            let state = self.state.lock().await;
            state.order.iter().find_map(|key| {
                let plugin = state.plugins.get(key)?;
                (plugin.loaded
                    && !plugin.load_failed
                    && plugin.commands.iter().any(|command| command.name == clean))
                .then(|| (key.clone(), clean.clone()))
            })
        };
        let Some((plugin_key, command)) = target else {
            return Err(WorkerError::Config(format!(
                "plugin command '/{clean}' is not registered"
            )));
        };
        self.ensure_worker_ready().await?;
        let outcome = worker_request(
            &self.worker,
            "command",
            json!({"plugin": plugin_key, "command": command, "raw_args": raw_args}),
            self.options.tool_timeout,
            None,
        )
        .await;
        match outcome {
            Ok(Value::Null) => Ok(None),
            Ok(Value::String(text)) => Ok(Some(text)),
            Ok(other) => serde_json::to_string(&other)
                .map(Some)
                .map_err(|error| WorkerError::Protocol(error.to_string())),
            Err(error) => {
                if error.is_timeout() || error.is_closed() {
                    let mut state = self.state.lock().await;
                    state.loaded_generation = None;
                }
                Err(error)
            }
        }
    }

    /// Execute a plugin-registered CLI subcommand by name with the raw argument text. The
    /// worker's `handler_fn(raw_args)` runs out of process; a command registered with only
    /// `setup_fn` fails closed with a clear error.
    pub async fn execute_cli_command(
        &self,
        name: &str,
        raw_args: &str,
    ) -> Result<Option<String>, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; the external plugin worker is disabled"
                    .to_owned(),
            ));
        }
        let clean = name.trim().to_ascii_lowercase();
        let target = {
            let state = self.state.lock().await;
            state.order.iter().find_map(|key| {
                let plugin = state.plugins.get(key)?;
                (plugin.loaded
                    && !plugin.load_failed
                    && plugin
                        .cli_commands
                        .iter()
                        .any(|command| command.name == clean))
                .then(|| (key.clone(), clean.clone()))
            })
        };
        let Some((plugin_key, command)) = target else {
            return Err(WorkerError::Config(format!(
                "plugin CLI command '{clean}' is not registered"
            )));
        };
        self.ensure_worker_ready().await?;
        let outcome = worker_request(
            &self.worker,
            "cli_command",
            json!({"plugin": plugin_key, "command": command, "raw_args": raw_args}),
            self.options.tool_timeout,
            None,
        )
        .await;
        match outcome {
            Ok(Value::Null) => Ok(None),
            Ok(Value::String(text)) => Ok(Some(text)),
            Ok(other) => serde_json::to_string(&other)
                .map(Some)
                .map_err(|error| WorkerError::Protocol(error.to_string())),
            Err(error) => {
                if error.is_timeout() || error.is_closed() {
                    let mut state = self.state.lock().await;
                    state.loaded_generation = None;
                }
                Err(error)
            }
        }
    }

    /// Apply a request middleware chain across loaded plugins. `tool_request` middleware sees
    /// `args` and may return `{"args": {...}}`; `llm_request` sees `request`. Callback failures
    /// are isolated and fail open (reported as diagnostics).
    pub async fn apply_middleware(&self, kind: &str, payload: Value) -> MiddlewareOutcome {
        let payload_key = match kind {
            "tool_request" => Some("args"),
            "llm_request" => Some("request"),
            "tool_execution" | "llm_execution" => None,
            _ => {
                self.push_diagnostic(
                    None,
                    DiagnosticLevel::Warning,
                    format!("unknown middleware kind {kind:?}; ignored"),
                );
                return MiddlewareOutcome {
                    payload,
                    changed: false,
                    results: Vec::new(),
                };
            }
        };
        if self.isolation != IsolationMode::Host {
            return MiddlewareOutcome {
                payload,
                changed: false,
                results: Vec::new(),
            };
        }
        let original = payload.clone();
        let mut current = if payload.is_object() {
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
                        plugin.loaded && !plugin.load_failed && plugin.middleware.contains(kind)
                    })
                })
                .cloned()
                .collect()
        };
        let mut results = Vec::new();
        for key in keys {
            if let Err(error) = self.ensure_worker_ready().await {
                self.push_diagnostic(
                    Some(&key),
                    DiagnosticLevel::Error,
                    sanitized_error("plugin host unavailable for middleware", &error),
                );
                continue;
            }
            let outcome = worker_request_optional(
                &self.worker,
                "middleware",
                json!({
                    "plugin": key,
                    "kind": kind,
                    "payload": current,
                    "payload_key": payload_key,
                }),
                self.hook_timeout(),
                None,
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
                                .unwrap_or("middleware callback failed");
                            let cleaned = sanitize_error(&bound_error_text(&format!(
                                "{type_name}: {message}"
                            )));
                            self.push_diagnostic(
                                Some(&key),
                                DiagnosticLevel::Warning,
                                format!(
                                    "Middleware '{kind}' callback in plugin '{key}' raised: {cleaned}"
                                ),
                            );
                        }
                    }
                    if let Some(values) = response.get("results").and_then(Value::as_array) {
                        results.extend(values.iter().cloned());
                    }
                    if let Some(next) = response.get("payload")
                        && next.is_object()
                    {
                        current = next.clone();
                    }
                }
                Err(error) => {
                    self.push_diagnostic(
                        Some(&key),
                        DiagnosticLevel::Error,
                        sanitized_error(
                            &format!("Middleware '{kind}' callback in plugin '{key}' failed"),
                            &error,
                        ),
                    );
                    if error.is_timeout() || error.is_closed() {
                        let mut state = self.state.lock().await;
                        state.loaded_generation = None;
                    }
                }
            }
        }
        MiddlewareOutcome {
            changed: current != original,
            payload: current,
            results,
        }
    }

    async fn dispatch_tool_from_plugin(
        &self,
        plugin_key: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<String, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; ctx.dispatch_tool is disabled".to_owned(),
            ));
        }
        let depth = self.dispatch_depth.fetch_add(1, Ordering::SeqCst);
        if depth >= 4 {
            self.dispatch_depth.fetch_sub(1, Ordering::SeqCst);
            return Err(WorkerError::Config(
                "ctx.dispatch_tool recursion limit exceeded".to_owned(),
            ));
        }
        struct DepthGuard<'a>(&'a AtomicU64);
        impl Drop for DepthGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = DepthGuard(&self.dispatch_depth);
        let source = {
            let state = self.state.lock().await;
            let Some(plugin) = state.plugins.get(plugin_key) else {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' is not loaded"
                )));
            };
            if !plugin.loaded || plugin.load_failed {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' is not active"
                )));
            }
            plugin.manifest.clone()
        };
        if let Some(dispatcher) = &self.options.host_tool_dispatcher {
            return dispatcher
                .dispatch_tool(plugin_key, tool_name, arguments)
                .await;
        }
        if let Some(allowlist) = self.entry_dispatch_tools(&source)
            && !allowlist.contains(tool_name)
        {
            return Err(WorkerError::Config(format!(
                "plugins.entries.{plugin_key}.dispatch_tools does not allow tool '{tool_name}'"
            )));
        }
        let target = {
            let state = self.state.lock().await;
            state.order.iter().find_map(|key| {
                let plugin = state.plugins.get(key)?;
                (plugin.loaded
                    && !plugin.load_failed
                    && plugin.tools.iter().any(|tool| tool.name == tool_name))
                .then(|| key.clone())
            })
        };
        let Some(target_key) = target else {
            return Err(WorkerError::Config(format!(
                "tool '{tool_name}' is not available through ctx.dispatch_tool (only hosted plugin tools can be dispatched)"
            )));
        };
        self.call_tool(&target_key, tool_name, arguments).await
    }

    fn entry_dispatch_tools(&self, manifest: &PluginManifest) -> Option<BTreeSet<String>> {
        let config = self.config_snapshot();
        let entry = config.get("plugins")?.get("entries")?.as_object()?;
        let entry = entry
            .get(&manifest.key)
            .or_else(|| entry.get(&manifest.name))?;
        let value = entry.get("dispatch_tools")?;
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
                    "plugins.entries.<key>.dispatch_tools is not a list; denying every dispatch_tool call for this plugin",
                );
                Some(BTreeSet::new())
            }
        }
    }

    pub async fn plugin_config_lookup(&self, plugin_key: &str, key: &str) -> Option<Value> {
        let segments = config_facade::validate_plugin_config_key(key).ok()?;
        let manifest_name = {
            let state = self.state.lock().await;
            state
                .plugins
                .get(plugin_key)
                .map(|plugin| plugin.manifest.name.clone())
        };
        let config = self.config_snapshot();
        let entries = config.get("plugins")?.get("entries")?.as_object()?;
        let entry = entries
            .get(plugin_key)
            .or_else(|| manifest_name.as_deref().and_then(|name| entries.get(name)))?;
        let root = entry
            .get("settings")
            .filter(|value| value.is_object())
            .or_else(|| entry.get("config").filter(|value| value.is_object()))?;
        let mut current = root;
        for segment in &segments {
            current = current.get(segment)?;
        }
        Some(current.clone())
    }

    /// Atomically write one plugin-relative setting (`ctx.set_config`) and refresh this host's
    /// in-memory config snapshot. Validation/containment follows upstream
    /// `_plugin_relative_segments`; managed keys and malformed config fail closed.
    pub async fn set_plugin_config(
        &self,
        plugin_key: &str,
        key: &str,
        value: Value,
    ) -> Result<(), WorkerError> {
        let full_path =
            config_facade::set_plugin_setting(&self.profile, plugin_key, key, value.clone())?;
        {
            let mut config = self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc::set_path(&mut config, &full_path, value).map_err(|error| {
                WorkerError::Config(format!("update in-memory plugin config: {error}"))
            })?;
        }
        Ok(())
    }

    async fn handle_llm_request(&self, params: Value) -> Result<Value, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Err(WorkerError::Config(
                "plugins.isolation is not 'host'; plugin LLM facade is disabled".to_owned(),
            ));
        }
        let plugin_key = params
            .get("plugin")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| WorkerError::Remote {
                type_name: "ValueError".to_owned(),
                message: "plugin LLM request requires a plugin id".to_owned(),
            })?;
        let (manifest_name, owned_tasks) = {
            let state = self.state.lock().await;
            let Some(plugin) = state.plugins.get(plugin_key) else {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' is not loaded; ctx.llm is unavailable"
                )));
            };
            if plugin.load_failed {
                return Err(WorkerError::Config(format!(
                    "plugin '{plugin_key}' failed to load; ctx.llm is unavailable"
                )));
            }
            (
                Some(plugin.manifest.name.clone()),
                plugin
                    .auxiliary_tasks
                    .iter()
                    .map(|task| task.key.clone())
                    .collect::<BTreeSet<_>>(),
            )
        };
        let config =
            config_facade::read_profile_config_mapping(&self.profile).unwrap_or_else(|_| json!({}));
        let call = llm::build_llm_call(
            &params,
            plugin_key,
            manifest_name.as_deref(),
            &config,
            &owned_tasks,
        )?;
        let schema_name = params.get("schema_name").and_then(Value::as_str);
        llm::execute_llm_call(call, self.options.llm_backend.as_ref(), schema_name).await
    }

    /// Capability probe backing `ctx.has_capability()`: bundled plugins are trusted for
    /// `tools.override`, otherwise explicit `granted_capabilities` or the deprecated legacy
    /// `allow_*` path decides. Unknown ids and unreadable state fail closed.
    async fn plugin_has_capability(&self, plugin_key: &str, capability: &str) -> bool {
        let capability = capability.trim();
        if capability.is_empty() || plugin_key.is_empty() {
            return false;
        }
        let Some(legacy_path) = capability_legacy_path(capability) else {
            return false;
        };
        let (manifest_name, bundled) = {
            let state = self.state.lock().await;
            match state.plugins.get(plugin_key) {
                Some(plugin) => (
                    Some(plugin.manifest.name.clone()),
                    plugin.manifest.source == "bundled",
                ),
                None => return false,
            }
        };
        if bundled && capability == "tools.override" {
            return true;
        }
        let config = self.config_snapshot();
        let Some(entries) = config
            .get("plugins")
            .and_then(|plugins| plugins.get("entries"))
            .and_then(Value::as_object)
        else {
            return false;
        };
        let Some(entry) = entries
            .get(plugin_key)
            .or_else(|| manifest_name.as_deref().and_then(|name| entries.get(name)))
        else {
            return false;
        };
        let granted = entry
            .get("granted_capabilities")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|candidate| candidate.trim() == capability)
            });
        if granted {
            return true;
        }
        if legacy_path.is_empty() {
            return false;
        }
        let mut value = entry;
        for part in legacy_path {
            let Some(next) = value.get(*part) else {
                return false;
            };
            value = next;
        }
        match value {
            Value::Bool(value) => *value,
            Value::String(text) => !text.trim().is_empty(),
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            _ => false,
        }
    }

    /// Unload one plugin: run its worker `on_unload` callbacks, drop every host registration and
    /// remove the redaction patterns it registered. Returns bounded callback error strings.
    pub async fn unload_plugin(&self, plugin_key: &str) -> Result<Vec<String>, WorkerError> {
        if self.isolation != IsolationMode::Host {
            return Ok(Vec::new());
        }
        let plugin_key = plugin_key.trim();
        if plugin_key.is_empty() {
            return Ok(Vec::new());
        }
        let existed = {
            let mut state = self.state.lock().await;
            let removed = state.plugins.remove(plugin_key).is_some();
            state.order.retain(|key| key != plugin_key);
            removed
        };
        crate::redact::unregister_redaction_patterns(plugin_key);
        if !existed || !self.worker_alive().await {
            return Ok(Vec::new());
        }
        let response = worker_request_optional(
            &self.worker,
            "unload",
            json!({"plugin_key": plugin_key}),
            Some(self.options.tool_timeout),
            None,
        )
        .await?;
        Ok(response
            .get("errors")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Dispatch the provider `fetch_account_usage` hook to every loaded plugin that registered
    /// it. The payload carries the provider slug plus optional base URL/API key; callback errors
    /// and timeouts are isolated by [`Self::invoke_hook`] before results return in load order.
    pub async fn fetch_account_usage_hook(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Vec<Value> {
        if !self.has_hook("fetch_account_usage").await {
            return Vec::new();
        }
        let mut payload = serde_json::Map::new();
        payload.insert(
            "provider".to_owned(),
            Value::String(provider.trim().to_owned()),
        );
        if let Some(base_url) = base_url.map(str::trim).filter(|url| !url.is_empty()) {
            payload.insert("base_url".to_owned(), Value::String(base_url.to_owned()));
        }
        if let Some(api_key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
            payload.insert("api_key".to_owned(), Value::String(api_key.to_owned()));
        }
        self.invoke_hook("fetch_account_usage", Value::Object(payload))
            .await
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
            let outcome = worker_request_optional(
                &self.worker,
                "hook",
                json!({"plugin": key, "hook": hook_name, "payload": payload}),
                self.hook_timeout(),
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

    /// Upstream `transform_llm_output`: fire the hook and return the first non-empty string
    /// result as the replacement reply; `None`/empty results leave the response unchanged.
    pub async fn transform_llm_output(&self, payload: Value) -> Option<String> {
        self.invoke_hook("transform_llm_output", payload)
            .await
            .into_iter()
            .find_map(|value| {
                value
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
    }

    /// Upstream `transform_terminal_output`: fire the hook and return the first string result
    /// (an empty string is a valid replacement, matching upstream).
    pub async fn transform_terminal_output(&self, payload: Value) -> Option<String> {
        self.invoke_hook("transform_terminal_output", payload)
            .await
            .into_iter()
            .find_map(|value| value.as_str().map(str::to_owned))
    }

    /// Upstream `get_pre_verify_continue_message`: first non-empty `{"action": "continue" |
    /// "block", "message" | "reason": ...}` directive keeps the turn going; anything else ends it.
    pub async fn pre_verify_continue_message(&self, payload: Value) -> Option<String> {
        let results = self.invoke_hook("pre_verify", payload).await;
        hermes_runtime::native_hooks::pre_verify_continue_message(&results)
    }

    /// Upstream `get_plugin_error_classification`: fire
    /// `transform_api_error_classification` with the provided failed-call payload and return
    /// the first valid sanitized classification (`reason` plus hint overrides), if any.
    pub async fn transform_api_error_classification(&self, payload: Value) -> Option<Value> {
        let results = self
            .invoke_hook("transform_api_error_classification", payload)
            .await;
        hermes_runtime::native_hooks::error_classification_override(&results)
    }

    /// Shut down the worker process, if any. Safe to call more than once.
    pub async fn shutdown(&self) {
        let keys: Vec<String> = {
            let state = self.state.lock().await;
            state.plugins.keys().cloned().collect()
        };
        shutdown_worker(&self.worker).await;
        let mut state = self.state.lock().await;
        state.loaded_generation = None;
        for key in keys {
            crate::redact::unregister_redaction_patterns(&key);
        }
    }

    /// Number of tool calls routed through this host (used by tests/diagnostics).
    pub fn call_count(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl TurnHooks for PluginHost {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        PluginHost::invoke_hook(self, name, payload).await
    }

    async fn apply_middleware(&self, kind: &str, payload: Value) -> Value {
        PluginHost::apply_middleware(self, kind, payload)
            .await
            .payload
    }

    fn stream_reasoning_deltas(&self) -> bool {
        self.options.stream_reasoning_deltas
    }

    async fn resolve_session_env(&self, session_id: &str) -> BTreeMap<String, Option<String>> {
        PluginHost::resolve_session_env(self, session_id).await
    }

    async fn session_env_names(&self) -> BTreeSet<String> {
        PluginHost::session_env_names(self).await
    }
}

const MAX_LOCALE_KEYS: usize = 4000;
const MAX_LOCALE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LOCALE_KEY_CHARS: usize = 256;
const MAX_LOCALE_VALUE_CHARS: usize = 8000;

/// Canonical language id spelling: lowercase, `_` -> `-`, surrounding whitespace dropped.
pub fn normalize_locale_language(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

/// `en`, `zh-hant`, `pt-br`, `sr-latn-rs`: lowercase language subtag plus optional parts.
pub fn valid_locale_language(value: &str) -> bool {
    let mut parts = value.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&first.len()) || !first.chars().all(|ch| ch.is_ascii_lowercase()) {
        return false;
    }
    parts.all(|part| {
        (2..=8).contains(&part.len())
            && part
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    })
}

fn flatten_locale_value(value: &Value, prefix: &str, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if out.len() >= MAX_LOCALE_KEYS {
                    return;
                }
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_locale_value(child, &path, out);
            }
        }
        Value::String(text) if !prefix.is_empty() => {
            if prefix.chars().count() > MAX_LOCALE_KEY_CHARS || out.len() >= MAX_LOCALE_KEYS {
                return;
            }
            out.insert(
                prefix.to_owned(),
                text.chars().take(MAX_LOCALE_VALUE_CHARS).collect(),
            );
        }
        _ => {}
    }
}

fn read_locale_file(plugin_dir: &Path, raw_path: &str) -> Result<BTreeMap<String, String>, String> {
    let path = Path::new(raw_path);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        plugin_dir.join(path)
    };
    let root = fs::canonicalize(plugin_dir)
        .map_err(|error| format!("resolve plugin directory: {error}"))?;
    let resolved = fs::canonicalize(&candidate)
        .map_err(|error| format!("read locale file {raw_path:?}: {error}"))?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "locale file {raw_path:?} escapes the plugin directory"
        ));
    }
    let metadata = fs::symlink_metadata(&resolved)
        .map_err(|error| format!("stat locale file {raw_path:?}: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err(format!("locale file {raw_path:?} is not a regular file"));
    }
    if metadata.len() > MAX_LOCALE_FILE_BYTES {
        return Err(format!(
            "locale file {raw_path:?} exceeds the {MAX_LOCALE_FILE_BYTES} byte cap"
        ));
    }
    let text = fs::read_to_string(&resolved)
        .map_err(|error| format!("read locale file {raw_path:?}: {error}"))?;
    let document = hermes_config::document::parse_document(&text)
        .map_err(|error| format!("parse locale file {raw_path:?}: {error}"))?;
    if !document.is_object() {
        return Err(format!(
            "locale file {raw_path:?} must contain a mapping of keys to text"
        ));
    }
    let mut out = BTreeMap::new();
    flatten_locale_value(&document, "", &mut out);
    Ok(out)
}

fn manifest_locale_only_plugin(manifest: &PluginManifest) -> bool {
    !manifest.is_entrypoint()
        && !manifest.dir.join("__init__.py").is_file()
        && manifest_has_locale_pack(manifest)
}

fn manifest_has_locale_pack(manifest: &PluginManifest) -> bool {
    let declared = manifest.raw.get("provides_locales");
    let present = match declared {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::String(id)) => !id.trim().is_empty(),
        _ => false,
    };
    present && manifest.dir.join("locales").is_dir()
}

fn manifest_locale_registrations(
    manifest: &PluginManifest,
) -> (Vec<PluginLocaleRegistration>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut metadata: BTreeMap<String, (Option<String>, bool)> = BTreeMap::new();
    let mut declared_ids = BTreeSet::new();
    match manifest.raw.get("provides_locales") {
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::String(id) => {
                        let id = normalize_locale_language(id);
                        if valid_locale_language(&id) {
                            declared_ids.insert(id);
                        }
                    }
                    Value::Object(object) => {
                        let Some(id) = object.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        let id = normalize_locale_language(id);
                        if !valid_locale_language(&id) {
                            continue;
                        }
                        let endonym = object
                            .get("endonym")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|endonym| !endonym.is_empty())
                            .map(str::to_owned);
                        let rtl = object.get("rtl").and_then(Value::as_bool).unwrap_or(false);
                        declared_ids.insert(id.clone());
                        metadata.insert(id, (endonym, rtl));
                    }
                    _ => {}
                }
            }
        }
        Some(Value::String(id)) => {
            let id = normalize_locale_language(id);
            if valid_locale_language(&id) {
                declared_ids.insert(id);
            }
        }
        _ => {}
    }
    let locales_dir = manifest.dir.join("locales");
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(&locales_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Some(name) = entry.file_name().to_str()
            {
                files.push(name.to_owned());
            }
        }
    }
    files.sort();
    let mut registrations = Vec::new();
    let mut registered_langs = BTreeSet::new();
    for name in files {
        let Some(stem) = name
            .strip_suffix(".yaml")
            .or_else(|| name.strip_suffix(".yml"))
        else {
            continue;
        };
        let (lang_raw, surface) = match stem.rsplit_once('.') {
            Some((lang, surface)) if matches!(surface, "tui" | "desktop") => (lang, surface),
            _ => (stem, "core"),
        };
        let lang = normalize_locale_language(lang_raw);
        if !valid_locale_language(&lang) {
            continue;
        }
        let messages = match read_locale_file(&manifest.dir, &format!("locales/{name}")) {
            Ok(messages) => messages,
            Err(error) => {
                warnings.push(format!(
                    "Plugin '{}' locale file {name} skipped: {error}",
                    manifest.name
                ));
                continue;
            }
        };
        let (endonym, rtl) = metadata.get(&lang).cloned().unwrap_or((None, false));
        registered_langs.insert(lang.clone());
        registrations.push(PluginLocaleRegistration {
            plugin_key: manifest.key.clone(),
            lang,
            surface: surface.to_owned(),
            messages,
            source: format!("plugin:{}", manifest.name),
            endonym,
            rtl,
        });
    }
    for declared in declared_ids {
        if !registered_langs.contains(&declared) {
            warnings.push(format!(
                "Plugin '{}' declares provides_locales {declared:?} but {} has no matching locale file",
                manifest.name,
                locales_dir.display()
            ));
        }
    }
    (registrations, warnings)
}

fn load_params(manifest: &PluginManifest) -> Value {
    json!({
        "plugin_key": manifest.key,
        "plugin_id": manifest.key,
        "name": manifest.name,
        "path": manifest.dir.to_string_lossy(),
        "entrypoint": manifest.entrypoint,
        "manifest": {
            "name": manifest.name,
            "version": manifest.version,
            "description": manifest.description,
            "source": manifest.source,
            "path": manifest.dir.to_string_lossy(),
            "key": manifest.key,
            "kind": manifest.kind,
            "platforms": manifest.platforms,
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

fn valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

const MAX_PLUGIN_STATE_BYTES: usize = 256 * 1024;
const OBJECT_PROVIDER_KINDS: [&str; 12] = [
    "image_gen",
    "video_gen",
    "web_search",
    "browser",
    "terminal_environment",
    "secret_source",
    "tts",
    "transcription",
    "delegation",
    "context_engine",
    "context_reference",
    "memory",
];

fn object_provider_builtins(kind: &str) -> &'static [&'static str] {
    match kind {
        "image_gen" => &crate::media_providers::BUILTIN_IMAGE_PROVIDERS,
        "video_gen" => &crate::media_providers::BUILTIN_VIDEO_PROVIDERS,
        "tts" => &crate::media_providers::BUILTIN_TTS_PROVIDERS,
        "transcription" => &crate::media_providers::BUILTIN_STT_PROVIDERS,
        "terminal_environment" => &[
            "local",
            "docker",
            "modal",
            "daytona",
            "vercel_sandbox",
            "ssh",
        ],
        "secret_source" => &["onepassword", "bitwarden", "command"],
        _ => &[],
    }
}

fn valid_object_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        && !name.contains("..")
}

fn valid_method_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn validate_state_plugin_key(plugin_key: &str) -> Result<(), WorkerError> {
    if plugin_key.is_empty() || plugin_key.len() > 128 || plugin_key.chars().any(char::is_control) {
        return Err(WorkerError::Config(
            "plugin state requires a bounded plugin key".to_owned(),
        ));
    }
    Ok(())
}

fn validate_state_key(key: &str) -> Result<(), WorkerError> {
    if key.is_empty()
        || key.len() > 128
        || !key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(WorkerError::Config(
            "plugin state key must be 1-128 characters of [A-Za-z0-9_.-]".to_owned(),
        ));
    }
    Ok(())
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_section_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && id.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn parse_middleware(
    manifest: &PluginManifest,
    response: &Value,
    mut warn: impl FnMut(String),
) -> BTreeSet<String> {
    const VALID: [&str; 4] = [
        "tool_request",
        "tool_execution",
        "llm_request",
        "llm_execution",
    ];
    let mut kinds = BTreeSet::new();
    let Some(items) = response.get("middleware").and_then(Value::as_array) else {
        return kinds;
    };
    for item in items {
        let Some(kind) = item.as_str().map(str::trim) else {
            warn(format!(
                "Plugin '{}' returned a non-string middleware registration; skipped",
                manifest.name
            ));
            continue;
        };
        if !VALID.contains(&kind) {
            warn(format!(
                "Plugin '{}' returned unknown middleware kind '{kind}'; skipped",
                manifest.name
            ));
            continue;
        }
        kinds.insert(kind.to_owned());
    }
    kinds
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
            .any(|entry| entry.name == name || entry.aliases.contains(&name))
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

/// Attach a loaded plugin host's platform-allowed tools and read-only skills to `tools`
/// (shared by gateway/RPC turn preparation). The host must stay alive for the turn.
pub async fn attach_host_to_tools(
    host: &Arc<PluginHost>,
    platform: &str,
    mut tools: crate::Tools,
) -> crate::Tools {
    let plugin_tools = host.plugin_tools_for_platform(platform).await;
    if !plugin_tools.is_empty() {
        tools = tools.with_plugin_tools(plugin_tools);
    }
    let plugin_skills: Vec<crate::skills_tool::PluginSkill> = host
        .skill_registrations()
        .await
        .into_iter()
        .map(|skill| crate::skills_tool::PluginSkill {
            qualified_name: skill.qualified_name,
            namespace: skill.namespace,
            name: skill.name,
            path: skill.path,
            description: skill.description,
            frontmatter: skill.frontmatter.as_object().cloned().unwrap_or_default(),
        })
        .collect();
    if !plugin_skills.is_empty() {
        tools = tools.with_plugin_skills(plugin_skills);
    }
    tools
}

/// Load a profile's plugin host and attach its platform-allowed tools and read-only skills to
/// `tools` (shared by gateway/RPC turn preparation). Returns the host so the caller keeps the
/// worker alive for the turn; discovery/load failures leave `tools` unchanged.
pub async fn attach_profile_plugins(
    profile: &Path,
    platform: &str,
    tools: crate::Tools,
) -> (crate::Tools, Option<Arc<PluginHost>>) {
    let host = match PluginHost::load_profile(profile).await {
        Ok(host) => Arc::new(host),
        Err(_) => return (tools, None),
    };
    let tools = attach_host_to_tools(&host, platform, tools).await;
    (tools, Some(host))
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

        let disabled = PluginRuntimeOptions::from_config(
            Path::new("."),
            &json!({"plugins": {"load_timeout_seconds": 0, "hook_callback_timeout": 0}}),
        );
        assert!(disabled.load_timeout_disabled);
        assert!(disabled.hook_timeout_disabled);
        let negative = PluginRuntimeOptions::from_config(
            Path::new("."),
            &json!({"plugins": {"load_timeout_seconds": -1, "hook_callback_timeout": -2}}),
        );
        assert!(!negative.load_timeout_disabled);
        assert!(!negative.hook_timeout_disabled);
        assert_eq!(negative.load_timeout, Duration::from_secs(10));
        assert_eq!(negative.hook_timeout, Duration::from_secs(30));
    }

    #[test]
    fn protocol_constant_is_positive() {
        assert_eq!(super::super::worker::PLUGIN_WORKER_PROTOCOL, 1);
    }
}
