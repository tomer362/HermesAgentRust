//! Background processes of `terminal(background=true)`.
//!
//! The registry itself lives in `hermes-exec`; this wrapper supplies the tool-side policy it
//! must not own: credential redaction of everything that leaves it, per-session routing context,
//! subagent handoff target and the completion-notification config hooks.

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hermes_config::completion_notices::CompletionNoticeConfig;
use hermes_exec::{MAX_HANDOFFS_PER_CHILD, WaitPolicy, WatcherRoute};
use serde_json::{Value, json};

pub use hermes_exec::{MAX_OUTPUT_CHARS, MAX_PROCESSES, Process};

/// Redact credentials with the same terminal-output policy as the foreground result.
pub(super) fn redact(text: &str) -> String {
    crate::redact::redact_terminal_output(text, None, false)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct RegistryConfig {
    profile: Option<PathBuf>,
    async_notifications: bool,
}

/// A `hermes-exec` process registry whose results are redacted, with the tool-side
/// notification/handoff context of one session view.
pub struct Registry {
    inner: Arc<hermes_exec::Registry>,
    config: Arc<Mutex<RegistryConfig>>,
    owner: String,
    session_key: String,
    parent_owner: Option<String>,
    delegated_child: bool,
    caller_receives: bool,
    route: WatcherRoute,
    handoff_count: Arc<AtomicUsize>,
}

impl Clone for Registry {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            config: Arc::clone(&self.config),
            owner: self.owner.clone(),
            session_key: self.session_key.clone(),
            parent_owner: self.parent_owner.clone(),
            delegated_child: self.delegated_child,
            caller_receives: self.caller_receives,
            route: self.route.clone(),
            handoff_count: Arc::clone(&self.handoff_count),
        }
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            inner: Arc::new(hermes_exec::Registry::with_redactor(redact)),
            config: Arc::new(Mutex::new(RegistryConfig {
                profile: None,
                async_notifications: false,
            })),
            owner: String::new(),
            session_key: String::new(),
            parent_owner: None,
            delegated_child: false,
            caller_receives: true,
            route: WatcherRoute::default(),
            handoff_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Registry {
    #[allow(clippy::too_many_arguments)]
    fn from_inner(
        inner: hermes_exec::Registry,
        profile: Option<PathBuf>,
        async_notifications: bool,
        owner: String,
        session_key: String,
        parent_owner: Option<String>,
        delegated_child: bool,
        caller_receives: bool,
        route: WatcherRoute,
    ) -> Self {
        Self {
            inner: Arc::new(inner),
            config: Arc::new(Mutex::new(RegistryConfig {
                profile,
                async_notifications,
            })),
            owner,
            session_key,
            parent_owner,
            delegated_child,
            caller_receives,
            route,
            handoff_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// A redacting registry that mirrors running processes to `path` (`processes.json`).
    pub fn with_checkpoint(path: impl AsRef<Path>) -> Self {
        Self {
            inner: Arc::new(
                hermes_exec::Registry::with_redactor(redact)
                    .with_checkpoint(path.as_ref().to_path_buf()),
            ),
            ..Self::default()
        }
    }

    /// A registry bound to a profile's `processes.json` and completed-result receipts
    /// (`logs/process-results`), recovering live host processes and retained results from a
    /// previous host/gateway/CLI instance.
    pub fn for_profile(profile: &Path) -> Self {
        let config = super::effective_terminal_config(profile).unwrap_or_default();
        let inner = hermes_exec::Registry::with_redactor(redact)
            .with_checkpoint(profile.join("processes.json"))
            .with_results_dir(profile.join("logs").join("process-results"))
            .with_output_dir(profile.join("logs").join("process-output"))
            .with_kill_grace_seconds(config.daemon_term_grace_seconds)
            .with_oneshot_completion_wait_seconds(config.oneshot_completion_wait_seconds);
        let registry = Self::from_inner(
            inner,
            Some(profile.to_path_buf()),
            false,
            String::new(),
            String::new(),
            None,
            false,
            true,
            WatcherRoute::default(),
        );
        let backend: Arc<dyn hermes_exec::ExecBackend> = Arc::new(hermes_exec::LocalBackend);
        let _ = registry.inner.recover_from_checkpoint(&backend);
        let _ = registry.inner.restore_completed_results();
        registry
    }

    /// A registry backed by `profile`'s directories but without recovering old PIDs.
    pub fn with_profile(profile: &Path) -> Self {
        let config = super::effective_terminal_config(profile).unwrap_or_default();
        let inner = hermes_exec::Registry::with_redactor(redact)
            .with_checkpoint(profile.join("processes.json"))
            .with_results_dir(profile.join("logs").join("process-results"))
            .with_output_dir(profile.join("logs").join("process-output"))
            .with_kill_grace_seconds(config.daemon_term_grace_seconds)
            .with_oneshot_completion_wait_seconds(config.oneshot_completion_wait_seconds);
        Self::from_inner(
            inner,
            Some(profile.to_path_buf()),
            false,
            String::new(),
            String::new(),
            None,
            false,
            true,
            WatcherRoute::default(),
        )
    }

    /// A view of the same processes acting for `owner` (a gateway/CLI session id).
    pub fn scoped(&self, owner: &str) -> Self {
        let session_key = if self.session_key.is_empty() {
            owner.to_owned()
        } else {
            self.session_key.clone()
        };
        let mut view = self.clone();
        view.inner = Arc::new(self.inner.scoped(owner));
        view.owner = owner.to_owned();
        view.session_key = session_key;
        view.parent_owner = None;
        view.delegated_child = false;
        view.caller_receives = true;
        view.handoff_count = Arc::new(AtomicUsize::new(0));
        view
    }

    /// A view acting for `owner` whose spawned processes carry `session_key` for routing.
    pub fn scoped_with_session(&self, owner: &str, session_key: &str) -> Self {
        let mut view = self.clone();
        view.inner = Arc::new(self.inner.scoped_with_session(owner, session_key));
        view.owner = owner.to_owned();
        view.session_key = session_key.to_owned();
        view.parent_owner = None;
        view.delegated_child = false;
        view.caller_receives = true;
        view.handoff_count = Arc::new(AtomicUsize::new(0));
        view
    }

    /// A subagent task view over the same registry: processes are owned by the child
    /// `owner`, routed through the parent conversation, and can be handed off to the parent.
    pub fn child_view(&self, owner: &str) -> Self {
        self.child_view_for(owner, &self.owner, &self.session_key)
    }

    /// Explicit-parent form used by delegation hosts whose parent context is updated per turn.
    pub fn child_view_for(
        &self,
        owner: &str,
        parent_owner: &str,
        parent_session_key: &str,
    ) -> Self {
        let parent_owner = if parent_owner.is_empty() {
            if self.owner.is_empty() {
                self.session_key.clone()
            } else {
                self.owner.clone()
            }
        } else {
            parent_owner.to_owned()
        };
        let session_key = if parent_session_key.is_empty() {
            if self.session_key.is_empty() {
                parent_owner.clone()
            } else {
                self.session_key.clone()
            }
        } else {
            parent_session_key.to_owned()
        };
        let mut view = self.clone();
        view.inner = Arc::new(self.inner.scoped_with_session(owner, &session_key));
        view.owner = owner.to_owned();
        view.session_key = session_key;
        view.parent_owner = (!parent_owner.is_empty()).then_some(parent_owner);
        view.delegated_child = true;
        view.caller_receives = false;
        view.handoff_count = Arc::new(AtomicUsize::new(0));
        view
    }

    /// Builder: set the conversation routing key on this view.
    pub fn with_session_key(mut self, session_key: &str) -> Self {
        if !session_key.is_empty() {
            self.session_key = session_key.to_owned();
            if self.owner.is_empty() {
                self.inner = Arc::new(self.inner.scoped_with_session(session_key, session_key));
                self.owner = session_key.to_owned();
            } else {
                self.inner = Arc::new(self.inner.scoped_with_session(&self.owner, session_key));
            }
        }
        self
    }

    /// Builder: watcher/gateway routing fields stamped on spawned processes.
    pub fn with_route(mut self, route: WatcherRoute) -> Self {
        self.route = route;
        self
    }

    pub fn set_async_notifications(&self, enabled: bool) {
        lock(&self.config).async_notifications = enabled;
    }

    pub fn async_notifications(&self) -> bool {
        lock(&self.config).async_notifications
    }

    pub fn profile_path(&self) -> Option<PathBuf> {
        lock(&self.config).profile.clone()
    }

    pub fn completion_config(&self) -> CompletionNoticeConfig {
        let Some(profile) = self.profile_path() else {
            return CompletionNoticeConfig::default();
        };
        crate::profile_config::read_config(&profile)
            .ok()
            .and_then(|source| CompletionNoticeConfig::parse(&source).ok())
            .unwrap_or_default()
    }

    pub fn owner_key(&self) -> &str {
        &self.owner
    }

    pub fn session_key(&self) -> &str {
        if self.session_key.is_empty() {
            &self.owner
        } else {
            &self.session_key
        }
    }

    pub fn parent_session_id(&self) -> String {
        self.session_key().to_owned()
    }

    pub fn route(&self) -> WatcherRoute {
        self.route.clone()
    }

    pub fn delegated_child(&self) -> bool {
        self.delegated_child
    }

    pub fn surface_child_notifications(&self) -> bool {
        self.completion_config().surface_child_process_notifications
    }

    pub fn wait_policy(&self) -> WaitPolicy {
        let config = self.completion_config();
        let async_ok = self.async_notifications();
        WaitPolicy {
            enabled: async_ok && config.should_auto_promote_wait(),
            deliverable: async_ok && config.notifications_enabled(),
            caller_receives_completion: self.caller_receives,
        }
    }

    /// Drain process notices for a turn admission/drain loop. `display.background_process_notifications: off`
    /// still consumes process events but reports none, while async delegation results always land.
    pub fn drain_for_turn(
        &self,
        session_key: &str,
        skip_poll_observed: bool,
    ) -> Vec<(Value, String)> {
        if !self.async_notifications() {
            return Vec::new();
        }
        // Advance detached liveness and due heartbeats at every drain boundary.
        self.inner.tick();
        let config = self.completion_config();
        let mut events = self.inner.drain_notifications_with_options(
            session_key,
            None,
            config.surface_child_process_notifications,
            skip_poll_observed,
        );
        if !config.drives_turns() {
            events.retain(|(event, _)| {
                event.get("type").and_then(Value::as_str) == Some("async_delegation")
            });
        }
        events
    }

    /// `process_manage(action="handoff")`: transfer a running child-owned process to the parent.
    pub fn handoff(&self, session_id: &str, note: &str) -> Value {
        let note = note.trim();
        if note.is_empty() {
            return json!({"error": "handoff requires `data`: one sentence saying what the process is for and what the parent should do with its result."});
        }
        let Some(parent) = self
            .parent_owner
            .as_deref()
            .filter(|owner| !owner.is_empty())
        else {
            return json!({"error": "handoff is only available to a running subagent with a live parent; you are not one."});
        };
        if self.handoff_count.load(Ordering::Relaxed) >= MAX_HANDOFFS_PER_CHILD {
            return json!({"error": format!("handoff cap reached ({MAX_HANDOFFS_PER_CHILD} per subagent); wait on or kill the rest yourself.")});
        }
        let Some(session) = self.inner.transfer_ownership(
            session_id,
            &self.owner,
            parent,
            self.session_key(),
            note,
        ) else {
            return json!({"error": format!("cannot hand off {session_id}: not a running process you own (already exited? read its result with poll/log and report it instead).")});
        };
        self.handoff_count.fetch_add(1, Ordering::Relaxed);
        json!({
            "status": "handed_off",
            "session_id": session.id(),
            "command": session.command_text(),
            "note": "Your parent now owns this process and will receive its completion; you will not. Mention the handoff in your final answer.",
        })
    }

    pub fn handed_off_processes(&self, owner: &str) -> Vec<Value> {
        self.inner.handed_off_from(owner)
    }
}

impl Deref for Registry {
    type Target = hermes_exec::Registry;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
