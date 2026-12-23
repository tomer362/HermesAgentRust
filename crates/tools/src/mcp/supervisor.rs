//! Bounded multi-server MCP supervisor: parallel connect with a concurrency cap, per-server
//! reconnect policy, dynamic `list_changed` refresh of tools/resources/prompts, and schema-cache
//! write-through.
//!
//! Upstream's `MCPServerTask` runs one long-lived task per server with keepalive/idle/park
//! state. This port keeps the lifecycle bounded and observable: servers are connected with the
//! existing retry policy, notifications are watched through the client's broadcast channel, and
//! callers can reconnect or shut down explicitly. Long-lived background parking/keepalive
//! loops remain a documented gap.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::cache::{utility_rows_for_config, write_server_cache};
use super::client::{ClientOptions, ListedPrompt, ListedResource, ListedTool, McpClient, McpError};
use super::config::ServerConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorState {
    Connected,
    Failed,
}

#[derive(Clone, Debug)]
pub struct SupervisedServerSnapshot {
    pub name: String,
    pub state: SupervisorState,
    pub generation: u64,
    pub tools: Vec<ListedTool>,
    pub resources: Vec<ListedResource>,
    pub prompts: Vec<ListedPrompt>,
    pub error: Option<String>,
    pub reconnect_attempts: u32,
}

struct SupervisedInner {
    state: SupervisorState,
    generation: u64,
    client: Option<Arc<McpClient>>,
    tools: Vec<ListedTool>,
    resources: Vec<ListedResource>,
    prompts: Vec<ListedPrompt>,
    error: Option<String>,
    reconnect_attempts: u32,
}

/// One supervised server: connection, current discovery snapshot and notification watcher.
pub struct SupervisedServer {
    name: String,
    config: ServerConfig,
    options: ClientOptions,
    inner: Arc<RwLock<SupervisedInner>>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for SupervisedServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SupervisedServer")
            .field("name", &self.name)
            .field("state", &self.state())
            .finish()
    }
}

