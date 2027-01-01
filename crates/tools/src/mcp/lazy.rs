//! Lazy MCP startup from the persistent schema cache (`mcp_servers.<name>.lazy: true`).
//!
//! Mirrors upstream `tools/mcp/discovery.py::_register_lazy_from_cache` and
//! `tools/mcp/registration.py::_register_from_cache_sync`: a server whose config matches a valid
//! cached manifest registers its filtered tools and generated utility tools without spawning a
//! child process or opening a network connection. The first real tool or utility call connects
//! on demand through [`LazyMcpServer`], and later calls reuse that live client.
//!
//! The cache file is user-writable input, so cached tools pass through the same schema
//! adaptation/sanitization and built-in collision filtering as a live discovery, and utility
//! rows are only accepted for the known handler keys allowed by the server's current config.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use super::cache::{
    config_fingerprint, get_cached_entry, tools_from_cache_entry, utility_tools_from_cache_entry,
};
use super::client::{ClientOptions, McpClient, McpError, UtilityKind};
use super::config::ServerConfig;
use super::registry::McpTool;
use super::schema::{adapt_server_tools, adapt_utility_tool};

/// A not-yet-connected MCP server that connects on its first tool/utility call.
pub struct LazyMcpServer {
    name: String,
    config: ServerConfig,
    options: ClientOptions,
    connect_lock: AsyncMutex<()>,
    client: Mutex<Option<Arc<McpClient>>>,
}

