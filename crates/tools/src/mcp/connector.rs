//! MCP connection-card backend for `manage_connections` (`install`/`enable`/`authorize`).
//!
//! Bounded port of upstream `tools/connectors/mcp.py` (`_CatalogBackend`), `tools/connectors/
//! mcp_oauth.py` (`probe_with_rollback` / `start`) and `hermes_cli/mcp_catalog.py`
//! (`card_install_config`): catalog installs resolve declared env specs with an explicit
//! secret/`.env` boundary, preserve a prior user tool filter, probe before saving, and report
//! discovered tools; OAuth entries install only after authorization commits; `enable` flips the
//! config, probes tools and invalidates the live session connection so the next turn reconnects;
//! `authorize` reuses cached tokens with a discovery probe or starts a background PKCE flow and
//! returns the authorization URL for the user to open.
//!
//! All external effects sit behind injectable seams ([`ConnectorProbe`],
//! [`ConnectorFlowStarter`], [`McpConnectorRuntime`]) so tests run deterministically without
//! spawning processes, opening browsers, or sleeping.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::credentials::ProfileEnv;
use hermes_config::env_file;
use serde_json::{Value, json};

use super::catalog::{
    CatalogEntry, build_server_config, default_tools_filter, get_entry, get_entry_in,
    inline_env_value,
};
use super::catalog_install::{CatalogInstallSeam, SystemCatalogInstallSeam, git_install_entry};
use super::config::OAuthConfig;
use super::content::sanitize_error;
use super::manage;
use super::oauth::{
    DevicePrompt, DevicePromptFn, SystemDevicePollSeam, TokenStorage, humanize_oauth_error,
    login_device_with_seam,
};
use super::oauth_session::{
    DiscoveringFlowApproval, FLOW_TTL_SECS, FlowApprovalHandler, FlowApprovalOutcome, FlowStart,
    OAuthFlowRegistry,
};

/// Result of a successful MCP connection-card action.
#[derive(Clone, Debug, PartialEq)]
pub enum ConnectorOutcome {
    Connected {
        detail: String,
        tools: Vec<Value>,
        discovery_error: Option<String>,
    },
    Initiated {
        connect_url: String,
        detail: Option<String>,
    },
}

impl ConnectorOutcome {
    pub fn connected(detail: impl Into<String>, tools: Vec<Value>) -> Self {
        Self::Connected {
            detail: detail.into(),
            tools,
            discovery_error: None,
        }
    }
}

/// Injectable MCP backend used by `manage_connections` for its MCP actions.
pub trait McpConnectorRuntime: Send + Sync {
    fn install(
        &self,
        profile: &Path,
        name: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<ConnectorOutcome, String>;
    fn enable(&self, profile: &Path, name: &str) -> Result<ConnectorOutcome, String>;
    fn authorize(&self, profile: &Path, name: &str) -> Result<ConnectorOutcome, String>;
}

/// Result of a tool/resource/prompt probe used by the connector runtime.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectorProbeResult {
    pub tools: Vec<Value>,
    pub prompts: usize,
    pub resources: usize,
}

/// Injectable probe seam: connect, list tools/resources/prompts, disconnect.
pub trait ConnectorProbe: Send + Sync {
    fn probe(
        &self,
        profile: &Path,
        name: &str,
        entry: &Value,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<ConnectorProbeResult, String>;

    /// Probe after an interactive login (`login_mode = true`): OAuth servers must have a cached
    /// token rather than passing on anonymous `initialize`/`tools/list`. Custom probes default
    /// to the plain probe; [`SystemConnectorProbe`] forwards the flag to the shared probe.
    fn probe_with_mode(
        &self,
        profile: &Path,
        name: &str,
        entry: &Value,
        extra_env: &BTreeMap<String, String>,
        login_mode: bool,
    ) -> Result<ConnectorProbeResult, String> {
        let _ = login_mode;
        self.probe(profile, name, entry, extra_env)
    }
}

/// Real probe: parse the entry with ephemeral env overrides on a dedicated runtime thread so a
/// blocking tool call never nests `block_on` inside a current-thread runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemConnectorProbe;

impl ConnectorProbe for SystemConnectorProbe {
    fn probe(
        &self,
        profile: &Path,
        name: &str,
        entry: &Value,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<ConnectorProbeResult, String> {
        self.probe_with_mode(profile, name, entry, extra_env, false)
    }

    fn probe_with_mode(
        &self,
        profile: &Path,
        name: &str,
        entry: &Value,
        extra_env: &BTreeMap<String, String>,
        login_mode: bool,
    ) -> Result<ConnectorProbeResult, String> {
        let issues = crate::mcp::security::validate_mcp_server_entry(name, entry);
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        let profile = profile.to_path_buf();
        let name = name.to_owned();
        let entry = entry.clone();
        let extra_env = extra_env.clone();
        std::thread::Builder::new()
            .name("hermes-mcp-connector-probe".to_owned())
            .spawn(move || -> Result<ConnectorProbeResult, String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("could not start probe runtime: {error}"))?;
                runtime.block_on(async move {
                    let config = manage::parse_entry_config_with_env(
                        &profile, &name, &entry, None, &extra_env,
                    )?;
                    let options = if login_mode {
                        manage::ProbeOptions::login()
                    } else {
                        manage::ProbeOptions::normal()
                    };
                    let report = manage::probe_server_with_options(&name, &config, options)
                        .await
                        .map_err(|failure| failure.message)?;
                    Ok(ConnectorProbeResult {
                        tools: report.tool_rows(),
                        prompts: report.prompts.len(),
                        resources: report.resources.len(),
                    })
                })
            })
            .map_err(|error| format!("could not spawn probe thread: {error}"))?
            .join()
            .map_err(|_| "MCP probe thread panicked".to_owned())?
    }
}

/// Injectable OAuth flow starter used by `authorize` / OAuth `install`.
pub trait ConnectorFlowStarter: Send + Sync {
    fn start_flow(
        &self,
        profile: &Path,
        name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        approval: Option<Arc<dyn FlowApprovalHandler>>,
    ) -> Result<FlowStart, String>;
}

/// First published device-authorization prompt for a card (`verification_url` + `user_code`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceFlowStart {
    pub verification_url: String,
    pub user_code: String,
    pub detail: String,
}

/// Injectable RFC 8628 device-flow starter used by card `authorize` / OAuth `install` when the
/// server config selects `oauth.flow: device`.
pub trait ConnectorDeviceFlowStarter: Send + Sync {
    fn start_device_flow(
        &self,
        profile: &Path,
        name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        approval: Option<Arc<dyn FlowApprovalHandler>>,
    ) -> Result<DeviceFlowStart, String>;
}

