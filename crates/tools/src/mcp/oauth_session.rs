//! Session-backed interactive OAuth flows for gateway/RPC clients.
//!
//! Bounded port of upstream `tui_gateway/mcp_oauth_sessions.py` +
//! `tools/connectors/mcp_oauth.py`: a flow starts in the background, publishes its
//! authorization URL for the client to open, and can be polled, cancelled, or fed a
//! client-captured redirect (`code`/`state`/`error`/`iss`) through the paste seam.
//! Sessions are owned by `(profile, server)` so one profile cannot poll or cancel another's
//! flow; tokens are persisted by the shared `TokenStorage` only on a successful grant.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::config::OAuthConfig;
use super::content::sanitize_error;
use super::manage;
use super::oauth::{
    self, AuthorizationPrompt, AuthorizationPromptFn, PasteCallbackFn, TokenStorage, now_unix,
};
use super::oauth_flow_store::{
    FileOAuthFlowStore, OAuthFlowRecord, OAuthFlowStore, normalize_discovery_error,
    normalize_flow_tools,
};
use super::oauth_lease::{
    FileOAuthFlowLeaseStore, FlowLeaseError, FlowLeaseGuard, OAuthFlowLease, OAuthFlowLeaseStore,
    new_flow_lease_owner,
};

pub const FLOW_TTL_SECS: f64 = 900.0;
pub const MAX_PENDING_FLOWS: usize = 12;
const AUTH_URL_TIMEOUT: Duration = Duration::from_secs(30);
const INTERRUPTED_FLOW_ERROR: &str =
    "OAuth flow was interrupted before completion; start a new login";

/// Post-login discovery outcome attached to an approved flow (`tools` are bounded
/// `{name, description}` rows; `discovery_error` means authorized but tools unavailable).
/// `rollback` requests restoring the pre-flow token/client snapshot when the probe never
/// initialized the server (fail closed; the flow becomes an error).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlowApprovalOutcome {
    pub tools: Vec<Value>,
    pub discovery_error: Option<String>,
    pub rollback: bool,
}

/// Injectable post-login hook run once tokens are persisted. The default implementation adopts
/// `auth: oauth` on the saved HTTP entry when needed and probes tools; callers can inject a
/// deterministic handler in tests or for card installs that commit their config after login.
#[async_trait]
pub trait FlowApprovalHandler: Send + Sync {
    async fn after_login(
        &self,
        profile_home: &Path,
        server_name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
    ) -> FlowApprovalOutcome;
}

/// Default post-login discovery: adopt the OAuth marker, probe the configured server and keep
/// tokens even when discovery fails (recording a sanitized `discovery_error` for a later retry).
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoveringFlowApproval;

/// Post-login discovery with the upstream `probe_with_rollback` policy: when the server never
/// completed MCP `initialize`, restore the pre-flow token/client snapshot and fail the flow;
/// a server that initialized but failed tool discovery keeps its grant and reports
/// `discovery_error`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RollbackDiscoveringFlowApproval;

async fn discover_after_login(
    profile_home: &Path,
    server_name: &str,
    rollback_uninitialized: bool,
) -> FlowApprovalOutcome {
    if let Err(error) = manage::adopt_oauth_auth(profile_home, server_name) {
        return FlowApprovalOutcome {
            tools: Vec::new(),
            discovery_error: Some(sanitize_error(&error)),
            rollback: false,
        };
    }
    let configured = manage::configured_servers(profile_home);
    let Some(entry) = configured.get(server_name) else {
        return FlowApprovalOutcome::default();
    };
    match manage::probe_configured_server_with_options(
        profile_home,
        server_name,
        entry,
        None,
        manage::ProbeOptions::login(),
    )
    .await
    {
        Ok(report) => FlowApprovalOutcome {
            tools: report.tool_rows(),
            discovery_error: None,
            rollback: false,
        },
        Err(failure) => FlowApprovalOutcome {
            tools: Vec::new(),
            discovery_error: Some(sanitize_error(&failure.message)),
            rollback: rollback_uninitialized && !failure.initialized,
        },
    }
}

#[async_trait]
impl FlowApprovalHandler for DiscoveringFlowApproval {
    async fn after_login(
        &self,
        profile_home: &Path,
        server_name: &str,
        _server_url: &str,
        _oauth: &OAuthConfig,
    ) -> FlowApprovalOutcome {
        discover_after_login(profile_home, server_name, false).await
    }
}

#[async_trait]
impl FlowApprovalHandler for RollbackDiscoveringFlowApproval {
    async fn after_login(
        &self,
        profile_home: &Path,
        server_name: &str,
        _server_url: &str,
        _oauth: &OAuthConfig,
    ) -> FlowApprovalOutcome {
        discover_after_login(profile_home, server_name, true).await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowStatus {
    Pending,
    Approved,
    Error(String),
}

impl FlowStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Error(_) => "error",
        }
    }

    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
}

