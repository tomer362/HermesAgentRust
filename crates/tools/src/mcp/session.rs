//! MCP tools for live sessions: which configured servers a session may use, and a
//! process-wide set of connections that turns of the same profile share.
//!
//! Selection mirrors upstream `tools/toolsets.py` `_merge_mcp_servers`; the bounded wait and
//! failure isolation mirror `hermes_cli/mcp_startup.py` and `tools/mcp/discovery.py`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hermes_config::schema::Config;
use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::client::{ClientOptions, McpClient};
use super::config::{ServerConfig, try_load_servers};
use super::interactive_session::{
    CallContextSlot, ContextProgressHandler, SessionElicitationHandler, SessionInteractiveContext,
    SessionSamplingHandler,
};
use super::registry::{
    McpServerConnection, McpTool, builtin_tool_names, connection_tools, mcp_tools_for,
    write_connection_cache,
};
use super::url_elicitation::SystemBrowserOpener;
use crate::profile_config::read_config;

/// A server that failed to connect is left alone this long, so a broken entry does not delay
/// or respawn on every turn.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
const DEFAULT_FIRST_WAIT: f64 = 15.0;
const DEFAULT_LATER_WAIT: f64 = 1.5;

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

#[derive(Clone)]
enum State {
    Connecting,
    Ready(Arc<McpClient>, Vec<McpTool>),
    Failed(String, Instant),
}

struct Slot {
    config: ServerConfig,
    state: watch::Receiver<State>,
    connecting: AbortHandle,
    /// A turn already waited for this attempt; later turns only wait briefly.
    waited: bool,
    reported: bool,
}

impl Slot {
    fn connect(profile: &Path, name: &str, config: &ServerConfig) -> Self {
        let (sender, state) = watch::channel(State::Connecting);
        let (name, server) = (name.to_owned(), config.clone());
        let profile = profile.to_path_buf();
        let task = tokio::spawn(async move {
            let call_context = CallContextSlot::new();
            let mut options = ClientOptions {
                call_context: Some(Arc::clone(&call_context)),
                progress: Some(Arc::new(ContextProgressHandler::new(Arc::clone(
                    &call_context,
                )))),
                ..ClientOptions::default()
            };
            if server.sampling.enabled {
                options.sampling = Some(Arc::new(SessionSamplingHandler::new(
                    name.clone(),
                    profile.clone(),
                    server.sampling.clone(),
                    Arc::clone(&call_context),
                )));
            }
            if server.elicitation.enabled {
                let mut handler = SessionElicitationHandler::new(
                    name.clone(),
                    profile,
                    server.elicitation.clone(),
                    Arc::clone(&call_context),
                );
                if server.elicitation_url {
                    handler = handler.with_browser_opener(Arc::new(SystemBrowserOpener));
                }
                options.elicitation = Some(Arc::new(handler));
            }
            let connection =
                match McpServerConnection::connect_with_options(&name, &server, options).await {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = sender.send(State::Failed(error.model_message(), Instant::now()));
                        return;
                    }
                };
            let client = connection.client();
            let initialize = connection.initialize_result().clone();
            let tools = connection.into_tools();
            if sender
                .send(State::Ready(Arc::clone(&client), tools))
                .is_err()
            {
                return;
            }
            // Live `notifications/tools/list_changed` refresh on the shared connection: re-fetch
            // tools/list and atomically swap the ready-state snapshot. Registry names stay
            // stable because adaptation is deterministic on `(server, raw tool name)`.
            let mut notifications = client.subscribe_notifications();
            let reserved = builtin_tool_names();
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
                                let (adapted, utility_kinds) = connection_tools(
                                    &name,
                                    &server,
                                    &initialize,
                                    &listed,
                                    &reserved,
                                );
                                write_connection_cache(
                                    &name,
                                    &server,
                                    &initialize,
                                    &listed,
                                    &client,
                                );
                                let tools =
                                    mcp_tools_for(&client, &server, adapted, &utility_kinds);
                                if sender
                                    .send(State::Ready(Arc::clone(&client), tools))
                                    .is_err()
                                {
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
        Self {
            config: config.clone(),
            state,
            connecting: task.abort_handle(),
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
                State::Ready(client, _) => !client.is_closed(),
                State::Failed(_, at) => at.elapsed() < FAILURE_COOLDOWN,
            }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.connecting.abort();
    }
}

type Slots = HashMap<(PathBuf, String), Slot>;
static SLOTS: LazyLock<Mutex<Slots>> = LazyLock::new(Mutex::default);

fn slots() -> MutexGuard<'static, Slots> {
    SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drop every shared connection, stopping stdio servers no session is still using.
pub fn shutdown_sessions() {
    slots().clear();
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
    let configured = match try_load_servers(profile) {
        Ok(configured) => configured,
        Err(error) => {
            return SessionTools {
                tools: Vec::new(),
                problems: vec![format!("MCP servers are unavailable: {error}")],
            };
        }
    };
    let config = read_config(profile)
        .ok()
        .and_then(|source| Config::parse(&source).ok());
    let mut names = selection.servers(&configured);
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
    let mut pending = Vec::new();
    {
        let mut slots = slots();
        // Servers removed from the profile or switched off must not keep running.
        slots.retain(|(home, name), _| {
            home != profile || configured.get(name).is_some_and(|config| config.enabled)
        });
        for name in &names {
            let key = (profile.to_owned(), name.clone());
            let config = &configured[name];
            if !slots.get(&key).is_some_and(|slot| slot.usable(config)) {
                slots.insert(key.clone(), Slot::connect(profile, name, config));
            }
            let slot = slots.get_mut(&key).expect("slot was just ensured");
            pending.push((slot.state.clone(), slot.waited));
            slot.waited = true;
        }
    }
    if pending.is_empty() {
        return SessionTools::default();
    }

    let (first, later) = waits(config.as_ref());
    let started = tokio::time::Instant::now();
    for (state, waited) in &mut pending {
        let deadline = started + if *waited { later } else { first };
        let _ = tokio::time::timeout_at(
            deadline,
            state.wait_for(|state| !matches!(state, State::Connecting)),
        )
        .await;
    }

    let mut session = SessionTools::default();
    let mut slots = slots();
    for (name, (state, _)) in names.iter().zip(&pending) {
        let problem = match &*state.borrow() {
            State::Ready(_, tools) => {
                for tool in tools {
                    let tool = match &context {
                        Some(context) => tool.clone().with_call_context(Arc::clone(context)),
                        None => tool.clone(),
                    };
                    session.tools.push(tool);
                }
                continue;
            }
            State::Failed(error, _) => format!("MCP server '{name}' is unavailable: {error}"),
            State::Connecting => format!(
                "MCP server '{name}' is still connecting; its tools join a later turn if it succeeds"
            ),
        };
        let slot = slots.get_mut(&(profile.to_owned(), name.clone()));
        if slot.is_none_or(|slot| !std::mem::replace(&mut slot.reported, true)) {
            session.problems.push(problem);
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