async fn discover_client(
    client: &McpClient,
) -> (Vec<ListedTool>, Vec<ListedResource>, Vec<ListedPrompt>) {
    let tools = client.list_tools().await.unwrap_or_default();
    let initialized = client.initialize_result();
    let resources = if initialized.is_some_and(|result| result.advertises_resources()) {
        client.list_resources().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let prompts = if initialized.is_some_and(|result| result.advertises_prompts()) {
        client.list_prompts().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    (tools, resources, prompts)
}

fn write_cache_for(name: &str, config: &ServerConfig, client: &McpClient, tools: &[ListedTool]) {
    let _ = write_server_cache(
        name,
        config,
        tools,
        &utility_rows_for_config(
            name,
            config,
            client
                .initialize_result()
                .and_then(|result| result.capabilities.as_ref()),
        ),
        client.last_tools_list_meta().ttl_ms,
        client.last_tools_list_meta().cache_scope.as_deref(),
    );
}

impl SupervisedServer {
    fn start_watcher(&self) {
        let Some(client) = self.client() else {
            return;
        };
        let mut receiver = client.subscribe_notifications();
        let inner = Arc::clone(&self.inner);
        let name = self.name.clone();
        let config = self.config.clone();
        let handle = tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(notification) => match notification.method.as_str() {
                        "notifications/tools/list_changed" => {
                            let client = inner
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .client
                                .clone();
                            if let Some(client) = client
                                && client
                                    .initialize_result()
                                    .is_none_or(|result| result.advertises_tools())
                            {
                                match client.list_tools().await {
                                    Ok(tools) => {
                                        {
                                            let mut state = inner
                                                .write()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            state.tools = tools.clone();
                                            state.generation += 1;
                                            state.error = None;
                                        }
                                        write_cache_for(&name, &config, &client, &tools);
                                    }
                                    Err(error) => {
                                        let mut state = inner
                                            .write()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        state.error = Some(error.to_string());
                                    }
                                }
                            }
                        }
                        "notifications/resources/list_changed" => {
                            let client = inner
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .client
                                .clone();
                            if let Some(client) = client
                                && client
                                    .initialize_result()
                                    .is_none_or(|result| result.advertises_resources())
                                && let Ok(resources) = client.list_resources().await
                            {
                                let mut state = inner
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                state.resources = resources;
                                state.generation += 1;
                            }
                        }
                        "notifications/prompts/list_changed" => {
                            let client = inner
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .client
                                .clone();
                            if let Some(client) = client
                                && client
                                    .initialize_result()
                                    .is_none_or(|result| result.advertises_prompts())
                                && let Ok(prompts) = client.list_prompts().await
                            {
                                let mut state = inner
                                    .write()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                state.prompts = prompts;
                                state.generation += 1;
                            }
                        }
                        _ => {}
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        if let Some(old) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(handle)
        {
            old.abort();
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    fn client(&self) -> Option<Arc<McpClient>> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .client
            .clone()
    }

    pub fn state(&self) -> SupervisorState {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .state
    }

    pub fn is_connected(&self) -> bool {
        self.state() == SupervisorState::Connected && self.client().is_some()
    }

    pub fn generation(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    pub fn snapshot(&self) -> SupervisedServerSnapshot {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SupervisedServerSnapshot {
            name: self.name.clone(),
            state: inner.state,
            generation: inner.generation,
            tools: inner.tools.clone(),
            resources: inner.resources.clone(),
            prompts: inner.prompts.clone(),
            error: inner.error.clone(),
            reconnect_attempts: inner.reconnect_attempts,
        }
    }

    pub fn tools(&self) -> Vec<ListedTool> {
        self.snapshot().tools
    }

    pub fn resources(&self) -> Vec<ListedResource> {
        self.snapshot().resources
    }

    pub fn prompts(&self) -> Vec<ListedPrompt> {
        self.snapshot().prompts
    }

    pub async fn refresh_tools(&self) {
        let Some(client) = self.client() else {
            return;
        };
        if !client
            .initialize_result()
            .is_none_or(|result| result.advertises_tools())
        {
            return;
        }
        match client.list_tools().await {
            Ok(tools) => {
                {
                    let mut inner = self
                        .inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.tools = tools.clone();
                    inner.generation += 1;
                    inner.error = None;
                }
                write_cache_for(&self.name, &self.config, &client, &tools);
            }
            Err(error) => {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.error = Some(error.to_string());
            }
        }
    }

    pub async fn refresh_resources(&self) {
        let Some(client) = self.client() else {
            return;
        };
        if !client
            .initialize_result()
            .is_none_or(|result| result.advertises_resources())
        {
            return;
        }
        if let Ok(resources) = client.list_resources().await {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.resources = resources;
            inner.generation += 1;
        }
    }

    pub async fn refresh_prompts(&self) {
        let Some(client) = self.client() else {
            return;
        };
        if !client
            .initialize_result()
            .is_none_or(|result| result.advertises_prompts())
        {
            return;
        }
        if let Ok(prompts) = client.list_prompts().await {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.prompts = prompts;
            inner.generation += 1;
        }
    }

    /// Reconnect with the configured initial/reconnect retry policy and refresh discovery.
    pub async fn reconnect(&self) -> Result<(), McpError> {
        if let Some(old) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            old.abort();
        }
        let old_client = {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.reconnect_attempts += 1;
            inner.client.take()
        };
        if let Some(old_client) = old_client
            && let Ok(mut client) = Arc::try_unwrap(old_client)
        {
            client.shutdown().await;
        }
        let attempt = async {
            let client = McpClient::connect_with_retry_and_options(
                self.name.clone(),
                &self.config,
                self.options.clone(),
            )
            .await?;
            let (tools, resources, prompts) = discover_client(&client).await;
            let client = Arc::new(client);
            {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.client = Some(client.clone());
                inner.tools = tools.clone();
                inner.resources = resources;
                inner.prompts = prompts;
                inner.generation += 1;
                inner.state = SupervisorState::Connected;
                inner.error = None;
            }
            write_cache_for(&self.name, &self.config, &client, &tools);
            Ok::<(), McpError>(())
        }
        .await;
        match attempt {
            Ok(()) => {
                self.start_watcher();
                Ok(())
            }
            Err(error) => {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.state = SupervisorState::Failed;
                inner.client = None;
                inner.error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Call one tool, reconnecting once if the transport is closed or fails transiently.
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value, McpError> {
        let mut client = self.client().ok_or_else(|| {
            McpError::Closed(format!("MCP server '{}' is not connected", self.name))
        })?;
        if client.is_closed() {
            self.reconnect().await?;
            client = self.client().ok_or_else(|| {
                McpError::Closed(format!("MCP server '{}' is not connected", self.name))
            })?;
        }
        match client.call_tool(tool_name, arguments.clone()).await {
            Ok(result) => Ok(serde_json::from_str(&result.render_for_model(&self.name))
                .unwrap_or_else(|_| Value::String(result.render_for_model(&self.name)))),
            Err(error) if !error.is_permanent() => {
                self.reconnect().await?;
                let client = self.client().ok_or_else(|| {
                    McpError::Closed(format!("MCP server '{}' is not connected", self.name))
                })?;
                let result = client.call_tool(tool_name, arguments).await?;
                Ok(serde_json::from_str(&result.render_for_model(&self.name))
                    .unwrap_or_else(|_| Value::String(result.render_for_model(&self.name))))
            }
            Err(error) => Err(error),
        }
    }

    /// Raw MCP tool call result (unrendered, for embedders/tests).
    pub async fn call_tool_raw(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<super::content::CallToolResult, McpError> {
        let mut client = self.client().ok_or_else(|| {
            McpError::Closed(format!("MCP server '{}' is not connected", self.name))
        })?;
        if client.is_closed() {
            self.reconnect().await?;
            client = self.client().ok_or_else(|| {
                McpError::Closed(format!("MCP server '{}' is not connected", self.name))
            })?;
        }
        client.call_tool(tool_name, arguments).await
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        let client = {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.client.take()
        };
        if let Some(client) = client
            && let Ok(client) = Arc::try_unwrap(client)
        {
            let mut client = client;
            client.shutdown().await;
        }
    }
}

/// Construct a supervised server from an already connected client (tests/embedders).
pub async fn supervised_from_client(
    name: &str,
    config: &ServerConfig,
    options: ClientOptions,
    client: McpClient,
) -> Arc<SupervisedServer> {
    let (tools, resources, prompts) = discover_client(&client).await;
    let server = Arc::new(SupervisedServer {
        name: name.to_owned(),
        config: config.clone(),
        options,
        inner: Arc::new(RwLock::new(SupervisedInner {
            state: SupervisorState::Connected,
            generation: 1,
            client: Some(Arc::new(client)),
            tools: tools.clone(),
            resources,
            prompts,
            error: None,
            reconnect_attempts: 0,
        })),
        watcher: Mutex::new(None),
    });
    if let Some(client) = server.client() {
        write_cache_for(&server.name, &server.config, &client, &tools);
    }
    server.start_watcher();
    server
}

impl SupervisedServer {
    async fn connect_named(
        name: String,
        config: ServerConfig,
        options: ClientOptions,
    ) -> Result<Arc<Self>, McpError> {
        let client =
            McpClient::connect_with_retry_and_options(name.clone(), &config, options.clone())
                .await?;
        Ok(supervised_from_client(&name, &config, options, client).await)
    }
}

struct SupervisorInner {
    servers: Mutex<BTreeMap<String, Arc<SupervisedServer>>>,
    configs: Mutex<BTreeMap<String, ServerConfig>>,
    options: Mutex<ClientOptions>,
}

/// Multi-server supervisor with bounded connect concurrency.
#[derive(Clone)]
pub struct McpSupervisor {
    inner: Arc<SupervisorInner>,
}

impl Default for McpSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl McpSupervisor {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SupervisorInner {
                servers: Mutex::new(BTreeMap::new()),
                configs: Mutex::new(BTreeMap::new()),
                options: Mutex::new(ClientOptions::default()),
            }),
        }
    }

    /// Set default client options (sampling/elicitation handlers) used by subsequent connects.
    pub fn set_options(&self, options: ClientOptions) {
        *self
            .inner
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = options;
    }

    pub fn add_server(&self, name: impl Into<String>, config: ServerConfig) {
        self.inner
            .configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.into(), config);
    }

    pub fn server(&self, name: &str) -> Option<Arc<SupervisedServer>> {
        self.inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    pub fn names(&self) -> Vec<String> {
        self.inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Connect one configured server and replace any existing connection of the same name.
    pub async fn connect(&self, name: &str) -> Result<Arc<SupervisedServer>, String> {
        let config = self
            .inner
            .configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
            .ok_or_else(|| format!("MCP server '{name}' is not registered"))?;
        let options = self
            .inner
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(old) = self.server(name) {
            old.shutdown().await;
        }
        let server = SupervisedServer::connect_named(name.to_owned(), config, options)
            .await
            .map_err(|error| error.to_string())?;
        self.inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_owned(), Arc::clone(&server));
        Ok(server)
    }

    /// Connect all registered servers with at most `max_concurrent` in flight. Results are
    /// returned in server-name order; one failure never aborts the others.
    pub async fn connect_all(&self, max_concurrent: usize) -> Vec<(String, Result<(), String>)> {
        let entries: Vec<(String, ServerConfig)> = self
            .inner
            .configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        let options = self
            .inner
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let semaphore = Arc::new(Semaphore::new(max_concurrent.max(1)));
        let mut handles = Vec::new();
        for (name, config) in entries {
            let semaphore = Arc::clone(&semaphore);
            let inner = Arc::clone(&self.inner);
            let options = options.clone();
            handles.push(tokio::spawn(async move {
                let _permit = semaphore.acquire().await;
                let result =
                    match SupervisedServer::connect_named(name.clone(), config, options).await {
                        Ok(server) => {
                            let old = inner
                                .servers
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(name.clone(), server);
                            if let Some(old) = old {
                                old.shutdown().await;
                            }
                            Ok(())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                (name, result)
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            match handle.await {
                Ok(entry) => results.push(entry),
                Err(error) => results.push((
                    "<join-error>".to_owned(),
                    Err(format!("supervisor connect task failed: {error}")),
                )),
            }
        }
        results.sort_by(|left, right| left.0.cmp(&right.0));
        results
    }

    pub async fn reconnect(&self, name: &str) -> Result<(), String> {
        let server = self
            .server(name)
            .ok_or_else(|| format!("MCP server '{name}' is not connected"))?;
        server.reconnect().await.map_err(|error| error.to_string())
    }

    pub async fn call_tool(
        &self,
        name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        let server = self
            .server(name)
            .ok_or_else(|| format!("MCP server '{name}' is not connected"))?;
        server
            .call_tool(tool_name, arguments)
            .await
            .map_err(|error| error.to_string())
    }

    /// Wait until `predicate` observes the server snapshot, bounded by `timeout` (test/helper).
    pub async fn wait_for(
        &self,
        name: &str,
        timeout: Duration,
        predicate: impl Fn(&SupervisedServerSnapshot) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(server) = self.server(name)
                && predicate(&server.snapshot())
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn shutdown_all(&self) {
        let servers: Vec<Arc<SupervisedServer>> = {
            let mut guard = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let taken = std::mem::take(&mut *guard);
            taken.into_values().collect()
        };
        for server in servers {
            server.shutdown().await;
        }
    }
}