impl std::fmt::Debug for LazyMcpServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LazyMcpServer")
            .field("name", &self.name)
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl LazyMcpServer {
    pub fn new(name: impl Into<String>, config: ServerConfig, options: ClientOptions) -> Self {
        Self {
            name: name.into(),
            config,
            options,
            connect_lock: AsyncMutex::new(()),
            client: Mutex::new(None),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The live client once a first-use connect has succeeded, or `None` before that.
    pub fn live_client(&self) -> Option<Arc<McpClient>> {
        self.client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        self.live_client().is_some_and(|client| !client.is_closed())
    }

    /// Connect on demand (single-flight) and return the shared live client. A closed client is
    /// treated like a failed connection and replaced on the next call.
    pub async fn client(&self) -> Result<Arc<McpClient>, McpError> {
        if let Some(client) = self.live_client().filter(|client| !client.is_closed()) {
            return Ok(client);
        }
        let _guard = self.connect_lock.lock().await;
        if let Some(client) = self.live_client().filter(|client| !client.is_closed()) {
            return Ok(client);
        }
        // Drop a dead client before reconnecting so its child/stream is reaped.
        self.client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let client = McpClient::connect_with_retry_and_options(
            self.name.clone(),
            &self.config,
            self.options.clone(),
        )
        .await?;
        let client = Arc::new(client);
        *self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&client));
        Ok(client)
    }

    /// Detach the live client for shutdown by the owning registry/session layer.
    pub fn take_client(&self) -> Option<Arc<McpClient>> {
        self.client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Best-effort shutdown of the live client; the next call would reconnect on demand.
    pub async fn shutdown(&self) {
        let Some(client) = self.take_client() else {
            return;
        };
        if let Ok(mut client) = Arc::try_unwrap(client) {
            client.shutdown().await;
        }
    }
}

/// Lazy registration built from one server's cached manifest.
pub struct LazyTools {
    pub server: Arc<LazyMcpServer>,
    pub tools: Vec<McpTool>,
}

fn utility_allowed(config: &ServerConfig, kind: UtilityKind) -> bool {
    match kind {
        UtilityKind::ListResources | UtilityKind::ReadResource => config.resources_enabled,
        UtilityKind::SubscribeResource | UtilityKind::UnsubscribeResource => {
            config.resources_enabled && config.resource_subscriptions
        }
        UtilityKind::ListPrompts | UtilityKind::GetPrompt => config.prompts_enabled,
        UtilityKind::ListEventTypes
        | UtilityKind::SubscribeEvent
        | UtilityKind::UnsubscribeEvent => config.events_enabled,
    }
}

/// Build lazy tools from a valid, non-expired schema-cache entry when `lazy: true`.
///
/// Returns `None` on a missing/stale/corrupt cache entry, when lazy startup is off, or when the
/// cached manifest is empty after filtering (the caller then falls back to an eager connect).
pub fn lazy_tools_from_cache(
    server_name: &str,
    config: &ServerConfig,
    options: ClientOptions,
    reserved: &BTreeSet<String>,
) -> Option<LazyTools> {
    if !config.lazy {
        return None;
    }
    let entry = get_cached_entry(
        server_name,
        &config_fingerprint(config),
        config.hermes_home.as_deref(),
    )?;
    let listed = tools_from_cache_entry(&entry);
    let utility_rows = utility_tools_from_cache_entry(&entry);
    let adapted = adapt_server_tools(server_name, &listed, &config.tool_filter, reserved);
    let mut taken: BTreeSet<String> = adapted
        .iter()
        .map(|tool| tool.registry_name.clone())
        .chain(reserved.iter().cloned())
        .collect();
    let mut utilities: Vec<(super::schema::AdaptedTool, UtilityKind)> = Vec::new();
    for row in &utility_rows {
        let Some(handler_key) = row.get("handler_key").and_then(Value::as_str) else {
            continue;
        };
        let Some(kind) = UtilityKind::from_tool_name(handler_key) else {
            continue;
        };
        if !utility_allowed(config, kind) {
            continue;
        }
        let adapted_utility = adapt_utility_tool(server_name, kind);
        if taken.insert(adapted_utility.registry_name.clone()) {
            utilities.push((adapted_utility, kind));
        }
    }
    if adapted.is_empty() && utilities.is_empty() {
        return None;
    }
    let server = Arc::new(LazyMcpServer::new(
        server_name.to_owned(),
        config.clone(),
        options,
    ));
    let trust = config.trust;
    let mut tools = Vec::with_capacity(adapted.len() + utilities.len());
    for tool in adapted {
        tools.push(McpTool::lazy(tool, None, Arc::clone(&server), trust));
    }
    for (tool, kind) in utilities {
        tools.push(McpTool::lazy(tool, Some(kind), Arc::clone(&server), trust));
    }
    Some(LazyTools { server, tools })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::cache::write_cache_entry;
    use serde_json::json;

    fn cached_config(home: &std::path::Path) -> ServerConfig {
        let mut config = ServerConfig::for_command("true");
        config.lazy = true;
        config.hermes_home = Some(home.to_path_buf());
        config
    }

    #[test]
    fn cached_manifest_builds_filtered_native_and_utility_tools() {
        let home = tempfile::tempdir().unwrap();
        let config = cached_config(home.path());
        let fingerprint = config_fingerprint(&config);
        write_cache_entry(
            "lazy",
            &fingerprint,
            &[
                json!({
                    "name": "echo",
                    "description": "Echo",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true}
                }),
                json!({
                    "name": "write",
                    "description": "Write",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": false}
                }),
            ],
            &[
                json!({"schema": {"name": "mcp__lazy__list_resources"}, "handler_key": "list_resources"}),
                json!({"schema": {"name": "mcp__lazy__read_resource"}, "handler_key": "read_resource"}),
                json!({"schema": {"name": "mcp__lazy__bogus"}, "handler_key": "bogus"}),
            ],
            None,
            None,
            Some(home.path()),
        )
        .unwrap();
        let reserved = BTreeSet::from(["mcp__lazy__write".to_owned()]);
        let lazy = lazy_tools_from_cache("lazy", &config, ClientOptions::default(), &reserved)
            .expect("cached lazy tools");
        let names: Vec<&str> = lazy.tools.iter().map(McpTool::name).collect();
        // Reserved collision drops `write`; unknown utility handler is ignored.
        assert_eq!(
            names,
            vec![
                "mcp__lazy__echo",
                "mcp__lazy__list_resources",
                "mcp__lazy__read_resource"
            ]
        );
        assert!(lazy.tools[1].is_utility());
        assert!(lazy.tools[0].client().is_none());

        // Fingerprint mismatch -> eager fallback.
        let mut other = config.clone();
        other.args.push("--changed".to_owned());
        assert!(
            lazy_tools_from_cache("lazy", &other, ClientOptions::default(), &reserved).is_none()
        );

        // Disabled resources family drops its cached utilities.
        let mut no_resources = config.clone();
        no_resources.resources_enabled = false;
        let fingerprint = config_fingerprint(&no_resources);
        write_cache_entry(
            "lazy-nr",
            &fingerprint,
            &[json!({
                "name": "echo", "description": "Echo",
                "inputSchema": {"type": "object"}
            })],
            &[json!({"schema": {"name": "mcp__lazy_nr__list_resources"}, "handler_key": "list_resources"})],
            None,
            None,
            Some(home.path()),
        )
        .unwrap();
        let lazy = lazy_tools_from_cache(
            "lazy-nr",
            &no_resources,
            ClientOptions::default(),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(lazy.tools.len(), 1);
        assert!(!lazy.tools[0].is_utility());
    }

    #[test]
    fn lazy_flag_defaults_off_and_parses_truthy() {
        let parsed = crate::mcp::parse_servers_with(
            "mcp_servers:\n  lazy_on: {command: x, lazy: true}\n  lazy_off: {command: x}\n",
            &|_| None,
            None,
        );
        assert!(parsed["lazy_on"].lazy);
        assert!(!parsed["lazy_off"].lazy);
    }
}