/// Real device-flow starter: publishes the first prompt to the caller while the background runtime
/// keeps polling until the user approves, then runs the post-login approval/discovery hook.
#[derive(Clone, Copy, Debug, Default)]
pub struct BackgroundDeviceFlows;

impl ConnectorDeviceFlowStarter for BackgroundDeviceFlows {
    fn start_device_flow(
        &self,
        profile: &Path,
        name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        approval: Option<Arc<dyn FlowApprovalHandler>>,
    ) -> Result<DeviceFlowStart, String> {
        let profile = profile.to_path_buf();
        let name = name.to_owned();
        let server_url = server_url.to_owned();
        let oauth = oauth.clone();
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<Result<DeviceFlowStart, String>>(1);
        let sender = Arc::new(Mutex::new(Some(sender)));
        let prompt_sender = Arc::clone(&sender);
        std::thread::Builder::new()
            .name(format!("hermes-mcp-device-{name}"))
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    if let Some(sender) = prompt_sender
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ =
                            sender
                                .send(Err("could not start the MCP device authorization runtime"
                                    .to_owned()));
                    }
                    return;
                };
                runtime.block_on(async move {
                    let storage = TokenStorage::new(&name, Some(&profile));
                    let snapshot = storage.snapshot();
                    let prompt: Option<DevicePromptFn> =
                        Some(Arc::new(move |prompt: &DevicePrompt| {
                            let verification_url = prompt
                                .verification_uri_complete
                                .clone()
                                .unwrap_or_else(|| prompt.verification_uri.clone());
                            let detail = format!(
                                "Open {verification_url} and enter code {}.",
                                prompt.user_code
                            );
                            let start = DeviceFlowStart {
                                verification_url,
                                user_code: prompt.user_code.clone(),
                                detail,
                            };
                            if let Some(sender) = prompt_sender
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                let _ = sender.send(Ok(start));
                            }
                        }));
                    let outcome = login_device_with_seam(
                        &name,
                        &server_url,
                        &oauth,
                        &storage,
                        prompt,
                        Arc::new(SystemDevicePollSeam::new()),
                    )
                    .await;
                    match outcome {
                        Ok(_) => {
                            if let Some(approval) = approval {
                                let discovered = approval
                                    .after_login(&profile, &name, &server_url, &oauth)
                                    .await;
                                if discovered.rollback {
                                    storage.restore(&snapshot, false);
                                } else {
                                    super::session::invalidate_server_connection(&profile, &name);
                                }
                            }
                            if let Some(sender) = sender
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                let _ = sender.send(Ok(DeviceFlowStart {
                                    verification_url: String::new(),
                                    user_code: String::new(),
                                    detail: "Device authorization completed".to_owned(),
                                }));
                            }
                        }
                        Err(error) => {
                            let message = humanize_flow_error(&name, &server_url, &error);
                            if let Some(sender) = sender
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                let _ = sender.send(Err(message));
                            }
                        }
                    }
                });
            })
            .map_err(|error| format!("could not spawn MCP device authorization thread: {error}"))?;
        match receiver.recv_timeout(Duration::from_secs(40)) {
            Ok(result) => result,
            Err(_) => Err("Timed out waiting for MCP device authorization code".to_owned()),
        }
    }
}

static CONNECTOR_FLOWS: LazyLock<OAuthFlowRegistry> = LazyLock::new(OAuthFlowRegistry::new);

/// The process-local registry backing connection-card flows. Shares the durable flow store and
/// cross-process leases with RPC/dashboard registries so two surfaces cannot start duplicate
/// logins for the same `(profile, server)`.
pub fn connector_flow_registry() -> &'static OAuthFlowRegistry {
    &CONNECTOR_FLOWS
}

/// Real flow starter: starts the PKCE flow on a background runtime thread (returning once the
/// authorization URL is published) and keeps that runtime alive until the flow settles so the
/// loopback callback and post-login discovery can complete.
#[derive(Clone, Copy, Debug, Default)]
pub struct BackgroundConnectorFlows;

impl ConnectorFlowStarter for BackgroundConnectorFlows {
    fn start_flow(
        &self,
        profile: &Path,
        name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        approval: Option<Arc<dyn FlowApprovalHandler>>,
    ) -> Result<FlowStart, String> {
        let profile = profile.to_path_buf();
        let name = name.to_owned();
        let server_url = server_url.to_owned();
        let oauth = oauth.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Result<FlowStart, String>>(1);
        std::thread::Builder::new()
            .name(format!("hermes-mcp-flow-{name}"))
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = sender.send(Err("could not start the MCP OAuth runtime".to_owned()));
                    return;
                };
                runtime.block_on(async move {
                    let registry = connector_flow_registry();
                    let result = match approval {
                        Some(handler) => {
                            registry
                                .start_flow_with_handler(
                                    &profile,
                                    &name,
                                    &server_url,
                                    &oauth,
                                    None,
                                    handler,
                                )
                                .await
                        }
                        None => {
                            registry
                                .start_flow(&profile, &name, &server_url, &oauth, None)
                                .await
                        }
                    };
                    let started = result.as_ref().ok().cloned();
                    let _ = sender.send(result);
                    if let Some(started) = started {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs_f64(FLOW_TTL_SECS + 60.0),
                            registry.wait_flow_terminal(&profile, &name, &started.session_id),
                        )
                        .await;
                    }
                });
            })
            .map_err(|error| format!("could not spawn MCP OAuth thread: {error}"))?;
        match receiver.recv_timeout(std::time::Duration::from_secs(40)) {
            Ok(result) => result,
            Err(_) => Err("Timed out waiting for MCP authorization URL".to_owned()),
        }
    }
}

/// Real MCP connector backend with injectable probe/flow seams.
pub struct RealMcpConnector {
    probe: Arc<dyn ConnectorProbe>,
    flows: Arc<dyn ConnectorFlowStarter>,
    device_flows: Arc<dyn ConnectorDeviceFlowStarter>,
    installer: Arc<dyn CatalogInstallSeam>,
    catalog_root: Option<std::path::PathBuf>,
}

impl Default for RealMcpConnector {
    fn default() -> Self {
        Self {
            probe: Arc::new(SystemConnectorProbe),
            flows: Arc::new(BackgroundConnectorFlows),
            device_flows: Arc::new(BackgroundDeviceFlows),
            installer: Arc::new(SystemCatalogInstallSeam),
            catalog_root: None,
        }
    }
}