struct FlowEntry {
    flow_id: String,
    server_name: String,
    profile_home: PathBuf,
    profile_key: PathBuf,
    auth_url: Mutex<Option<String>>,
    status: Mutex<FlowStatus>,
    created_at: f64,
    callback_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    snapshot: BTreeMap<String, Vec<u8>>,
    storage: TokenStorage,
    store: Arc<dyn OAuthFlowStore>,
    lease: Mutex<Option<Arc<FlowLeaseGuard>>>,
    approval: Arc<dyn FlowApprovalHandler>,
    tools: Mutex<Vec<Value>>,
    discovery_error: Mutex<Option<String>>,
    notify: Notify,
}

impl FlowEntry {
    fn status(&self) -> FlowStatus {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_error_if_pending(&self, message: impl Into<String>) -> bool {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !status.is_pending() {
            return false;
        }
        *status = FlowStatus::Error(message.into());
        drop(status);
        self.notify.notify_waiters();
        true
    }

    fn tools(&self) -> Vec<Value> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn discovery_error(&self) -> Option<String> {
        self.discovery_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn abort_and_restore(&self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        self.callback_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.release_lease();
        self.storage.restore(&self.snapshot, false);
    }

    fn release_lease(&self) {
        if let Some(lease) = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            lease.release();
        }
    }

    fn is_active(&self) -> bool {
        self.status().is_pending()
            && self
                .task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|task| !task.is_finished())
    }

    fn record(&self) -> OAuthFlowRecord {
        let status = self.status();
        let error_message = match &status {
            FlowStatus::Error(message) => Some(message.clone()),
            _ => None,
        };
        OAuthFlowRecord {
            flow_id: self.flow_id.clone(),
            server_name: self.server_name.clone(),
            status: status.as_str().to_owned(),
            authorization_url: self
                .auth_url
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            error_message,
            created_at: self.created_at,
            updated_at: now_unix(),
            tools: normalize_flow_tools(&self.tools()),
            discovery_error: normalize_discovery_error(self.discovery_error().as_deref()),
        }
    }

    fn persist(&self) {
        let _ = self.store.save(&self.profile_home, &self.record());
    }

    fn expected_state(&self) -> Option<String> {
        let authorization_url = self
            .auth_url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let parsed = reqwest::Url::parse(&authorization_url).ok()?;
        parsed
            .query_pairs()
            .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
    }
}

struct FlowTable {
    flows: Mutex<HashMap<String, Arc<FlowEntry>>>,
    hydrated: Mutex<HashSet<PathBuf>>,
}

impl Drop for FlowTable {
    fn drop(&mut self) {
        let flows = std::mem::take(
            &mut *self
                .flows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for entry in flows.into_values() {
            if entry.status().is_pending() {
                entry.set_error_if_pending(INTERRUPTED_FLOW_ERROR);
                entry.abort_and_restore();
                entry.persist();
            } else {
                entry.release_lease();
            }
        }
    }
}

/// Session-backed registry of OAuth flows with durable record snapshots. Shared by gateway RPC
/// handlers; each profile/server pair has at most one active flow. Terminal snapshots survive a
/// restart through the injected [`OAuthFlowStore`], while pre-restart pending flows hydrate as
/// interrupted errors and can never accept a callback.
#[derive(Clone)]
pub struct OAuthFlowRegistry {
    table: Arc<FlowTable>,
    ttl_secs: f64,
    max_pending: usize,
    store: Arc<dyn OAuthFlowStore>,
    leases: Arc<dyn OAuthFlowLeaseStore>,
    approval: Arc<dyn FlowApprovalHandler>,
}

impl Default for OAuthFlowRegistry {
    fn default() -> Self {
        Self::with_limits_store_and_leases(
            FLOW_TTL_SECS,
            MAX_PENDING_FLOWS,
            Arc::new(FileOAuthFlowStore::new()),
            Arc::new(FileOAuthFlowLeaseStore::new()),
        )
    }
}

impl OAuthFlowRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use an injectable flow-record store with the default TTL/cap and file-backed leases.
    pub fn with_store(store: Arc<dyn OAuthFlowStore>) -> Self {
        Self::with_limits_and_store(FLOW_TTL_SECS, MAX_PENDING_FLOWS, store)
    }

    /// Test/tightened construction with explicit TTL and pending cap.
    pub fn with_limits(ttl_secs: f64, max_pending: usize) -> Self {
        Self::with_limits_and_store(ttl_secs, max_pending, Arc::new(FileOAuthFlowStore::new()))
    }

