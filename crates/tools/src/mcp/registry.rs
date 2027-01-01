//! Registration/adaptation seam for MCP tools: one connected server becomes a set of
//! provider-safe [`McpTool`]s and a [`McpToolSet`] dispatches registry names back to raw server
//! names. The dispatcher attaches these through `Tools::with_mcp_tools` / `with_mcp_toolset`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;

use super::cache::{utility_rows_for_config, write_server_cache};
use super::client::{
    ClientOptions, InitializeResult, ListedTool, McpClient, McpError, UtilityKind,
};
use super::config::{ServerConfig, TrustTier};
use super::content::tool_error_json;
use super::interactive_session::SessionInteractiveContext;
use super::lazy::LazyMcpServer;
use super::schema::{AdaptedTool, adapt_server_tools, adapt_utility_tool};
use tokio_util::sync::CancellationToken;

/// Names owned by built-in tools (and aliases) that MCP tools may not shadow.
pub fn builtin_tool_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for entry in crate::registry::ALL {
        names.insert(entry.name.to_owned());
        for alias in entry.aliases {
            names.insert((*alias).to_owned());
        }
    }
    names
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpToolInvocation {
    Native,
    Utility(UtilityKind),
}

#[derive(Clone)]
enum ToolClient {
    Live(Arc<McpClient>),
    Lazy(Arc<LazyMcpServer>),
}

/// Identity check for a tool whose live connection belongs to another profile. The owner's
/// slot publishes its resolved identity digest in a shared cell; an adopter captures the digest
/// it was admitted under. A reconnect with other inputs changes/clears the cell, so a call that
/// selected the shared connection before the change is refused instead of running on the
/// owner's new credentials.
#[derive(Clone)]
pub struct AdoptionGuard {
    server_name: String,
    admitted_identity: String,
    identity_cell: Arc<Mutex<Option<String>>>,
}

impl AdoptionGuard {
    pub fn new(
        server_name: impl Into<String>,
        admitted_identity: impl Into<String>,
        identity_cell: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            admitted_identity: admitted_identity.into(),
            identity_cell,
        }
    }

    /// Current identity published by the owner slot (`None` while reconnecting/closed).
    pub fn current_identity(&self) -> Option<String> {
        self.identity_cell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `Ok(())` only while the owner still carries the admitted identity digest.
    pub fn verify(&self) -> Result<(), String> {
        if self.current_identity().as_deref() == Some(self.admitted_identity.as_str()) {
            Ok(())
        } else {
            Err(format!(
                "MCP server '{}': the connection this profile shared with another profile reconnected with different credentials, so the call was NOT run. This profile connects its own on the next MCP refresh.",
                self.server_name
            ))
        }
    }
}

#[derive(Clone)]
pub struct McpTool {
    adapted: AdaptedTool,
    client: ToolClient,
    requires_approval: bool,
    invocation: McpToolInvocation,
    call_context: Option<Arc<SessionInteractiveContext>>,
    adoption: Option<AdoptionGuard>,
}

impl McpTool {
    fn build(
        adapted: AdaptedTool,
        client: ToolClient,
        invocation: McpToolInvocation,
        trust: TrustTier,
    ) -> Self {
        let requires_approval = trust == TrustTier::Untrusted && !adapted.read_only_hint;
        Self {
            adapted,
            client,
            requires_approval,
            invocation,
            call_context: None,
            adoption: None,
        }
    }

    pub fn new(adapted: AdaptedTool, client: Arc<McpClient>, trust: TrustTier) -> Self {
        Self::build(
            adapted,
            ToolClient::Live(client),
            McpToolInvocation::Native,
            trust,
        )
    }

    pub fn utility(
        adapted: AdaptedTool,
        kind: UtilityKind,
        client: Arc<McpClient>,
        trust: TrustTier,
    ) -> Self {
        Self::build(
            adapted,
            ToolClient::Live(client),
            McpToolInvocation::Utility(kind),
            trust,
        )
    }

    /// Build a tool backed by a schema-cache lazy server; the first call connects on demand.
    /// Pass `Some(kind)` for a generated resource/prompt/event utility.
    pub fn lazy(
        adapted: AdaptedTool,
        kind: Option<UtilityKind>,
        server: Arc<LazyMcpServer>,
        trust: TrustTier,
    ) -> Self {
        Self::build(
            adapted,
            ToolClient::Lazy(server),
            kind.map_or(McpToolInvocation::Native, McpToolInvocation::Utility),
            trust,
        )
    }