impl RealMcpConnector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_parts(
        probe: Arc<dyn ConnectorProbe>,
        flows: Arc<dyn ConnectorFlowStarter>,
    ) -> Self {
        Self {
            probe,
            flows,
            device_flows: Arc::new(BackgroundDeviceFlows),
            installer: Arc::new(SystemCatalogInstallSeam),
            catalog_root: None,
        }
    }

    /// Inject the device-flow starter used when `oauth.flow: device` selects RFC 8628.
    pub fn with_device_flows(mut self, device_flows: Arc<dyn ConnectorDeviceFlowStarter>) -> Self {
        self.device_flows = device_flows;
        self
    }

    /// Override the catalog source directory (tests/embedders); defaults to the profile env
    /// `HERMES_OPTIONAL_MCPS` / checkout directory.
    pub fn with_catalog_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.catalog_root = Some(root.into());
        self
    }

    /// Inject the git/bootstrap/fs seam used by catalog entries with a git install block.
    pub fn with_install_seam(mut self, installer: Arc<dyn CatalogInstallSeam>) -> Self {
        self.installer = installer;
        self
    }

    fn catalog_entry(&self, name: &str) -> Option<CatalogEntry> {
        match &self.catalog_root {
            Some(root) => get_entry_in(root, name),
            None => get_entry(name),
        }
    }
}

/// Declared env specs resolved for one catalog entry: all values for interpolation/probing, plus
/// the secret subset that was explicitly supplied (and therefore must be written to `.env`).
#[derive(Debug)]
struct ResolvedCatalogEnv {
    values: BTreeMap<String, String>,
    secrets: BTreeMap<String, String>,
}

fn resolve_catalog_env(
    profile: &Path,
    entry: &CatalogEntry,
    provided: &BTreeMap<String, String>,
) -> Result<ResolvedCatalogEnv, String> {
    let declared: HashSet<&str> = entry
        .auth
        .env
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    for key in provided.keys() {
        if !declared.contains(key.as_str()) {
            return Err(format!(
                "'{}' does not declare the environment variable {key}",
                entry.name
            ));
        }
    }
    let profile_env = ProfileEnv::load(profile);
    let mut values = BTreeMap::new();
    let mut secrets = BTreeMap::new();
    let mut missing = Vec::new();
    for spec in &entry.auth.env {
        let from_card = provided
            .get(&spec.name)
            .filter(|value| !value.is_empty())
            .cloned();
        let value = from_card
            .clone()
            .or_else(|| {
                profile_env
                    .resolve(&spec.name, |var| std::env::var(var).ok())
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| (!spec.default.is_empty()).then(|| spec.default.clone()));
        match value {
            Some(value) => {
                if spec.secret && from_card.is_some() {
                    secrets.insert(spec.name.clone(), value.clone());
                }
                values.insert(spec.name.clone(), value);
            }
            None if spec.required => missing.push(spec.name.clone()),
            None => {}
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing required environment variable(s) for '{}': {}",
            entry.name,
            missing.join(", ")
        ));
    }
    Ok(ResolvedCatalogEnv { values, secrets })
}

fn read_prior_tool_list(tools: Option<&Value>, key: &str) -> Option<Vec<String>> {
    let raw = tools?.get(key)?.as_array()?;
    let mut list = Vec::with_capacity(raw.len());
    for item in raw {
        list.push(item.as_str()?.to_owned());
    }
    Some(list)
}

/// Build the `mcp_servers.<name>` block an install writes: manifest transport/auth, non-secret
/// env values inlined, secrets left as `${VAR}` references, and the prior user tool selection
/// preserved ahead of the manifest defaults (upstream `card_install_config`).
fn build_card_install_config(
    _profile: &Path,
    entry: &CatalogEntry,
    values: &BTreeMap<String, String>,
    prior_tools: Option<&Value>,
    install_dir: Option<&Path>,
) -> Result<Value, String> {
    let mut config = build_server_config(entry, install_dir).map_err(|error| error.to_string())?;
    for spec in &entry.auth.env {
        if spec.secret {
            continue;
        }
        if let Some(value) = values.get(&spec.name) {
            inline_env_value(&mut config, &spec.name, value);
        }
    }
    config["enabled"] = json!(true);
    let prior_include = read_prior_tool_list(prior_tools, "include");
    let prior_exclude = read_prior_tool_list(prior_tools, "exclude");
    if let Some(include) = prior_include {
        config["tools"] = json!({"include": include});
    } else if let Some(exclude) = prior_exclude {
        config["tools"] = json!({"exclude": exclude});
    } else if let Some(filter) = default_tools_filter(entry) {
        config["tools"] = filter;
    }
    if !crate::mcp::security::validate_mcp_server_entry(&entry.name, &config).is_empty() {
        return Err(format!(
            "catalog entry '{}' rejected: suspicious command/args configuration",
            entry.name
        ));
    }
    Ok(config)
}

fn redact_probe_error(error: &str, values: &BTreeMap<String, String>) -> String {
    let mut text = error.to_owned();
    for value in values.values().filter(|value| !value.is_empty()) {
        text = text.replace(value, "[REDACTED]");
    }
    let redacted = crate::redact::redact_sensitive_text(&text, true);
    let sanitized = sanitize_error(&redacted);
    if sanitized.trim().is_empty() {
        "error".to_owned()
    } else {
        sanitized
    }
}

fn humanize_flow_error(name: &str, server_url: &str, error: &str) -> String {
    let sanitized = sanitize_error(error);
    humanize_oauth_error(name, server_url, &sanitized).unwrap_or(sanitized)
}

/// Post-login commit handler for an OAuth catalog card install: writes supplied secrets into the
/// profile `.env`, saves the in-memory server config, then probes tools. Nothing is written until
/// the authorization succeeds.
struct CardInstallApproval {
    config: Value,
    secrets: BTreeMap<String, String>,
    probe: Arc<dyn ConnectorProbe>,
}

#[async_trait]
impl FlowApprovalHandler for CardInstallApproval {
    async fn after_login(
        &self,
        profile_home: &Path,
        server_name: &str,
        _server_url: &str,
        _oauth: &OAuthConfig,
    ) -> FlowApprovalOutcome {
        // Probe the in-memory config with the approved secrets first: a failed install writes
        // nothing (no `.env` write, no config entry) and reports a redacted discovery error.
        let probed = match self.probe.probe_with_mode(
            profile_home,
            server_name,
            &self.config,
            &self.secrets,
            true,
        ) {
            Ok(result) => result,
            Err(error) => {
                return FlowApprovalOutcome {
                    tools: Vec::new(),
                    discovery_error: Some(redact_probe_error(&error, &self.secrets)),
                    rollback: true,
                };
            }
        };
        for (key, value) in &self.secrets {
            if value.is_empty() {
                continue;
            }
            if let Err(error) = env_file::set_env_value(profile_home, key, value) {
                return FlowApprovalOutcome {
                    tools: Vec::new(),
                    discovery_error: Some(redact_probe_error(
                        &format!("could not save credential for '{server_name}': {error:#}"),
                        &self.secrets,
                    )),
                    rollback: true,
                };
            }
        }
        if let Err(error) = manage::save_server_entry(profile_home, server_name, &self.config) {
            return FlowApprovalOutcome {
                tools: Vec::new(),
                discovery_error: Some(redact_probe_error(&error, &self.secrets)),
                rollback: true,
            };
        }
        crate::mcp::session::invalidate_server_connection(profile_home, server_name);
        FlowApprovalOutcome {
            tools: probed.tools,
            discovery_error: None,
            rollback: false,
        }
    }
}

