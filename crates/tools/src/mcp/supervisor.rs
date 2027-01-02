//! Bounded multi-server MCP supervisor: parallel connect with a concurrency cap, per-server
//! reconnect policy, dynamic `list_changed` refresh of tools/resources/prompts, schema-cache
//! write-through, keepalive probes, idle/lifetime recycling, parking with backoff and a circuit
//! breaker.
//!
//! Upstream's `MCPServerTask` keeps one long-lived task per server. This port keeps lifecycle
//! decisions deterministic and observable: timers are injectable ([`SupervisorTimers`]),
//! [`SupervisedServer::run_maintenance`] evaluates a monotonic timestamp without sleeping, and the
//! optional background task drives the same method through the injected timer. Existing connect,
//! reconnect, notification and tool-call behavior is preserved.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::cache::{utility_rows_for_config, write_server_cache};
use super::client::{ClientOptions, ListedPrompt, ListedResource, ListedTool, McpClient, McpError};
use super::config::ServerConfig;
use super::identity::adoption_identity;
use super::ownership::{ConnectionOwnership, OwnershipError, OwnershipLedger};
use super::response_cache::{
    FileResponseCache, McpResponseCache, MemoryResponseCache, ResponseCacheConfig,
    response_cache_config_for_profile,
};
use super::snapshot_hub::{
    SnapshotCallback, SnapshotChange, SnapshotEvent, SnapshotHub, SnapshotSubscription,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorState {
    Connected,
    Failed,
    /// Reconnect budget exhausted (or parked on a permanent failure); periodic probe may revive.
    Parked,
    /// Stdio session recycled after idle/lifetime limit; lazily revived on the next call or probe.
    Dormant,
}

/// Injectable monotonic clock + sleeper used by the background lifecycle task.
pub trait SupervisorTimers: Send + Sync {
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Real process clock + tokio sleep.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSupervisorTimers;

static PROCESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

impl SupervisorTimers for SystemSupervisorTimers {
    fn now(&self) -> Duration {
        PROCESS_START.elapsed()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Circuit-breaker / keepalive / parking policy. Defaults mirror upstream constants.
#[derive(Clone, Debug)]
pub struct SupervisorPolicy {
    pub circuit_failure_threshold: u32,
    pub circuit_backoff_base: Duration,
    pub circuit_backoff_max: Duration,
    pub default_keepalive: Duration,
    pub parked_backoff_max: Duration,
    /// Per-server connect retry cooldown base/max after a failed connect attempt
    /// (upstream 30s doubling to 600s).
    pub connect_retry_base: Duration,
    pub connect_retry_max: Duration,
}

impl Default for SupervisorPolicy {
    fn default() -> Self {
        Self {
            circuit_failure_threshold: 3,
            circuit_backoff_base: Duration::from_secs(1),
            circuit_backoff_max: Duration::from_secs(60),
            default_keepalive: Duration::from_secs(300),
            parked_backoff_max: Duration::from_secs(3600),
            connect_retry_base: Duration::from_secs(30),
            connect_retry_max: Duration::from_secs(600),
        }
    }
}

/// Result of evaluating one maintenance tick (pure decision + any I/O performed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintenanceAction {
    Idle,
    KeepaliveOk,
    KeepaliveFailed(String),
    Recycled(String),
    Revived,
    ProbeFailed(String),
    /// The parked self-probe was skipped because the server is disabled or removed in the
    /// profile's current config.
    ConfigDisabled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SupervisedServerSnapshot {
    pub name: String,
    pub state: SupervisorState,
    pub generation: u64,
    pub tools: Vec<ListedTool>,
    pub resources: Vec<ListedResource>,
    pub prompts: Vec<ListedPrompt>,
    pub error: Option<String>,
    pub reconnect_attempts: u32,
    pub consecutive_failures: u32,
    pub circuit_open_until: Option<Duration>,
    pub session_proven: bool,
    pub park_reason: Option<String>,
    pub parked_probe_failures: u32,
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
    consecutive_failures: u32,
    circuit_failures: u32,
    circuit_open_until: Option<Duration>,
    session_proven: bool,
    ping_unsupported: bool,
    last_activity: Duration,
    lifecycle_started: Duration,
    parked_probe_failures: u32,
    park_reason: Option<String>,
    next_probe_at: Option<Duration>,
}

/// One supervised server: connection, current discovery snapshot, notification watcher and
/// optional lifecycle task.
pub struct SupervisedServer {
    name: String,
    config: ServerConfig,
    options: ClientOptions,
    timers: Arc<dyn SupervisorTimers>,
    policy: SupervisorPolicy,
    inner: Arc<RwLock<SupervisedInner>>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    lifecycle_task: Mutex<Option<JoinHandle<()>>>,
    event_task: Mutex<Option<JoinHandle<()>>>,
    in_flight: Arc<AtomicU32>,
    profile: Option<PathBuf>,
    hub: Option<Arc<SnapshotHub>>,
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

struct InFlightGuard(Arc<AtomicU32>);

impl InFlightGuard {
    fn new(counter: Arc<AtomicU32>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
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

/// Attach a response cache to base client options for a server with `response_cache` enabled
/// unless the caller already injected one. Uses a durable profile cache when a profile path is
/// known, else an in-memory cache for standalone/in-memory supervisors.
fn options_with_response_cache(
    base: &ClientOptions,
    server: &ServerConfig,
    cache_config: &ResponseCacheConfig,
    profile: Option<&std::path::Path>,
) -> ClientOptions {
    let mut options = base.clone();
    if options.response_cache.is_some() || !server.response_cache {
        return options;
    }
    let resolved = server
        .response_cache_config
        .clone()
        .unwrap_or_else(|| cache_config.clone());
    let cache: Arc<dyn McpResponseCache> = match profile.or(server.hermes_home.as_deref()) {
        Some(root) => Arc::new(FileResponseCache::new(root, resolved)),
        None => Arc::new(MemoryResponseCache::new(resolved)),
    };
    options.response_cache = Some(cache);
    options
}

fn snapshot_from_inner(name: &str, inner: &SupervisedInner) -> SupervisedServerSnapshot {
    SupervisedServerSnapshot {
        name: name.to_owned(),
        state: inner.state,
        generation: inner.generation,
        tools: inner.tools.clone(),
        resources: inner.resources.clone(),
        prompts: inner.prompts.clone(),
        error: inner.error.clone(),
        reconnect_attempts: inner.reconnect_attempts,
        consecutive_failures: inner.consecutive_failures,
        circuit_open_until: inner.circuit_open_until,
        session_proven: inner.session_proven,
        park_reason: inner.park_reason.clone(),
        parked_probe_failures: inner.parked_probe_failures,
    }
}

fn publish_snapshot_value(
    hub: &Option<Arc<SnapshotHub>>,
    profile: &Option<PathBuf>,
    server_name: &str,
    change: SnapshotChange,
    snapshot: SupervisedServerSnapshot,
) {
    if let Some(hub) = hub {
        hub.publish(SnapshotEvent {
            profile: profile.clone(),
            server_name: server_name.to_owned(),
            change,
            snapshot,
        });
    }
}

impl SupervisedServer {
    fn publish_snapshot(&self, change: SnapshotChange) {
        publish_snapshot_value(
            &self.hub,
            &self.profile,
            &self.name,
            change,
            self.snapshot(),
        );
    }

    fn start_watcher(&self) {
        let Some(client) = self.client() else {
            return;
        };
        let mut receiver = client.subscribe_notifications();
        let inner = Arc::clone(&self.inner);
        let name = self.name.clone();
        let config = self.config.clone();
        let hub = self.hub.clone();
        let profile = self.profile.clone();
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
                                        let snapshot = {
                                            let mut state = inner
                                                .write()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            state.tools = tools.clone();
                                            state.generation += 1;
                                            state.error = None;
                                            snapshot_from_inner(&name, &state)
                                        };
                                        write_cache_for(&name, &config, &client, &tools);
                                        publish_snapshot_value(
                                            &hub,
                                            &profile,
                                            &name,
                                            SnapshotChange::Updated,
                                            snapshot,
                                        );
                                    }
                                    Err(error) => {
                                        let snapshot = {
                                            let mut state = inner
                                                .write()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            state.error = Some(error.to_string());
                                            snapshot_from_inner(&name, &state)
                                        };
                                        publish_snapshot_value(
                                            &hub,
                                            &profile,
                                            &name,
                                            SnapshotChange::StateChanged,
                                            snapshot,
                                        );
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
                                let snapshot = {
                                    let mut state = inner
                                        .write()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    state.resources = resources;
                                    state.generation += 1;
                                    snapshot_from_inner(&name, &state)
                                };
                                publish_snapshot_value(
                                    &hub,
                                    &profile,
                                    &name,
                                    SnapshotChange::Updated,
                                    snapshot,
                                );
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
                                let snapshot = {
                                    let mut state = inner
                                        .write()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    state.prompts = prompts;
                                    state.generation += 1;
                                    snapshot_from_inner(&name, &state)
                                };
                                publish_snapshot_value(
                                    &hub,
                                    &profile,
                                    &name,
                                    SnapshotChange::Updated,
                                    snapshot,
                                );
                            }
                        }
                        "notifications/resources/updated" => {
                            // Resource subscription push: refresh the resource snapshot and bump
                            // the generation so watchers observe the update.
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
                                let snapshot = {
                                    let mut state = inner
                                        .write()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    state.resources = resources;
                                    state.generation += 1;
                                    snapshot_from_inner(&name, &state)
                                };
                                publish_snapshot_value(
                                    &hub,
                                    &profile,
                                    &name,
                                    SnapshotChange::Updated,
                                    snapshot,
                                );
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

    fn start_event_refresh_task(&self) {
        if !self.config.events_enabled {
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        let home = client
            .config()
            .hermes_home
            .clone()
            .or_else(|| {
                std::env::var("HERMES_HOME")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| {
                std::env::var("HOME")
                    .or_else(|_| std::env::var("USERPROFILE"))
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(".hermes")
            });
        let server_name = self.name.clone();
        let handle = tokio::spawn(async move {
            super::events::run_refresh_loop(client, server_name, home).await;
        });
        if let Some(old) = self
            .event_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(handle)
        {
            old.abort();
        }
    }

    fn start_lifecycle_task(self: &Arc<Self>) {
        let timers = Arc::clone(&self.timers);
        let server = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                let now = timers.now();
                let delay = server
                    .next_maintenance_in(now)
                    .unwrap_or(Duration::from_secs(3600));
                timers.sleep(delay).await;
                let _ = server.run_maintenance(timers.now()).await;
            }
        });
        if let Some(old) = self
            .lifecycle_task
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

    pub fn policy(&self) -> &SupervisorPolicy {
        &self.policy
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
        snapshot_from_inner(&self.name, &inner)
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

    fn circuit_backoff(&self, failures: u32) -> Duration {
        let excess = failures.saturating_sub(self.policy.circuit_failure_threshold);
        let base = self.policy.circuit_backoff_base.as_secs_f64();
        let seconds = (base * 2.0_f64.powi(excess.min(20) as i32))
            .min(self.policy.circuit_backoff_max.as_secs_f64());
        Duration::from_secs_f64(seconds)
    }

    fn parked_probe_delay(&self, failures: u32) -> Duration {
        let base = self
            .config
            .lifecycle
            .parked_retry_interval
            .as_secs_f64()
            .max(0.001);
        let seconds = (base * 2.0_f64.powi(failures.min(20) as i32))
            .min(self.policy.parked_backoff_max.as_secs_f64());
        Duration::from_secs_f64(seconds)
    }

    fn record_success(&self, now: Duration) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.consecutive_failures = 0;
        inner.circuit_failures = 0;
        inner.circuit_open_until = None;
        inner.session_proven = true;
        inner.parked_probe_failures = 0;
        inner.park_reason = None;
        inner.next_probe_at = None;
        if inner.state == SupervisorState::Connected || inner.state == SupervisorState::Dormant {
            inner.state = SupervisorState::Connected;
        }
        inner.last_activity = now;
    }

    fn record_failure(&self, now: Duration) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
        inner.circuit_failures = inner.circuit_failures.saturating_add(1);
        if inner.circuit_failures >= self.policy.circuit_failure_threshold {
            let delay = self.circuit_backoff(inner.circuit_failures);
            inner.circuit_open_until = Some(now + delay);
        }
    }

    fn circuit_check(&self, now: Duration) -> Result<(), McpError> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(until) = inner.circuit_open_until {
            if now < until {
                let remaining = until.saturating_sub(now).as_secs_f64();
                return Err(McpError::Closed(format!(
                    "circuit breaker open for MCP server '{}' (retry in {remaining:.1}s)",
                    self.name
                )));
            }
            // Cooldown elapsed: allow one half-open probe; a failure reopens with a longer delay.
            inner.circuit_open_until = None;
        }
        Ok(())
    }

    fn park(&self, reason: &str, now: Duration) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.state = SupervisorState::Parked;
        inner.error = Some(reason.to_owned());
        inner.park_reason = Some(reason.to_owned());
        inner.next_probe_at = Some(now + self.parked_probe_delay(inner.parked_probe_failures));
        inner.ping_unsupported = false;
        let client = inner.client.take();
        drop(inner);
        if let Some(client) = client
            && let Ok(mut client) = Arc::try_unwrap(client)
        {
            // Best-effort shutdown without blocking the caller's lock.
            let handle = tokio::spawn(async move {
                client.shutdown().await;
            });
            drop(handle);
        }
    }

    /// Evaluate the next lifecycle deadline relative to `now` (keepalive, recycle, parked probe).
    pub fn next_maintenance_in(&self, now: Duration) -> Option<Duration> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match inner.state {
            SupervisorState::Parked => inner.next_probe_at.map(|probe| probe.saturating_sub(now)),
            SupervisorState::Connected => {
                let mut next: Option<Duration> = None;
                if !self.config.is_http() && self.in_flight.load(Ordering::SeqCst) == 0 {
                    for (start, limit) in [
                        (inner.lifecycle_started, self.config.lifecycle.max_lifetime),
                        (inner.last_activity, self.config.lifecycle.idle_timeout),
                    ] {
                        if let Some(limit) = limit {
                            let deadline = start + limit;
                            let remaining = deadline.saturating_sub(now);
                            next = Some(next.map_or(remaining, |current| current.min(remaining)));
                        }
                    }
                }
                let keepalive = self.config.lifecycle.keepalive_interval.or_else(|| {
                    self.config
                        .is_http()
                        .then_some(self.policy.default_keepalive)
                });
                if let Some(keepalive) = keepalive {
                    let remaining = (inner.last_activity + keepalive).saturating_sub(now);
                    next = Some(next.map_or(remaining, |current| current.min(remaining)));
                }
                next
            }
            _ => None,
        }
    }

    fn recycle_reason(&self, now: Duration) -> Option<&'static str> {
        if self.config.is_http() || self.in_flight.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let inner = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(limit) = self.config.lifecycle.max_lifetime
            && now >= inner.lifecycle_started + limit
        {
            return Some("max_lifetime_seconds");
        }
        if let Some(limit) = self.config.lifecycle.idle_timeout
            && now >= inner.last_activity + limit
        {
            return Some("idle_timeout_seconds");
        }
        None
    }

    /// True unless the server's profile config exists and no longer enables this server.
    /// Missing/unreadable config files are left alone so embedders/tests without a profile
    /// file keep working; an authoritative config that removed/disabled the entry gates
    /// parked self-probes.
    fn config_allows_probe(&self) -> bool {
        let Some(home) = self.config.hermes_home.as_deref() else {
            return true;
        };
        let path = home.join("config.yaml");
        if !path.is_file() {
            return true;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return true;
        };
        let Ok(config) = hermes_config::document::parse_document(&text) else {
            return true;
        };
        let Ok(Some(Value::Object(servers))) =
            hermes_config::document::get_path(&config, "mcp_servers")
        else {
            return false;
        };
        let Some(entry) = servers.get(&self.name) else {
            return false;
        };
        let boolish = |value: Option<&Value>, default: bool| match value {
            None | Some(Value::Null) => default,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "false" | "0" | "no" | "off" => false,
                "true" | "1" | "yes" | "on" => true,
                _ => default,
            },
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            Some(_) => default,
        };
        let enabled = boolish(entry.get("enabled"), true);
        let disabled = boolish(entry.get("disabled"), false);
        enabled && !disabled
    }

    /// Probe the session: `ping` first (optional in MCP); on method-not-found or timeout with a
    /// tools capability, fall back to `list_tools` and latch `ping_unsupported` for this connection.
    async fn keepalive_probe_client(&self, client: &Arc<McpClient>) -> Result<(), McpError> {
        let ping_unsupported = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ping_unsupported;
        let advertises_tools = client
            .initialize_result()
            .is_none_or(|result| result.advertises_tools());
        if !ping_unsupported {
            match client.ping().await {
                Ok(()) => return Ok(()),
                Err(error) if error.is_method_not_found() => {
                    if !advertises_tools {
                        return Err(error);
                    }
                    self.inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ping_unsupported = true;
                }
                Err(error) if error.is_timeout() && advertises_tools => {
                    if client.list_tools().await.is_err() {
                        return Err(error);
                    }
                    self.inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ping_unsupported = true;
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
        let client = Arc::clone(client);
        tokio::time::timeout(
            Duration::from_secs_f64(client.config().tool_timeout.as_secs_f64().min(30.0)),
            client.list_tools(),
        )
        .await
        .map_err(|_| McpError::Timeout {
            method: "tools/list".to_owned(),
            timeout: Duration::from_secs(30),
        })?
        .map(|_| ())
    }

    /// Run one keepalive probe now and record its outcome.
    pub async fn keepalive(&self) -> Result<(), McpError> {
        let now = self.timers.now();
        let Some(client) = self.client() else {
            return Err(McpError::Closed(format!(
                "MCP server '{}' is not connected",
                self.name
            )));
        };
        match self.keepalive_probe_client(&client).await {
            Ok(()) => {
                self.record_success(now);
                Ok(())
            }
            Err(error) => {
                self.record_failure(now);
                Err(error)
            }
        }
    }

    /// Deterministic maintenance tick evaluated at monotonic timestamp `now`. Performs the
    /// scheduled keepalive/recycle/parked-probe action (if due) and returns what happened.
    pub async fn run_maintenance(&self, now: Duration) -> MaintenanceAction {
        // 1. Stdio idle/max-lifetime recycle (never while an RPC is in flight).
        if self.state() == SupervisorState::Connected
            && let Some(reason) = self.recycle_reason(now)
        {
            let client = {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.state = SupervisorState::Dormant;
                inner.park_reason = Some(format!("recycled: {reason}"));
                inner.next_probe_at = None;
                inner.client.take()
            };
            if let Some(client) = client
                && let Ok(mut client) = Arc::try_unwrap(client)
            {
                client.shutdown().await;
            }
            self.publish_snapshot(SnapshotChange::StateChanged);
            return MaintenanceAction::Recycled(reason.to_owned());
        }
        // 2. Parked server: self-probe when the backoff deadline has elapsed.
        if self.state() == SupervisorState::Parked {
            let due = self
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next_probe_at
                .is_some_and(|probe| now >= probe);
            if !due {
                return MaintenanceAction::Idle;
            }
            if !self.config_allows_probe() {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.next_probe_at =
                    Some(now + self.parked_probe_delay(inner.parked_probe_failures));
                drop(inner);
                self.publish_snapshot(SnapshotChange::StateChanged);
                return MaintenanceAction::ConfigDisabled;
            }
            match self.reconnect().await {
                Ok(()) => {
                    let mut inner = self
                        .inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.parked_probe_failures = 0;
                    inner.park_reason = None;
                    inner.next_probe_at = None;
                    drop(inner);
                    self.publish_snapshot(SnapshotChange::Updated);
                    return MaintenanceAction::Revived;
                }
                Err(error) => {
                    let mut inner = self
                        .inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.parked_probe_failures = inner.parked_probe_failures.saturating_add(1);
                    inner.next_probe_at =
                        Some(now + self.parked_probe_delay(inner.parked_probe_failures));
                    drop(inner);
                    self.publish_snapshot(SnapshotChange::StateChanged);
                    return MaintenanceAction::ProbeFailed(error.to_string());
                }
            }
        }
        // 3. Connected: keepalive when configured/defaulted for remote servers and due.
        if self.state() == SupervisorState::Connected {
            let keepalive = self.config.lifecycle.keepalive_interval.or_else(|| {
                self.config
                    .is_http()
                    .then_some(self.policy.default_keepalive)
            });
            let Some(interval) = keepalive else {
                return MaintenanceAction::Idle;
            };
            let (last_activity, has_client) = {
                let inner = self
                    .inner
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (inner.last_activity, inner.client.is_some())
            };
            if !has_client || now < last_activity + interval {
                return MaintenanceAction::Idle;
            }
            if self.in_flight.load(Ordering::SeqCst) > 0 {
                return MaintenanceAction::Idle;
            }
            let Some(client) = self.client() else {
                return MaintenanceAction::Idle;
            };
            return match self.keepalive_probe_client(&client).await {
                Ok(()) => {
                    self.record_success(now);
                    MaintenanceAction::KeepaliveOk
                }
                Err(error) => {
                    self.record_failure(now);
                    let message = error.to_string();
                    // A failed keepalive triggers a reconnect (suspect -> degraded).
                    let _ = self.reconnect_with(false).await;
                    MaintenanceAction::KeepaliveFailed(message)
                }
            };
        }
        MaintenanceAction::Idle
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
                self.publish_snapshot(SnapshotChange::Updated);
            }
            Err(error) => {
                let mut inner = self
                    .inner
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inner.error = Some(error.to_string());
                drop(inner);
                self.publish_snapshot(SnapshotChange::StateChanged);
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
            drop(inner);
            self.publish_snapshot(SnapshotChange::Updated);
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
            drop(inner);
            self.publish_snapshot(SnapshotChange::Updated);
        }
    }

    /// Reconnect with the configured initial/reconnect retry policy and refresh discovery.
    /// Explicit reconnect closes the circuit breaker and resets failure counters; auto-reconnect
    /// preserves breaker state until a tool call succeeds. Exhausting the configured reconnect
    /// budget parks the server with backoff.
    pub async fn reconnect(&self) -> Result<(), McpError> {
        self.reconnect_with(true).await
    }

    async fn reconnect_with(&self, reset_breaker: bool) -> Result<(), McpError> {
        if let Some(old) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            old.abort();
        }
        let now = self.timers.now();
        let old_client = {
            let mut inner = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.reconnect_attempts += 1;
            inner.ping_unsupported = false;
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
                if reset_breaker {
                    inner.circuit_failures = 0;
                    inner.circuit_open_until = None;
                    inner.consecutive_failures = 0;
                }
                inner.ping_unsupported = false;
                inner.lifecycle_started = now;
                inner.last_activity = now;
                inner.session_proven = false;
                inner.park_reason = None;
                inner.next_probe_at = None;
            }
            write_cache_for(&self.name, &self.config, &client, &tools);
            Ok::<(), McpError>(())
        }
        .await;
        match attempt {
            Ok(()) => {
                self.start_watcher();
                self.start_event_refresh_task();
                self.publish_snapshot(SnapshotChange::Updated);
                Ok(())
            }
            Err(error) => {
                let (should_park, reason, parked_failures) = {
                    let mut inner = self
                        .inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.state = SupervisorState::Failed;
                    inner.client = None;
                    inner.error = Some(error.to_string());
                    inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
                    inner.circuit_failures = inner.circuit_failures.saturating_add(1);
                    game_over_check(self, &mut inner)
                };
                if should_park {
                    self.park(&reason, now);
                    let mut inner = self
                        .inner
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.parked_probe_failures = parked_failures;
                    inner.next_probe_at = Some(now + self.parked_probe_delay(parked_failures));
                }
                self.publish_snapshot(SnapshotChange::StateChanged);
                Err(error)
            }
        }
    }

    async fn ensure_connected_for_call(&self) -> Result<Arc<McpClient>, McpError> {
        let now = self.timers.now();
        self.circuit_check(now)?;
        match self.state() {
            SupervisorState::Parked => {
                return Err(McpError::Closed(format!(
                    "MCP server '{}' is parked: {}",
                    self.name,
                    self.snapshot()
                        .park_reason
                        .unwrap_or_else(|| "waiting for revival".to_owned())
                )));
            }
            SupervisorState::Dormant => {
                self.reconnect_with(false).await?;
            }
            _ => {}
        }
        let mut client = self.client().ok_or_else(|| {
            McpError::Closed(format!("MCP server '{}' is not connected", self.name))
        })?;
        if client.is_closed() {
            self.reconnect_with(false).await?;
            client = self.client().ok_or_else(|| {
                McpError::Closed(format!("MCP server '{}' is not connected", self.name))
            })?;
        }
        Ok(client)
    }

    /// Call one tool, reconnecting once if the transport is closed or fails transiently.
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value, McpError> {
        let _guard = InFlightGuard::new(Arc::clone(&self.in_flight));
        let client = self.ensure_connected_for_call().await?;
        match client.call_tool(tool_name, arguments.clone()).await {
            Ok(result) => {
                self.record_success(self.timers.now());
                let rendered = result.render_for_model_with_cache(&self.name, client.blob_cache());
                Ok(serde_json::from_str(&rendered).unwrap_or(Value::String(rendered)))
            }
            Err(error) if !error.is_permanent() => {
                self.record_failure(self.timers.now());
                self.reconnect_with(false).await?;
                let client = self.client().ok_or_else(|| {
                    McpError::Closed(format!("MCP server '{}' is not connected", self.name))
                })?;
                match client.call_tool(tool_name, arguments).await {
                    Ok(result) => {
                        self.record_success(self.timers.now());
                        let rendered =
                            result.render_for_model_with_cache(&self.name, client.blob_cache());
                        Ok(serde_json::from_str(&rendered).unwrap_or(Value::String(rendered)))
                    }
                    Err(error) => {
                        self.record_failure(self.timers.now());
                        Err(error)
                    }
                }
            }
            Err(error) => {
                self.record_failure(self.timers.now());
                Err(error)
            }
        }
    }

    /// Raw MCP tool call result (unrendered, for embedders/tests).
    pub async fn call_tool_raw(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<super::content::CallToolResult, McpError> {
        let _guard = InFlightGuard::new(Arc::clone(&self.in_flight));
        let client = self.ensure_connected_for_call().await?;
        match client.call_tool(tool_name, arguments).await {
            Ok(result) => {
                self.record_success(self.timers.now());
                Ok(result)
            }
            Err(error) => {
                self.record_failure(self.timers.now());
                Err(error)
            }
        }
    }

    pub async fn shutdown(&self) {
        if let Some(task) = self
            .event_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        if let Some(task) = self
            .lifecycle_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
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
        self.publish_snapshot(SnapshotChange::Shutdown);
    }
}

/// Decide whether repeated reconnect failures should park the server.
fn game_over_check(server: &SupervisedServer, inner: &mut SupervisedInner) -> (bool, String, u32) {
    let budget = server.config.lifecycle.max_reconnect_retries;
    if inner.consecutive_failures > budget {
        (
            true,
            format!(
                "reconnect budget exhausted after {} consecutive failures",
                inner.consecutive_failures
            ),
            inner.parked_probe_failures.saturating_add(1),
        )
    } else {
        (false, String::new(), inner.parked_probe_failures)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_supervised(
    name: &str,
    config: &ServerConfig,
    options: ClientOptions,
    client: McpClient,
    timers: Arc<dyn SupervisorTimers>,
    policy: SupervisorPolicy,
    tools: Vec<ListedTool>,
    resources: Vec<ListedResource>,
    prompts: Vec<ListedPrompt>,
    profile: Option<PathBuf>,
    hub: Option<Arc<SnapshotHub>>,
) -> Arc<SupervisedServer> {
    let now = timers.now();
    Arc::new(SupervisedServer {
        name: name.to_owned(),
        config: config.clone(),
        options,
        timers,
        policy,
        inner: Arc::new(RwLock::new(SupervisedInner {
            state: SupervisorState::Connected,
            generation: 1,
            client: Some(Arc::new(client)),
            tools,
            resources,
            prompts,
            error: None,
            reconnect_attempts: 0,
            consecutive_failures: 0,
            circuit_failures: 0,
            circuit_open_until: None,
            session_proven: false,
            ping_unsupported: false,
            last_activity: now,
            lifecycle_started: now,
            parked_probe_failures: 0,
            park_reason: None,
            next_probe_at: None,
        })),
        watcher: Mutex::new(None),
        lifecycle_task: Mutex::new(None),
        event_task: Mutex::new(None),
        in_flight: Arc::new(AtomicU32::new(0)),
        profile,
        hub,
    })
}

/// Construct a supervised server from an already connected client (tests/embedders).
pub async fn supervised_from_client(
    name: &str,
    config: &ServerConfig,
    options: ClientOptions,
    client: McpClient,
) -> Arc<SupervisedServer> {
    let (tools, resources, prompts) = discover_client(&client).await;
    let server = build_supervised(
        name,
        config,
        options,
        client,
        Arc::new(SystemSupervisorTimers),
        SupervisorPolicy::default(),
        tools.clone(),
        resources,
        prompts,
        None,
        None,
    );
    if let Some(client) = server.client() {
        write_cache_for(&server.name, &server.config, &client, &tools);
    }
    server.start_watcher();
    server.start_lifecycle_task();
    server.start_event_refresh_task();
    server
}

#[allow(clippy::too_many_arguments)]
async fn supervised_from_client_with_timers(
    name: &str,
    config: &ServerConfig,
    options: ClientOptions,
    client: McpClient,
    timers: Arc<dyn SupervisorTimers>,
    policy: SupervisorPolicy,
    profile: Option<PathBuf>,
    hub: Option<Arc<SnapshotHub>>,
) -> Arc<SupervisedServer> {
    let (tools, resources, prompts) = discover_client(&client).await;
    let server = build_supervised(
        name,
        config,
        options,
        client,
        timers,
        policy,
        tools.clone(),
        resources,
        prompts,
        profile,
        hub,
    );
    if let Some(client) = server.client() {
        write_cache_for(&server.name, &server.config, &client, &tools);
    }
    server.start_watcher();
    server.start_lifecycle_task();
    server.start_event_refresh_task();
    server.publish_snapshot(SnapshotChange::Connected);
    server
}

impl SupervisedServer {
    #[allow(clippy::too_many_arguments)]
    async fn connect_named(
        name: String,
        config: ServerConfig,
        options: ClientOptions,
        timers: Arc<dyn SupervisorTimers>,
        policy: SupervisorPolicy,
        profile: Option<PathBuf>,
        hub: Option<Arc<SnapshotHub>>,
    ) -> Result<Arc<Self>, McpError> {
        let client =
            McpClient::connect_with_retry_and_options(name.clone(), &config, options.clone())
                .await?;
        Ok(supervised_from_client_with_timers(
            &name, &config, options, client, timers, policy, profile, hub,
        )
        .await)
    }
}

struct SupervisorInner {
    servers: Mutex<BTreeMap<String, Arc<SupervisedServer>>>,
    configs: Mutex<BTreeMap<String, ServerConfig>>,
    options: Mutex<ClientOptions>,
    policy: Mutex<SupervisorPolicy>,
    timers: Arc<dyn SupervisorTimers>,
    /// Per-server connect retry cooldown: `(consecutive_failures, retry_after_monotonic)`.
    connect_state: Mutex<BTreeMap<String, (u32, Option<Duration>)>>,
    hub: Arc<SnapshotHub>,
    owner_profile: Mutex<Option<PathBuf>>,
    ownership: Arc<OwnershipLedger>,
    /// Explicit supervisor response-cache bounds; `None` reads `mcp.response_cache` from the
    /// owner profile's config.yaml (falling back to defaults).
    response_cache_config: Mutex<Option<ResponseCacheConfig>>,
}

impl SupervisorInner {
    fn effective_response_cache_config(
        &self,
        profile: Option<&std::path::Path>,
    ) -> ResponseCacheConfig {
        if let Some(explicit) = self
            .response_cache_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return explicit;
        }
        profile
            .map(response_cache_config_for_profile)
            .unwrap_or_default()
    }
    fn connect_cooldown_remaining(&self, name: &str) -> Option<Duration> {
        let state = self
            .connect_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_, retry_after) = state.get(name)?;
        let now = self.timers.now();
        retry_after
            .filter(|deadline| *deadline > now)
            .map(|deadline| deadline - now)
    }

    fn record_connect_failure(&self, name: &str) {
        let policy = self
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let now = self.timers.now();
        let mut state = self
            .connect_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.entry(name.to_owned()).or_insert((0, None));
        entry.0 = entry.0.saturating_add(1);
        let base = policy.connect_retry_base.as_secs_f64().max(0.0);
        let max = policy.connect_retry_max.as_secs_f64().max(base);
        let delay = (base * 2.0_f64.powi(entry.0.saturating_sub(1).min(20) as i32)).min(max);
        entry.1 = Some(now + Duration::from_secs_f64(delay));
    }

    fn clear_connect_failure(&self, name: &str) {
        self.connect_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }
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
        Self::with_timers(Arc::new(SystemSupervisorTimers))
    }

    /// Build a supervisor with an injectable timer/clock seam (tests / embedders).
    pub fn with_timers(timers: Arc<dyn SupervisorTimers>) -> Self {
        Self::with_timers_and_hub(timers, Arc::new(SnapshotHub::new()))
    }

    /// Build a supervisor with an injectable snapshot hub: pass [`super::snapshot_hub::global_snapshot_hub`]
    /// for a process-wide push registry.
    pub fn with_timers_and_hub(timers: Arc<dyn SupervisorTimers>, hub: Arc<SnapshotHub>) -> Self {
        Self::with_timers_hub_and_ownership(timers, hub, Arc::new(OwnershipLedger::new()))
    }

    /// Build a supervisor with an injectable ownership ledger (for example a durable
    /// [`OwnershipLedger::with_store`]).
    pub fn with_timers_hub_and_ownership(
        timers: Arc<dyn SupervisorTimers>,
        hub: Arc<SnapshotHub>,
        ownership: Arc<OwnershipLedger>,
    ) -> Self {
        Self {
            inner: Arc::new(SupervisorInner {
                servers: Mutex::new(BTreeMap::new()),
                configs: Mutex::new(BTreeMap::new()),
                options: Mutex::new(ClientOptions::default()),
                policy: Mutex::new(SupervisorPolicy::default()),
                timers,
                connect_state: Mutex::default(),
                hub,
                owner_profile: Mutex::new(None),
                ownership,
                response_cache_config: Mutex::new(None),
            }),
        }
    }

    /// Build a supervisor whose ownership/adoption ledger persists to each owner profile's
    /// `cache/mcp_ownership.json` and hydrates on restart.
    pub fn with_durable_ownership(hub: Arc<SnapshotHub>) -> Self {
        Self::with_timers_hub_and_ownership(
            Arc::new(SystemSupervisorTimers),
            hub,
            Arc::new(OwnershipLedger::with_store(Arc::new(
                super::ownership::FileOwnershipStore::new(),
            ))),
        )
    }

    /// Build a supervisor over an injectable snapshot hub with real timers.
    pub fn with_hub(hub: Arc<SnapshotHub>) -> Self {
        Self::with_timers_and_hub(Arc::new(SystemSupervisorTimers), hub)
    }

    /// The snapshot push registry this supervisor publishes to.
    pub fn snapshot_hub(&self) -> Arc<SnapshotHub> {
        Arc::clone(&self.inner.hub)
    }

    /// Subscribe to snapshot push events; dropping the returned guard unsubscribes.
    pub fn subscribe_snapshots(&self, callback: SnapshotCallback) -> SnapshotSubscription {
        let hub = Arc::clone(&self.inner.hub);
        hub.subscribe(callback)
    }

    /// Set the profile that owns connections managed by this supervisor. When set, connects
    /// register in the ownership ledger and snapshot events carry the profile.
    pub fn set_owner_profile(&self, profile: Option<PathBuf>) {
        *self
            .inner
            .owner_profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = profile;
    }

    pub fn owner_profile(&self) -> Option<PathBuf> {
        self.inner
            .owner_profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The per-profile connection ownership/adoption ledger.
    pub fn ownership_ledger(&self) -> Arc<OwnershipLedger> {
        Arc::clone(&self.inner.ownership)
    }

    /// Adopt this supervisor's owned connection for `profile` when the identity digest matches.
    pub fn adopt_connection(
        &self,
        profile: &std::path::Path,
        name: &str,
        identity: &str,
    ) -> Result<ConnectionOwnership, OwnershipError> {
        let owner = self.owner_profile().ok_or(OwnershipError::NoOwner)?;
        self.inner.ownership.adopt(&owner, name, profile, identity)
    }

    /// Set the circuit-breaker / keepalive / parking policy for subsequent connects.
    pub fn set_policy(&self, policy: SupervisorPolicy) {
        *self
            .inner
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// Set default client options (sampling/elicitation/events handlers) used by subsequent connects.
    pub fn set_options(&self, options: ClientOptions) {
        *self
            .inner
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = options;
    }

    /// Override response-cache bounds for supervisor connections (`None` clears the override and
    /// reads `mcp.response_cache` from the owner profile's config.yaml again).
    pub fn set_response_cache_config(&self, config: Option<ResponseCacheConfig>) {
        *self
            .inner
            .response_cache_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    /// Response-cache bounds used for servers with `response_cache: true` and no per-server
    /// mapping: explicit override, then `mcp.response_cache` from the owner profile.
    pub fn response_cache_config(&self) -> ResponseCacheConfig {
        let profile = self.owner_profile();
        self.inner
            .effective_response_cache_config(profile.as_deref())
    }

    /// Resolve the effective client options for one server, attaching a cache when the server
    /// opts in (`response_cache: true`/mapping) and options carry no explicit cache.
    fn options_for_server(
        &self,
        base: &ClientOptions,
        config: &ServerConfig,
        profile: Option<&std::path::Path>,
    ) -> ClientOptions {
        let cache_config = config
            .response_cache_config
            .clone()
            .unwrap_or_else(|| self.inner.effective_response_cache_config(profile));
        options_with_response_cache(base, config, &cache_config, profile)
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

    /// Clear one server's connect retry cooldown (explicit reload/retry).
    pub fn reset_connect_cooldown(&self, name: &str) {
        self.inner.clear_connect_failure(name);
    }

    /// Consecutive failed connect attempts recorded for `name` since its last success.
    pub fn connect_failures(&self, name: &str) -> u32 {
        self.inner
            .connect_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .map_or(0, |(failures, _)| *failures)
    }

    /// Remaining connect retry cooldown, or `None` when a connect is allowed now.
    pub fn connect_cooldown_remaining(&self, name: &str) -> Option<Duration> {
        self.inner.connect_cooldown_remaining(name)
    }

    /// Snapshot all live supervised servers keyed by name.
    pub fn snapshots(&self) -> BTreeMap<String, SupervisedServerSnapshot> {
        self.inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, server)| (name.clone(), server.snapshot()))
            .collect()
    }

    /// Connect one configured server and replace any existing connection of the same name.
    pub async fn connect(&self, name: &str) -> Result<Arc<SupervisedServer>, String> {
        if let Some(remaining) = self.inner.connect_cooldown_remaining(name) {
            return Err(format!(
                "MCP server '{name}' is in connect retry cooldown for {:.1}s",
                remaining.as_secs_f64()
            ));
        }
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
        let policy = self
            .inner
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let timers = Arc::clone(&self.inner.timers);
        let hub = Arc::clone(&self.inner.hub);
        let profile = self.owner_profile();
        let options = self.options_for_server(&options, &config, profile.as_deref());
        let identity = adoption_identity(name, &config);
        if let Some(old) = self.server(name) {
            old.shutdown().await;
        }
        let server = match SupervisedServer::connect_named(
            name.to_owned(),
            config,
            options,
            timers,
            policy,
            profile.clone(),
            Some(hub),
        )
        .await
        {
            Ok(server) => {
                self.inner.clear_connect_failure(name);
                if let Some(profile) = profile.as_deref() {
                    self.inner.ownership.register_owner(profile, name, identity);
                }
                server
            }
            Err(error) => {
                self.inner.record_connect_failure(name);
                return Err(error.to_string());
            }
        };
        self.inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_owned(), Arc::clone(&server));
        Ok(server)
    }

    /// Connect all registered servers with at most `max_concurrent` in flight. Results are
    /// returned in server-name order; one failure never aborts the others. Servers inside
    /// their connect retry cooldown are skipped without spawning.
    pub async fn connect_all(&self, max_concurrent: usize) -> Vec<(String, Result<(), String>)> {
        let entries: Vec<(String, ServerConfig)> = self
            .inner
            .configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        let base_options = self
            .inner
            .options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let policy = self
            .inner
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let timers = Arc::clone(&self.inner.timers);
        let semaphore = Arc::new(Semaphore::new(max_concurrent.max(1)));
        let mut handles = Vec::new();
        let mut results = Vec::new();
        for (name, config) in entries {
            if let Some(remaining) = self.inner.connect_cooldown_remaining(&name) {
                results.push((
                    name.clone(),
                    Err(format!(
                        "MCP server '{name}' is in connect retry cooldown for {:.1}s",
                        remaining.as_secs_f64()
                    )),
                ));
                continue;
            }
            let semaphore = Arc::clone(&semaphore);
            let inner = Arc::clone(&self.inner);
            let policy = policy.clone();
            let timers = Arc::clone(&timers);
            let profile = self.owner_profile();
            let options = self.options_for_server(&base_options, &config, profile.as_deref());
            let hub = Arc::clone(&self.inner.hub);
            let identity = adoption_identity(&name, &config);
            handles.push(tokio::spawn(async move {
                let _permit = semaphore.acquire().await;
                let result = match SupervisedServer::connect_named(
                    name.clone(),
                    config,
                    options,
                    timers,
                    policy,
                    profile.clone(),
                    Some(hub),
                )
                .await
                {
                    Ok(server) => {
                        inner.clear_connect_failure(&name);
                        let old = inner
                            .servers
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(name.clone(), server);
                        if let Some(old) = old {
                            old.shutdown().await;
                        }
                        if let Some(profile) = profile.as_deref() {
                            inner.ownership.register_owner(profile, &name, identity);
                        }
                        Ok(())
                    }
                    Err(error) => {
                        inner.record_connect_failure(&name);
                        Err(error.to_string())
                    }
                };
                (name, result)
            }));
        }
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
        self.inner.clear_connect_failure(name);
        match server.reconnect().await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.inner.record_connect_failure(name);
                Err(error.to_string())
            }
        }
    }

    /// Reconnect every live server with a bounded concurrency cap, isolating failures.
    pub async fn reconnect_all(&self, max_concurrent: usize) -> Vec<(String, Result<(), String>)> {
        let servers: Vec<(String, Arc<SupervisedServer>)> = {
            let guard = self
                .inner
                .servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .map(|(name, server)| (name.clone(), Arc::clone(server)))
                .collect()
        };
        let semaphore = Arc::new(Semaphore::new(max_concurrent.max(1)));
        let mut handles = Vec::new();
        for (name, server) in servers {
            let semaphore = Arc::clone(&semaphore);
            let inner = Arc::clone(&self.inner);
            handles.push(tokio::spawn(async move {
                let _permit = semaphore.acquire().await;
                let result = match server.reconnect().await {
                    Ok(()) => {
                        inner.clear_connect_failure(&name);
                        Ok(())
                    }
                    Err(error) => {
                        inner.record_connect_failure(&name);
                        Err(error.to_string())
                    }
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
                    Err(format!("supervisor reconnect task failed: {error}")),
                )),
            }
        }
        results.sort_by(|left, right| left.0.cmp(&right.0));
        results
    }

    /// Remove one server from the supervisor (config and live connection).
    pub async fn remove_server(&self, name: &str) -> bool {
        self.inner.clear_connect_failure(name);
        let removed_config = self
            .inner
            .configs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name)
            .is_some();
        let removed_server = self
            .inner
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
        if let Some(server) = removed_server {
            let snapshot = server.snapshot();
            server.shutdown().await;
            publish_snapshot_value(
                &Some(Arc::clone(&self.inner.hub)),
                &self.owner_profile(),
                name,
                SnapshotChange::Removed,
                snapshot,
            );
            if let Some(profile) = self.owner_profile().as_deref() {
                let _ = self.inner.ownership.remove_owner(profile, name);
            }
            return true;
        }
        removed_config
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
        if let Some(profile) = self.owner_profile().as_deref() {
            let _ = self.inner.ownership.remove_profile(profile);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{InMemoryServer, InMemoryTransport};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn next_message(server: &InMemoryServer) -> Value {
        tokio::time::timeout(Duration::from_secs(2), server.recv_json())
            .await
            .expect("timed out waiting for client frame")
            .expect("client closed before sending frame")
    }

    fn respond(server: &InMemoryServer, request: &Value, result: Value) {
        server.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": result,
        }));
    }

    #[test]
    fn supervisor_cache_config_reads_profile_yaml_and_explicit_override() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        std::fs::write(
            profile.join("config.yaml"),
            "mcp:\n  response_cache:\n    ttl_secs: 45\n    max_entries: 12\n    max_value_chars: 4096\n",
        )
        .unwrap();
        let supervisor = McpSupervisor::new();
        assert_eq!(
            supervisor.response_cache_config(),
            ResponseCacheConfig::default()
        );
        supervisor.set_owner_profile(Some(profile.to_path_buf()));
        assert_eq!(
            supervisor.response_cache_config(),
            ResponseCacheConfig {
                ttl_secs: 45.0,
                max_entries: 12,
                max_value_chars: 4096,
            }
        );
        let explicit = ResponseCacheConfig {
            ttl_secs: 3.0,
            max_entries: 2,
            max_value_chars: 100,
        };
        supervisor.set_response_cache_config(Some(explicit.clone()));
        assert_eq!(supervisor.response_cache_config(), explicit);
        supervisor.set_response_cache_config(None);
        assert_eq!(supervisor.response_cache_config().ttl_secs, 45.0);

        let mut config = ServerConfig::for_command("in-memory");
        assert!(
            options_with_response_cache(
                &ClientOptions::default(),
                &config,
                &explicit,
                Some(profile)
            )
            .response_cache
            .is_none()
        );
        config.response_cache = true;
        let options =
            supervisor.options_for_server(&ClientOptions::default(), &config, Some(profile));
        assert!(options.response_cache.is_some());
        let explicit_cache: Arc<dyn McpResponseCache> =
            Arc::new(MemoryResponseCache::new(explicit));
        let base = ClientOptions {
            response_cache: Some(Arc::clone(&explicit_cache)),
            ..ClientOptions::default()
        };
        let untouched =
            options_with_response_cache(&base, &config, &ResponseCacheConfig::default(), None);
        assert!(Arc::ptr_eq(
            untouched.response_cache.as_ref().unwrap(),
            &explicit_cache
        ));
    }

    #[tokio::test]
    async fn supervisor_cache_options_cache_resource_reads_with_memory_and_profile_cache() {
        let directory = tempfile::tempdir().unwrap();
        let cases: [Option<&std::path::Path>; 2] = [None, Some(directory.path())];
        for profile in cases {
            let mut config = ServerConfig::for_command("in-memory");
            config.response_cache = true;
            config.connect_timeout = Duration::from_secs(2);
            config.tool_timeout = Duration::from_secs(2);
            let cache_config = ResponseCacheConfig {
                ttl_secs: 30.0,
                max_entries: 8,
                max_value_chars: 4096,
            };
            let options = options_with_response_cache(
                &ClientOptions::default(),
                &config,
                &cache_config,
                profile,
            );
            assert!(options.response_cache.is_some());

            let calls = Arc::new(AtomicUsize::new(0));
            let (transport, server) = InMemoryTransport::pair();
            let server_task = tokio::spawn({
                let server = Arc::clone(&server);
                let calls = Arc::clone(&calls);
                async move {
                    let init = next_message(&server).await;
                    assert_eq!(init["method"], "initialize");
                    respond(
                        &server,
                        &init,
                        json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {"resources": {}},
                            "serverInfo": {"name": "cache-fake"}
                        }),
                    );
                    let initialized = next_message(&server).await;
                    assert_eq!(initialized["method"], "notifications/initialized");
                    while let Some(message) = server.recv_json().await {
                        if message["method"] == "resources/read" {
                            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                            let uri = message["params"]["uri"].as_str().unwrap_or("");
                            respond(
                                &server,
                                &message,
                                json!({"contents": [{"uri": uri, "text": format!("call-{call}")}]}),
                            );
                        }
                    }
                }
            });
            let mut client =
                McpClient::connect_with_transport("cache-srv", &config, transport, options)
                    .await
                    .unwrap();
            let first = client.read_resource("file:///doc").await.unwrap();
            let second = client.read_resource("file:///doc").await.unwrap();
            assert_eq!(
                first.render_for_model("cache-srv"),
                second.render_for_model("cache-srv")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "profile={profile:?}");
            client.shutdown().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), server_task)
                .await
                .expect("server task did not finish");
            if let Some(profile) = profile {
                assert!(profile.join("cache/mcp_response_cache.json").is_file());
            }
        }
    }
}