    /// Test/tightened construction with explicit TTL, pending cap and injectable storage.
    pub fn with_limits_and_store(
        ttl_secs: f64,
        max_pending: usize,
        store: Arc<dyn OAuthFlowStore>,
    ) -> Self {
        Self::with_limits_store_and_leases(
            ttl_secs,
            max_pending,
            store,
            Arc::new(FileOAuthFlowLeaseStore::new()),
        )
    }

    /// Full construction with injectable flow-record and cross-process lease stores.
    pub fn with_limits_store_and_leases(
        ttl_secs: f64,
        max_pending: usize,
        store: Arc<dyn OAuthFlowStore>,
        leases: Arc<dyn OAuthFlowLeaseStore>,
    ) -> Self {
        Self::with_limits_store_leases_and_approval(
            ttl_secs,
            max_pending,
            store,
            leases,
            Arc::new(DiscoveringFlowApproval),
        )
    }

    /// Full construction including the post-login discovery/commit handler.
    pub fn with_limits_store_leases_and_approval(
        ttl_secs: f64,
        max_pending: usize,
        store: Arc<dyn OAuthFlowStore>,
        leases: Arc<dyn OAuthFlowLeaseStore>,
        approval: Arc<dyn FlowApprovalHandler>,
    ) -> Self {
        Self {
            table: Arc::new(FlowTable {
                flows: Mutex::new(HashMap::new()),
                hydrated: Mutex::new(HashSet::new()),
            }),
            ttl_secs,
            max_pending,
            store,
            leases,
            approval,
        }
    }

    /// Replace the post-login approval handler (builder style).
    pub fn with_approval_handler(mut self, approval: Arc<dyn FlowApprovalHandler>) -> Self {
        self.approval = approval;
        self
    }

    /// Inspect the active cross-process lease for a profile/server, if one is held.
    pub fn active_flow_lease(
        &self,
        profile_home: &Path,
        server_name: &str,
    ) -> Option<OAuthFlowLease> {
        self.leases
            .active(profile_home, server_name, now_unix())
            .ok()
            .flatten()
    }