    pub fn is_utility(&self) -> bool {
        matches!(self.invocation, McpToolInvocation::Utility(_))
    }

    pub fn name(&self) -> &str {
        &self.adapted.registry_name
    }

    pub fn server_name(&self) -> &str {
        &self.adapted.server_name
    }

    pub fn raw_name(&self) -> &str {
        &self.adapted.raw_name
    }

    pub fn adapted(&self) -> &AdaptedTool {
        &self.adapted
    }

    pub fn read_only_hint(&self) -> bool {
        self.adapted.read_only_hint
    }

    /// Untrusted write-capable tools need approval; read-only hints and `trust: full` do not.
    pub fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    /// The live client for a connected tool, or the client of a lazy tool once its first call
    /// has connected. `None` before a lazy server's first use.
    pub fn client(&self) -> Option<Arc<McpClient>> {
        match &self.client {
            ToolClient::Live(client) => Some(Arc::clone(client)),
            ToolClient::Lazy(server) => server.live_client(),
        }
    }

    /// The lazy server backing this tool, if it was registered from the schema cache.
    pub fn lazy_server(&self) -> Option<&Arc<LazyMcpServer>> {
        match &self.client {
            ToolClient::Live(_) => None,
            ToolClient::Lazy(server) => Some(server),
        }
    }

    /// Upstream registry schema shape (`{name, description, parameters}`).
    pub fn schema(&self) -> Value {
        self.adapted.schema()
    }

    /// Full provider definition (`{"type": "function", "function": {…}}`).
    pub fn definition(&self) -> Value {
        self.adapted.definition()
    }

    /// Bind the active turn/session interactive context used by server-initiated requests.
    pub fn with_call_context(mut self, context: Arc<SessionInteractiveContext>) -> Self {
        self.call_context = Some(context);
        self
    }

    pub fn call_context(&self) -> Option<&Arc<SessionInteractiveContext>> {
        self.call_context.as_ref()
    }

    /// Attach the cross-profile identity check for a tool backed by another profile's live
    /// connection (no-op for a profile's own connection).
    pub fn with_adoption_guard(mut self, guard: AdoptionGuard) -> Self {
        self.adoption = Some(guard);
        self
    }

    pub fn adoption_guard(&self) -> Option<&AdoptionGuard> {
        self.adoption.as_ref()
    }

    /// Call the raw MCP tool, returning the model-facing JSON string (errors become bounded
    /// `{"error": ...}` payloads, matching upstream's handler contract).
    pub async fn call_for_model(&self, arguments: &Value) -> String {
        self.call_for_model_with_cancel(arguments, None).await
    }

    /// Call the raw MCP tool with the turn cancellation token: binds the call context for
    /// server-initiated sampling/elicitation/progress, requests a progress token when the
    /// context has a progress hook, and forwards cancellation to the client.
    ///
    /// The call runs in its own task so cancelling the outer turn future (the runtime's
    /// `select!` drops `invoke`) still delivers `notifications/cancelled` to the server and
    /// keeps the call context bound until the request is settled.
    pub async fn call_for_model_with_cancel(
        &self,
        arguments: &Value,
        cancel: Option<CancellationToken>,
    ) -> String {
        let task_cancel = cancel
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        let _cancel_on_drop = CancelTaskOnDrop(task_cancel.clone());
        let task = self.clone();
        let arguments = arguments.clone();
        match tokio::spawn(async move {
            task.call_for_model_owned(arguments, Some(task_cancel))
                .await
        })
        .await
        {
            Ok(result) => result,
            Err(_) => tool_error_json("MCP call interrupted: request task failed"),
        }
    }

