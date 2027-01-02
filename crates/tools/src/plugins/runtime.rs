//! Shared profile hook runtime for native hosts (CLI, gateway API/messaging, RPC and ACP).
//!
//! Composes the external Python [`PluginHost`] lifecycle hooks and the config-driven
//! [`ShellHookHooks`] bridge so one profile has a deterministic invocation order (plugin callbacks
//! in plugin load order, then shell hooks in config order), per-callback timeouts and isolated
//! errors. Hosts call [`ProfileHookRuntime::attach_tools`] to attach platform-filtered plugin
//! tools/read-only skills and [`ProfileHookRuntime::turn_hook_layers`] to chain turn hooks onto
//! `Tools`. Lifecycle hooks (`pre_gateway_dispatch`, `post_gateway_admission`, `pre_command`,
//! `on_session_open`, `on_session_reset`, `on_session_finalize`, `on_session_delete`,
//! `agent_loop_stopped`) go through [`ProfileHookRuntime::invoke_hook`].

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use async_trait::async_trait;
use hermes_runtime::TurnHooks;

use super::host::{PluginHost, attach_host_to_tools};
use super::shell_hooks::ShellHookHooks;

/// One profile's plugin host plus shell-hook layer.
pub struct ProfileHookRuntime {
    plugin_host: Option<Arc<PluginHost>>,
    shell_hooks: Option<Arc<ShellHookHooks>>,
}

impl ProfileHookRuntime {
    /// Load the profile's plugin host (discovery always; external worker only when
    /// `plugins.isolation: host`) and consented shell hooks. Discovery failures fail open:
    /// either component may be absent. `accept_hooks` mirrors `--accept-hooks`.
    pub async fn load_profile(profile: &Path, accept_hooks: bool) -> Self {
        let plugin_host = match PluginHost::load_profile(profile).await {
            Ok(host) => Some(Arc::new(host)),
            Err(error) => {
                eprintln!("warning: plugin host discovery failed: {error}");
                None
            }
        };
        let shell_hooks = ShellHookHooks::for_profile(profile, accept_hooks).map(Arc::new);
        Self {
            plugin_host,
            shell_hooks,
        }
    }

    /// Compose already-built components (tests / embedders).
    pub fn from_parts(
        plugin_host: Option<Arc<PluginHost>>,
        shell_hooks: Option<Arc<ShellHookHooks>>,
    ) -> Self {
        Self {
            plugin_host,
            shell_hooks,
        }
    }

    pub fn plugin_host(&self) -> Option<&Arc<PluginHost>> {
        self.plugin_host.as_ref()
    }

    pub fn shell_hooks(&self) -> Option<&Arc<ShellHookHooks>> {
        self.shell_hooks.as_ref()
    }

    /// Attach this runtime's platform-allowed plugin tools and read-only skills to `tools`.
    pub async fn attach_tools(&self, platform: &str, tools: crate::Tools) -> crate::Tools {
        match &self.plugin_host {
            Some(host) => attach_host_to_tools(host, platform, tools).await,
            None => tools,
        }
    }

    /// Turn-hook layers in deterministic order (plugin host then shell hooks).
    pub fn turn_hook_layers(&self) -> Vec<Arc<dyn TurnHooks>> {
        let mut layers: Vec<Arc<dyn TurnHooks>> = Vec::new();
        if let Some(host) = &self.plugin_host {
            layers.push(Arc::clone(host) as Arc<dyn TurnHooks>);
        }
        if let Some(shell) = &self.shell_hooks {
            layers.push(Arc::clone(shell) as Arc<dyn TurnHooks>);
        }
        layers
    }

    /// Invoke one hook across the plugin host then shell hooks, returning non-null results in
    /// that deterministic order. Callback/process errors are isolated by each layer (the plugin
    /// host fails closed for `pre_tool_call`).
    pub async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        let mut results = Vec::new();
        if let Some(host) = &self.plugin_host {
            results.extend(host.invoke_hook(name, payload.clone()).await);
        }
        if let Some(shell) = &self.shell_hooks {
            results.extend(shell.invoke(name, payload).await);
        }
        results
    }

    pub async fn has_hook(&self, name: &str) -> bool {
        if self
            .shell_hooks
            .as_ref()
            .is_some_and(|shell| shell.has_hook(name))
        {
            return true;
        }
        match &self.plugin_host {
            Some(host) => host.has_hook(name).await,
            None => false,
        }
    }

    /// Shut down the plugin worker (when loaded). Safe to call more than once.
    pub async fn shutdown(&self) {
        if let Some(host) = &self.plugin_host {
            host.shutdown().await;
        }
    }
}

/// The whole runtime behaves as one [`TurnHooks`] chain (plugin host then shell hooks), so
/// hosts can attach it directly as an auxiliary-call observer or generic hook dispatcher.
#[async_trait]
impl TurnHooks for ProfileHookRuntime {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        ProfileHookRuntime::invoke_hook(self, name, payload).await
    }

    async fn apply_middleware(&self, kind: &str, mut payload: Value) -> Value {
        for layer in self.turn_hook_layers() {
            payload = layer.apply_middleware(kind, payload).await;
        }
        payload
    }

    fn stream_reasoning_deltas(&self) -> bool {
        self.plugin_host
            .as_ref()
            .is_some_and(|host| TurnHooks::stream_reasoning_deltas(host.as_ref()))
    }

    async fn resolve_session_env(
        &self,
        session_id: &str,
    ) -> std::collections::BTreeMap<String, Option<String>> {
        match &self.plugin_host {
            Some(host) => host.resolve_session_env(session_id).await,
            None => std::collections::BTreeMap::new(),
        }
    }

    async fn session_env_names(&self) -> std::collections::BTreeSet<String> {
        match &self.plugin_host {
            Some(host) => host.session_env_names().await,
            None => std::collections::BTreeSet::new(),
        }
    }
}