impl McpConnectorRuntime for RealMcpConnector {
    fn install(
        &self,
        profile: &Path,
        name: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<ConnectorOutcome, String> {
        let entry = self
            .catalog_entry(name)
            .ok_or_else(|| format!("catalog entry '{name}' is no longer available"))?;
        let install_dir = if entry.install.is_some() {
            Some(
                git_install_entry(profile, &entry, self.installer.as_ref())
                    .map_err(|error| redact_probe_error(&error.message, env))?,
            )
        } else {
            None
        };
        let configured = manage::configured_servers(profile);
        let prior_tools = configured
            .get(&entry.name)
            .and_then(|existing| existing.get("tools"));
        let (values, secrets) = {
            let resolved = resolve_catalog_env(profile, &entry, env)?;
            (resolved.values, resolved.secrets)
        };
        let config = build_card_install_config(
            profile,
            &entry,
            &values,
            prior_tools,
            install_dir.as_deref(),
        )?;
        let server_url = config
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if entry.auth.kind == "oauth" && entry.auth.provider.is_none() {
            let parsed =
                manage::parse_entry_config_with_env(profile, &entry.name, &config, None, &values)
                    .map_err(|error| redact_probe_error(&error, env))?;
            let approval: Arc<dyn FlowApprovalHandler> = Arc::new(CardInstallApproval {
                config: config.clone(),
                secrets,
                probe: Arc::clone(&self.probe),
            });
            if parsed.oauth.flow.as_deref() == Some("device") {
                let started = self
                    .device_flows
                    .start_device_flow(
                        profile,
                        &entry.name,
                        &server_url,
                        &parsed.oauth,
                        Some(approval),
                    )
                    .map_err(|error| humanize_flow_error(&entry.name, &server_url, &error))?;
                return Ok(ConnectorOutcome::Initiated {
                    connect_url: started.verification_url,
                    detail: Some(format!(
                        "Open the device verification page and enter code {}; '{}' is installed once authorization completes. {}",
                        started.user_code, entry.name, started.detail
                    )),
                });
            }
            let started = self
                .flows
                .start_flow(
                    profile,
                    &entry.name,
                    &server_url,
                    &parsed.oauth,
                    Some(approval),
                )
                .map_err(|error| humanize_flow_error(&entry.name, &server_url, &error))?;
            return Ok(ConnectorOutcome::Initiated {
                connect_url: started.auth_url,
                detail: Some(format!(
                    "Complete authorization for '{}' in your browser; the server is installed once login succeeds.",
                    entry.name
                )),
            });
        }
        let _ = manage::parse_entry_config_with_env(profile, &entry.name, &config, None, &values)
            .map_err(|error| redact_probe_error(&error, env))?;
        let probed = self
            .probe
            .probe(profile, &entry.name, &config, &values)
            .map_err(|error| redact_probe_error(&error, env))?;
        for (key, value) in &secrets {
            if value.is_empty() {
                continue;
            }
            env_file::set_env_value(profile, key, value).map_err(|error| {
                redact_probe_error(
                    &format!("could not save credential for '{}': {error:#}", entry.name),
                    env,
                )
            })?;
        }
        manage::save_server_entry(profile, &entry.name, &config)
            .map_err(|error| redact_probe_error(&error, env))?;
        crate::mcp::session::invalidate_server_connection(profile, &entry.name);
        Ok(ConnectorOutcome::Connected {
            detail: "installed".to_owned(),
            tools: probed.tools,
            discovery_error: None,
        })
    }

    fn enable(&self, profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
        let configured = manage::configured_servers(profile);
        let Some(entry) = configured.get(name) else {
            return Err(format!("unknown MCP server for enable: {name}"));
        };
        let _ = entry;
        manage::set_enabled(profile, name, true).map_err(|error| error.message)?;
        let updated = manage::configured_servers(profile)
            .remove(name)
            .unwrap_or(Value::Null);
        crate::mcp::session::invalidate_server_connection(profile, name);
        let empty = BTreeMap::new();
        let (tools, discovery_error) = match self.probe.probe(profile, name, &updated, &empty) {
            Ok(result) => (result.tools, None),
            Err(error) => (Vec::new(), Some(redact_probe_error(&error, &empty))),
        };
        Ok(ConnectorOutcome::Connected {
            detail: "enabled".to_owned(),
            tools,
            discovery_error,
        })
    }

    fn authorize(&self, profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
        let configured = manage::configured_servers(profile);
        let Some(entry) = configured.get(name) else {
            return Err(format!("unknown MCP server for authorize: {name}"));
        };
        let storage = TokenStorage::new(name, Some(profile));
        let is_http = entry
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.trim().is_empty());
        if storage.has_cached_tokens() {
            if is_http {
                let empty = BTreeMap::new();
                match self.probe.probe(profile, name, entry, &empty) {
                    Ok(result) => {
                        return Ok(ConnectorOutcome::Connected {
                            detail: "authorization token is present".to_owned(),
                            tools: result.tools,
                            discovery_error: None,
                        });
                    }
                    Err(error) => {
                        return Ok(ConnectorOutcome::Connected {
                            detail: "authorization token is present".to_owned(),
                            tools: Vec::new(),
                            discovery_error: Some(redact_probe_error(&error, &empty)),
                        });
                    }
                }
            }
            return Ok(ConnectorOutcome::connected(
                "authorization token is present",
                Vec::new(),
            ));
        }
        let Some(url) = entry
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
        else {
            return Err("stdio servers authenticate via env keys, not OAuth".to_owned());
        };
        if entry
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(|headers| !headers.is_empty())
            && entry.get("auth").and_then(Value::as_str) != Some("oauth")
        {
            return Err("this server uses header/API-key auth, not OAuth".to_owned());
        }
        let mut oauth_entry = entry.clone();
        oauth_entry["auth"] = json!("oauth");
        let parsed = manage::parse_entry_config(profile, name, &oauth_entry, None)
            .map_err(|error| sanitize_error(&error))?;
        if parsed.oauth.flow.as_deref() == Some("device") {
            let started = self
                .device_flows
                .start_device_flow(
                    profile,
                    name,
                    &url,
                    &parsed.oauth,
                    Some(discovering_approval()),
                )
                .map_err(|error| humanize_flow_error(name, &url, &error))?;
            return Ok(ConnectorOutcome::Initiated {
                connect_url: started.verification_url,
                detail: Some(format!(
                    "Open the device verification page for '{name}' and enter code {}; run this action again to discover its tools once approved. {}",
                    started.user_code, started.detail
                )),
            });
        }
        let started = self
            .flows
            .start_flow(profile, name, &url, &parsed.oauth, None)
            .map_err(|error| humanize_flow_error(name, &url, &error))?;
        Ok(ConnectorOutcome::Initiated {
            connect_url: started.auth_url,
            detail: Some(format!(
                "Open the authorization URL for '{name}' in a browser, then run this action again to discover its tools."
            )),
        })
    }
}