    fn flows(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<FlowEntry>>> {
        self.table
            .flows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn gc(&self) {
        let cutoff = now_unix() - self.ttl_secs;
        let expired: Vec<(String, Arc<FlowEntry>)> = {
            let mut flows = self.flows();
            let keys: Vec<String> = flows
                .iter()
                .filter(|(_, entry)| entry.created_at < cutoff)
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| flows.remove(&key).map(|entry| (key, entry)))
                .collect()
        };
        for (key, entry) in expired {
            if entry.status().is_pending() {
                entry.abort_and_restore();
            } else {
                entry.release_lease();
            }
            let _ = self.store.remove(&entry.profile_home, &key);
        }
    }

    /// Load persisted flow snapshots for a profile once per registry instance. Terminal records
    /// (approved/error) are restored so status polling keeps working across restarts; a record
    /// still marked pending was interrupted by the restart and is converted to a fail-closed
    /// error with its old authorization URL dropped (its in-memory PKCE/callback state is gone).
    fn hydrate_profile(&self, profile_home: &Path) {
        let key = profile_key(profile_home);
        {
            let mut hydrated = self
                .table
                .hydrated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !hydrated.insert(key.clone()) {
                return;
            }
        }
        let records = match self.store.load(profile_home) {
            Ok(records) => records,
            Err(_) => {
                self.table
                    .hydrated
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
                return;
            }
        };
        let cutoff = now_unix() - self.ttl_secs;
        let approval = Arc::clone(&self.approval);
        for record in records {
            if record.validate().is_err() {
                let _ = self.store.remove(profile_home, &record.flow_id);
                continue;
            }
            if record.created_at < cutoff {
                let _ = self.store.remove(profile_home, &record.flow_id);
                continue;
            }
            let mut flows = self.flows();
            if flows.contains_key(&record.flow_id) {
                continue;
            }
            let interrupted = record.status == "pending";
            let status = match record.status.as_str() {
                "approved" => FlowStatus::Approved,
                "error" => FlowStatus::Error(
                    record
                        .error_message
                        .clone()
                        .filter(|message| !message.trim().is_empty())
                        .unwrap_or_else(|| "MCP OAuth flow failed".to_owned()),
                ),
                _ => FlowStatus::Error(INTERRUPTED_FLOW_ERROR.to_owned()),
            };
            let auth_url = if interrupted {
                None
            } else {
                record.authorization_url.clone()
            };
            let tools = if interrupted {
                Vec::new()
            } else {
                normalize_flow_tools(&record.tools)
            };
            let discovery_error = if interrupted {
                None
            } else {
                normalize_discovery_error(record.discovery_error.as_deref())
            };
            let entry = Arc::new(FlowEntry {
                flow_id: record.flow_id.clone(),
                server_name: record.server_name.clone(),
                profile_home: profile_home.to_path_buf(),
                profile_key: key.clone(),
                auth_url: Mutex::new(auth_url),
                status: Mutex::new(status),
                created_at: record.created_at,
                callback_tx: Mutex::new(None),
                task: Mutex::new(None),
                snapshot: BTreeMap::new(),
                storage: TokenStorage::new(record.server_name.clone(), Some(profile_home)),
                store: Arc::clone(&self.store),
                lease: Mutex::new(None),
                approval: Arc::clone(&approval),
                tools: Mutex::new(tools),
                discovery_error: Mutex::new(discovery_error),
                notify: Notify::new(),
            });
            flows.insert(record.flow_id.clone(), Arc::clone(&entry));
            drop(flows);
            if interrupted {
                entry.persist();
            }
        }
    }

    /// Start a background PKCE authorization-code flow and return once its authorization URL
    /// has been built. `client_redirect_uri` pins a loopback client-owned callback and disables
    /// the gateway-side listener; the client later relays the code via [`Self::deliver_callback_flow`].
    pub async fn start_flow(
        &self,
        profile_home: &Path,
        server_name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        client_redirect_uri: Option<&str>,
    ) -> Result<FlowStart, String> {
        let callback_redirect = match client_redirect_uri {
            Some(uri) => Some(validate_client_redirect_uri(uri)?),
            None => None,
        };
        self.start_flow_inner(
            profile_home,
            server_name,
            server_url,
            oauth,
            callback_redirect.as_deref(),
            None,
        )
        .await
    }

    /// Like [`Self::start_flow`] but runs `handler` after tokens are persisted (used by
    /// connection-card installs that commit their config only once the login succeeds).
    pub async fn start_flow_with_handler(
        &self,
        profile_home: &Path,
        server_name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        client_redirect_uri: Option<&str>,
        handler: Arc<dyn FlowApprovalHandler>,
    ) -> Result<FlowStart, String> {
        let callback_redirect = match client_redirect_uri {
            Some(uri) => Some(validate_client_redirect_uri(uri)?),
            None => None,
        };
        self.start_flow_inner(
            profile_home,
            server_name,
            server_url,
            oauth,
            callback_redirect.as_deref(),
            Some(handler),
        )
        .await
    }

    /// Start a dashboard-mediated browser PKCE flow whose redirect URI is the dashboard's
    /// public callback route (`/api/mcp/oauth/callback/<server>`). The browser redirect is
    /// delivered by [`Self::deliver_browser_callback`] after constant-time state matching.
    pub async fn start_dashboard_flow(
        &self,
        profile_home: &Path,
        server_name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        redirect_uri: &str,
    ) -> Result<FlowStart, String> {
        let redirect = validate_dashboard_redirect_uri(redirect_uri)?;
        self.start_flow_inner(
            profile_home,
            server_name,
            server_url,
            oauth,
            Some(&redirect),
            None,
        )
        .await
    }

    async fn start_flow_inner(
        &self,
        profile_home: &Path,
        server_name: &str,
        server_url: &str,
        oauth: &OAuthConfig,
        callback_redirect_uri: Option<&str>,
        approval: Option<Arc<dyn FlowApprovalHandler>>,
    ) -> Result<FlowStart, String> {
        self.gc();
        let profile_key = profile_key(profile_home);
        let storage = TokenStorage::new(server_name, Some(profile_home));
        let snapshot = storage.snapshot();
        let session_id = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        {
            let flows = self.flows();
            let active: Vec<&Arc<FlowEntry>> =
                flows.values().filter(|entry| entry.is_active()).collect();
            if active.len() >= self.max_pending {
                return Err("Too many MCP OAuth flows are already in progress".to_owned());
            }
            if active
                .iter()
                .any(|entry| entry.server_name == server_name && entry.profile_key == profile_key)
            {
                return Err(format!(
                    "MCP OAuth for '{server_name}' is already in progress"
                ));
            }
        }
        let lease_owner = new_flow_lease_owner();
        let lease = match self.leases.acquire(
            profile_home,
            server_name,
            &lease_owner,
            now_unix(),
            self.ttl_secs.max(1.0),
        ) {
            Ok(lease) => lease,
            Err(FlowLeaseError::Busy) => {
                return Err(format!(
                    "MCP OAuth for '{server_name}' is already in progress"
                ));
            }
            Err(FlowLeaseError::Storage(message)) => {
                return Err(format!(
                    "could not reserve MCP OAuth flow for '{server_name}': {}",
                    sanitize_error(&message)
                ));
            }
        };
        let lease_guard = Arc::new(FlowLeaseGuard::new(
            Arc::clone(&self.leases),
            profile_home,
            server_name,
            lease.owner.clone(),
        ));
        let mut effective = oauth.clone();
        let bind_loopback = if let Some(uri) = callback_redirect_uri {
            effective.redirect_uri = Some(uri.to_owned());
            effective.redirect_port = None;
            false
        } else {
            true
        };

        let (url_tx, url_rx) = oneshot::channel::<AuthorizationPrompt>();
        let url_tx = Arc::new(Mutex::new(Some(url_tx)));
        let prompt: AuthorizationPromptFn = Arc::new(move |prompt: &AuthorizationPrompt| {
            if let Some(sender) = url_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = sender.send(prompt.clone());
            }
            Ok(())
        });
        let (callback_tx, callback_rx) = mpsc::unbounded_channel::<String>();
        let callback_rx = Arc::new(tokio::sync::Mutex::new(callback_rx));
        let paste: PasteCallbackFn = Arc::new(move |_prompt: &AuthorizationPrompt| {
            let receiver = Arc::clone(&callback_rx);
            Box::pin(async move {
                let mut guard = receiver.lock().await;
                Ok(guard.recv().await)
            }) as Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>
        });

        let approval = approval.unwrap_or_else(|| Arc::clone(&self.approval));
        let entry = Arc::new(FlowEntry {
            flow_id: session_id.clone(),
            server_name: server_name.to_owned(),
            profile_home: profile_home.to_path_buf(),
            profile_key,
            auth_url: Mutex::new(None),
            status: Mutex::new(FlowStatus::Pending),
            created_at: now_unix(),
            callback_tx: Mutex::new(Some(callback_tx)),
            task: Mutex::new(None),
            snapshot: snapshot.clone(),
            storage: storage.clone(),
            store: Arc::clone(&self.store),
            lease: Mutex::new(Some(lease_guard)),
            approval,
            tools: Mutex::new(Vec::new()),
            discovery_error: Mutex::new(None),
            notify: Notify::new(),
        });
        self.flows().insert(session_id.clone(), Arc::clone(&entry));
        entry.persist();

        let task_entry = Arc::clone(&entry);
        let task_storage = storage.clone();
        let task_server = server_name.to_owned();
        let task_url = server_url.to_owned();
        let task_oauth = effective;
        let task_profile = profile_home.to_path_buf();
        let task_approval = Arc::clone(&entry.approval);
        let task = tokio::spawn(async move {
            let outcome = oauth::login_authorization_code_with_paste_inner(
                &task_server,
                &task_url,
                &task_oauth,
                &task_storage,
                Some(prompt),
                Some(paste),
                bind_loopback,
            )
            .await;
            match outcome {
                Ok(_) => {
                    if task_storage.has_cached_tokens() {
                        let discovered = task_approval
                            .after_login(&task_profile, &task_server, &task_url, &task_oauth)
                            .await;
                        if discovered.rollback {
                            // The probe never initialized the server: restore the pre-flow token
                            // snapshot and fail the flow closed instead of approving a dead grant.
                            let message = discovered
                                .discovery_error
                                .clone()
                                .filter(|message| !message.trim().is_empty())
                                .unwrap_or_else(|| {
                                    "MCP server did not initialize after login; the new authorization was rolled back".to_owned()
                                });
                            task_storage.restore(&task_entry.snapshot, false);
                            task_entry.release_lease();
                            if task_entry.set_error_if_pending(message) {
                                task_entry.persist();
                            }
                        } else {
                            *task_entry
                                .tools
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                discovered.tools;
                            *task_entry
                                .discovery_error
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                discovered.discovery_error;
                            // Force the next session refresh to reconnect with the new credentials.
                            super::session::invalidate_server_connection(
                                &task_profile,
                                &task_server,
                            );
                            task_entry.release_lease();
                            {
                                let mut status = task_entry
                                    .status
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if status.is_pending() {
                                    *status = FlowStatus::Approved;
                                }
                            }
                            task_entry.persist();
                            task_entry.notify.notify_waiters();
                        }
                    } else {
                        task_entry
                            .set_error_if_pending("OAuth flow finished without obtaining a token");
                        task_entry.persist();
                    }
                }
                Err(error) => {
                    let sanitized = sanitize_error(&error);
                    let message = oauth::humanize_oauth_error(&task_server, &task_url, &sanitized)
                        .unwrap_or(sanitized);
                    if task_entry.set_error_if_pending(message) {
                        task_entry.persist();
                    }
                }
            }
            task_entry.release_lease();
        });
        *entry
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);

