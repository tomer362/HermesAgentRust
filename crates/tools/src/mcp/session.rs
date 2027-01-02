//! MCP tools for live sessions: which configured servers a session may use, and a
//! process-wide set of connections that turns of the same profile share.
//!
//! Selection mirrors upstream `tools/toolsets.py` `_merge_mcp_servers`; the bounded wait and
//! failure isolation mirror `hermes_cli/mcp_startup.py` and `tools/mcp/discovery.py`.
//!
//! Shared connections are keyed by owning profile: two profiles configuring the same
//! non-OAuth HTTP server with the same resolved connection identity adopt one live connection
//! (upstream `register_connected_into_current_scope` / `_same_server_route`), while differing
//! credentials/headers/certs or OAuth/stdio get separate connections. An adopted call is refused
//! once the owner's identity changes (reconnect/disable), and every profile applies its own
//! tool filter, utility flags and trust gate to the shared connection's discovered tools.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hermes_config::schema::Config;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::client::{ClientOptions, InitializeResult, ListedTool, McpClient};
use super::config::{ServerConfig, try_load_servers};
use super::identity::adoption_identity;
use super::interactive_session::{
    CallContextSlot, ContextProgressHandler, SessionElicitationHandler, SessionInteractiveContext,
    SessionSamplingHandler,
};
use super::lazy::{LazyMcpServer, lazy_tools_from_cache};
use super::oauth::TokenStorage;
use super::registry::{
    AdoptionGuard, McpServerConnection, McpTool, builtin_tool_names, connection_tools,
    mcp_tools_for, write_connection_cache,
};
use super::url_elicitation::SystemBrowserOpener;
use crate::profile_config::read_config;

/// A server that failed to connect is left alone this long, so a broken entry does not delay
/// or respawn on every turn.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
const DEFAULT_FIRST_WAIT: f64 = 15.0;
const DEFAULT_LATER_WAIT: f64 = 1.5;

type IdentityCell = Arc<Mutex<Option<String>>>;

/// Which configured servers a session asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpSelection {
    /// A toolset list from configuration, or `None` when the platform default applies.
    Configured(Option<Vec<String>>),
    /// Exactly these servers (command-line selection).
    Only(Vec<String>),
}

impl McpSelection {
    /// The servers this selection turns on. In a configured list, naming a server makes the list
    /// an allowlist; otherwise every enabled server joins. `no_mcp` and an empty list mean none.
    /// A named server that is disabled stays off without widening the selection.
    pub fn servers(&self, configured: &BTreeMap<String, ServerConfig>) -> Vec<String> {
        let (named, all): (Vec<&str>, bool) = match self {
            Self::Only(names) => (
                names
                    .iter()
                    .filter_map(|name| server_name(name, configured))
                    .collect(),
                false,
            ),
            Self::Configured(None) => (Vec::new(), true),
            Self::Configured(Some(names)) => {
                if names.is_empty() || names.iter().any(|name| name == "no_mcp") {
                    return Vec::new();
                }
                let named: Vec<&str> = names
                    .iter()
                    .filter_map(|name| server_name(name, configured))
                    .collect();
                let all = named.is_empty();
                (named, all)
            }
        };
        configured
            .iter()
            .filter(|(name, config)| config.enabled && (all || named.contains(&name.as_str())))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// Resolve a toolset entry (`<server>` or `mcp-<server>`) to a configured server name.
pub fn server_name<'a>(
    entry: &'a str,
    configured: &BTreeMap<String, ServerConfig>,
) -> Option<&'a str> {
    if configured.contains_key(entry) {
        return Some(entry);
    }
    entry
        .strip_prefix("mcp-")
        .filter(|name| configured.contains_key(*name))
}

/// Tools of the servers that are ready, plus problems that have not been reported before.
#[derive(Default)]
pub struct SessionTools {
    pub tools: Vec<McpTool>,
    pub problems: Vec<String>,
}

/// Cached runtime state for one configured server, used by status RPCs without reconnecting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionServerStatus {
    pub status: String,
    pub tools: usize,
    pub connected: bool,
    pub error: Option<String>,
    pub needs_auth: Option<bool>,
}