/// Default post-login discovery handler for OAuth flows started by the connection tool.
pub fn discovering_approval() -> Arc<dyn FlowApprovalHandler> {
    Arc::new(DiscoveringFlowApproval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::catalog::{AuthSpec, EnvVarSpec, ToolsSpec, TransportKind, TransportSpec};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn entry_with_env() -> CatalogEntry {
        CatalogEntry {
            name: "demo".to_owned(),
            description: "Demo".to_owned(),
            source: String::new(),
            transport: TransportSpec {
                kind: TransportKind::Stdio,
                command: Some("npx".to_owned()),
                args: vec!["-y".to_owned(), "demo-mcp".to_owned()],
                url: None,
                version: None,
                env: BTreeMap::new(),
            },
            auth: AuthSpec {
                kind: "api_key".to_owned(),
                env: vec![
                    EnvVarSpec {
                        name: "DEMO_LABEL".to_owned(),
                        prompt: "Label".to_owned(),
                        required: true,
                        secret: false,
                        default: String::new(),
                    },
                    EnvVarSpec {
                        name: "DEMO_TOKEN".to_owned(),
                        prompt: "Token".to_owned(),
                        required: true,
                        secret: true,
                        default: String::new(),
                    },
                ],
                provider: None,
                scopes: Vec::new(),
                env_var: None,
                oauth: BTreeMap::new(),
            },
            connector_slug: None,
            tools: ToolsSpec {
                default_enabled: Some(vec!["echo".to_owned()]),
                default_excluded: None,
            },
            install: None,
            post_install: String::new(),
            suggest: None,
            manifest_path: std::path::PathBuf::from("manifest.yaml"),
        }
    }

    fn write_config(profile: &Path, body: &str) {
        std::fs::write(profile.join("config.yaml"), body).unwrap();
    }

    #[test]
    fn card_config_preserves_prior_filters_and_secret_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe\n");
        let entry = entry_with_env();
        let mut values = BTreeMap::new();
        values.insert("DEMO_LABEL".to_owned(), "inline-label".to_owned());
        values.insert("DEMO_TOKEN".to_owned(), "sk-secret".to_owned());
        let prior = json!({"include": ["only-this"], "defer": true});
        let config =
            build_card_install_config(profile, &entry, &values, Some(&prior), None).unwrap();
        assert_eq!(config["enabled"], json!(true));
        assert_eq!(config["tools"], json!({"include": ["only-this"]}));
        // Non-secret values inline inside args? Here values only referenced by auth env, so the
        // block keeps only the transport; verify the env ref boundary via an HTTP-style manifest.
        assert!(!config.to_string().contains("sk-secret"));

        let prior_exclude = json!({"exclude": ["dangerous"]});
        let config =
            build_card_install_config(profile, &entry, &values, Some(&prior_exclude), None)
                .unwrap();
        assert_eq!(config["tools"], json!({"exclude": ["dangerous"]}));
        let config = build_card_install_config(profile, &entry, &values, None, None).unwrap();
        assert_eq!(config["tools"], json!({"include": ["echo"]}));
        let prior_empty = json!({"include": []});
        let config =
            build_card_install_config(profile, &entry, &values, Some(&prior_empty), None).unwrap();
        assert_eq!(config["tools"], json!({"include": []}));
    }

    #[test]
    fn resolve_env_rejects_undeclared_missing_and_separates_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        let entry = entry_with_env();
        let provided = BTreeMap::from([("UNDECLARED".to_owned(), "x".to_owned())]);
        let error = resolve_catalog_env(profile, &entry, &provided).unwrap_err();
        assert!(error.contains("does not declare"), "{error}");

        let error = resolve_catalog_env(profile, &entry, &BTreeMap::new()).unwrap_err();
        assert!(
            error.contains("DEMO_LABEL") && error.contains("DEMO_TOKEN"),
            "{error}"
        );

        let provided = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "inline-label".to_owned()),
            ("DEMO_TOKEN".to_owned(), "sk-secret".to_owned()),
        ]);
        let resolved = resolve_catalog_env(profile, &entry, &provided).unwrap();
        assert_eq!(resolved.values["DEMO_LABEL"], "inline-label");
        assert_eq!(resolved.values["DEMO_TOKEN"], "sk-secret");
        assert_eq!(resolved.secrets.len(), 1);
        assert_eq!(resolved.secrets["DEMO_TOKEN"], "sk-secret");
    }

    #[test]
    fn real_install_probes_before_save_preserves_prior_tools_and_writes_secret_env() {
        let catalog = tempfile::tempdir().unwrap();
        let demo = catalog.path().join("demo");
        std::fs::create_dir_all(&demo).unwrap();
        std::fs::write(
            demo.join("manifest.yaml"),
            r#"manifest_version: 1
name: demo
description: Demo MCP
transport:
  type: http
  url: https://${DEMO_LABEL}.example.test/mcp
auth:
  type: api_key
  env:
    - name: DEMO_LABEL
      prompt: Label
      required: true
      secret: false
    - name: MCP_DEMO_API_KEY
      prompt: API key
      required: true
      secret: true
tools:
  default_enabled: ["echo"]
"#,
        )
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe\n");
        let probe = Arc::new(FakeProbe {
            calls: Arc::default(),
            fail: None,
        });
        let flows = Arc::new(FakeFlows {
            starts: AtomicUsize::default(),
            handler: Mutex::new(None),
        });
        let connector =
            RealMcpConnector::with_parts(probe.clone(), flows).with_catalog_root(catalog.path());

        let error = connector
            .install(profile, "demo", &BTreeMap::new())
            .unwrap_err();
        assert!(error.contains("DEMO_LABEL"), "{error}");
        assert!(error.contains("MCP_DEMO_API_KEY"), "{error}");
        assert!(probe.calls.lock().unwrap().is_empty());
        assert!(!manage::configured_servers(profile).contains_key("demo"));

        let undeclared = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "team".to_owned()),
            ("MCP_DEMO_API_KEY".to_owned(), "sk-secret".to_owned()),
            ("OTHER".to_owned(), "x".to_owned()),
        ]);
        let error = connector.install(profile, "demo", &undeclared).unwrap_err();
        assert!(error.contains("does not declare"), "{error}");

        let provided = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "team".to_owned()),
            ("MCP_DEMO_API_KEY".to_owned(), "sk-secret".to_owned()),
        ]);
        let outcome = connector.install(profile, "demo", &provided).unwrap();
        let ConnectorOutcome::Connected {
            detail,
            tools,
            discovery_error,
        } = outcome
        else {
            panic!("expected connected outcome");
        };
        assert_eq!(detail, "installed");
        assert_eq!(tools.len(), 1);
        assert!(discovery_error.is_none());
        {
            let calls = probe.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["entry"]["url"], "https://team.example.test/mcp");
            assert_eq!(
                calls[0]["entry"]["headers"]["Authorization"],
                "Bearer ${MCP_DEMO_API_KEY}"
            );
            assert_eq!(calls[0]["env"]["MCP_DEMO_API_KEY"], "sk-secret");
        }
        let stored = manage::configured_servers(profile).remove("demo").unwrap();
        assert_eq!(stored["url"], "https://team.example.test/mcp");
        assert_eq!(
            stored["headers"]["Authorization"],
            "Bearer ${MCP_DEMO_API_KEY}"
        );
        assert_eq!(stored["tools"], json!({"include": ["echo"]}));
        assert_eq!(stored["enabled"], json!(true));
        assert!(!stored.to_string().contains("sk-secret"));
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("MCP_DEMO_API_KEY=sk-secret"),
            "{env_text}"
        );
        assert!(!env_text.contains("DEMO_LABEL"), "{env_text}");

        // Idempotent reinstall preserves the user's prior tool selection over manifest defaults.
        crate::profile_store::edit_config(profile, |source| {
            hermes_config::document::set_text(
                source,
                "mcp_servers.demo.tools",
                &json!({"include": ["custom"]}),
                false,
            )
        })
        .unwrap();
        connector.install(profile, "demo", &provided).unwrap();
        let stored = manage::configured_servers(profile).remove("demo").unwrap();
        assert_eq!(stored["tools"], json!({"include": ["custom"]}));

        // Probe failure writes nothing and redacts exact supplied credentials.
        let failing_probe = Arc::new(FakeProbe {
            calls: Arc::default(),
            fail: Some("probe failed with sk-other".to_owned()),
        });
        let failing = RealMcpConnector::with_parts(
            failing_probe,
            Arc::new(FakeFlows {
                starts: AtomicUsize::default(),
                handler: Mutex::new(None),
            }),
        )
        .with_catalog_root(catalog.path());
        let provided = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "other".to_owned()),
            ("MCP_DEMO_API_KEY".to_owned(), "sk-other".to_owned()),
        ]);
        let error = failing.install(profile, "demo", &provided).unwrap_err();
        assert!(error.contains("[REDACTED]"), "{error}");
        assert!(!error.contains("sk-other"), "{error}");
        let stored = manage::configured_servers(profile).remove("demo").unwrap();
        assert_eq!(stored["url"], "https://team.example.test/mcp");
        assert_eq!(stored["tools"], json!({"include": ["custom"]}));
    }

    struct FakeProbe {
        calls: Arc<Mutex<Vec<Value>>>,
        fail: Option<String>,
    }

    impl ConnectorProbe for FakeProbe {
        fn probe(
            &self,
            _profile: &Path,
            _name: &str,
            entry: &Value,
            extra_env: &BTreeMap<String, String>,
        ) -> Result<ConnectorProbeResult, String> {
            self.calls.lock().unwrap().push(json!({
                "entry": entry,
                "env": extra_env,
            }));
            if let Some(error) = &self.fail {
                return Err(error.clone());
            }
            Ok(ConnectorProbeResult {
                tools: vec![json!({"name": "echo", "description": "Echo"})],
                prompts: 0,
                resources: 0,
            })
        }
    }

    struct FakeFlows {
        starts: AtomicUsize,
        handler: Mutex<Option<Arc<dyn FlowApprovalHandler>>>,
    }

    impl ConnectorFlowStarter for FakeFlows {
        fn start_flow(
            &self,
            _profile: &Path,
            _name: &str,
            _server_url: &str,
            _oauth: &OAuthConfig,
            approval: Option<Arc<dyn FlowApprovalHandler>>,
        ) -> Result<FlowStart, String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            *self.handler.lock().unwrap() = approval;
            Ok(FlowStart {
                session_id: "flow-1".to_owned(),
                auth_url: "https://auth.example.test/authorize?state=abc".to_owned(),
                flow: "pkce",
            })
        }
    }

    #[test]
    fn fake_runtime_install_helpers_commit_only_after_probe_and_redact_secret() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe\n");
        let entry = entry_with_env();

        // Probe failure writes nothing and redacts the exact supplied secret value.
        let probe = FakeProbe {
            calls: Arc::default(),
            fail: Some("failed with sk-secret from server".to_owned()),
        };
        let flows = FakeFlows {
            starts: AtomicUsize::default(),
            handler: Mutex::new(None),
        };
        let connector = RealMcpConnector::with_parts(Arc::new(probe), Arc::new(flows));
        // Exercise the card approval path directly for the secret redaction / commit semantics.
        let values = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "inline-label".to_owned()),
            ("DEMO_TOKEN".to_owned(), "sk-secret".to_owned()),
        ]);
        let secrets = resolve_catalog_env(profile, &entry, &values)
            .unwrap()
            .secrets;
        let config = build_card_install_config(profile, &entry, &values, None, None).unwrap();
        let approval = CardInstallApproval {
            config: config.clone(),
            secrets,
            probe: connector.probe.clone(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome =
            runtime.block_on(approval.after_login(profile, "demo", "", &OAuthConfig::default()));
        assert!(outcome.tools.is_empty());
        assert!(outcome.rollback);
        let error = outcome.discovery_error.unwrap();
        assert!(error.contains("[REDACTED]"), "{error}");
        assert!(!error.contains("sk-secret"), "{error}");
        // Nothing was saved on discovery failure.
        assert!(!profile.join(".env").exists());
        assert!(
            !std::fs::read_to_string(profile.join("config.yaml"))
                .unwrap()
                .contains("mcp_servers")
        );
        assert!(!config.to_string().contains("sk-secret"));
    }

    #[test]
    fn authorize_uses_cached_token_probe_and_starts_flow_for_http() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(
            profile,
            "model:\n  default: safe\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    oauth:\n      authorization_endpoint: https://auth.example.test/authorize\n      token_endpoint: https://auth.example.test/token\n  header:\n    url: https://mcp.example.test/header\n    headers:\n      Authorization: Bearer ${TOKEN}\n  stdio:\n    command: npx\n",
        );
        let probe = FakeProbe {
            calls: Arc::default(),
            fail: None,
        };
        let flows = Arc::new(FakeFlows {
            starts: AtomicUsize::default(),
            handler: Mutex::new(None),
        });
        let connector = RealMcpConnector::with_parts(Arc::new(probe), flows.clone());

        let error = connector.authorize(profile, "stdio").unwrap_err();
        assert!(error.contains("stdio servers authenticate"), "{error}");
        let error = connector.authorize(profile, "header").unwrap_err();
        assert!(error.contains("header/API-key"), "{error}");

        // No token: HTTP server starts a flow and returns the authorization URL.
        let outcome = connector.authorize(profile, "remote").unwrap();
        let ConnectorOutcome::Initiated {
            connect_url,
            detail,
        } = outcome
        else {
            panic!("expected initiated outcome");
        };
        assert_eq!(connect_url, "https://auth.example.test/authorize?state=abc");
        assert!(detail.unwrap().contains("authorization URL"));
        assert_eq!(flows.starts.load(Ordering::SeqCst), 1);

        // Cached token: probes and reports discovered tools.
        let storage = TokenStorage::new("remote", Some(profile));
        storage
            .save_tokens(&crate::mcp::OAuthToken {
                access_token: "token".to_owned(),
                token_type: Some("Bearer".to_owned()),
                ..Default::default()
            })
            .unwrap();
        let outcome = connector.authorize(profile, "remote").unwrap();
        let ConnectorOutcome::Connected {
            detail,
            tools,
            discovery_error,
        } = outcome
        else {
            panic!("expected connected outcome");
        };
        assert_eq!(detail, "authorization token is present");
        assert_eq!(tools.len(), 1);
        assert!(discovery_error.is_none());

        // Stale token that fails discovery still reports connected with a discovery error.
        let failing = RealMcpConnector::with_parts(
            Arc::new(FakeProbe {
                calls: Arc::default(),
                fail: Some("HTTP 401 unauthorized".to_owned()),
            }),
            Arc::new(FakeFlows {
                starts: AtomicUsize::default(),
                handler: Mutex::new(None),
            }),
        );
        let outcome = failing.authorize(profile, "remote").unwrap();
        let ConnectorOutcome::Connected {
            tools,
            discovery_error,
            ..
        } = outcome
        else {
            panic!("expected connected outcome");
        };
        assert!(tools.is_empty());
        assert!(discovery_error.unwrap().contains("401"));
    }

    #[test]
    fn card_install_approval_commits_env_config_and_probes_tools() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(profile, "model:\n  default: safe\n");
        let entry = entry_with_env();
        let values = BTreeMap::from([
            ("DEMO_LABEL".to_owned(), "inline-label".to_owned()),
            ("DEMO_TOKEN".to_owned(), "sk-secret".to_owned()),
        ]);
        let secrets = resolve_catalog_env(profile, &entry, &values)
            .unwrap()
            .secrets;
        let config = build_card_install_config(profile, &entry, &values, None, None).unwrap();
        let probe = FakeProbe {
            calls: Arc::default(),
            fail: None,
        };
        let approval = CardInstallApproval {
            config,
            secrets,
            probe: Arc::new(probe),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome =
            runtime.block_on(approval.after_login(profile, "demo", "", &OAuthConfig::default()));
        assert!(outcome.discovery_error.is_none());
        assert!(!outcome.rollback);
        assert_eq!(outcome.tools.len(), 1);
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(env_text.contains("DEMO_TOKEN=sk-secret"), "{env_text}");
        let config_text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(config_text.contains("mcp_servers"), "{config_text}");
        assert!(!config_text.contains("sk-secret"), "{config_text}");
        assert!(config_text.contains("command: npx"), "{config_text}");
    }

    #[derive(Default)]
    struct FakeGitSeam {
        git: Option<String>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CatalogInstallSeam for FakeGitSeam {
        fn resolve_git(&self) -> Option<std::path::PathBuf> {
            self.git.clone().map(std::path::PathBuf::from)
        }

        fn run_git(
            &self,
            _git: &Path,
            args: &[String],
        ) -> Result<crate::mcp::catalog_install::CommandOutcome, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            if args.first().is_some_and(|arg| arg == "clone") {
                let dest = std::path::PathBuf::from(args.last().unwrap());
                std::fs::create_dir_all(&dest).unwrap();
                std::fs::write(dest.join("checkout.txt"), "cloned").unwrap();
            }
            Ok(crate::mcp::catalog_install::CommandOutcome {
                success: true,
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn run_bootstrap(
            &self,
            cwd: &Path,
            command: &str,
        ) -> Result<crate::mcp::catalog_install::CommandOutcome, String> {
            std::fs::write(cwd.join("bootstrap.txt"), command).unwrap();
            Ok(crate::mcp::catalog_install::CommandOutcome {
                success: true,
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn real_install_git_bootstrap_expands_install_dir_and_replaces_existing_clone() {
        let catalog = tempfile::tempdir().unwrap();
        let gitdemo = catalog.path().join("gitdemo");
        std::fs::create_dir_all(&gitdemo).unwrap();
        std::fs::write(
            gitdemo.join("manifest.yaml"),
            r#"manifest_version: 1
name: gitdemo
description: Git backed MCP
transport:
  type: stdio
  command: "${INSTALL_DIR}/run"
  args: ["--root", "${INSTALL_DIR}"]
auth:
  type: none
tools:
  default_enabled: ["echo"]
install:
  type: git
  url: https://example.test/repo.git
  ref: main
  bootstrap:
    - "echo setup"
"#,
        )
        .unwrap();
        let profile = tempfile::tempdir().unwrap();
        write_config(profile.path(), "model:\n  default: safe\n");
        let probe = Arc::new(FakeProbe {
            calls: Arc::default(),
            fail: None,
        });
        let seam = Arc::new(FakeGitSeam {
            git: Some("/usr/bin/git".to_owned()),
            calls: Mutex::new(Vec::new()),
        });
        let connector = RealMcpConnector::with_parts(
            probe.clone(),
            Arc::new(FakeFlows {
                starts: AtomicUsize::default(),
                handler: Mutex::new(None),
            }),
        )
        .with_catalog_root(catalog.path())
        .with_install_seam(seam.clone());

        let outcome = connector
            .install(profile.path(), "gitdemo", &BTreeMap::new())
            .unwrap();
        let ConnectorOutcome::Connected {
            detail,
            tools,
            discovery_error,
        } = outcome
        else {
            panic!("expected connected outcome");
        };
        assert_eq!(detail, "installed");
        assert_eq!(tools.len(), 1);
        assert!(discovery_error.is_none());
        let install_dir = profile.path().join("mcp-installs").join("gitdemo");
        assert_eq!(
            std::fs::read_to_string(install_dir.join("bootstrap.txt")).unwrap(),
            "echo setup"
        );
        let saved = crate::mcp::manage::configured_servers(profile.path());
        let entry = saved.get("gitdemo").unwrap();
        assert_eq!(
            entry["command"],
            json!(install_dir.join("run").to_string_lossy())
        );
        assert_eq!(
            entry["args"],
            json!(["--root", install_dir.to_string_lossy().into_owned()])
        );
        assert!(!entry.to_string().contains("${INSTALL_DIR}"));
        let probed = probe.calls.lock().unwrap().clone();
        assert_eq!(probed[0]["entry"]["command"], entry["command"]);
        let first_calls = seam.calls.lock().unwrap().clone();
        assert_eq!(first_calls.len(), 1);
        assert!(first_calls[0].contains(&"--branch".to_owned()));

        // Reinstall is fresh: a stale file in the checkout directory disappears.
        std::fs::write(install_dir.join("stale.txt"), "old").unwrap();
        connector
            .install(profile.path(), "gitdemo", &BTreeMap::new())
            .unwrap();
        assert!(!install_dir.join("stale.txt").exists());
        assert_eq!(seam.calls.lock().unwrap().len(), 2);

        // Missing git fails before any config/env write and keeps the secret redaction boundary.
        let missing = RealMcpConnector::with_parts(
            Arc::new(FakeProbe {
                calls: Arc::default(),
                fail: None,
            }),
            Arc::new(FakeFlows {
                starts: AtomicUsize::default(),
                handler: Mutex::new(None),
            }),
        )
        .with_catalog_root(catalog.path())
        .with_install_seam(Arc::new(FakeGitSeam::default()));
        let other_profile = tempfile::tempdir().unwrap();
        write_config(other_profile.path(), "model:\n  default: safe\n");
        let error = missing
            .install(other_profile.path(), "gitdemo", &BTreeMap::new())
            .unwrap_err();
        assert!(error.contains("git is required"), "{error}");
        assert!(
            !std::fs::read_to_string(other_profile.path().join("config.yaml"))
                .unwrap()
                .contains("gitdemo")
        );
        assert!(!other_profile.path().join(".env").exists());
    }

    struct FakeDeviceFlows {
        calls: Mutex<Vec<(String, String)>>,
        error: Option<String>,
    }

    impl ConnectorDeviceFlowStarter for FakeDeviceFlows {
        fn start_device_flow(
            &self,
            _profile: &Path,
            name: &str,
            server_url: &str,
            oauth: &OAuthConfig,
            _approval: Option<Arc<dyn FlowApprovalHandler>>,
        ) -> Result<DeviceFlowStart, String> {
            self.calls
                .lock()
                .unwrap()
                .push((name.to_owned(), format!("{server_url}|{:?}", oauth.flow)));
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(DeviceFlowStart {
                verification_url: "https://device.example.test/verify".to_owned(),
                user_code: "ABCD-1234".to_owned(),
                detail: "Open https://device.example.test/verify and enter code ABCD-1234."
                    .to_owned(),
            })
        }
    }

    #[test]
    fn authorize_and_install_select_device_flow_when_configured() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path();
        write_config(
            profile,
            "model:\n  default: safe\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    oauth:\n      flow: device\n      device_authorization_endpoint: https://auth.example.test/device\n      token_endpoint: https://auth.example.test/token\n",
        );
        let flows = Arc::new(FakeFlows {
            starts: AtomicUsize::default(),
            handler: Mutex::new(None),
        });
        let device = Arc::new(FakeDeviceFlows {
            calls: Mutex::new(Vec::new()),
            error: None,
        });
        let connector = RealMcpConnector::with_parts(
            Arc::new(FakeProbe {
                calls: Arc::default(),
                fail: None,
            }),
            flows.clone(),
        )
        .with_device_flows(device.clone());
        let outcome = connector.authorize(profile, "remote").unwrap();
        let ConnectorOutcome::Initiated {
            connect_url,
            detail,
        } = outcome
        else {
            panic!("expected initiated outcome");
        };
        assert_eq!(connect_url, "https://device.example.test/verify");
        let detail = detail.unwrap();
        assert!(detail.contains("ABCD-1234"), "{detail}");
        assert_eq!(flows.starts.load(Ordering::SeqCst), 0);
        {
            let calls = device.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "remote");
            assert!(calls[0].1.contains("Some(\"device\")"), "{}", calls[0].1);
        }

        let failing = RealMcpConnector::with_parts(
            Arc::new(FakeProbe {
                calls: Arc::default(),
                fail: None,
            }),
            Arc::new(FakeFlows {
                starts: AtomicUsize::default(),
                handler: Mutex::new(None),
            }),
        )
        .with_device_flows(Arc::new(FakeDeviceFlows {
            calls: Mutex::new(Vec::new()),
            error: Some("Device authorization failed: expired_token".to_owned()),
        }));
        let error = failing.authorize(profile, "remote").unwrap_err();
        assert!(error.contains("--flow device"), "{error}");

        let catalog = tempfile::tempdir().unwrap();
        let demo = catalog.path().join("demo-oauth");
        std::fs::create_dir_all(&demo).unwrap();
        std::fs::write(
            demo.join("manifest.yaml"),
            r#"manifest_version: 1
name: demo-oauth
description: Demo OAuth MCP
transport:
  type: http
  url: https://mcp.example.test/mcp
auth:
  type: oauth
  oauth:
    flow: device
"#,
        )
        .unwrap();
        let installed_flows = Arc::new(FakeFlows {
            starts: AtomicUsize::default(),
            handler: Mutex::new(None),
        });
        let installed_device = Arc::new(FakeDeviceFlows {
            calls: Mutex::new(Vec::new()),
            error: None,
        });
        let installer = RealMcpConnector::with_parts(
            Arc::new(FakeProbe {
                calls: Arc::default(),
                fail: None,
            }),
            installed_flows.clone(),
        )
        .with_catalog_root(catalog.path())
        .with_device_flows(installed_device.clone());
        let outcome = installer
            .install(profile, "demo-oauth", &BTreeMap::new())
            .unwrap();
        let ConnectorOutcome::Initiated {
            connect_url,
            detail,
        } = outcome
        else {
            panic!("expected initiated outcome");
        };
        assert_eq!(connect_url, "https://device.example.test/verify");
        assert!(detail.unwrap().contains("ABCD-1234"));
        assert_eq!(installed_flows.starts.load(Ordering::SeqCst), 0);
        assert_eq!(installed_device.calls.lock().unwrap().len(), 1);
    }
}