        let prompt = match tokio::time::timeout(AUTH_URL_TIMEOUT, url_rx).await {
            Ok(Ok(prompt)) => prompt,
            Ok(Err(_)) => {
                let message = match entry.status() {
                    FlowStatus::Error(message) => message,
                    _ => "MCP OAuth flow failed before authorization".to_owned(),
                };
                entry.set_error_if_pending(message.clone());
                entry.abort_and_restore();
                self.flows().remove(&session_id);
                let _ = self.store.remove(profile_home, &session_id);
                return Err(message);
            }
            Err(_) => {
                entry.set_error_if_pending("Timed out waiting for MCP authorization URL");
                entry.abort_and_restore();
                self.flows().remove(&session_id);
                let _ = self.store.remove(profile_home, &session_id);
                return Err("Timed out waiting for MCP authorization URL".to_owned());
            }
        };
        *entry
            .auth_url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(prompt.authorization_url.clone());
        entry.persist();
        Ok(FlowStart {
            session_id,
            auth_url: prompt.authorization_url,
            flow: "pkce",
        })
    }

    fn lookup(
        &self,
        profile_home: &Path,
        server_name: &str,
        session_id: &str,
    ) -> Result<Arc<FlowEntry>, String> {
        self.gc();
        self.hydrate_profile(profile_home);
        let entry = self
            .flows()
            .get(session_id)
            .cloned()
            .ok_or_else(|| "OAuth session not found or expired".to_owned())?;
        if entry.server_name != server_name {
            return Err("server name mismatch for session".to_owned());
        }
        if entry.profile_key != profile_key(profile_home) {
            return Err("profile mismatch for session".to_owned());
        }
        Ok(entry)
    }

    /// Poll a flow owned by this profile/server. Returns upstream-shaped JSON:
    /// `{session_id, status: pending|approved|error, error_message, auth_url}` plus
    /// `tools`/`tokens_present` on approval.
    pub fn poll_flow(&self, profile_home: &Path, server_name: &str, session_id: &str) -> Value {
        let entry = match self.lookup(profile_home, server_name, session_id) {
            Ok(entry) => entry,
            Err(error) => {
                return json!({
                    "session_id": session_id,
                    "status": "error",
                    "error_message": error,
                    "auth_url": Value::Null,
                });
            }
        };
        let status = entry.status();
        let auth_url = entry
            .auth_url
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let error_message = match &status {
            FlowStatus::Error(message) => Some(message.clone()),
            _ => None,
        };
        let mut value = json!({
            "session_id": session_id,
            "status": status.as_str(),
            "error_message": error_message,
            "auth_url": auth_url,
        });
        if status == FlowStatus::Approved {
            value["tools"] = json!(entry.tools());
            value["discovery_error"] = json!(entry.discovery_error());
            value["tokens_present"] = json!(entry.storage.has_cached_tokens());
        }
        value
    }

    /// Wait until a flow leaves the pending state (approved/error) or disappears, returning the
    /// terminal poll snapshot. Used by background login threads; bounded wakeups even if a status
    /// transition notification races the wait registration.
    pub async fn wait_flow_terminal(
        &self,
        profile_home: &Path,
        server_name: &str,
        session_id: &str,
    ) -> Value {
        loop {
            let entry = match self.lookup(profile_home, server_name, session_id) {
                Ok(entry) => entry,
                Err(_) => return self.poll_flow(profile_home, server_name, session_id),
            };
            if !entry.status().is_pending() {
                return self.poll_flow(profile_home, server_name, session_id);
            }
            let notified = entry.notify.notified();
            if !entry.status().is_pending() {
                continue;
            }
            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }
    }

    /// Cancel a flow owned by this profile/server. An already-approved flow is never revoked.
    pub fn cancel_flow(&self, profile_home: &Path, server_name: &str, session_id: &str) -> Value {
        let entry = match self.lookup(profile_home, server_name, session_id) {
            Ok(entry) => entry,
            Err(error) => {
                return json!({"ok": false, "error_message": error});
            }
        };
        cancel_entry(&entry)
    }

    /// Cancel a dashboard-started flow by its id (no server name in the route). `None` when
    /// the flow is unknown, expired, or owned by another profile.
    pub fn cancel_flow_by_id(&self, profile_home: &Path, session_id: &str) -> Option<Value> {
        self.gc();
        self.hydrate_profile(profile_home);
        let entry = self.flows().get(session_id).cloned()?;
        if entry.profile_key != profile_key(profile_home) {
            return None;
        }
        Some(cancel_entry(&entry))
    }

    /// Dashboard-shaped flow snapshot (`flow_id`, `server_name`, upstream status names,
    /// `authorization_url`, `error`). Never exposes the expected state or response body.
    pub fn snapshot_flow_by_id(
        &self,
        profile_home: &Path,
        session_id: &str,
    ) -> Result<Value, String> {
        self.gc();
        self.hydrate_profile(profile_home);
        let entry = self
            .flows()
            .get(session_id)
            .cloned()
            .ok_or_else(|| "OAuth flow not found or expired".to_owned())?;
        if entry.profile_key != profile_key(profile_home) {
            return Err("OAuth flow not found or expired".to_owned());
        }
        Ok(flow_snapshot(&entry, session_id))
    }

    /// Deliver a browser redirect to the pending dashboard flow for `server_name` after a
    /// constant-time state match. Used by the public dashboard OAuth callback route.
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_browser_callback(
        &self,
        profile_home: &Path,
        server_name: &str,
        code: Option<&str>,
        state: Option<&str>,
        error: Option<&str>,
        iss: Option<&str>,
    ) -> Result<Value, CallbackDeliveryError> {
        self.gc();
        self.hydrate_profile(profile_home);
        let profile_key = profile_key(profile_home);
        let entry = {
            let flows = self.flows();
            flows
                .values()
                .find(|entry| {
                    entry.server_name == server_name
                        && entry.profile_key == profile_key
                        && entry.status().is_pending()
                })
                .cloned()
        }
        .ok_or(CallbackDeliveryError::NotFound)?;
        let expected = entry
            .expected_state()
            .ok_or(CallbackDeliveryError::NotFound)?;
        let supplied = state
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(CallbackDeliveryError::StateMismatch)?;
        let equal = expected.len() == supplied.len()
            && bool::from(expected.as_bytes().ct_eq(supplied.as_bytes()));
        if !equal {
            return Err(CallbackDeliveryError::StateMismatch);
        }
        let encoded =
            encode_callback_pairs(code, state, error, iss).ok_or(CallbackDeliveryError::Invalid)?;
        let sender = entry
            .callback_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or(CallbackDeliveryError::AlreadyReceived)?;
        sender
            .send(encoded)
            .map_err(|_| CallbackDeliveryError::AlreadyReceived)?;
        Ok(json!({"ok": true, "server_name": server_name}))
    }

    /// Relay a client-captured OAuth redirect into a pending flow's paste seam. The
    /// underlying login validates `state`/issuer exactly like the loopback listener.
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_callback_flow(
        &self,
        profile_home: &Path,
        server_name: &str,
        session_id: &str,
        code: Option<&str>,
        state: Option<&str>,
        error: Option<&str>,
        iss: Option<&str>,
    ) -> Value {
        let entry = match self.lookup(profile_home, server_name, session_id) {
            Ok(entry) => entry,
            Err(error) => return json!({"ok": false, "error_message": error}),
        };
        if !entry.status().is_pending() {
            return json!({
                "ok": false,
                "error_message": "OAuth session is no longer awaiting a callback",
            });
        }
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (key, value) in [
            ("code", code),
            ("state", state),
            ("error", error),
            ("iss", iss),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                pairs.push((key.to_owned(), value.to_owned()));
            }
        }
        if pairs.is_empty() {
            return json!({
                "ok": false,
                "error_message": "OAuth callback requires code or error",
            });
        }
        let encoded = pairs
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let sender = entry
            .callback_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(sender) = sender else {
            return json!({
                "ok": false,
                "error_message": "OAuth session is no longer awaiting a callback",
            });
        };
        if sender.send(encoded).is_err() {
            return json!({
                "ok": false,
                "error_message": "OAuth session is no longer awaiting a callback",
            });
        }
        json!({"ok": true, "session_id": session_id})
    }
}

