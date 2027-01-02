//! Generic slash-command confirmation primitive, ported from upstream
//! `approval/slash_confirm.py`.
//!
//! Expensive slash commands register a pending confirm keyed by session before rendering the
//! Approve Once / Always Approve / Cancel card; adapters resolve it through
//! [`SlashConfirmRegistry::resolve`] and send the handler's text result as a follow-up. State is
//! bounded to one pending confirm per session (a newer prompt supersedes it), expires after the
//! timeout, and pops before running so duplicate callbacks cannot run the handler twice.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::approval::{ApprovalAuthority, ApprovalRefusal};

/// Default pending lifetime (upstream `DEFAULT_TIMEOUT_SECONDS`).
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 300.0;

/// Future returned by a pending slash-confirm handler.
pub type SlashConfirmFuture = Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>;
/// Handler invoked with the chosen answer (`once` / `always` / `cancel`).
pub type SlashConfirmHandler = Arc<dyn Fn(String) -> SlashConfirmFuture + Send + Sync>;
/// Injectable wall-clock source returning Unix seconds.
pub type SlashConfirmClock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn system_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

struct PendingEntry {
    confirm_id: String,
    command: String,
    handler: Option<SlashConfirmHandler>,
    created_at: f64,
    authority: Option<ApprovalAuthority>,
}

/// Read-only snapshot of one pending slash confirmation.
#[derive(Debug, Clone)]
pub struct PendingSlashConfirm {
    pub session_key: String,
    pub confirm_id: String,
    pub command: String,
    pub created_at: f64,
    pub authority: Option<ApprovalAuthority>,
}

#[derive(Default)]
struct RegistryState {
    pending: HashMap<String, PendingEntry>,
}

/// Pending slash-command confirmations shared between a gateway runner and adapters.
#[derive(Clone)]
pub struct SlashConfirmRegistry {
    inner: Arc<Mutex<RegistryState>>,
    clock: SlashConfirmClock,
    timeout: f64,
}