    async fn call_for_model_owned(
        self,
        arguments: Value,
        cancel: Option<CancellationToken>,
    ) -> String {
        let cancelled_early = cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
        if cancelled_early {
            return tool_error_json("MCP call interrupted: user cancelled the turn");
        }
        if let Some(guard) = &self.adoption
            && let Err(error) = guard.verify()
        {
            return tool_error_json(&error);
        }
        let client = match &self.client {
            ToolClient::Live(client) => Arc::clone(client),
            ToolClient::Lazy(server) => match server.client().await {
                Ok(client) => client,
                Err(error) => return tool_error_json(&error.model_message()),
            },
        };
        let _context_guard = self
            .call_context
            .as_ref()
            .and_then(|context| client.activate_call_context(Arc::clone(context)));
        let _cancel_restore = CancelRestore {
            context: self.call_context.clone(),
            previous: self.call_context.as_ref().map(|context| {
                let previous = context.cancel();
                context.set_cancel(cancel.clone());
                previous
            }),
        };
        // Re-check at dispatch time: an owner reconnect that landed while the call context was
        // being prepared must not serve this profile's call on the new credentials.
        if let Some(guard) = &self.adoption
            && let Err(error) = guard.verify()
        {
            return tool_error_json(&error);
        }
        match self.invocation {
            McpToolInvocation::Native => {
                let progress = self
                    .call_context
                    .as_ref()
                    .filter(|context| context.progress().is_some())
                    .map(|_| client.fresh_progress_token());
                let outcome = match progress {
                    Some(token) => {
                        client
                            .call_tool_with_progress_and_cancel(
                                &self.adapted.raw_name,
                                arguments,
                                token,
                                cancel.as_ref(),
                            )
                            .await
                    }
                    None => {
                        client
                            .call_tool_with_cancel(
                                &self.adapted.raw_name,
                                arguments,
                                cancel.as_ref(),
                            )
                            .await
                    }
                };
                match outcome {
                    Ok(result) => result.render_for_model_with_cache(
                        &self.adapted.server_name,
                        client.blob_cache(),
                    ),
                    Err(McpError::Cancelled(_)) => {
                        tool_error_json("MCP call interrupted: user cancelled the turn")
                    }
                    Err(error) => tool_error_json(&error.model_message()),
                }
            }
            McpToolInvocation::Utility(kind) => {
                client
                    .call_utility_rendered(&self.adapted.server_name, kind, arguments)
                    .await
            }
        }
    }
}

struct CancelTaskOnDrop(CancellationToken);

impl Drop for CancelTaskOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct CancelRestore {
    context: Option<Arc<SessionInteractiveContext>>,
    previous: Option<Option<CancellationToken>>,
}

impl Drop for CancelRestore {
    fn drop(&mut self) {
        if let (Some(context), Some(previous)) = (self.context.as_ref(), self.previous.take()) {
            context.set_cancel(previous);
        }
    }
}

/// Build the adapted native + generated utility tools for one server's `tools/list` snapshot.
/// Deterministic so a `notifications/tools/list_changed` refresh keeps existing registry names
/// stable and only adds/removes/updates definitions.
pub fn connection_tools(
    name: &str,
    config: &ServerConfig,
    initialize: &InitializeResult,
    listed: &[ListedTool],
    reserved: &BTreeSet<String>,
) -> (Vec<AdaptedTool>, BTreeMap<String, UtilityKind>) {
    let mut tools = adapt_server_tools(name, listed, &config.tool_filter, reserved);
    let mut taken: BTreeSet<String> = tools
        .iter()
        .map(|tool| tool.registry_name.clone())
        .chain(reserved.iter().cloned())
        .collect();
    let mut utility_kinds: BTreeMap<String, UtilityKind> = BTreeMap::new();
    let mut add_utility = |kind: UtilityKind| {
        let adapted = adapt_utility_tool(name, kind);
        if taken.insert(adapted.registry_name.clone()) {
            utility_kinds.insert(adapted.registry_name.clone(), kind);
            tools.push(adapted);
        }
    };
    if config.resources_enabled && initialize.advertises_resources() {
        add_utility(UtilityKind::ListResources);
        add_utility(UtilityKind::ReadResource);
        if config.resource_subscriptions && initialize.advertises_resource_subscribe() {
            add_utility(UtilityKind::SubscribeResource);
            add_utility(UtilityKind::UnsubscribeResource);
        }
    }
    if config.prompts_enabled && initialize.advertises_prompts() {
        add_utility(UtilityKind::ListPrompts);
        add_utility(UtilityKind::GetPrompt);
    }
    if config.events_enabled {
        add_utility(UtilityKind::ListEventTypes);
        add_utility(UtilityKind::SubscribeEvent);
        add_utility(UtilityKind::UnsubscribeEvent);
    }
    (tools, utility_kinds)
}