/// Errors from the dashboard browser-callback delivery path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallbackDeliveryError {
    NotFound,
    StateMismatch,
    AlreadyReceived,
    Invalid,
}

impl CallbackDeliveryError {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotFound => "OAuth flow expired",
            Self::StateMismatch => "OAuth callback state mismatch",
            Self::AlreadyReceived => "OAuth callback already received",
            Self::Invalid => "OAuth callback did not include code or error",
        }
    }
}

fn cancel_entry(entry: &Arc<FlowEntry>) -> Value {
    let mut status = entry
        .status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cancelled = false;
    let result = match &*status {
        FlowStatus::Approved => json!({"ok": true, "status": "approved"}),
        FlowStatus::Error(message) => json!({
            "ok": true,
            "status": "error",
            "error_message": message,
        }),
        FlowStatus::Pending => {
            *status = FlowStatus::Error("OAuth cancelled by user".to_owned());
            cancelled = true;
            json!({
                "ok": true,
                "status": "error",
                "error_message": "OAuth cancelled by user",
            })
        }
    };
    drop(status);
    if cancelled {
        entry.abort_and_restore();
        entry.persist();
        entry.notify.notify_waiters();
    }
    result
}

fn flow_snapshot(entry: &FlowEntry, session_id: &str) -> Value {
    let status = entry.status();
    let auth_url = entry
        .auth_url
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let (display_status, error) = match status {
        FlowStatus::Pending if auth_url.is_some() => ("authorization_required", None),
        FlowStatus::Pending => ("starting", None),
        FlowStatus::Approved => ("approved", None),
        FlowStatus::Error(message) => ("error", Some(message)),
    };
    json!({
        "flow_id": session_id,
        "server_name": entry.server_name,
        "status": display_status,
        "authorization_url": auth_url,
        "error": error,
        "tools": entry.tools(),
        "discovery_error": entry.discovery_error(),
    })
}