impl Default for SlashConfirmRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SlashConfirmRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryState::default())),
            clock: Arc::new(system_clock),
            timeout: DEFAULT_TIMEOUT_SECONDS,
        }
    }

    /// Replace the wall clock used for staleness checks (deterministic tests).
    #[must_use]
    pub fn with_clock(mut self, clock: SlashConfirmClock) -> Self {
        self.clock = clock;
        self
    }

    /// Override the pending lifetime in seconds.
    #[must_use]
    pub fn with_timeout(mut self, timeout: f64) -> Self {
        self.timeout = if timeout.is_finite() && timeout > 0.0 {
            timeout
        } else {
            DEFAULT_TIMEOUT_SECONDS
        };
        self
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    /// Register a pending confirm, superseding any prior one for the session.
    pub fn register(
        &self,
        session_key: &str,
        confirm_id: &str,
        command: &str,
        handler: SlashConfirmHandler,
        authority: Option<ApprovalAuthority>,
    ) {
        let now = self.now();
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .insert(
                session_key.to_owned(),
                PendingEntry {
                    confirm_id: confirm_id.to_owned(),
                    command: command.to_owned(),
                    handler: Some(handler),
                    created_at: now,
                    authority,
                },
            );
    }

    /// Pending confirm snapshot for a session, or `None`.
    pub fn get_pending(&self, session_key: &str) -> Option<PendingSlashConfirm> {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .pending
            .get(session_key)
            .map(|entry| PendingSlashConfirm {
                session_key: session_key.to_owned(),
                confirm_id: entry.confirm_id.clone(),
                command: entry.command.clone(),
                created_at: entry.created_at,
                authority: entry.authority.clone(),
            })
    }

    /// Drop the pending confirm for `session_key` without running it.
    pub fn clear(&self, session_key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .remove(session_key);
    }

    /// Drop the pending confirm when older than `timeout` seconds (default registry timeout).
    pub fn clear_if_stale(&self, session_key: &str, timeout: Option<f64>) -> bool {
        let timeout = timeout.unwrap_or(self.timeout);
        let now = self.now();
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let stale = state
            .pending
            .get(session_key)
            .is_some_and(|entry| now - entry.created_at > timeout);
        if stale {
            state.pending.remove(session_key);
        }
        stale
    }

    /// Whether an actor may answer the pending confirm. A missing/superseded confirm never
    /// refuses (the resolver reports it as before); a recorded authority uses the confirmed
    /// command as its slash floor.
    pub fn check_answer(
        &self,
        session_key: &str,
        confirm_id: &str,
        actor_id: &str,
        admin_ids: &[String],
        admitted: bool,
    ) -> Result<(), ApprovalRefusal> {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = state.pending.get(session_key) else {
            return Ok(());
        };
        if entry.confirm_id != confirm_id {
            return Ok(());
        }
        let Some(authority) = entry.authority.as_ref() else {
            return Ok(());
        };
        let command = entry
            .command
            .trim()
            .trim_start_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("")
            .replace('_', "-");
        authority.check_slash_command(actor_id, admin_ids, admitted, &command)
    }

    /// Run the pending handler with `choice` (`once` / `always` / `cancel`).
    ///
    /// Returns the handler's output text, or `None` when the confirm was stale, already
    /// resolved, or the `confirm_id` does not match (superseded prompt). Handler failures become
    /// the upstream `❌ Error handling confirmation: ...` text.
    pub async fn resolve(
        &self,
        session_key: &str,
        confirm_id: &str,
        choice: &str,
        timeout: Option<f64>,
    ) -> Option<String> {
        let timeout = timeout.unwrap_or(self.timeout);
        let now = self.now();
        let taken = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let matches = state
                .pending
                .get(session_key)
                .is_some_and(|entry| entry.confirm_id == confirm_id);
            if !matches {
                return None;
            }
            let entry = state.pending.remove(session_key)?;
            if now - entry.created_at > timeout {
                return None;
            }
            entry.handler
        };
        let handler = taken?;
        match handler(choice.to_owned()).await {
            Ok(result) => result,
            Err(error) => Some(format!("❌ Error handling confirmation: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn handler(
        seen: Arc<Mutex<Vec<String>>>,
        counter: Arc<AtomicUsize>,
        result: Option<String>,
    ) -> SlashConfirmHandler {
        Arc::new(move |choice| {
            let seen = seen.clone();
            let counter = counter.clone();
            let result = result.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push(choice);
                Ok(result)
            })
        })
    }

    #[tokio::test]
    async fn register_resolve_runs_once_and_reports_superseded_ids() {
        let now = Arc::new(Mutex::new(100.0));
        let clock_now = now.clone();
        let registry =
            SlashConfirmRegistry::new().with_clock(Arc::new(move || *clock_now.lock().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::new(AtomicUsize::new(0));
        registry.register(
            "sess-1",
            "c1",
            "/reload mcp",
            handler(seen.clone(), counter.clone(), Some("reloaded".to_owned())),
            None,
        );
        let pending = registry.get_pending("sess-1").unwrap();
        assert_eq!(pending.confirm_id, "c1");
        assert_eq!(pending.command, "/reload mcp");
        assert_eq!(
            registry.resolve("sess-1", "wrong", "once", None).await,
            None
        );
        assert_eq!(
            registry.resolve("sess-1", "c1", "once", None).await,
            Some("reloaded".to_owned())
        );
        assert_eq!(registry.resolve("sess-1", "c1", "once", None).await, None);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        assert_eq!(*seen.lock().unwrap(), vec!["once".to_owned()]);

        // A newer prompt supersedes the older one for the same session.
        registry.register(
            "sess-1",
            "c2",
            "/reload mcp",
            handler(seen.clone(), counter.clone(), None),
            None,
        );
        registry.register(
            "sess-1",
            "c3",
            "/reload mcp",
            handler(seen.clone(), counter.clone(), Some("third".to_owned())),
            None,
        );
        assert_eq!(registry.get_pending("sess-1").unwrap().confirm_id, "c3");
        assert_eq!(registry.resolve("sess-1", "c2", "always", None).await, None);
        assert_eq!(
            registry.resolve("sess-1", "c3", "cancel", None).await,
            Some("third".to_owned())
        );
        assert!(registry.get_pending("sess-1").is_none());
    }

    #[tokio::test]
    async fn expiry_clear_and_handler_error_text() {
        let now = Arc::new(Mutex::new(1000.0));
        let clock_now = now.clone();
        let registry = SlashConfirmRegistry::new()
            .with_clock(Arc::new(move || *clock_now.lock().unwrap()))
            .with_timeout(30.0);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::new(AtomicUsize::new(0));
        registry.register(
            "sess-1",
            "c1",
            "/clear",
            handler(seen, counter, Some("never".to_owned())),
            None,
        );
        *now.lock().unwrap() = 1040.0;
        assert_eq!(registry.resolve("sess-1", "c1", "once", None).await, None);
        assert!(registry.get_pending("sess-1").is_none());

        registry.register(
            "sess-1",
            "c2",
            "/clear",
            Arc::new(|_| Box::pin(async { Err("boom".to_owned()) })),
            None,
        );
        assert_eq!(
            registry.resolve("sess-1", "c2", "once", None).await,
            Some("❌ Error handling confirmation: boom".to_owned())
        );

        registry.register(
            "sess-1",
            "c3",
            "/clear",
            Arc::new(|_| Box::pin(async { Ok(None) })),
            None,
        );
        *now.lock().unwrap() = 2000.0;
        assert!(registry.clear_if_stale("sess-1", Some(10.0)));
        assert!(registry.get_pending("sess-1").is_none());
        assert!(!registry.clear_if_stale("sess-1", None));

        registry.register(
            "sess-2",
            "c4",
            "/clear",
            Arc::new(|_| Box::pin(async { Ok(None) })),
            None,
        );
        registry.clear("sess-2");
        assert!(registry.get_pending("sess-2").is_none());
    }

    #[tokio::test]
    async fn authority_refuses_non_requesters_only_for_matching_pending_confirm() {
        let registry = SlashConfirmRegistry::new();
        registry.register(
            "sess-1",
            "c1",
            "/reload mcp",
            Arc::new(|_| Box::pin(async { Ok(Some("ok".to_owned())) })),
            Some(ApprovalAuthority {
                requester_id: "7".to_owned(),
                requester_name: "Ann".to_owned(),
                approvers: vec!["8".to_owned()],
                ..ApprovalAuthority::default()
            }),
        );
        assert!(
            registry
                .check_answer("sess-1", "c1", "7", &[], true)
                .is_ok()
        );
        assert!(
            registry
                .check_answer("sess-1", "c1", "8", &[], true)
                .is_ok()
        );
        let refusal = registry
            .check_answer("sess-1", "c1", "99", &[], true)
            .unwrap_err();
        assert!(refusal.text().contains("Ann"), "{}", refusal.text());
        // Wrong confirm id or missing pending never refuses here.
        assert!(
            registry
                .check_answer("sess-1", "c2", "99", &[], true)
                .is_ok()
        );
        assert!(
            registry
                .check_answer("other", "c1", "99", &[], true)
                .is_ok()
        );
    }
}