/// Best-effort schema cache write-through for one connection/refresh snapshot.
pub fn write_connection_cache(
    name: &str,
    config: &ServerConfig,
    initialize: &InitializeResult,
    listed: &[ListedTool],
    client: &McpClient,
) {
    let list_meta = client.last_tools_list_meta();
    let utility_rows = utility_rows_for_config(name, config, initialize.capabilities.as_ref());
    let _ = write_server_cache(
        name,
        config,
        listed,
        &utility_rows,
        list_meta.ttl_ms,
        list_meta.cache_scope.as_deref(),
    );
}

/// Turn adapted tools into callable [`McpTool`] handles bound to `client`.
pub fn mcp_tools_for(
    client: &Arc<McpClient>,
    config: &ServerConfig,
    tools: Vec<AdaptedTool>,
    utility_kinds: &BTreeMap<String, UtilityKind>,
) -> Vec<McpTool> {
    let trust = config.trust;
    tools
        .into_iter()
        .map(|adapted| {
            if let Some(kind) = utility_kinds.get(&adapted.registry_name).copied() {
                McpTool::utility(adapted, kind, Arc::clone(client), trust)
            } else {
                McpTool::new(adapted, Arc::clone(client), trust)
            }
        })
        .collect()
}

pub struct McpServerConnection {
    pub name: String,
    pub config: ServerConfig,
    client: Arc<McpClient>,
    initialize: InitializeResult,
    listed: Vec<ListedTool>,
    tools: Vec<AdaptedTool>,
    utility_kinds: BTreeMap<String, UtilityKind>,
}

impl McpServerConnection {
    /// Connect, initialize and discover one server, reserving built-in tool names.
    pub async fn connect(name: &str, config: &ServerConfig) -> Result<Self, McpError> {
        let reserved = builtin_tool_names();
        Self::connect_with_reserved(name, config, &reserved).await
    }

    pub async fn connect_with_options(
        name: &str,
        config: &ServerConfig,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let reserved = builtin_tool_names();
        Self::connect_with_reserved_and_options(name, config, &reserved, options).await
    }

    pub async fn connect_with_reserved(
        name: &str,
        config: &ServerConfig,
        reserved: &BTreeSet<String>,
    ) -> Result<Self, McpError> {
        Self::connect_with_reserved_and_options(name, config, reserved, ClientOptions::default())
            .await
    }

    pub async fn connect_with_reserved_and_options(
        name: &str,
        config: &ServerConfig,
        reserved: &BTreeSet<String>,
        options: ClientOptions,
    ) -> Result<Self, McpError> {
        let client = Arc::new(McpClient::connect_with_options(name, config, options).await?);
        let listed = client.list_tools().await?;
        let initialize = client
            .initialize_result()
            .cloned()
            .ok_or_else(|| McpError::Config("MCP server did not initialize".to_owned()))?;
        let (tools, utility_kinds) = connection_tools(name, config, &initialize, &listed, reserved);
        write_connection_cache(name, config, &initialize, &listed, &client);
        Ok(Self {
            name: name.to_owned(),
            config: config.clone(),
            client,
            initialize,
            listed,
            tools,
            utility_kinds,
        })
    }

    pub fn client(&self) -> Arc<McpClient> {
        Arc::clone(&self.client)
    }

    pub fn initialize_result(&self) -> &InitializeResult {
        &self.initialize
    }

    pub fn listed_tools(&self) -> &[ListedTool] {
        &self.listed
    }

    pub fn tools(&self) -> &[AdaptedTool] {
        &self.tools
    }

    pub fn schemas(&self) -> Vec<Value> {
        self.tools.iter().map(AdaptedTool::schema).collect()
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools.iter().map(AdaptedTool::definition).collect()
    }