fn encode_callback_pairs(
    code: Option<&str>,
    state: Option<&str>,
    error: Option<&str>,
    iss: Option<&str>,
) -> Option<String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (key, value) in [
        ("code", code),
        ("state", state),
        ("error", error),
        ("iss", iss),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            pairs.push((key.to_owned(), value.to_owned()));
        }
    }
    if pairs.is_empty() {
        return None;
    }
    Some(
        pairs
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&"),
    )
}

/// Successful flow start payload (`{session_id, auth_url, flow: "pkce"}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowStart {
    pub session_id: String,
    pub auth_url: String,
    pub flow: &'static str,
}

impl FlowStart {
    pub fn to_json(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "auth_url": self.auth_url,
            "flow": self.flow,
        })
    }
}

/// Validate and normalize a client-supplied loopback redirect URI (HTTP only, loopback host,
/// explicit port, no credentials/query/fragment). Empty path defaults to `/callback`.
pub fn validate_client_redirect_uri(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "client_redirect_uri must be an http://127.0.0.1:<port>/callback URI".to_owned(),
        );
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "client_redirect_uri must be a valid loopback http URL".to_owned())?;
    if parsed.scheme() != "http" {
        return Err("client_redirect_uri must use http on a loopback address".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("client_redirect_uri must not include credentials".to_owned());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("client_redirect_uri must not include a query or fragment".to_owned());
    }
    let host = parsed.host_str().unwrap_or("");
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return Err("client_redirect_uri must target 127.0.0.1 or localhost".to_owned());
    }
    if parsed.port().is_none() {
        return Err("client_redirect_uri must include an explicit port".to_owned());
    }
    let mut normalized = parsed;
    if normalized.path().is_empty() || normalized.path() == "/" {
        normalized.set_path("/callback");
    }
    Ok(normalized.to_string())
}