fn lock_cell(cell: &IdentityCell) -> MutexGuard<'_, Option<String>> {
    cell.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Per-server status from the process-local shared connection cache; never connects.
pub fn cached_session_statuses(profile: &Path) -> BTreeMap<String, SessionServerStatus> {
    let mut statuses: BTreeMap<String, SessionServerStatus> = BTreeMap::new();
    {
        let slots = slots();
        // A profile's own connection wins over a connection it adopted from another profile.
        for ((home, name), slot) in slots.iter() {
            if home != profile {
                continue;
            }
            statuses.insert(name.clone(), slot.status_for(profile));
        }
        for ((home, name), slot) in slots.iter() {
            if home == profile || statuses.contains_key(name) {
                continue;
            }
            if let Some(tools) = slot.adopted_by.get(profile) {
                let mut status = slot.status_for(home);
                if status.connected {
                    status.tools = *tools;
                    statuses.insert(name.clone(), status);
                }
            }
        }
    }
    let lazy = lazy_slots();
    for ((home, name), entry) in lazy.iter() {
        if home != profile || statuses.contains_key(name) {
            continue;
        }
        let connected = entry.server.is_connected();
        statuses.insert(
            name.clone(),
            SessionServerStatus {
                status: if connected { "connected" } else { "lazy" }.to_owned(),
                tools: entry.tools.len(),
                connected,
                ..Default::default()
            },
        );
    }
    statuses
}

/// Snapshot of one live MCP connection shared across profiles of the same process.
#[derive(Clone)]
struct ConnectionSnapshot {
    client: Arc<McpClient>,
    initialize: InitializeResult,
    listed: Vec<ListedTool>,
}

#[derive(Clone)]
enum State {
    Connecting,
    Ready(Arc<ConnectionSnapshot>),
    Failed(String, Instant),
}

struct Slot {
    name: String,
    config: ServerConfig,
    /// Digest of this connection's resolved inputs; `None` for non-adoptable transports.
    adoption_identity: Option<String>,
    identity_cell: IdentityCell,
    state: watch::Receiver<State>,
    connecting: AbortHandle,
    watcher: Arc<Mutex<Option<AbortHandle>>>,
    /// Profiles currently serving their tools from this connection -> their tool count.
    adopted_by: BTreeMap<PathBuf, usize>,
    /// A turn already waited for this attempt; later turns only wait briefly.
    waited: bool,
    reported: bool,
}