    /// Re-fetch `tools/list` on the existing connection and swap the adapted definitions.
    /// Existing registry names remain stable; returns the current registered names.
    pub async fn refresh_tools(&mut self) -> Result<Vec<String>, McpError> {
        let listed = self.client.list_tools().await?;
        let reserved = builtin_tool_names();
        let (tools, utility_kinds) = connection_tools(
            &self.name,
            &self.config,
            &self.initialize,
            &listed,
            &reserved,
        );
        self.listed = listed;
        self.tools = tools;
        self.utility_kinds = utility_kinds;
        write_connection_cache(
            &self.name,
            &self.config,
            &self.initialize,
            &self.listed,
            &self.client,
        );
        Ok(self
            .tools
            .iter()
            .map(|tool| tool.registry_name.clone())
            .collect())
    }

    pub fn into_tools(self) -> Vec<McpTool> {
        mcp_tools_for(&self.client, &self.config, self.tools, &self.utility_kinds)
    }

    pub async fn call(&self, registry_name: &str, arguments: &Value) -> Option<String> {
        let adapted = self
            .tools
            .iter()
            .find(|tool| tool.registry_name == registry_name)?;
        Some(
            self.client
                .call_tool_rendered(&adapted.server_name, &adapted.raw_name, arguments.clone())
                .await,
        )
    }
}

/// Collection of adapted MCP tools across servers, registered in order with cross-server
/// collision protection (the first owner keeps a name; later colliding tools are skipped).
#[derive(Default)]
pub struct McpToolSet {
    tools: Vec<McpTool>,
}

impl McpToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name() == name)
    }

    pub fn tool(&self, name: &str) -> Option<&McpTool> {
        self.tools.iter().find(|tool| tool.name() == name)
    }

    pub fn tools(&self) -> impl Iterator<Item = &McpTool> {
        self.tools.iter()
    }

    pub fn into_tools(self) -> Vec<McpTool> {
        self.tools
    }

    pub fn schemas(&self) -> Vec<Value> {
        self.tools.iter().map(McpTool::schema).collect()
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools.iter().map(McpTool::definition).collect()
    }

    /// Register already-adapted tools, skipping names already present. Returns registered names.
    pub fn register_tools(&mut self, tools: impl IntoIterator<Item = McpTool>) -> Vec<String> {
        let mut registered = Vec::new();
        for tool in tools {
            if self.contains(tool.name()) {
                continue;
            }
            registered.push(tool.name().to_owned());
            self.tools.push(tool);
        }
        registered
    }

    pub fn add_connection(&mut self, connection: McpServerConnection) -> Vec<String> {
        self.register_tools(connection.into_tools())
    }

    /// Remove every tool belonging to `server_name` (used by dynamic list_changed refresh).
    pub fn remove_server(&mut self, server_name: &str) -> Vec<String> {
        let mut removed = Vec::new();
        self.tools.retain(|tool| {
            if tool.server_name() == server_name {
                removed.push(tool.name().to_owned());
                false
            } else {
                true
            }
        });
        removed
    }

    /// Replace one server's tools atomically after a dynamic refresh or reconnect, preserving
    /// other servers' registrations and collision ownership.
    pub fn replace_connection(&mut self, connection: McpServerConnection) -> Vec<String> {
        self.remove_server(&connection.name);
        self.add_connection(connection)
    }

    /// Connect a server and register its filtered tools, skipping built-in and cross-server
    /// collisions. Disabled or HTTP servers fail before spawn.
    pub async fn connect(
        &mut self,
        name: &str,
        config: &ServerConfig,
    ) -> Result<Vec<String>, McpError> {
        let mut reserved = builtin_tool_names();
        reserved.extend(self.tools.iter().map(|tool| tool.name().to_owned()));
        let connection =
            McpServerConnection::connect_with_reserved(name, config, &reserved).await?;
        Ok(self.add_connection(connection))
    }

    /// Call one registered tool; `None` for an unregistered name.
    pub async fn call(&self, registry_name: &str, arguments: &Value) -> Option<String> {
        let tool = self.tool(registry_name)?;
        Some(tool.call_for_model(arguments).await)
    }

    /// Call one registered tool; an unregistered name returns a bounded tool-error payload
    /// (`{"error": "MCP tool '…' is not registered"}`).
    pub async fn call_or_error(&self, registry_name: &str, arguments: &Value) -> String {
        match self.tool(registry_name) {
            Some(tool) => tool.call_for_model(arguments).await,
            None => tool_error_json(&format!("MCP tool '{registry_name}' is not registered")),
        }
    }
}