/// Validate a dashboard callback redirect URI: http(s), host present, no credentials/query/
/// fragment, and an absolute path (`/api/mcp/oauth/callback/...`). Loopback is allowed.
pub fn validate_dashboard_redirect_uri(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("dashboard OAuth redirect URI must not be empty".to_owned());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "dashboard OAuth redirect URI must be a valid http(s) URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("dashboard OAuth redirect URI must use http or https".to_owned());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("dashboard OAuth redirect URI must include a host".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("dashboard OAuth redirect URI must not include credentials".to_owned());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("dashboard OAuth redirect URI must not include a query or fragment".to_owned());
    }
    if !parsed.path().starts_with('/') || parsed.path() == "/" {
        return Err(
            "dashboard OAuth redirect URI must include an absolute callback path".to_owned(),
        );
    }
    Ok(parsed.to_string())
}

fn profile_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dashboard_redirects_reject_unsafe_shapes() {
        assert_eq!(
            validate_dashboard_redirect_uri(
                "https://hermes.example.com/api/mcp/oauth/callback/remote"
            )
            .unwrap(),
            "https://hermes.example.com/api/mcp/oauth/callback/remote"
        );
        assert!(
            validate_dashboard_redirect_uri("http://127.0.0.1:8080/api/mcp/oauth/callback/s")
                .is_ok()
        );
        for raw in [
            "",
            "javascript:alert(1)",
            "ftp://example.com/callback",
            "https://user:pass@example.com/callback",
            "https://example.com/callback?x=1",
            "https://example.com/callback#frag",
            "https://example.com/",
            "https://example.com",
        ] {
            assert!(validate_dashboard_redirect_uri(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn validates_and_normalizes_loopback_redirects() {
        for (raw, expected) in [
            (
                "http://127.0.0.1:8412/callback",
                "http://127.0.0.1:8412/callback",
            ),
            (
                "http://localhost:60000/callback",
                "http://localhost:60000/callback",
            ),
            ("http://127.0.0.1:9999", "http://127.0.0.1:9999/callback"),
            (
                "  http://127.0.0.1:8412/callback  ",
                "http://127.0.0.1:8412/callback",
            ),
        ] {
            assert_eq!(
                validate_client_redirect_uri(raw).unwrap(),
                expected,
                "{raw}"
            );
        }
        for raw in [
            "https://127.0.0.1:8412/callback",
            "http://evil.example.com:8412/callback",
            "http://192.168.1.10:8412/callback",
            "http://127.0.0.1/callback",
            "http://user:pass@127.0.0.1:8412/callback",
            "http://127.0.0.1:8412/callback?x=1",
            "http://127.0.0.1:8412/callback#frag",
            "javascript:alert(1)",
            "",
            "not a url",
        ] {
            assert!(validate_client_redirect_uri(raw).is_err(), "{raw}");
        }
    }
}