impl Slot {
    fn connect(
        profile: &Path,
        name: &str,
        config: &ServerConfig,
        identity_cell: IdentityCell,
    ) -> Self {
        *lock_cell(&identity_cell) = None;
        let adoption = adoption_identity(name, config);
        let (sender, state) = watch::channel(State::Connecting);
        let slot_name = name.to_owned();
        let (name, server) = (name.to_owned(), config.clone());
        let profile = profile.to_path_buf();
        let watcher_handle: Arc<Mutex<Option<AbortHandle>>> = Arc::new(Mutex::new(None));
        let watcher_slot = Arc::clone(&watcher_handle);
        let task_cell = Arc::clone(&identity_cell);
        let task_adoption = adoption.clone();
        let task = tokio::spawn(async move {
            let call_context = CallContextSlot::new();
            let options = connection_options(&profile, &name, &server, call_context);
            let connection =
                match McpServerConnection::connect_with_options(&name, &server, options).await {
                    Ok(connection) => connection,
                    Err(error) => {
                        *lock_cell(&task_cell) = None;
                        let _ = sender.send(State::Failed(error.model_message(), Instant::now()));
                        return;
                    }
                };
            let client = connection.client();
            let initialize = connection.initialize_result().clone();
            let listed = connection.listed_tools().to_vec();
            let snapshot = Arc::new(ConnectionSnapshot {
                client: Arc::clone(&client),
                initialize: initialize.clone(),
                listed,
            });
            if sender.send(State::Ready(Arc::clone(&snapshot))).is_err() {
                return;
            }
            // Publish the digest only once the connection is live so adopters fail closed while
            // the owner is still connecting or after a failed replacement.
            *lock_cell(&task_cell) = task_adoption;
            let watcher = tokio::spawn(async move {
                // Live `notifications/tools/list_changed` refresh on the shared connection:
                // re-fetch tools/list and atomically swap the ready-state snapshot. Adopters
                // rebuild their tools from the new snapshot on their next turn.
                let mut notifications = client.subscribe_notifications();
                loop {
                    match notifications.recv().await {
                        Ok(notification)
                            if notification.method == "notifications/tools/list_changed" =>
                        {
                            let advertises_tools = client
                                .initialize_result()
                                .is_none_or(|result| result.advertises_tools());
                            if !advertises_tools {
                                continue;
                            }
                            match client.list_tools().await {
                                Ok(listed) => {
                                    write_connection_cache(
                                        &name,
                                        &server,
                                        &initialize,
                                        &listed,
                                        &client,
                                    );
                                    let snapshot = Arc::new(ConnectionSnapshot {
                                        client: Arc::clone(&client),
                                        initialize: initialize.clone(),
                                        listed,
                                    });
                                    if sender.send(State::Ready(snapshot)).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    // Keep the last known-good definitions; a later list_changed or
                                    // reconnect can recover without surfacing a partial tool set.
                                }
                            }
                        }
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            if let Ok(mut guard) = watcher_slot.lock() {
                *guard = Some(watcher.abort_handle());
            }
        });
        Self {
            name: slot_name,
            config: config.clone(),
            adoption_identity: adoption,
            identity_cell,
            state,
            connecting: task.abort_handle(),
            watcher: watcher_handle,
            adopted_by: BTreeMap::new(),
            waited: false,
            reported: false,
        }
    }

    /// Whether this slot still serves `config`, or a new attempt is due.
    fn usable(&self, config: &ServerConfig) -> bool {
        self.config == *config
            && match &*self.state.borrow() {
                // A finished task that never published a result was cancelled.
                State::Connecting => !self.connecting.is_finished(),
                State::Ready(snapshot) => !snapshot.client.is_closed(),
                State::Failed(_, at) => at.elapsed() < FAILURE_COOLDOWN,
            }
    }

    /// Ready snapshot plus the owner identity digest, only while the shared identity cell still
    /// matches it (so a replaced/reconnecting owner is never adopted).
    fn live_shared(&self) -> Option<(Arc<ConnectionSnapshot>, String)> {
        let identity = self.adoption_identity.as_ref()?;
        if lock_cell(&self.identity_cell).as_deref() != Some(identity.as_str()) {
            return None;
        }
        match &*self.state.borrow() {
            State::Ready(snapshot) if !snapshot.client.is_closed() => {
                Some((Arc::clone(snapshot), identity.clone()))
            }
            _ => None,
        }
    }

    fn status_for(&self, profile: &Path) -> SessionServerStatus {
        match &*self.state.borrow() {
            State::Connecting => SessionServerStatus {
                status: "connecting".to_owned(),
                ..Default::default()
            },
            State::Ready(snapshot) => SessionServerStatus {
                status: "connected".to_owned(),
                tools: owner_tool_count(&self.name, &self.config, snapshot),
                connected: true,
                ..Default::default()
            },
            State::Failed(error, _) => {
                let lower = error.to_ascii_lowercase();
                let needs_auth = lower.contains("401")
                    || lower.contains("403")
                    || lower.contains("authentication")
                    || lower.contains("credentials rejected")
                    || lower.contains("oauth")
                    || TokenStorage::new(&self.name, Some(profile)).is_quarantined();
                SessionServerStatus {
                    status: "failed".to_owned(),
                    error: Some(error.clone()),
                    needs_auth: needs_auth.then_some(true),
                    ..Default::default()
                }
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.connecting.abort();
        if let Ok(mut watcher) = self.watcher.lock()
            && let Some(watcher) = watcher.take()
        {
            watcher.abort();
        }
        // Clear the published identity so any adopted guard/tool fails closed immediately.
        *lock_cell(&self.identity_cell) = None;
    }
}

/// Client options shared by eager session connections and lazy first-use connections.
fn connection_options(
    profile: &Path,
    name: &str,
    server: &ServerConfig,
    call_context: Arc<CallContextSlot>,
) -> ClientOptions {
    let mut options = ClientOptions {
        call_context: Some(Arc::clone(&call_context)),
        progress: Some(Arc::new(ContextProgressHandler::new(Arc::clone(
            &call_context,
        )))),
        blob_cache: Some(Arc::new(super::blob_cache::FileBlobCache::new(
            profile.to_path_buf(),
        ))),
        ..ClientOptions::default()
    };
    if server.response_cache {
        options.response_cache = Some(Arc::new(super::response_cache::FileResponseCache::new(
            profile.to_path_buf(),
            super::response_cache::response_cache_config_for_server(profile, server),
        )));
    }
    if server.sampling.enabled {
        options.sampling = Some(Arc::new(SessionSamplingHandler::new(
            name.to_owned(),
            profile.to_path_buf(),
            server.sampling.clone(),
            Arc::clone(&call_context),
        )));
    }
    if server.elicitation.enabled {
        let mut handler = SessionElicitationHandler::new(
            name.to_owned(),
            profile.to_path_buf(),
            server.elicitation.clone(),
            Arc::clone(&call_context),
        );
        if server.elicitation_url {
            handler = handler.with_browser_opener(Arc::new(SystemBrowserOpener));
        }
        options.elicitation = Some(Arc::new(handler));
    }
    options
}

fn owner_tool_count(name: &str, config: &ServerConfig, snapshot: &ConnectionSnapshot) -> usize {
    let reserved = builtin_tool_names();
    connection_tools(
        name,
        config,
        &snapshot.initialize,
        &snapshot.listed,
        &reserved,
    )
    .0
    .len()
}

/// Build one profile's callable tools from a shared connection snapshot using that profile's
/// tool filter, utility flags and trust policy.
fn tools_from_snapshot(
    name: &str,
    config: &ServerConfig,
    snapshot: &ConnectionSnapshot,
    guard: Option<AdoptionGuard>,
) -> Vec<McpTool> {
    let reserved = builtin_tool_names();
    let (adapted, utility_kinds) = connection_tools(
        name,
        config,
        &snapshot.initialize,
        &snapshot.listed,
        &reserved,
    );
    mcp_tools_for(&snapshot.client, config, adapted, &utility_kinds)
        .into_iter()
        .map(|tool| match &guard {
            Some(guard) => tool.with_adoption_guard(guard.clone()),
            None => tool,
        })
        .collect()
}

struct LazyEntry {
    config: ServerConfig,
    server: Arc<LazyMcpServer>,
    tools: Vec<McpTool>,
}

type LazySlots = HashMap<(PathBuf, String), LazyEntry>;
static LAZY_SLOTS: LazyLock<Mutex<LazySlots>> = LazyLock::new(Mutex::default);

fn lazy_slots() -> MutexGuard<'static, LazySlots> {
    LAZY_SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn stop_lazy_server(entry: LazyEntry) {
    let Some(client) = entry.server.take_client() else {
        return;
    };
    if let Ok(mut client) = Arc::try_unwrap(client)
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            client.shutdown().await;
        });
    }
}

/// Reuse or build a lazy server registration from the schema cache for `config`.
fn lazy_tools_for(
    profile: &Path,
    name: &str,
    config: &ServerConfig,
) -> Option<(Arc<LazyMcpServer>, Vec<McpTool>)> {
    let key = (profile.to_path_buf(), name.to_owned());
    let mut guard = lazy_slots();
    if let Some(existing) = guard.get(&key) {
        if existing.config == *config {
            return Some((Arc::clone(&existing.server), existing.tools.clone()));
        }
        if let Some(old) = guard.remove(&key) {
            stop_lazy_server(old);
        }
    }
    let call_context = CallContextSlot::new();
    let options = connection_options(profile, name, config, call_context);
    let reserved = builtin_tool_names();
    let lazy = lazy_tools_from_cache(name, config, options, &reserved)?;
    guard.insert(
        key,
        LazyEntry {
            config: config.clone(),
            server: Arc::clone(&lazy.server),
            tools: lazy.tools.clone(),
        },
    );
    Some((lazy.server, lazy.tools))
}

type Slots = HashMap<(PathBuf, String), Slot>;
static SLOTS: LazyLock<Mutex<Slots>> = LazyLock::new(Mutex::default);

fn slots() -> MutexGuard<'static, Slots> {
    SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drop every shared connection, stopping stdio servers no session is still using.
pub fn shutdown_sessions() {
    let mut guard = slots();
    for slot in guard.values() {
        *lock_cell(&slot.identity_cell) = None;
    }
    guard.clear();
    drop(guard);
    let lazy: Vec<LazyEntry> = {
        let mut guard = lazy_slots();
        let taken = std::mem::take(&mut *guard);
        taken.into_values().collect()
    };
    for entry in lazy {
        stop_lazy_server(entry);
    }
}

/// Drop one profile's shared connection (and lazy registration) for a server so the next turn
/// reconnects with fresh credentials. Used after an interactive OAuth login commits new tokens.
pub fn invalidate_server_connection(profile: &Path, name: &str) {
    let key = (profile.to_path_buf(), name.to_owned());
    let removed = slots().remove(&key);
    if let Some(slot) = removed {
        *lock_cell(&slot.identity_cell) = None;
    }
    let lazy = lazy_slots().remove(&key);
    if let Some(entry) = lazy {
        stop_lazy_server(entry);
    }
}

/// Connect the selected servers of `profile` and return the tools that are ready.
///
/// The wait is bounded by `mcp_single_query_discovery_timeout` for a new connection and by
/// `mcp_discovery_timeout` once a turn has already waited for it. A slow server keeps
/// connecting and joins a later turn; a failed one never fails the session.
pub async fn session_tools(profile: &Path, selection: &McpSelection) -> SessionTools {
    session_tools_with_context(profile, selection, None).await
}

/// Connect the selected servers and bind the returned tools to one turn/session's interactive
/// context so server-initiated sampling/elicitation/approval prompts route to its surfaces.
pub async fn session_tools_with_context(
    profile: &Path,
    selection: &McpSelection,
    context: Option<Arc<SessionInteractiveContext>>,
) -> SessionTools {
    session_tools_with_context_and_servers(profile, selection, BTreeMap::new(), context).await
}

/// Like [`session_tools_with_context`], plus session-local server specs (for example ACP
/// editor-supplied `mcpServers`) that are merged for this session only and always enabled unless
/// the profile's global `disabled_toolsets` suppresses them.
pub async fn session_tools_with_context_and_servers(
    profile: &Path,
    selection: &McpSelection,
    local_servers: BTreeMap<String, ServerConfig>,
    context: Option<Arc<SessionInteractiveContext>>,
) -> SessionTools {
    let mut configured = match try_load_servers(profile) {
        Ok(configured) => configured,
        Err(error) => {
            return SessionTools {
                tools: Vec::new(),
                problems: vec![format!("MCP servers are unavailable: {error}")],
            };
        }
    };
    let local_names: Vec<String> = local_servers.keys().cloned().collect();
    for (name, config) in local_servers {
        configured.insert(name, config);
    }
    let config = read_config(profile)
        .ok()
        .and_then(|source| Config::parse(&source).ok());
    let mut names = selection.servers(&configured);
    for name in &local_names {
        if configured.get(name).is_some_and(|server| server.enabled) && !names.contains(name) {
            names.push(name.clone());
        }
    }
    if let Some(config) = &config {
        // The global suppression list overrides every selection.
        names.retain(|name| {
            !config
                .agent
                .disabled_toolsets
                .iter()
                .any(|entry| server_name(entry.trim(), &configured) == Some(name.as_str()))
        });
    }
    enum PendingEntry {
        Lazy(Vec<McpTool>),
        Waiting {
            state: watch::Receiver<State>,
            waited: bool,
        },
        Adopted {
            snapshot: Arc<ConnectionSnapshot>,
            admitted_identity: String,
            identity_cell: IdentityCell,
        },
    }
    {
        let mut lazy = lazy_slots();
        let stale: Vec<(PathBuf, String)> = lazy
            .keys()
            .filter(|(home, name)| {
                home != profile
                    || !configured
                        .get(name)
                        .is_some_and(|config| config.enabled && config.lazy)
            })
            .cloned()
            .collect();
        for key in stale {
            if let Some(old) = lazy.remove(&key) {
                stop_lazy_server(old);
            }
        }
    }
    let mut entries: Vec<(String, PendingEntry)> = Vec::new();
    {
        let mut slots = slots();
        // Servers removed from the profile or switched off must not keep running. Only this
        // profile's own connections are pruned; other profiles' same-named connections and their
        // adopters stay untouched (upstream scoped teardown rule).
        slots.retain(|(home, name), _| {
            home != profile || configured.get(name).is_some_and(|config| config.enabled)
        });
        // Recompute this profile's adoptions from scratch for names it selected now.
        for ((home, _), slot) in slots.iter_mut() {
            if home != profile {
                slot.adopted_by.remove(profile);
            }
        }
        for name in &names {
            let config = &configured[name];
            if config.lazy
                && let Some((_server, tools)) = lazy_tools_for(profile, name, config)
            {
                entries.push((name.clone(), PendingEntry::Lazy(tools)));
                continue;
            }
            let key = (profile.to_owned(), name.clone());
            if slots.get(&key).is_some_and(|slot| slot.usable(config)) {
                let slot = slots.get_mut(&key).expect("slot was just checked");
                entries.push((
                    name.clone(),
                    PendingEntry::Waiting {
                        state: slot.state.clone(),
                        waited: slot.waited,
                    },
                ));
                slot.waited = true;
                continue;
            }
            // Cross-profile adoption: a live non-OAuth HTTP connection owned by another profile
            // with the same resolved connection identity. Session-local servers and stdio/OAuth
            // entries never cross profiles (the helper returns None).
            let expected_identity = if local_names.contains(name) {
                None
            } else {
                adoption_identity(name, config)
            };
            let adopted = if let Some(expected_identity) = expected_identity {
                let mut found = None;
                for ((owner_home, slot_name), slot) in slots.iter_mut() {
                    if owner_home == profile || slot_name != name {
                        continue;
                    }
                    if let Some((snapshot, admitted_identity)) = slot.live_shared()
                        && admitted_identity == expected_identity
                    {
                        slot.adopted_by.insert(profile.to_path_buf(), 0);
                        found = Some((slot.identity_cell.clone(), snapshot, admitted_identity));
                        break;
                    }
                }
                found
            } else {
                None
            };
            if let Some((identity_cell, snapshot, admitted_identity)) = adopted {
                // Drop any unusable own slot for this name before serving from the shared one.
                slots.remove(&key);
                entries.push((
                    name.clone(),
                    PendingEntry::Adopted {
                        snapshot,
                        admitted_identity,
                        identity_cell,
                    },
                ));
                continue;
            }
            let cell = slots
                .get(&key)
                .map(|slot| Arc::clone(&slot.identity_cell))
                .unwrap_or_else(|| Arc::new(Mutex::new(None)));
            slots.insert(key.clone(), Slot::connect(profile, name, config, cell));
            let slot = slots.get_mut(&key).expect("slot was just ensured");
            entries.push((
                name.clone(),
                PendingEntry::Waiting {
                    state: slot.state.clone(),
                    waited: slot.waited,
                },
            ));
            slot.waited = true;
        }
    }
    if entries.is_empty() {
        return SessionTools::default();
    }

    let (first, later) = waits(config.as_ref());
    let started = tokio::time::Instant::now();
    for (_, entry) in &mut entries {
        if let PendingEntry::Waiting { state, waited } = entry {
            let deadline = started + if *waited { later } else { first };
            let _ = tokio::time::timeout_at(
                deadline,
                state.wait_for(|state| !matches!(state, State::Connecting)),
            )
            .await;
        }
    }

    let mut session = SessionTools::default();
    let mut slots = slots();
    for (name, entry) in &entries {
        let configured = &configured[name];
        match entry {
            PendingEntry::Lazy(tools) => {
                for tool in tools {
                    let tool = match &context {
                        Some(context) => tool.clone().with_call_context(Arc::clone(context)),
                        None => tool.clone(),
                    };
                    session.tools.push(tool);
                }
            }
            PendingEntry::Adopted {
                snapshot,
                admitted_identity,
                identity_cell,
            } => {
                let guard = AdoptionGuard::new(
                    name.clone(),
                    admitted_identity.clone(),
                    Arc::clone(identity_cell),
                );
                let tools = tools_from_snapshot(name, configured, snapshot, Some(guard));
                let count = tools.len();
                if let Some(slot) = slots
                    .iter_mut()
                    .find(|((home, slot_name), slot)| {
                        home != profile
                            && slot_name == name
                            && Arc::ptr_eq(&slot.identity_cell, identity_cell)
                    })
                    .map(|(_, slot)| slot)
                {
                    slot.adopted_by.insert(profile.to_path_buf(), count);
                }
                for tool in tools {
                    let tool = match &context {
                        Some(context) => tool.with_call_context(Arc::clone(context)),
                        None => tool,
                    };
                    session.tools.push(tool);
                }
            }
            PendingEntry::Waiting { state, .. } => {
                let problem = match &*state.borrow() {
                    State::Ready(snapshot) => {
                        let tools = tools_from_snapshot(name, configured, snapshot, None);
                        for tool in tools {
                            let tool = match &context {
                                Some(context) => tool.with_call_context(Arc::clone(context)),
                                None => tool,
                            };
                            session.tools.push(tool);
                        }
                        continue;
                    }
                    State::Failed(error, _) => {
                        format!("MCP server '{name}' is unavailable: {error}")
                    }
                    State::Connecting => format!(
                        "MCP server '{name}' is still connecting; its tools join a later turn if it succeeds"
                    ),
                };
                let slot = slots.get_mut(&(profile.to_owned(), name.clone()));
                if slot.is_none_or(|slot| !std::mem::replace(&mut slot.reported, true)) {
                    session.problems.push(problem);
                }
            }
        }
    }
    session
}

fn waits(config: Option<&Config>) -> (Duration, Duration) {
    let bound = |value: Option<f64>, default: f64| {
        value
            .filter(|seconds| *seconds > 0.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(Duration::from_secs_f64(default))
            // Keeps the deadline arithmetic in range whatever the profile says.
            .min(Duration::from_secs(600))
    };
    (
        bound(
            config.map(|config| config.mcp_single_query_discovery_timeout),
            DEFAULT_FIRST_WAIT,
        ),
        bound(
            config.map(|config| config.mcp_discovery_timeout),
            DEFAULT_LATER_WAIT,
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> BTreeMap<String, ServerConfig> {
        let mut off = ServerConfig::for_command("off");
        off.enabled = false;
        BTreeMap::from([
            ("docs".to_owned(), ServerConfig::for_command("docs")),
            ("git".to_owned(), ServerConfig::for_command("git")),
            ("off".to_owned(), off),
        ])
    }

    #[test]
    fn selection_follows_upstream_merge_rules() {
        let list = |names: &[&str]| {
            McpSelection::Configured(Some(names.iter().map(|name| (*name).to_owned()).collect()))
                .servers(&configured())
        };
        assert_eq!(
            McpSelection::Configured(None).servers(&configured()),
            ["docs", "git"]
        );
        assert_eq!(list(&["file", "todo"]), ["docs", "git"]);
        assert_eq!(list(&["file", "git"]), ["git"]);
        assert_eq!(list(&["mcp-docs"]), ["docs"]);
        // Naming a disabled server is still a selection: it must not widen to every server.
        assert!(list(&["file", "off"]).is_empty());
        assert!(list(&["file", "no_mcp"]).is_empty());
        assert!(list(&[]).is_empty());
        assert_eq!(
            McpSelection::Only(vec!["mcp-git".to_owned()]).servers(&configured()),
            ["git"]
        );
        assert!(
            McpSelection::Only(Vec::new())
                .servers(&configured())
                .is_empty()
        );
    }
}
